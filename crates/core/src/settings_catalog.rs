//! 設定のカテゴリ、行、共有設定の値と保存先。

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Page {
    #[default]
    General,
    Providers,
    Plugins,
    Mcp,
    Keys,
    Connection,
    Sharing,
    Data,
    Resources,
    Project,
    About,
}

impl Page {
    pub const ALL: [Self; 11] = [
        Self::General,
        Self::Project,
        Self::Keys,
        Self::Providers,
        Self::Mcp,
        Self::Plugins,
        Self::Connection,
        Self::Sharing,
        Self::Data,
        Self::Resources,
        Self::About,
    ];

    pub fn id(self) -> &'static str {
        match self {
            Self::General => "general",
            Self::Resources => "resources",
            Self::Providers => "providers",
            Self::Plugins => "plugins",
            Self::Mcp => "agent-mcp",
            Self::Keys => "keys",
            Self::Connection => "connection",
            Self::Sharing => "sharing",
            Self::Data => "data",
            Self::Project => "project",
            Self::About => "about",
        }
    }

    pub fn nav_group(self) -> &'static str {
        match self {
            Self::General | Self::Project | Self::Keys => "基本",
            Self::Providers | Self::Mcp | Self::Plugins => "AI と拡張",
            Self::Connection | Self::Sharing => "端末と外部連携",
            Self::Data | Self::Resources | Self::About => "管理",
        }
    }

    pub fn title(self) -> &'static str {
        match self {
            Self::General => "一般",
            Self::Resources => "CPU・メモリ",
            Self::Providers => "プロバイダー",
            Self::Plugins => "プラグイン",
            Self::Mcp => "AI が使う MCP",
            Self::Keys => "ショートカット",
            Self::Connection => "スマホ・別 PC",
            Self::Sharing => "外部アプリ連携",
            Self::Data => "データと容量",
            Self::Project => "プロジェクト",
            Self::About => "アプリ情報",
        }
    }

    pub fn summary(self) -> &'static str {
        match self {
            Self::General => "見た目・入力・スレッドの自動処理・会話の圧縮",
            Self::Project => "開いているフォルダにだけ適用される設定",
            Self::Keys => "キーボードショートカットの確認と変更（キーを押して編集）",
            Self::Providers => "各 AI CLI の導入・ログイン・更新と、既定モデル・価格",
            Self::Mcp => "Claude Code・Codex が起動時に読み込む MCP サーバー",
            Self::Plugins => "サイドバーに並べる組み込み機能と Web プラグイン",
            Self::Connection => "この PC の待ち受け設定と、スマホ・ほかの PC との接続",
            Self::Sharing => "外部アプリから hisyocode を MCP サーバーとして操作するための設定",
            Self::Data => "会話履歴の整理・書き出し、トークン使用量、保存領域の管理",
            Self::Resources => "この PC の CPU・メモリ・GPU の使用状況と直近 5 分の推移",
            Self::About => "バージョン確認・アプリの更新・ログと診断情報の書き出し",
        }
    }

    pub fn groups(self) -> &'static [Group] {
        match self {
            Self::Resources => &[Group::Settings(
                "",
                &[Row("resources", "リソース使用量", "")],
            )],
            Self::General => &[
                Group::Settings(
                    "表示",
                    &[
                        Row("theme", "テーマ", ""),
                        Row("color-theme", "カラーセット", ""),
                        Row("custom-theme", "独自テーマ", ""),
                        Row("text-size", "文字の大きさ", ""),
                        Row("chat-width", "会話の幅", ""),
                        Row("body-font", "会話の本文の書体", ""),
                        Row("code-font", "会話のコードの書体", ""),
                        Row("reduced-motion", "アニメーションを減らす", ""),
                        Row("language", "言語", ""),
                        Row("editor", "エディタ", ""),
                        Row(
                            "settings.toggleResources",
                            "左下に CPU 使用量を表示",
                            "サイドバーの左下に使用率を表示",
                        ),
                        Row("os-notify", "OS 通知", ""),
                        Row("notify-sound", "通知音", ""),
                        Row(
                            "workspace.toggleGrouping",
                            "サイドバーをワークスペースでまとめる",
                            "スレッド一覧を登録したワークスペースごとに分類",
                        ),
                    ],
                ),
                Group::Settings(
                    "新規スレッドと入力",
                    &[
                        Row(
                            "default-permission",
                            "既定の承認方法",
                            "新規スレッドで最初に選ばれる承認方法",
                        ),
                        Row(
                            "features.toggleAutoWorktree",
                            "worktree を自動で作る",
                            "新規スレッドを別の Git worktree で開始",
                        ),
                        Row(
                            "features.toggleSendKey",
                            "Shift+Enter で送信",
                            "オフなら Enter で送信、Shift+Enter で改行",
                        ),
                        Row("voice-input", "音声入力", ""),
                        Row(
                            "features.toggleSuggest",
                            "次に送る文を提案",
                            "返答のあとに入力候補を表示",
                        ),
                    ],
                ),
                Group::Settings(
                    "スレッドの自動処理",
                    &[
                        Row("features.toggleAutoTitle", "タイトルを自動で付ける", ""),
                        Row(
                            "titles.setInstructions",
                            "タイトルの付け方",
                            "自動生成するときのルールを編集",
                        ),
                        Row(
                            "features.toggleWorking",
                            "作業内容を一覧に出す",
                            "実行中の操作をサイドバーとタブに表示",
                        ),
                        Row(
                            "features.toggleAutoPrLink",
                            "PR を自動でひも付ける",
                            "ブランチに対応する GitHub PR をスレッドに結び付ける",
                        ),
                        Row(
                            "features.toggleAutoSettle",
                            "応答が終わったら「完了」へ移す",
                            "返答が終わったスレッドをサイドバーの完了欄へ移動",
                        ),
                    ],
                ),
                Group::Settings(
                    "Git",
                    &[
                        Row(
                            "git.toggleKeepDefaultFresh",
                            "既定ブランチを最新に保つ",
                            "取得して、早送りできるときだけ進める",
                        ),
                        Row(
                            "git.toggleStripAiCoauthor",
                            "マージで AI の共著者行を外す",
                            "スカッシュのときだけ。人の共著者は残る",
                        ),
                        Row(
                            "git.setBranchPrefix",
                            "ブランチ名の接頭辞",
                            "新しい worktree のブランチ名の先頭",
                        ),
                        Row(
                            "git.setBranchInstructions",
                            "ブランチ名の付け方",
                            "最初の依頼から名前を付けるときのルールを編集",
                        ),
                    ],
                ),
                Group::Settings(
                    "作業の継続",
                    &[
                        Row("settings.toggleKeepAwake", "作業中は PC をスリープさせない", ""),
                        Row("settings.toggleKeepRunning", "作業中は閉じても続ける", ""),
                        Row("settings.toggleResumeWork", "再起動前の作業を自動で続ける", ""),
                        Row("settings.toggleHibernate", "待機が続いた AI のプロセスを止める", ""),
                        Row("hibernate-after", "待機の時間", ""),
                    ],
                ),
                Group::Settings(
                    "自動アーカイブ",
                    &[
                        Row(
                            "features.toggleAutoArchive",
                            "放置したスレッドを自動でアーカイブ",
                            "ピン留め・スヌーズ中・実行中のスレッドは対象外",
                        ),
                        Row(
                            "auto-archive-after",
                            "アーカイブするまでの時間",
                            "最後のやり取りからの経過時間",
                        ),
                    ],
                ),
                Group::Settings(
                    "会話の圧縮",
                    &[
                        Row(
                            "composer.toggleAutoCompact",
                            "Claude 本体の自動圧縮",
                            "オフにすると hisyocode から起動する Claude だけ本体の自動圧縮を停止（ほかの AI には影響しません）",
                        ),
                        Row(
                            "features.toggleCacheCompact",
                            "時間が空いた長い会話を先に圧縮（Claude）",
                            "キャッシュ期限切れ後に送るとき、長い会話を先に圧縮して消費を抑える",
                        ),
                        Row("compaction-details", "詳細設定（しきい値・ほかの AI）", ""),
                        Row(
                            "cache-compact-claude-ttl",
                            "Claude のキャッシュ期限",
                            "API キーの 5 分キャッシュを使う場合は 5 分に変更",
                        ),
                        Row(
                            "features.toggleCodexCacheCompact",
                            "Codex でも時間が空いたら先に圧縮",
                            "",
                        ),
                        Row("cache-compact-codex-ttl", "Codex のキャッシュ期限", ""),
                        Row(
                            "features.toggleOpenCodeCacheCompact",
                            "OpenCode でも時間が空いたら先に圧縮",
                            "",
                        ),
                        Row(
                            "cache-compact-opencode-ttl",
                            "OpenCode のキャッシュ期限",
                            "",
                        ),
                        Row(
                            "cache-compact-tokens",
                            "先に圧縮する会話の長さ",
                            "標準は 200k トークン超の長い会話だけを対象",
                        ),
                        Row(
                            "features.toggleAutoCompact",
                            "コンテキスト使用率で自動圧縮",
                            "AI 本体の自動圧縮とは別に、待機中に指定の使用率へ達したら圧縮",
                        ),
                        Row("compact-threshold", "圧縮を始める使用率", ""),
                    ],
                ),
            ],
            Self::Providers => &[
                Group::Settings(
                    "インストールとログイン",
                    &[
                        Row("provider-status", "プロバイダーの状態・ログイン", ""),
                        Row(
                            "provider-versions",
                            "取得したバージョン情報",
                            "アイコンにカーソルを置くと検出結果を表示",
                        ),
                    ],
                ),
                Group::Settings(
                    "モデルと価格",
                    &[
                        Row(
                            "provider-defaults",
                            "既定のモデル・思考量",
                            "新規スレッドで最初に選ばれるモデル・思考量・アカウント",
                        ),
                        Row(
                            "model-visibility",
                            "一覧に出すモデル",
                            "プロバイダーを開いてモデルの表示・非表示を切り替え",
                        ),
                        Row(
                            "model-prices",
                            "モデルの独自価格",
                            "公開料金表の代わりに使う単価を設定",
                        ),
                    ],
                ),
            ],
            Self::Plugins => &[
                Group::Settings(
                    "サイドバー",
                    &[
                        Row(
                            "plugins-visibility",
                            "サイドバーに表示",
                            "組み込み機能と Web プラグインをサイドバーへ表示",
                        ),
                        Row(
                            "plugins-position",
                            "サイドバーでの位置",
                            "一覧の上と下のどちらに置くかを選択",
                        ),
                    ],
                ),
                Group::BuiltinPlugins,
                Group::Settings(
                    "Web プラグイン",
                    &[Row(
                        "plugins-custom",
                        "カスタム Web プラグイン",
                        "任意の URL をサイドバーに追加",
                    )],
                ),
            ],
            Self::Keys => &[Group::Settings(
                "",
                &[
                    Row("keys.list", "キー割り当て", ""),
                    Row("keys.reset", "すべて初期値に戻す", ""),
                ],
            )],
            Self::Connection => &[
                Group::Settings(
                    "この PC",
                    &[
                        Row(
                            "listen-scope",
                            "ほかの端末からの接続を受け付ける",
                            "オフにするとこの PC 内だけで待ち受け",
                        ),
                        Row(
                            "connection-autostart",
                            "アプリ起動時に自動で待ち受ける",
                            "オフにすると次回から手動で起動するまで接続を受け付けない",
                        ),
                        Row("connection-details", "詳細設定", ""),
                        Row("server", "接続サーバー", "今すぐ待ち受けを開始・停止"),
                        Row(
                            "listen-address",
                            "待ち受けるアドレス",
                            "スマホや別 PC から接続する IP アドレス",
                        ),
                        Row(
                            "login-startup",
                            "PC 起動時にバックグラウンド起動",
                            "アプリを開いていなくても接続サーバーを常駐",
                        ),
                        Row(
                            "phone-apns",
                            "プッシュ通知 (APNs)",
                            "iOS アプリへ通知を送るための設定ファイルを読み込む",
                        ),
                    ],
                ),
                Group::Settings(
                    "ほかの端末",
                    &[
                        Row("phone-pair", "スマホをつなぐ", "QR コードを読み取ってスマホから操作"),
                        Row("phone-devices", "つないだスマホ", ""),
                        Row(
                            "link-url",
                            "ほかの PC をつなぐ",
                            "接続用 URL を発行するか、相手の URL を入力して連携",
                        ),
                        Row("linked-pcs", "つないだ PC", ""),
                    ],
                ),
            ],
            Self::Mcp => &[Group::Settings("", &[Row("agent-mcp", "AI が使う MCP", "")])],
            Self::Sharing => &[Group::Settings(
                "",
                &[Row("mcp", "外部アプリ連携 (MCP)", "")],
            )],
            Self::Data => &[
                Group::Settings(
                    "会話履歴",
                    &[
                        Row(
                            "history",
                            "会話の記録",
                            "保存している件数の確認と古い記録の削除",
                        ),
                        Row(
                            "thread.export",
                            "選択中の会話を書き出す",
                            "開いている会話を Markdown ファイルで保存",
                        ),
                    ],
                ),
                Group::Settings(
                    "使用量",
                    &[Row(
                        "usage",
                        "トークン・費用の合計",
                        "全スレッドの累計使用量を確認",
                    )],
                ),
                Group::Settings(
                    "保存領域",
                    &[Row(
                        "storage.organize",
                        "ストレージ",
                        "キャッシュやログの使用量確認と不要データの整理",
                    )],
                ),
            ],
            Self::About => &[Group::Settings(
                "hisyocode",
                &[
                    Row("version", "バージョンと更新", ""),
                    Row("update-channel", "更新の配信先", ""),
                    Row("update-apply", "更新の入れ方", ""),
                    Row("log-path", "ログの場所", "デバッグログの保存先を開く"),
                    Row(
                        "diagnostics.export",
                        "診断ログを書き出す",
                        "不具合調査用のログをまとめて保存",
                    ),
                ],
            )],
            Self::Project => &[Group::Settings(
                "",
                &[
                    Row(
                        "project.identity",
                        "名前と表示",
                        "サイドバーでの表示名・アイコン・ピン留め・アーカイブ",
                    ),
                    Row(
                        "project-providers",
                        "使うプロバイダー",
                        "このプロジェクトで有効にする AI プロバイダー",
                    ),
                    Row(
                        "repository",
                        "リポジトリ",
                        "このプロジェクトにひも付ける Git リポジトリ",
                    ),
                    Row("diff-comments", "差分コメント", "差分パネルで付けたメモ一覧"),
                    Row(
                        "project-actions",
                        "アクション",
                        "このフォルダで実行するコマンドや開発サーバーの登録",
                    ),
                    Row(
                        "running-servers",
                        "起動中のサーバー",
                        "アクションから起動したサーバーを停止",
                    ),
                    Row("schedule", "定期実行", "アクションを決まったタイミングで自動実行"),
                    Row("issues", "Issue", "リポジトリの Issue を取得・作成"),
                    Row(
                        "settings.resetProject",
                        "このフォルダの上書き設定を戻す",
                        ".hisyocode/settings.json を消して全体設定に戻す",
                    ),
                ],
            )],
        }
    }
}

pub enum Group {
    Settings(&'static str, &'static [Row]),
    BuiltinPlugins,
}

impl Group {
    pub fn title(&self) -> &'static str {
        match self {
            Self::Settings(title, _) => title,
            Self::BuiltinPlugins => "組み込み",
        }
    }
}

#[derive(Clone, Copy)]
pub struct Row(pub &'static str, pub &'static str, pub &'static str);

use std::{
    path::Path,
    sync::{
        atomic::{AtomicU64, Ordering},
        Mutex,
    },
};

use serde::Serialize;
use serde_json::{json, Value};

use crate::{
    account_profiles, defaults, extra, generate, model_catalog, project_meta, project_providers,
    settings_layers::{self, Layer},
    sidebar_plugins::{self, SidebarPosition},
    titles, ui_prefs,
};

pub const CONFIG: &str = "~/.hisyocode/config.json";
pub const UI_PREFS: &str = "~/.hisyocode/ui-prefs.json";
pub const DEFAULTS: &str = "~/.hisyocode/defaults.json";
pub const PROJECT_META: &str = "~/.hisyocode/projects.json";
pub const PROJECT_PROVIDERS: &str = "~/.hisyocode/project-providers.json";
const PLUGINS: &str = "~/.hisyocode/sidebar-plugins.json";
pub const PROJECT_LAYER: &str = ".hisyocode/settings.json";

// The desktop writer and the embedded phone server update the same files.
pub fn update<T>(write: impl FnOnce() -> Result<T, String>) -> Result<T, String> {
    static WRITES: Mutex<()> = Mutex::new(());
    let _guard = WRITES.lock().unwrap_or_else(|error| error.into_inner());
    write()
}

static PHONE_REVISION: AtomicU64 = AtomicU64::new(0);

pub fn phone_revision() -> u64 {
    PHONE_REVISION.load(Ordering::Acquire)
}

impl Row {
    pub fn layered(self) -> Option<&'static str> {
        match self.0 {
            "features.toggleAutoWorktree" => Some("worktree"),
            "features.toggleAutoTitle" => Some("title"),
            "features.toggleAutoPrLink" => Some("pr"),
            "features.toggleSuggest" => Some("suggest"),
            "features.toggleAutoSettle" => Some("settle"),
            "features.toggleAutoCompact" => Some("compact"),
            "features.toggleAutoArchive" => Some("archive"),
            _ => None,
        }
    }
}

pub const PROJECT_ONLY: &str = "開いているフォルダだけに保存";

pub fn layer_description(description: &str, flag: &settings_layers::ResolvedFlag) -> String {
    match (flag.source, description) {
        (Layer::Project, "") => PROJECT_ONLY.into(),
        (Layer::Project, text) => format!("{text} · {PROJECT_ONLY}"),
        _ => description.into(),
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Choice {
    pub value: String,
    pub label: String,
    #[serde(skip_serializing_if = "str::is_empty")]
    pub description: &'static str,
}

impl Choice {
    fn new(value: impl Into<String>, label: impl Into<String>) -> Self {
        Self {
            value: value.into(),
            label: label.into(),
            description: "",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Field {
    pub id: String,
    pub name: String,
    pub description: String,
    pub kind: &'static str,
    pub value: Value,
    pub default: Value,
    pub storage: &'static str,
    pub layer: &'static str,
    pub conflict: bool,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub choices: Vec<Choice>,
}

impl Field {
    fn new(
        row: Row,
        kind: &'static str,
        value: impl Into<Value>,
        default: impl Into<Value>,
        storage: &'static str,
    ) -> Self {
        Self {
            id: row.0.into(),
            name: row.1.into(),
            description: row.2.into(),
            kind,
            value: value.into(),
            default: default.into(),
            storage,
            layer: Layer::User.label(),
            conflict: false,
            choices: Vec::new(),
        }
    }

    fn child(mut self, id: &str, name: impl Into<String>) -> Self {
        self.id.push('.');
        self.id.push_str(id);
        self.name = name.into();
        self
    }

    fn select(mut self, choices: Vec<Choice>) -> Self {
        self.kind = "select";
        self.choices = choices;
        self
    }
}

pub const PROVIDERS: [&str; 7] = [
    "codex", "claude", "opencode", "agy", "grok", "cursor", "devin",
];

pub fn provider_label(id: &str) -> &str {
    match id {
        "codex" => "Codex",
        "claude" => "Claude",
        "opencode" => "OpenCode",
        "agy" | "antigravity" => "Antigravity",
        "grok" => "Grok",
        "cursor" => "Cursor",
        "devin" => "Devin",
        other => crate::acp_agents::label(other).unwrap_or(other),
    }
}

pub fn provider_permission_text(provider: Option<&str>, mode: &crate::session::PermissionMode) -> (&'static str, &'static str) {
    use crate::session::PermissionMode::*;

    match (provider, mode) {
        (Some("claude" | "agy"), Supervised) => ("Default", "承認が必要な操作を確認"),
        (Some("claude" | "agy"), AutoEdits) => ("Accept edits", "ファイル編集は自動で許可、ほかは都度確認"),
        (Some("claude" | "agy"), Auto) => ("Auto", "危険な操作だけ確認"),
        (Some("claude"), FullAccess) => ("Bypass permissions", "操作を確認なしで実行"),
        (Some("agy"), FullAccess) => ("Bypass", "許可できる操作を自動で承認"),
        (Some("codex"), Supervised) => ("Read Only", "読み取りのみ、編集と通信は確認"),
        (Some("codex"), AutoEdits) => ("Ask for approval", "フォルダ内で編集・実行、範囲外の編集と通信は確認"),
        (Some("codex"), Auto) => ("Workspace (never)", "フォルダ内で編集・実行、範囲外の編集と通信は制限"),
        (Some("codex"), FullAccess) => ("Full Access", "サンドボックスと承認確認なしで実行"),
        _ => permission_text(mode),
    }
}

pub fn permission_text(mode: &crate::session::PermissionMode) -> (&'static str, &'static str) {
    use crate::session::PermissionMode::*;
    match mode {
        Supervised => ("毎回確認", "編集もコマンドも毎回確認"),
        AutoEdits => ("編集のみ自動", "ファイルの編集は自動、コマンドは確認"),
        AutoReview => ("Auto Review", "承認が必要な操作は Codex が審査して許可または拒否"),
        Auto => ("自動判定", "危険な操作だけ確認"),
        FullAccess => ("確認なし", "すべての操作を確認なしで実行"),
    }
}

pub fn plugin_name(desc: &sidebar_plugins::PluginDescriptor) -> String {
    desc.name.clone()
}

pub const PROJECT_NAME: &str = "名前を編集";
pub const PROJECT_ICON: &str = "アイコンを編集";
pub fn project_pin(on: bool) -> &'static str {
    if on {
        "ピン解除"
    } else {
        "ピン留め"
    }
}
pub fn project_archive(on: bool) -> &'static str {
    if on {
        "アーカイブ解除"
    } else {
        "アーカイブ"
    }
}

pub fn provider_fields(
    row: Row,
    provider: &str,
    defaults: &defaults::Defaults,
    models: &model_catalog::ModelCatalog,
    accounts: &[String],
) -> Vec<Field> {
    let row = Row(row.0, row.1, "");
    let initial = defaults.provider(provider, models);
    let chosen_model = initial.model.as_deref().unwrap_or("");
    let chosen_effort = initial.effort.as_deref().unwrap_or("");
    let label = provider_label(provider);
    let mut choices = vec![Choice::new("", "既定")];
    for entry in models
        .entries
        .iter()
        .filter(|entry| entry.provider.eq_ignore_ascii_case(provider))
    {
        for model in &entry.models {
            if !choices.iter().any(|choice| choice.value == model.id) {
                choices.push(Choice::new(&model.id, model.display_name()));
            }
        }
    }
    if !choices.iter().any(|choice| choice.value == chosen_model) {
        choices.push(Choice::new(chosen_model, chosen_model));
    }
    let model = Field::new(row, "select", chosen_model, "", DEFAULTS)
        .child(provider, format!("{label} · モデル"))
        .select(choices);
    let mut efforts = vec![Choice::new("", "既定")];
    for entry in models
        .entries
        .iter()
        .filter(|entry| entry.provider.eq_ignore_ascii_case(provider))
    {
        if let Some(model) = entry.models.iter().find(|model| {
            model.matches_id(chosen_model) || chosen_model.is_empty() && model.is_default
        }) {
            for effort in &model.efforts {
                if !efforts.iter().any(|choice| &choice.value == effort) {
                    efforts.push(Choice::new(effort, model.effort_label(effort)));
                }
            }
        }
    }
    if !efforts.iter().any(|choice| choice.value == chosen_effort) {
        efforts.push(Choice::new(chosen_effort, chosen_effort));
    }
    let effort = Field::new(row, "select", chosen_effort, "", DEFAULTS)
        .child(&format!("{provider}.effort"), format!("{label} · 思考量"))
        .select(efforts);
    let mut fields = vec![model, effort];
    if account_profiles::supported(provider) {
        let mut choices = vec![Choice::new("", "既定")];
        choices.extend(accounts.iter().map(|name| Choice::new(name, name)));
        let account = initial
            .account
            .as_deref()
            .filter(|name| choices.iter().any(|choice| choice.value == *name))
            .unwrap_or("");
        fields.push(
            Field::new(Row(row.0, row.1, "この PC"), "select", account, "", DEFAULTS)
                .child(
                    &format!("{provider}.account"),
                    format!("{label} · アカウント"),
                )
                .select(choices),
        );
    }
    fields
}

pub struct Project<'a> {
    pub path: &'a Path,
    pub key: &'a str,
}

#[derive(Serialize)]
pub struct Category {
    id: &'static str,
    name: &'static str,
    groups: Vec<Section>,
}

#[derive(Serialize)]
struct Section {
    name: &'static str,
    rows: Vec<Field>,
}

pub struct Snapshot<'a> {
    pub home: &'a Path,
    pub project: Option<Project<'a>>,
    pub providers: &'a [String],
    pub models: &'a model_catalog::ModelCatalog,
}

impl Snapshot<'_> {
    pub fn categories(&self) -> Vec<Category> {
        let project = self.project.as_ref();
        let cwd = project.map(|project| project.path);
        let config = crate::plugins::load_config(self.home);
        let prefs = ui_prefs::load(self.home);
        let resolved = settings_layers::resolve_in(self.home, cwd);
        let defaults = defaults::load(self.home);
        let default_features = extra::Features::default();
        let plugin_config = sidebar_plugins::load_config(self.home);
        let builtins = sidebar_plugins::all_builtins();
        let plugins = sidebar_plugins::load_descriptors(self.home, &builtins);
        let projects = project_meta::load(self.home);
        let providers = project_providers::ProjectProviders::load(self.home);
        let mut categories = Vec::new();
        for page in Page::ALL {
            if !matches!(
                page,
                Page::General | Page::Providers | Page::Plugins | Page::Project
            ) {
                continue;
            }
            let mut groups = Vec::new();
            for group in page.groups() {
                let rows: Vec<Field> = match group {
                    Group::BuiltinPlugins => plugins
                        .iter()
                        .filter(|desc| desc.builtin)
                        .filter_map(|desc| self.plugin_field(desc, &plugin_config))
                        .collect(),
                    Group::Settings(_, rows) => rows
                        .iter()
                        .flat_map(|&row| {
                            if let Some(key) = row.layered() {
                                let flag = resolved.get(key).unwrap();
                                let initial = settings_layers::LayerPatch::from(&default_features)
                                    .get(key)
                                    .unwrap();
                                let mut field = Field::new(
                                    row,
                                    "toggle",
                                    flag.value,
                                    initial,
                                    if cwd.is_some() { PROJECT_LAYER } else { CONFIG },
                                );
                                field.description = layer_description(row.2, flag);
                                field.layer = flag.source.label();
                                field.conflict = flag.mixed;
                                return vec![field];
                            }
                            match row.0 {
                                "plugins-visibility" => vec![Field::new(
                                    row,
                                    "toggle",
                                    !plugin_config.hidden,
                                    true,
                                    PLUGINS,
                                )],
                                "plugins-position" => {
                                    let choices = [
                                        Choice::new("top", SidebarPosition::Top.label()),
                                        Choice::new("bottom", SidebarPosition::Bottom.label()),
                                    ];
                                    vec![Field::new(
                                        row,
                                        "select",
                                        json!(plugin_config.position),
                                        json!(SidebarPosition::default()),
                                        PLUGINS,
                                    )
                                    .select(choices.into())]
                                }
                                "git.toggleKeepDefaultFresh" => vec![Field::new(
                                    row,
                                    "toggle",
                                    prefs.keep_default_fresh,
                                    ui_prefs::UiPrefs::default().keep_default_fresh,
                                    UI_PREFS,
                                )],
                                "git.toggleStripAiCoauthor" => vec![Field::new(
                                    row,
                                    "toggle",
                                    prefs.strip_ai_coauthors,
                                    ui_prefs::UiPrefs::default().strip_ai_coauthors,
                                    UI_PREFS,
                                )],
                                "git.setBranchPrefix" => vec![Field::new(
                                    row,
                                    "text",
                                    generate::branch_prefix(self.home),
                                    "hisyocode/",
                                    "~/.hisyocode/branch-prefix.txt",
                                )],
                                "git.setBranchInstructions" => vec![Field::new(
                                    row,
                                    "textarea",
                                    generate::branch_instructions(self.home),
                                    "",
                                    "~/.hisyocode/branch-instructions.txt",
                                )],
                                "titles.setInstructions" => vec![Field::new(
                                    row,
                                    "textarea",
                                    titles::load_instructions(self.home),
                                    "",
                                    "~/.hisyocode/title-instructions.txt",
                                )],
                                "features.toggleWorking" => vec![Field::new(
                                    row,
                                    "toggle",
                                    prefs.show_working,
                                    ui_prefs::UiPrefs::default().show_working,
                                    UI_PREFS,
                                )],
                                "compact-threshold" => vec![Field::new(
                                    row,
                                    "percent",
                                    config.features.auto_compact_threshold,
                                    extra::compact_threshold(),
                                    CONFIG,
                                )],
                                "auto-archive-after" => vec![Field::new(
                                    row,
                                    "text",
                                    extra::archive_after_label(config.features.auto_archive_hours),
                                    extra::archive_after_label(extra::archive_after_hours()),
                                    CONFIG,
                                )],
                                "provider-defaults" => self
                                    .providers
                                    .iter()
                                    .flat_map(|provider| {
                                        provider_fields(
                                            row,
                                            provider,
                                            &defaults,
                                            self.models,
                                            &account_profiles::names(self.home, provider),
                                        )
                                    })
                                    .collect(),
                                "project-providers" => project.map_or_else(Vec::new, |project| {
                                    self.providers
                                        .iter()
                                        .map(|id| {
                                            let mut field = Field::new(
                                                row,
                                                "toggle",
                                                providers.is_enabled(project.key, id),
                                                true,
                                                PROJECT_PROVIDERS,
                                            )
                                            .child(id, provider_label(id));
                                            field.description = row.1.into();
                                            field.layer = Layer::Project.label();
                                            field
                                        })
                                        .collect()
                                }),
                                "plugins-custom" => plugins
                                    .iter()
                                    .filter(|desc| !desc.builtin)
                                    .filter_map(|desc| self.plugin_field(desc, &plugin_config))
                                    .collect(),
                                "default-permission" => {
                                    let choices = crate::mode_filter::ALL
                                        .iter()
                                        .map(|mode| {
                                            let (label, description) = permission_text(mode);
                                            Choice {
                                                value: json!(mode).as_str().unwrap().into(),
                                                label: label.into(),
                                                description,
                                            }
                                        })
                                        .collect();
                                    vec![Field::new(
                                        row,
                                        "select",
                                        json!(defaults.permission_mode()),
                                        json!(defaults::Defaults::default().permission_mode()),
                                        DEFAULTS,
                                    )
                                    .select(choices)]
                                }
                                "project.identity" => cwd.map_or_else(Vec::new, |cwd| {
                                    let meta = project_meta::get(&projects, cwd);
                                    let name = cwd
                                        .file_name()
                                        .unwrap_or(cwd.as_os_str())
                                        .to_string_lossy();
                                    let pin = meta.is_some_and(|meta| meta.pin);
                                    let archived = meta.is_some_and(|meta| meta.archived);
                                    let mut fields = vec![
                                        Field::new(
                                            row,
                                            "text",
                                            meta.and_then(|meta| meta.name.as_deref())
                                                .unwrap_or(&name),
                                            name.as_ref(),
                                            PROJECT_META,
                                        )
                                        .child("name", PROJECT_NAME),
                                        Field::new(
                                            row,
                                            "text",
                                            meta.and_then(|meta| meta.icon.as_deref())
                                                .unwrap_or(""),
                                            "",
                                            PROJECT_META,
                                        )
                                        .child("icon", PROJECT_ICON),
                                        Field::new(row, "toggle", pin, false, PROJECT_META)
                                            .child("pin", "ピン留め"),
                                        Field::new(row, "toggle", archived, false, PROJECT_META)
                                            .child("archive", "アーカイブ"),
                                    ];
                                    for field in &mut fields {
                                        field.layer = Layer::Project.label();
                                    }
                                    fields
                                }),
                                "settings.resetProject" if cwd.is_some() => {
                                    let mut field = Field::new(
                                        row,
                                        "action",
                                        Value::Null,
                                        Value::Null,
                                        PROJECT_LAYER,
                                    );
                                    field.layer = Layer::Project.label();
                                    vec![field]
                                }
                                _ => Vec::new(),
                            }
                        })
                        .collect(),
                };
                if !rows.is_empty() {
                    groups.push(Section {
                        name: group.title(),
                        rows,
                    });
                }
            }
            if !groups.is_empty() || page == Page::Project {
                categories.push(Category {
                    id: page.id(),
                    name: page.title(),
                    groups,
                });
            }
        }
        categories
    }

    fn plugin_field(
        &self,
        desc: &sidebar_plugins::PluginDescriptor,
        config: &sidebar_plugins::SidebarPluginsConfig,
    ) -> Option<Field> {
        let (value, storage) = match desc.kind {
            sidebar_plugins::PluginKind::WebPage => (
                config.state(&desc.id).is_some_and(|state| state.enabled),
                PLUGINS,
            ),
            sidebar_plugins::PluginKind::Native if desc.id == "hermes" => (
                crate::hermes::Config::load(self.home).enabled,
                "~/.hisyocode/hermes.json",
            ),
            // Connecting Notion requires OAuth and disconnecting removes the credential.
            sidebar_plugins::PluginKind::Native => return None,
        };
        let mut field = Field::new(Row("plugin", "", ""), "toggle", value, false, storage)
            .child(&desc.id, plugin_name(desc));
        field.description.clone_from(&desc.description);
        Some(field)
    }

    pub fn set(&self, id: &str, value: Value) -> Result<(), String> {
        update(|| {
            let field = self
                .categories()
                .into_iter()
                .flat_map(|category| category.groups)
                .flat_map(|group| group.rows)
                .find(|field| field.id == id)
                .ok_or("設定がありません")?;
            let invalid = "設定値を確認";
            let flag = || value.as_bool().ok_or(invalid.to_owned());
            let text = || value.as_str().ok_or(invalid.to_owned());
            let cwd = self.project.as_ref().map(|project| project.path);
            if field.kind == "select"
                && !field
                    .choices
                    .iter()
                    .any(|choice| value.as_str() == Some(&choice.value))
            {
                return Err(invalid.into());
            }
            if let Some(key) = Row::from_id(id).and_then(Row::layered) {
                let layer = if cwd.is_some() {
                    Layer::Project
                } else {
                    Layer::User
                };
                return settings_layers::write_layer(self.home, cwd, layer, key, Some(flag()?));
            }
            match id {
                "plugins-visibility" | "plugins-position" => {
                    let mut config = sidebar_plugins::load_config(self.home);
                    if id == "plugins-visibility" {
                        config.hidden = !flag()?;
                    } else {
                        config.place_plugins(serde_json::from_value(value).map_err(|_| invalid)?);
                    }
                    sidebar_plugins::save_config(self.home, &config)
                }
                "titles.setInstructions" => titles::save_instructions(self.home, text()?),
                "git.setBranchPrefix" => generate::save_branch_prefix(self.home, text()?),
                "git.setBranchInstructions" => generate::save_branch_instructions(self.home, text()?),
                "git.toggleKeepDefaultFresh" => {
                    let mut prefs = ui_prefs::load(self.home);
                    prefs.keep_default_fresh = flag()?;
                    ui_prefs::save(self.home, &prefs)
                }
                "git.toggleStripAiCoauthor" => {
                    let mut prefs = ui_prefs::load(self.home);
                    prefs.strip_ai_coauthors = flag()?;
                    ui_prefs::save(self.home, &prefs)
                }
                "features.toggleWorking" => {
                    let mut prefs = ui_prefs::load(self.home);
                    prefs.show_working = flag()?;
                    ui_prefs::save(self.home, &prefs)
                }
                "compact-threshold" => {
                    let threshold = value
                        .as_u64()
                        .filter(|number| (1..=100).contains(number))
                        .ok_or(invalid)? as u8;
                    let mut features = extra::get_in(self.home);
                    features.auto_compact_threshold = threshold;
                    extra::save_in(self.home, features).map(|_| ())
                }
                "auto-archive-after" => {
                    let hours = value
                        .as_u64()
                        .and_then(|hours| u32::try_from(hours).ok())
                        .filter(|hours| (1..=extra::ARCHIVE_AFTER_MAX_HOURS).contains(hours))
                        .or_else(|| value.as_str().and_then(extra::parse_archive_after))
                        .ok_or(invalid)?;
                    let mut features = extra::get_in(self.home);
                    features.auto_archive_hours = hours;
                    extra::save_in(self.home, features).map(|_| ())
                }
                "default-permission" => {
                    let mode = serde_json::from_value(value).map_err(|_| invalid)?;
                    set_permission(self.home, mode)
                }
                "project.identity.name" => {
                    project_meta::set_name(self.home, cwd.ok_or("フォルダがありません")?, text()?)
                        .map(|_| ())
                }
                "project.identity.icon" => {
                    project_meta::set_icon(self.home, cwd.ok_or("フォルダがありません")?, text()?)
                        .map(|_| ())
                }
                "project.identity.pin" => {
                    project_meta::set_pin(self.home, cwd.ok_or("フォルダがありません")?, flag()?)
                        .map(|_| ())
                }
                "project.identity.archive" => {
                    project_meta::set_archived(self.home, cwd.ok_or("フォルダがありません")?, flag()?)
                        .map(|_| ())
                }
                "settings.resetProject" if value.is_null() => {
                    settings_layers::reset_layer(self.home, cwd, Layer::Project)
                }
                "plugin.hermes" => {
                    let mut config = crate::hermes::Config::load(self.home);
                    config.enabled = flag()?;
                    config.save(self.home)
                }
                _ => {
                    if let Some(id) = id.strip_prefix("plugin.") {
                        let mut config = sidebar_plugins::load_config(self.home);
                        set_plugin_enabled(&mut config, id, flag()?);
                        sidebar_plugins::save_config(self.home, &config)
                    } else if let Some(id) = id.strip_prefix("project-providers.") {
                        set_project_provider(
                            self.home,
                            self.project.as_ref().ok_or("フォルダがありません")?.key,
                            id,
                            flag()?,
                        )
                    } else if let Some(id) = id.strip_prefix("provider-defaults.") {
                        set_provider_default(self.home, self.models, id, text()?)
                    } else {
                        Err(invalid.into())
                    }
                }
            }
        })?;
        PHONE_REVISION.fetch_add(1, Ordering::Release);
        Ok(())
    }
}

impl Row {
    fn from_id(id: &str) -> Option<Self> {
        Page::ALL
            .iter()
            .flat_map(|page| page.groups())
            .find_map(|group| match group {
                Group::Settings(_, rows) => rows.iter().copied().find(|row| row.0 == id),
                Group::BuiltinPlugins => None,
            })
    }
}

pub fn set_permission(home: &Path, mode: crate::session::PermissionMode) -> Result<(), String> {
    if !crate::mode_filter::ALL.contains(&mode) {
        return Err("この承認方法は共通の既定に設定できません".into());
    }
    let mut defaults = defaults::load(home);
    defaults.set_permission_mode(mode);
    defaults::save(home, &defaults)
}

pub fn set_provider_default(
    home: &Path,
    models: &model_catalog::ModelCatalog,
    id: &str,
    value: &str,
) -> Result<(), String> {
    let (provider, field) = id.split_once('.').unwrap_or((id, "model"));
    let mut defaults = defaults::load(home);
    let mut choice = defaults.provider(provider, models);
    match field {
        "model" => {
            if choice.model.as_deref() != Some(value) {
                choice.model = Some(value.into());
                choice.effort = Some(String::new());
            }
        }
        "effort" => choice.effort = Some(value.into()),
        "account" => choice.account = Some(value.into()),
        _ => return Err("設定がありません".into()),
    }
    defaults.providers.insert(provider.into(), choice);
    defaults::save(home, &defaults)
}

pub fn set_project_provider(
    home: &Path,
    project: &str,
    provider: &str,
    enabled: bool,
) -> Result<(), String> {
    let mut providers = project_providers::ProjectProviders::load(home);
    providers.set(project, provider, enabled);
    providers.save(home)
}

pub fn set_plugin_enabled(
    config: &mut sidebar_plugins::SidebarPluginsConfig,
    id: &str,
    enabled: bool,
) {
    let state = config.state_mut(id);
    state.enabled = enabled;
    if enabled {
        state.hidden = false;
        config.hidden = false;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn model_effort_and_account_use_the_desktop_catalog_and_store() {
        use crate::agent::location::Location;
        use model_catalog::{Model, ModelCatalog, ModelList, ModelState};
        let home = tempfile::tempdir().unwrap();
        let registered = home.path().join(".hisyocode/codex-profiles/work");
        std::fs::create_dir_all(registered).unwrap();
        let models = ModelCatalog {
            entries: vec![ModelList {
                provider: "codex".into(),
                location: Location::Native,
                models: [("sol", "Sol"), ("luna", "Luna")]
                    .into_iter()
                    .map(|(id, name)| Model {
                        id: id.into(),
                        name: name.into(),
                        efforts: vec!["high".into()],
                        ..Default::default()
                    })
                    .collect(),
                state: ModelState::Ready,
                failure: None,
                fetched_at_ms: None,
            }],
            ..Default::default()
        };
        let providers = ["codex".to_owned()];
        let snapshot = Snapshot {
            home: home.path(),
            project: None,
            providers: &providers,
            models: &models,
        };
        let model = "provider-defaults.codex";
        let effort = "provider-defaults.codex.effort";
        let account = "provider-defaults.codex.account";
        assert!(snapshot.set(model, json!("unknown")).is_err());
        snapshot.set(model, json!("sol")).unwrap();
        snapshot.set(effort, json!("high")).unwrap();
        snapshot.set(account, json!("work")).unwrap();
        let choice = defaults::load(home.path()).provider("codex", &models);
        assert_eq!(choice.model.as_deref(), Some("sol"));
        assert_eq!(choice.effort.as_deref(), Some("high"));
        assert_eq!(choice.account.as_deref(), Some("work"));
        snapshot.set(model, json!("luna")).unwrap();
        let choice = defaults::load(home.path()).provider("codex", &models);
        assert_eq!(choice.model.as_deref(), Some("luna"));
        assert_eq!(choice.effort.as_deref(), Some(""));
        assert_eq!(choice.account.as_deref(), Some("work"));
    }
}
