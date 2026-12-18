//! Translations for desktop UI labels and operation errors.

use crate::ui_prefs::UiLanguage;
use std::borrow::Cow;

pub fn t(lang: UiLanguage, ja: &'static str, en: &'static str) -> &'static str {
    match lang {
        UiLanguage::Ja => ja,
        UiLanguage::En => en,
    }
}

pub fn automation_concurrency(lang: UiLanguage, running: usize, limit: usize) -> String {
    match lang {
        UiLanguage::Ja => format!("実行中 {running} / 上限 {limit}"),
        UiLanguage::En => format!("Running {running} / limit {limit}"),
    }
}

pub fn schedule_action_exit(lang: UiLanguage, code: i32) -> String {
    match lang {
        UiLanguage::Ja => format!("アクションを実行できませんでした（終了コード {code}）"),
        UiLanguage::En => format!("Action failed (exit code {code})"),
    }
}

pub fn schedule_weekday(lang: UiLanguage, day: crate::schedule::Weekday) -> &'static str {
    let index = day as usize;
    match lang {
        UiLanguage::Ja => ["月", "火", "水", "木", "金", "土", "日"][index],
        UiLanguage::En => ["Mon", "Tue", "Wed", "Thu", "Fri", "Sat", "Sun"][index],
    }
}

pub fn ui_label(lang: UiLanguage, ja: &'static str) -> &'static str {
    if lang == UiLanguage::Ja {
        return ja;
    }
    match ja {
        "このサイトは AI に許可されていません" => "This site is not allowed for AI",
        "許可していないサイトへの移動を止めました" => "Blocked navigation to a site without permission",
        "利用者がブラウザを操作中です" => "You have browser control",
        "AI がブラウザを操作中です" => "AI is using the browser",
        "ブラウザを開けませんでした" => "Could not open the browser",
        "プレビューを開いてください" => "Open a preview first",
        "AI のブラウザ操作を止めました" => "Stopped AI browser control",
        "ブラウザの応答がありません" => "The browser did not respond",
        "ブラウザを操作できませんでした" => "Could not perform the browser action",
        "指定した要素が見つかりません" => "Could not find the specified element",
        "指定した欄に入力できませんでした" => "Could not fill the specified field",
        "スクリーンショットを保存できませんでした" => "Could not save the screenshot",
        "許可サイトを保存できませんでした" => "Could not save the allowed sites",
        "ブラウザを操作する PC の MCP に接続してください" => "Connect to MCP on the computer running the browser",
        "AI に許可したサイト" => "Sites allowed for AI",
        "許可するサイトを追加" => "Add an allowed site",
        "許可したサイトはありません" => "No allowed sites",
        "AI に許可" => "Allow AI",
        "このサイトで AI 操作が有効です" => "AI can use this site",
        "AI 操作の許可がありません" => "AI does not have permission",
        "AI の操作履歴" => "AI browser history",
        "このサイトを AI に許可" => "Allow AI on this site",
        "AI の操作履歴はありません" => "No AI browser history",
        "成功" => "Succeeded",
        "コンソールエラー" => "Console errors",
        "スクリーンショットを開く" => "Open screenshot",
        "スクリーンショットを開けませんでした" => "Could not open the screenshot",
        "検証結果を下書きに追加しました" => "Added browser results to the draft",
        "ブラウザ履歴を消す" => "Clear browser history",
        "ページを開く" => "Open page",
        "キー入力" => "Press key",
        "ページを確認" => "Observe page",
        "要素の状態を確認" => "Check element state",
        "ブラウザ操作を引き取る" => "Take browser control",
        "ブラウザの AI 操作を再開" => "Resume AI browser control",
        "AI に許可するサイトの URL を入力" => "Enter a site URL to allow for AI",
        "プレビューを開く" => "Open preview",
        "プレビューを閉じる" => "Close preview",
        "プレビューに戻る" => "Back to preview",
        "ソースを見る" => "View source",
        "プレビューを表示できませんでした" => "Could not display the preview",
        "プレビューを読み込み中" => "Loading preview",
        "チャート" => "Chart",
        "取得の依頼を確認" => "Review request to fetch",
        "MCP UI の内容はまだありません" => "MCP UI content is not available yet",
        "MCP UI で選んだ内容" => "Selection from MCP UI",
        "この MCP UI リソースの内容を取得してください。" => "Fetch the contents of this MCP UI resource.",
        "下書きに追加" => "Add to draft",
        "下書きに追加しました" => "Added to draft",
        "下書きに追加できませんでした" => "Could not add to draft",
        "スキルとフックをまとめて入れる" => "Install skills and hooks together",
        "取得元" => "Source",
        "フォルダ・ファイルのパス、または HTTPS URL" => "Folder or file path, or HTTPS URL",
        "中身を確認" => "Preview contents",
        "処理中…" => "Working…",
        "すべてのフォルダ" => "All folders",
        "この範囲で導入できる AI はありません" => "No compatible AI for this scope",
        "選択した AI の対象外" => "Unavailable for selected AI",
        "導入すると、AI がフックや MCP のコマンドを実行できるようになります。" => "Installing allows the AI to run the hook and MCP commands.",
        "まとめて導入" => "Install bundle",
        "導入したバンドル" => "Installed bundles",
        "導入したバンドルはありません" => "No installed bundles",
        "バンドルは無効" => "Disabled",
        "有効にする" => "Enable",
        "無効にする" => "Disable",
        "バンドルを導入しました" => "Installed the bundle",
        "バンドルを無効にしました" => "Disabled the bundle",
        "バンドルを有効にしました" => "Enabled the bundle",
        "バンドルを削除しました" => "Removed the bundle",
        "バンドルの取得元を開けませんでした" => "Could not open the bundle source",
        "バンドルのパスを安全に開けませんでした" => "Could not open the bundle path safely",
        "バンドルが大きすぎて読み込めませんでした" => "The bundle is too large to load",
        "バンドルの形式を読み込めませんでした" => "Could not read the bundle format",
        "導入できる項目はありません" => "No installable items",
        "選んだ AI と範囲に導入できませんでした" => "Could not install for the selected AI and scope",
        "既存のファイルや設定と重なるため変更できませんでした" => "Could not apply changes because they conflict with existing files or settings",
        "バンドルの設定を読み込めませんでした" => "Could not read bundle settings",
        "バンドルの設定を保存できませんでした" => "Could not save bundle settings",
        "スキル" => "Skill",
        "フック" => "Hook",
        "ルール・指示" => "Rules and instructions",
        "秘書" => "Secretary",
        "MCP" => "MCP",
        "横に並べて開く" => "Open side by side",
        "会話を横に並べて見る" => "View conversations side by side",
        "別ウィンドウで開く" => "Open in a separate window",
        "全幅に戻す" => "Restore full width",
        "左右の会話を入れ替える" => "Swap conversations",
        "もう一方のペインへ移動" => "Focus the other pane",
        "元のウィンドウへ戻す" => "Return to the main window",
        "会話の幅を調整" => "Resize conversation panes",
        "キューに追加" => "Add to queue",
        "リソース使用量" => "Resource usage",
        "毎回確認" => "Ask every time",
        "編集もコマンドも毎回確認" => "Confirm edits and commands every time",
        "ファイルの編集は自動、コマンドは確認" => "Automatically allow file edits; confirm commands",
        "承認が必要な操作は Codex が審査して許可または拒否" => "Codex reviews actions that require approval",
        "危険な操作だけ確認" => "Confirm only risky actions",
        "許可フォルダ内の読み取りは自動、編集とコマンドは確認" => "Read in allowed folders automatically, confirm edits and commands",
        "許可フォルダ内の読み取りと編集は自動、コマンドは確認" => "Read and edit in allowed folders automatically, confirm commands",
        "許可フォルダ内の編集と読み取り専用のコマンドは自動" => "Edit in allowed folders and run read-only commands automatically",
        "すべての操作を確認なしで実行" => "Run all actions without confirmation",
        "承認が必要な操作を確認" => "Review actions that require approval",
        "ファイル編集は自動で許可、ほかは都度確認" => "Allow file edits automatically; confirm other actions",
        "操作を確認なしで実行" => "Run actions without confirmation",
        "許可できる操作を自動で承認" => "Automatically approve allowed actions",
        "読み取りは自動、編集と通信は確認" => "Allow reads automatically; confirm edits and network access",
        "フォルダ内で編集・実行、範囲外の編集と通信は確認" => "Edit and run in the folder; confirm edits outside it and network access",
        "フォルダ内で編集・実行、範囲外の編集と通信は制限" => "Edit and run in the folder; restrict edits outside it and network access",
        "サンドボックスと承認確認なしで実行" => "Run without sandbox or approval prompts",
        "日本語" => "Japanese",
        "ログイン" => "Sign in",
        "Sakana Code のログイン" => "Sign in to Sakana Code",
        "Sakana Code のログアウト" => "Sign out of Sakana Code",
        "Sakana Code のインストール" => "Install Sakana Code",
        "読み取りのみ" => "Read-only",
        "読み取り専用で実行" => "Run with read-only access",
        "フォルダ内の書き込み" => "Workspace write",
        "作業フォルダ内の書き込みを許可" => "Allow writes within the working folder",
        "フルアクセス" => "Full access",
        "読み取りと書き込みを制限せずに実行" => "Run with unrestricted read and write access",
        "Sakana Code の実行に失敗しました" => "Sakana Code failed to run",
        "Sakana Code を停止できませんでした" => "Could not stop Sakana Code",
        "ログアウト" => "Sign out",
        "ログアウト中…" => "Signing out…",
        "まとめて更新" => "Update all",
        "確認中…" => "Checking…",
        "再確認" => "Check again",
        "名前を編集" => "Edit name",
        "アイコンを編集" => "Edit icon",
        "価格を編集" => "Edit prices",
        "独自価格を削除" => "Remove custom price",
        "一覧を取得" => "Fetch list",
        "作成" => "Create",
        "削除" => "Delete",
        "消す" => "Remove",
        "追加" => "Add",
        "ファイルを開く" => "Open file",
        "停止" => "Stop",
        "全体設定に戻す" => "Reset to global settings",
        "開いているフォルダだけに保存" => "Saved only to the open folder",
        "インストール" => "Install",
        "手動" => "Manual",
        "最後の発言順" => "Last message",
        "作成順" => "Created",
        "ラベル" => "Label",
        "ワークスペースを追加" => "Add workspace",
        "プロジェクトを追加" => "Add project",
        "プロジェクトを編集" => "Edit project",
        "スレッドを追加" => "Add threads",
        "題名やフォルダ名で絞り込む" => "Filter by title or folder name",
        "追加できるスレッドがありません" => "No threads to add",
        "スレッドを追加できませんでした" => "Could not add threads",
        "担当とアカウント" => "Roles and accounts",
        "担当を追加" => "Add role",
        "既定のモデル" => "Default model",
        "モデルを検索" => "Search models",
        "読み込み中…" => "Loading…",
        "モデル一覧を取得できません" => "Couldn't load models",
        "担当の名前を入力してください" => "Enter a role name",
        "使うアカウント" => "Accounts to use",
        "既定のアカウント" => "Default account",
        "使用量はまだ届いていません" => "Usage data hasn’t arrived yet",
        "調整役と同じアカウントを使います" => "Uses the coordinator’s account",
        "アカウントを読み込めませんでした" => "Could not load accounts",
        "プロジェクトを削除" => "Delete project",
        "プロジェクトの指示・記憶・設定を消します。スレッドは残ります。" => "Delete the project’s instructions, memory, and settings. Its threads will remain.",
        "状況" => "Status",
        "プロジェクトの状況" => "Project status",
        "プロジェクトを選んでください" => "Select a project",
        "調整役" => "Coordinator",
        "調整役を開始" => "Start coordinator",
        "調整役を開始できませんでした" => "Could not start the coordinator",
        "提案" => "Proposed",
        "報告あり" => "Report pending",
        "開始しています" => "Starting",
        "開始" => "Start",
        "取り消し" => "Cancel",
        "終わりにする" => "Close task",
        "終わった仕事" => "Closed tasks",
        "仕事はまだありません" => "No tasks yet",
        "調整役に頼むと、仕事がここに並びます" => "Tasks you assign to the coordinator will appear here.",
        "報告を届けられませんでした" => "Could not deliver the report",
        "もう一度送る" => "Send again",
        "仕事を開始できませんでした" => "Could not start the task",
        "提案を取り消せませんでした" => "Could not cancel the proposal",
        "仕事を終わりにできませんでした" => "Could not close the task",
        "仕事を始める前に確認" => "Confirm before starting tasks",
        "調整役が分けた仕事を、状況の画面で開始するまで待たせます" => "Tasks assigned by the coordinator wait until you start them from the status board.",
        "記憶" => "Memory",
        "記憶はまだありません" => "No memories yet",
        "記憶を追加" => "Add memory",
        "記憶を削除" => "Delete memory",
        "選んだ記憶を削除します。" => "Delete the selected memory.",
        "見出し" => "Title",
        "本文" => "Body",
        "見出しを入力してください" => "Enter a title",
        "記憶が見つかりません" => "This memory could not be found",
        "プロジェクトが見つかりません" => "This project could not be found",
        "記憶を読み込めませんでした" => "Could not load project memory",
        "記憶を保存できませんでした" => "Could not save the memory",
        "記憶を削除できませんでした" => "Could not delete the memory",
        "次の依頼から新しい指示が届きます" => "Updated instructions apply to your next request.",
        "目的" => "Goal",
        "指示" => "Instructions",
        "フォルダを追加" => "Add folder",
        "フォルダを外す" => "Remove folder",
        "ワークスペースを編集" => "Edit workspace",
        "書き出す" => "Export",
        "更新中…" => "Updating…",
        "更新あり" => "Update available",
        "整理" => "Clean up",
        "発言だけ" => "Messages only",
        "安定版" => "Stable",
        "先行版" => "Beta",
        "確認して入れる" => "Ask before installing",
        "自動で入れる" => "Install automatically",
        "除外" => "Exclude",
        "リモートへ公開" => "Publish to remote",
        "実行" => "Run",
        "起動" => "Start",
        "待ち受け中" => "Listening",
        "停止中" => "Stopped",
        "切り替え中" => "Switching",
        "接続用 URL を出す" => "Show connection URL",
        "接続サーバーを起動" => "Start connection server",
        "ほかの端末からの接続を有効にして起動" => "Allow connections from other devices and start",
        "SSH 設定から候補を見る" => "Find hosts in SSH config",
        "SSH 用の接続 URL を出す" => "Show SSH connection URL",
        "SSH 用の接続 URL" => "Enter the SSH connection URL",
        "接続サーバーのポート" => "Enter the remote server port",
        "SSH ホストが見つかりませんでした" => "No SSH hosts found",
        "接続経路を切り替える" => "Switch connection route",
        "起動時の経路" => "Launch route",
        "接続経路を追加" => "Add connection route",
        "この経路でつなぐ" => "Connect via this route",
        "主経路" => "Primary route",
        "代替経路" => "Alternate route",
        "上に移動" => "Move up",
        "下に移動" => "Move down",
        "リレー" => "Relay",
        "SSH 踏み台経由" => "SSH via jump host",
        "接続中" => "Connected",
        "再接続中" => "Reconnecting",
        "更新中" => "Updating",
        "URL を入力" => "Enter URL",
        "つなぐ" => "Connect",
        "取得中" => "Downloading",
        "最小" => "Minimal",
        "低" => "Low",
        "中" => "Medium",
        "高" => "High",
        "最高" => "Highest",
        "標準" => "Default",
        "自動判定" => "Auto decision",
        "推奨" => "Recommended",
        "OAuth" => "OAuth",
        "出力を見る" => "View output",
        "APNs 設定を開く" => "Open APNs settings",
        "解除" => "Disable",
        "クリックして入力" => "Click to type",
        "入力中 · Ctrl+V で貼り付け" => "Input active · Ctrl+V to paste",
        "入力中 · Cmd+V で貼り付け" => "Input active · Cmd+V to paste",
        "URL をコピー" => "Copy URL",
        "更新" => "Update",
        "外す" => "Remove",
        "開く" => "Open",
        "無制限" => "Unlimited",
        "残す件数" => "Items to keep",
        "残す日数" => "Days to keep",
        "件" => "items",
        "日" => "days",
        "合計" => "Total",
        "前回の整理で" => "Freed in the last cleanup:",
        "この PC を自動で整理" => "Clean up this PC automatically",
        "アーカイブ時に worktree を保管して片づける" => "Keep and clean up worktrees when archiving",
        "保管中の worktree" => "Archived worktrees",
        "古い worktree を整理" => "Clean up old worktrees",
        "このフォルダでアクションと AI の定期実行や、PR・Webhook・Slack などをきっかけにした自動実行を許可しますか？" => "Allow automatic execution in this folder, including scheduled actions and AI tasks and automations triggered by PRs, webhooks, or Slack?",
        "動かさない" => "Don’t allow",
        "許可する" => "Allow",
        "このフォルダで定期実行とイベントからの自動実行を許可" => "Allow scheduled and event-triggered execution in this folder",
        "実行タイミングを変更" => "Change when to run",
        "失敗" => "Failed",
        "未読のみ" => "Unread only",
        "状態" => "Status",
        "原因を開く" => "Show cause",
        "編集は自動" => "Auto edit",
        "自動審査" => "Auto review",
        "確認なし" => "No confirmation",
        "青" => "Blue",
        "紫" => "Purple",
        "緑" => "Green",
        "橙" => "Orange",
        "赤" => "Red",
        "黄" => "Yellow",
        "桃" => "Pink",
        "水色" => "Cyan",
        "モデルを取得" => "Download model",
        "自動" => "Automatic",
        "語彙を編集" => "Edit vocabulary",
        "語彙の編集" => "Edit vocabulary",
        "分" => "minutes",
        "時間" => "hours",
        "短め" => "Short",
        "長め" => "Long",
        "トークン超" => "tokens or more",
        "5 分" => "5 minutes",
        "60 分" => "60 minutes",
        "100k トークン超" => "Over 100k tokens",
        "200k トークン超（推奨）" => "Over 200k tokens (recommended)",
        "400k トークン超" => "Over 400k tokens",
        "このフォルダのみ" => "This folder only",
        "フォルダのみ" => "Folder only",
        "この PC のフォルダを選んでください" => "Select a folder on this PC",
        "この PC のフォルダを選ぶ" => "Choose a folder on this PC",
        "フォルダを選ぶ" => "Choose a folder",
        "この会話は引き継げませんでした" => "This conversation could not be transferred",
        "移動元の PC に接続できませんでした" => "Could not connect to the source PC",
        "会話履歴を開けませんでした" => "Could not open the conversation history",
        "シェルを起動できませんでした。実行権限を確認してください" => "Could not start the shell. Check execute permissions",
        "シェルを起動できませんでした。もう一度試してください" => "Could not start the shell. Try again",
        "シェルが見つかりませんでした。別のシェルを選んでください" => "Shell not found. Choose another shell",
        "コマンドが見つかりませんでした。設定の「フォルダ」でコマンドを確認してください" => "Command not found. Check the command in Folder settings",
        "コマンドを起動できませんでした。もう一度試してください" => "Could not start the command. Try again",
        "フォルダが見つかりません" => "Folder not found",
        "このフォルダでは使えないプロバイダーです" => "This provider is unavailable in this folder",
        "ターミナルを開いてください" => "Open a terminal",
        "スレッドを再開できません" => "Could not resume the thread",
        "このスレッドは削除されています" => "This thread has been deleted",
        "この会話では AI を替えられません" => "Cannot switch agents in this conversation",
        "push できませんでした" => "Could not push",
        "差分がありません" => "No diff",
        "履歴を読めません" => "Could not read history",
        "保存できません" => "Could not save",
        "「ほかの端末からの接続を受け付ける」をオンにしてください" => "Enable “Allow connections from other devices”",
        "画像が大きすぎます" => "The image is too large",
        "画像を読み込めませんでした" => "Could not load the image",
        "貼り付けが大きすぎます" => "The paste is too large",
        "接続サーバーを起動できませんでした" => "Could not start the connection server",
        "言語" => "Language",
        "テーマ" => "Theme",
        "カラーセット" => "Color palette",
        "独自テーマ" => "Custom theme",
        "文字の大きさ" => "Text size",
        "会話の幅" => "Conversation width",
        "会話の表示段階" => "Conversation detail",
        "会話の本文の書体" => "Conversation body font",
        "会話のコードの書体" => "Conversation code font",
        "アニメーションを減らす" => "Reduce motion",
        "エディタ" => "Editor",
        "左下に CPU 使用量を表示" => "Show CPU usage in the sidebar",
        "OS 通知" => "System notifications",
        "通知音" => "Notification sound",
        "完了の通知" => "Completion notifications",
        "承認の通知" => "Approval notifications",
        "承認待ちの通知" => "Pending approval notifications",
        "通知の登録あり" => "Notifications registered",
        "通知の登録なし" => "Notifications not registered",
        "質問の通知" => "Question notifications",
        "失敗の通知" => "Failure notifications",
        "サイドバーをワークスペースでまとめる" => {
            "Group the sidebar by workspace"
        }
        "作業の変化を読み上げる" => "Announce work activity",
        "既定の承認方法" => "Default approval mode",
        "全体の既定" => "Use global default",
        "自動審査 · 審査中" => "Auto review · In progress",
        "自動審査 · 許可" => "Auto review · Allowed",
        "自動審査 · 拒否" => "Auto review · Denied",
        "自動審査 · 時間切れ" => "Auto review · Timed out",
        "自動審査 · 中断" => "Auto review · Aborted",
        "確認して再審査" => "Review denied action",
        "キャンセル" => "Cancel",
        "再審査を頼む" => "Request another review",
        "この操作を確認したことを Codex に伝え、同じ会話で再試行を頼みます。" =>
            "Tell Codex you verified this action and ask it to retry in this conversation.",
        "再審査を頼みました" => "Requested another review",
        "worktree を自動で作る" => "Create worktrees automatically",
        "Shift+Enter で送信" => "Send with Shift+Enter",
        "音声入力" => "Voice input",
        "次に送る文を提案" => "Suggest the next message",
        "タイトルを自動で付ける" => "Generate titles automatically",
        "タイトルの付け方" => "Title instructions",
        "作業内容を一覧に出す" => "Show activity in the thread list",
        "PR を自動でひも付ける" => "Link pull requests automatically",
        "応答が終わったら「完了」へ移す" => {
            "Mark conversations complete after a reply"
        }
        "既定ブランチを最新に保つ" => "Keep the default branch up to date",
        "マージで AI の共著者行を外す" => "Remove AI co-author lines when merging",
        "ブランチ名の接頭辞" => "Branch name prefix",
        "ブランチ名の付け方" => "Branch naming instructions",
        "作業中は PC をスリープさせない" => "Keep the PC awake while working",
        "作業中は閉じても続ける" => "Keep working when the window closes",
        "再起動前の作業を自動で続ける" => "Resume work on startup",
        "待機が続いた AI のプロセスを止める" => "Stop idle AI processes",
        "待機の時間" => "Idle timeout",
        "作業が終わったスレッドを自動でアーカイブ" => "Archive finished threads automatically",
        "AI の返答が終わるたびに、直近のやり取りを下の判定サービスへ送って確かめます" =>
            "After each reply, send recent messages to the service below to check whether the work is finished",
        "作業が終わったかの判定に使うサービス" => "Service that checks whether work is finished",
        "無料枠では送った内容が Google の製品改善に使われます" => "On the free tier, Google uses submitted content to improve its products",
        "判定サービスの API キー" => "Judgment service API key",
        "環境変数 {name} を使用中" => "Using the {name} environment variable",
        "保存したキーを使用中" => "Using the saved key",
        "キーがないため判定しません" => "A key is required to check whether work is finished",
        "判定サービスの API キーを保存できませんでした" => "Could not save the judgment service API key",
        "「{title}」をアーカイブしました" => "Archived “{title}”",
        "放置したスレッドを自動でアーカイブ" => {
            "Archive inactive threads automatically"
        }
        "アーカイブするまでの時間" => "Time before archiving",
        "Claude 本体の自動圧縮" => "Claude automatic compaction",
        "時間が空いた長い会話を先に圧縮（Claude）" => {
            "Compact long Claude conversations after inactivity"
        }
        "詳細設定（しきい値・ほかの AI）" => {
            "Advanced settings (thresholds and other agents)"
        }
        "Claude のキャッシュ期限" => "Claude cache lifetime",
        "Codex でも時間が空いたら先に圧縮" => {
            "Compact Codex conversations after inactivity"
        }
        "Codex のキャッシュ期限" => "Codex cache lifetime",
        "OpenCode でも時間が空いたら先に圧縮" => {
            "Compact OpenCode conversations after inactivity"
        }
        "OpenCode のキャッシュ期限" => "OpenCode cache lifetime",
        "先に圧縮する会話の長さ" => "Minimum conversation length for early compaction",
        "コンテキスト使用率で自動圧縮" => "Compact conversations by context usage",
        "圧縮を始める使用率" => "Compaction threshold",
        "プロバイダーの状態・ログイン" => "Provider status and sign-in",
        "取得したバージョン情報" => "Detected versions",
        "DeepSeek ハーネス" => "DeepSeek harness",
        "既定のモデル・思考量" => "Default models and reasoning effort",
        "一覧に出すモデル" => "Visible models",
        "モデルの独自価格" => "Custom model prices",
        "サイドバーに表示" => "Show in sidebar",
        "サイドバーでの位置" => "Sidebar position",
        "カスタム Web プラグイン" => "Custom web plugins",
        "キー割り当て" => "Key bindings",
        "すべて初期値に戻す" => "Reset all shortcuts",
        "ほかの端末からの接続を受け付ける" => {
            "Allow connections from other devices"
        }
        "アプリ起動時に自動で待ち受ける" => "Listen automatically on startup",
        "詳細設定" => "Advanced settings",
        "接続サーバー" => "Connection server",
        "待ち受けるアドレス" => "Listen address",
        "PC 起動時にバックグラウンド起動" => "Run in the background at login",
        "プッシュ通知 (APNs)" => "Push notifications (APNs)",
        "スマホをつなぐ" => "Pair a phone",
        "つないだスマホ" => "Paired phones",
        "他の PC をつなぐ" => "Connect another PC",
        "つないだ PC" => "Connected PCs",
        "MCP サーバーを追加" => "Add MCP server",
        "MCP サーバーを編集" => "Edit MCP server",
        "サーバー名" => "Server name",
        "HTTP 接続" => "HTTP connection",
        "全体" => "Global",
        "ユーザー" => "User",
        "claude.ai のコネクタ" => "claude.ai connectors",
        "ログインしていません" => "Not signed in",
        "ログイン中" => "Signed in",
        "認証を更新" => "Refresh authorization",
        "認証解除" => "Disconnect",
        "未設定" => "Not set",
        "設定あり" => "Set",
        "秘密の値" => "Secret value",
        "秘密情報を登録" => "Set secret",
        "環境変数名" => "Environment variable name",
        "ヘッダー名" => "Header name",
        "引数（JSON 配列）" => "Arguments (JSON array)",
        "OAuth クライアント ID" => "OAuth client ID",
        "認可エンドポイント" => "Authorization endpoint",
        "トークンエンドポイント" => "Token endpoint",
        "OAuth スコープ" => "OAuth scope",
        "自動検出" => "Auto-detect",
        "1. MCP の提供元で公開 OAuth クライアントを作り、以下の戻り先 URL を登録してください。" => "1. Create a public OAuth client with the MCP provider and register the redirect URL below.",
        "2. クライアント ID を入力してください。自動検出に対応している場合はエンドポイントを空欄にできます。" => "2. Enter the client ID. Leave the endpoints blank if the server supports discovery.",
        "3. 保存してから「ログイン」を押し、ブラウザーで許可してください。" => "3. Save, click Sign in, and authorize access in your browser.",
        "接続先を変えると保存したヘッダーと認証が消えます" => "Changing the endpoint clears stored headers and authorization.",
        "MCP のログイン応答を受け取りました。hisyocode に戻ってください" => "Sign-in response received. Return to hisyocode.",
        "MCP のログイン応答を確認できませんでした" => "Could not verify the MCP sign-in response",
        "MCP 設定を読み込めませんでした" => "Could not load MCP settings",
        "MCP 設定を保存できませんでした" => "Could not save MCP settings",
        "MCP の名前、接続先、または入力形式を確認してください" => "Check the MCP name, connection settings, and input format",
        "同じ名前の MCP サーバーがすでにあります" => "An MCP server with this name already exists",
        "MCP サーバーが見つかりませんでした" => "Could not find the MCP server",
        "MCP を追加するフォルダを開いてください" => "Open the folder where you want to add the MCP server",
        "MCP の秘密情報の名前と値を入力してください" => "Enter a name and value for the MCP secret",
        "MCP のログインを取り消しました" => "MCP sign-in was canceled",
        "MCP の認証を更新できませんでした。もう一度ログインしてください" => "Could not refresh MCP authorization. Sign in again.",
        "MCP のクライアント ID を設定してください" => "Set the MCP client ID",
        "MCP の OAuth 設定を見つけられませんでした" => "Could not discover the MCP OAuth settings",
        "MCP にログインできませんでした" => "Could not sign in to the MCP server",
        "AI が使う MCP" => "MCP for agents",
        "外部アプリ連携 (MCP)" => "External app integrations (MCP)",
        "会話の記録" => "Conversation records",
        "選択中の会話を書き出す" => "Export selected conversation",
        "トークン・費用の合計" => "Token and cost totals",
        "ストレージ" => "Storage",
        "worktree の整理" => "Worktree cleanup",
        "バージョンと更新" => "Version and updates",
        "更新の配信先" => "Update channel",
        "更新の入れ方" => "Update method",
        "ログの場所" => "Log location",
        "診断ログを書き出す" => "Export diagnostic logs",
        "名前と表示" => "Name and appearance",
        "使うプロバイダー" => "Enabled providers",
        "リポジトリ" => "Repositories",
        "差分コメント" => "Diff comments",
        "アクション" => "Actions",
        "worktree コピー対象" => "Files to copy to worktrees",
        "起動中のサーバー" => "Running servers",
        "定期実行" => "Schedules",
        "Issue" => "Issues",
        "このフォルダの上書き設定を戻す" => "Reset folder overrides",
        "新規スレッド" => "New thread",
        "設定" => "Settings",
        "完全に終了" => "Quit application",
        "使用量" => "Usage",
        "外部アプリをつなぐ（MCP）" => "Connect external apps (MCP)",
        "スレッドを検索・移動" => "Find or switch threads",
        "送信" => "Send",
        "止める" => "Interrupt",
        "セッションを終了" => "End session",
        "子スレッドをすべて止める" => "Stop all child threads",
        "確認なしで進めさせる" => "Continue without asking",
        "子スレッドの操作を開閉" => "Toggle child thread controls",
        "スレッド内を検索" => "Find in thread",
        "サイドセッション" => "Side session",
        "サイドセッションで送る" => "Send in side session",
        "サイドセッションの履歴を残さず閉じる" => {
            "Close side session and discard history"
        }
        "スレッドを切り替えてもサイドセッションを引き継ぐ" => {
            "Keep the side session when switching threads"
        }
        "オフならスレッドごとに別のサイドセッションになる" => {
            "When off, each thread has its own side session"
        }
        "サイドセッションの引き継ぎを切り替え" => {
            "Toggle side session carry-over"
        }
        "スレッドを切り替えてもサイドセッションを引き継ぎます" => {
            "The side session will carry over when switching threads"
        }
        "スレッドごとに別のサイドセッションにします" => {
            "Side sessions will be separate for each thread"
        }
        "スレッド情報" => "Thread info",
        "他の PC を外す" => "Disconnect a PC",
        "前のスレッド" => "Previous thread",
        "次のスレッド" => "Next thread",
        "次の要対応へ移る" => "Go to next thread needing attention",
        "未読だけを表示" => "Show unread only",
        "すべて既読にする" => "Mark all as read",
        "直前に見たスレッドへ戻る" => "Go back to previous thread",
        "見た順に進む" => "Go forward in thread history",
        "一覧で名前を書き換える" => "Rename in sidebar",
        "一覧を絞り込む" => "Filter sidebar",
        "絞り込みを解除" => "Clear sidebar filters",
        "並び順: 最後の発言順" => "Sort by latest message",
        "並び順: 作成順" => "Sort by creation time",
        "並び順: 手動" => "Sort manually",
        "ラベルを付ける" => "Add label",
        "ラベルを外す" => "Remove label",
        "ピン留め" => "Pin",
        "ピン解除" => "Unpin",
        "完了にする" => "Mark complete",
        "選択を完了にする" => "Mark selected threads complete",
        "完了を戻す" => "Mark incomplete",
        "スヌーズ" => "Snooze",
        "スヌーズ解除" => "Unsnooze",
        "アーカイブ" => "Archive",
        "アーカイブを開く" => "Open archive",
        "アーカイブ解除" => "Unarchive",
        "一覧から削除" => "Remove from list",
        "操作を取り消す" => "Undo action",
        "新しい会話を始める" => "Start a new conversation",
        "複数の AI にまとめて送る" => "Send to multiple agents",
        "まとめた会話を見比べる" => "Compare grouped conversations",
        "複数モデルへ送る" => "Send to multiple models",
        "秘書に作業を分けてもらう" => "Split work with the secretary",
        "元の依頼" => "Original request",
        "共通の指示" => "Shared instructions",
        "先行作業の結果" => "Earlier results",
        "担当する作業" => "Your assignment",
        "結果と次の担当への引き継ぎを最後の返答にまとめてください。" => "Summarize your results and any handoff for the next assignee in your final reply.",
        "停止要求中" => "Stop requested",
        "作業分割の結果" => "Work split results",
        "作業分割の進行" => "Work split progress",
        "下書き" => "Draft",
        "待機" => "Waiting",
        "承認の確認" => "Awaiting approval",
        "子スレッドを開く" => "Open child thread",
        "担当を再実行" => "Retry assignment",
        "秘書に分割案を頼む" => "Ask the secretary for a proposal",
        "分割案を作成中…" => "Preparing a proposal…",
        "同じ順番の作業は並行して進みます。" => "Assignments with the same order run in parallel.",
        "担当" => "Assignee",
        "順番" => "Order",
        "依頼内容" => "Task",
        "実行先" => "Run on",
        "モデル（任意）" => "Model (optional)",
        "フォルダ（任意）" => "Folder (optional)",
        "作業を削除" => "Remove assignment",
        "作業を追加" => "Add assignment",
        "下書きを保存" => "Save draft",
        "作業を開始" => "Start work",
        "子スレッドに任せる" => "Delegate to a child thread",
        "ここから編集" => "Edit from here",
        "コミットメッセージ候補" => "Suggest a commit message",
        "入力に答える" => "Answer prompt",
        "接続サーバーを停止" => "Stop connection server",
        "今回だけ許可" => "Allow once",
        "このセッションで許可" => "Allow for this session",
        "拒否" => "Deny",
        "ターミナル" => "Terminal",
        "ターミナルを全画面" => "Toggle fullscreen terminal",
        "ターミナルを左右に分割" => "Split terminal horizontally",
        "ターミナルを上下に分割" => "Split terminal vertically",
        "ターミナルの分割を行き来" => "Focus next terminal split",
        "ターミナルの出力を検索" => "Search terminal output",
        "承認方法を切り替え" => "Switch approval mode",
        "思考量を切り替え" => "Switch reasoning effort",
        "次の一致" => "Next search result",
        "前の一致" => "Previous search result",
        "入力を退避" => "Stash draft",
        "退避した入力を戻す" => "Restore stashed draft",
        "退避した下書き一覧" => "List stashed drafts",
        "選択中の発言を引用" => "Insert reference",
        "送信方法を切り替え" => "Switch send mode",
        "送って新規スレッド" => "Send and start a new thread",
        "フォルダごとに並べる" => "Toggle folder grouping",
        "ワークスペースでまとめる" => "Group by workspace",
        "フォルダを一覧から消す" => "Remove folder",
        "会話の表示段階を切り替える" => "Switch conversation detail",
        "会話を返答中心にする" => "Show replies",
        "会話に思考も表示する" => "Show reasoning",
        "会話にツール詳細も表示する" => "Show tool details",
        "前の発言へ" => "Previous message",
        "次の発言へ" => "Next message",
        "スレッド参照をコピー" => "Copy thread reference",
        "会話リンクをコピー" => "Copy thread link",
        "端末の会話を探して続ける" => "Find and continue terminal thread",
        "リンクを開く" => "Open link",
        "hisyocode:// のリンクを入力" => "Enter a hisyocode:// link",
        "キューを保留" => "Pause queue",
        "キューを再開" => "Resume queue",
        "キューを今すぐ送る" => "Send queued message now",
        "キューを中断して送る" => "Interrupt and send queued message",
        "キューの項目を削除" => "Remove queue item",
        "キューを上へ" => "Move queue item up",
        "キューを下へ" => "Move queue item down",
        "キューの項目を編集" => "Edit queue item",
        "キューの編集を反映" => "Apply queue edit",
        "テーマを切り替え" => "Switch theme",
        "カラーセットを切り替え" => "Switch color palette",
        "文字の大きさを切り替え" => "Switch text size",
        "カラーセット: 標準" => "Color palette: Default",
        "カラーセット: Claude" => "Color palette: Claude",
        "カラーセット: Codex" => "Color palette: Codex",
        "カラーセット: Antigravity" => "Color palette: Antigravity",
        "カラーセット: Grok" => "Color palette: Grok",
        "プラグイン設定" => "Plugin settings",
        "プラグインの表示を切り替え" => "Toggle plugin visibility",
        "プラグインを折りたたむ・開く" => "Expand or collapse plugins",
        "プラグインの位置を上・下で切り替え" => "Switch plugin position",
        "Hermes メニューを開く / 閉じる" => "Toggle Hermes menu",
        "Hermes を再接続" => "Reconnect Hermes",
        "フォルダを開く" => "Open folder",
        "ファイル" => "Files",
        "差分の中を検索" => "Search diff",
        "次の差分検索結果" => "Next diff match",
        "前の差分検索結果" => "Previous diff match",
        "差分: AI レビューを開く" => "Diff: Open AI review",
        "差分: AI レビューを実行" => "Diff: Run AI review",
        "差分: 作業中" => "Diff: Working tree",
        "差分: ステージ" => "Diff: Staged",
        "差分: 未ステージ" => "Diff: Unstaged",
        "差分: ターン" => "Diff: Turn",
        "差分: ブランチ" => "Diff: Branch",
        "差分: コミット" => "Diff: Commit",
        "差分: コミット欄を開く" => "Diff: Open commit panel",
        "差分: AI でコミット文案を作成" => "Diff: Generate commit message with AI",
        "次の変更" => "Next change",
        "前の変更" => "Previous change",
        "差分の表示を一列・左右並べで切り替え" => {
            "Toggle unified or side-by-side diff"
        }
        "差分の空白無視を切り替え" => "Toggle whitespace in diff",
        "ファイルを閉じる" => "Close file",
        "会話に戻る" => "Back to conversation",
        "次のタブ" => "Next tab",
        "前のタブ" => "Previous tab",
        "モデル価格を設定" => "Set model prices",
        "モデル価格を消す" => "Clear model prices",
        "モデルを表示から外す" => "Hide model",
        "モデルを再表示" => "Show model",
        "リポジトリを複製" => "Clone repository",
        "リポジトリを新規作成" => "Initialize repository",
        "リモートに送る" => "Push to remote",
        "フォルダにリポジトリを足す" => "Add repository to folder",
        "フォルダからリポジトリを外す" => "Remove repository from folder",
        "リポジトリ除外を足す" => "Exclude a repository",
        "差分" => "Diff",
        "リポジトリを切り替え" => "Switch repository",
        "新しいブランチ" => "Create branch",
        "worktree の起点を指定" => "Set worktree base",
        "差分にコメント" => "Comment on diff",
        "差分コメントを入力欄へまとめる" => "Insert diff comments into the composer",
        "差分コメントを AI にまとめて送る" => "Send diff comments to AI",
        "差分コメントをすべて消す" => "Clear all diff comments",
        "差分コメントを消す" => "Delete diff comment",
        "フォルダのアクションを足す" => "Add folder action",
        "フォルダのアクションを実行" => "Run folder action",
        "フォルダのアクションを止める" => "Stop folder action",
        "フォルダのアクションを消す" => "Remove folder action",
        "PR を作る" => "Create pull request",
        "PR をレビュー" => "Review pull request",
        "PR をマージ" => "Merge pull request",
        "PR のスタックを見る" => "View pull request stack",
        "PR の状態を見る" => "View pull request status",
        "PR の失敗チェックを選ぶ" => "Choose a failed pull request check",
        "失敗したチェックのログ" => "View failed check logs",
        "失敗したチェックを再実行" => "Rerun failed checks",
        "PR を見張る" => "Watch pull request",
        "PR の見張りをやめる" => "Unwatch pull request",
        "レビュー指摘を見る" => "View review comments",
        "レビュー指摘に返信" => "Reply to review comment",
        "レビュー指摘を解決" => "Resolve review comment",
        "タイトルを生成し直す" => "Regenerate title",
        "ゲストリンクを共有" => "Share guest link",
        "この会話は共有できません" => "This conversation can’t be shared",
        "この会話の返信を開いてください" => "Open the conversation for this reply",
        "有効期限" => "Expires after",
        "1 時間" => "1 hour",
        "24 時間" => "24 hours",
        "7 日間" => "7 days",
        "閲覧のみ" => "View only",
        "確認してから返信を受け取る" => "Review replies before sending",
        "「スマホ・他の PC」で、ほかの端末からの接続を受け付けてください" =>
            "Enable connections from other devices in Phone & other PCs",
        "リンクを作成してコピー" => "Create and copy link",
        "リンクをコピー" => "Copy link",
        "同じネットワーク内で使えます" => "Available on the same network",
        "発行したリンク" => "Guest links",
        "無効" => "Revoked",
        "期限切れ" => "Expired",
        "返信を受け取る" => "Allow replies",
        "返信を受け取らない" => "Disable replies",
        "リンクを無効にする" => "Revoke link",
        "ゲスト" => "Guest",
        "ゲストからの返信" => "Guest reply",
        "会話に送る" => "Send to conversation",
        "却下" => "Reject",
        "タイトルを書き換える" => "Rename thread",
        "タイトルの指示文を編集" => "Edit title instructions",
        "既定ブランチを最新に保つ設定を切り替え" => {
            "Toggle keeping the default branch up to date"
        }
        "マージで AI の共著者行を外す設定を切り替え" => {
            "Toggle removing AI co-author lines when merging"
        }
        "ブランチ名の接頭辞を編集" => "Edit branch name prefix",
        "ブランチ名の付け方を編集" => "Edit branch naming instructions",
        "Git ホストへログイン" => "Sign in to Git host",
        "会話を書き出す" => "Export conversation",
        "発言だけ書き出す" => "Export messages only",
        "別の AI に替える" => "Switch agent",
        "会話をフォーク" => "Fork conversation",
        "新しい worktree でフォーク" => "Fork into a new worktree",
        "作業場所を選んでフォーク" => "Choose a location and fork",
        "作業場所を移す" => "Move working location",
        "会話を巻き戻す" => "Roll back conversation",
        "前の発言を選んで戻す" => "Select a message to roll back to",
        "会話を圧縮する" => "Compact conversation",
        "目標を一時停止" => "Pause goal",
        "目標を再開" => "Resume goal",
        "目標を解除" => "Clear goal",
        "コンテキスト使用率で自動圧縮を切り替え" => {
            "Toggle automatic compaction by context usage"
        }
        "圧縮を始める使用率を設定" => "Set compaction threshold",
        "スレッドの参照を入力" => "Insert thread mention",
        "端末で会話を続ける" => "Continue in terminal",
        "入力欄に参照を追加" => "Add reference to composer",
        "ピンを上へ" => "Move pin up",
        "ピンを下へ" => "Move pin down",
        "自動完了しない" => "Disable automatic completion",
        "自動完了に戻す" => "Restore automatic completion",
        "指定時間スヌーズ" => "Snooze for a duration",
        "次の入力の提案を切り替え" => "Toggle next-message suggestions",
        "自動完了を切り替え" => "Toggle automatic completion",
        "作業が終わったスレッドの自動アーカイブを切り替え" => "Toggle automatic archiving of finished threads",
        "自動アーカイブを切り替え" => "Toggle automatic archiving",
        "自動アーカイブまでの時間を設定" => "Set time before auto-archiving",
        "次の提案を使う" => "Use next suggestion",
        "Issue 一覧" => "List issues",
        "Issue を作る" => "Create issue",
        "プロバイダーのバージョンを調べる" => "Check provider versions",
        "フォルダのアクションを起動したままにする" => {
            "Start persistent folder action"
        }
        "アクションのタイミングを設定" => "Set action trigger",
        "この会話の worktree を保管して片づける" => {
            "Archive this conversation's worktree"
        }
        "保管した worktree の変更を見る" => "View archived worktree changes",
        "保管した worktree を復元" => "Restore archived worktree",
        "古い worktree を保管して整理" => "Clean up old worktrees",
        "worktree コピー対象を追加" => "Add worktree copy pattern",
        "worktree コピー対象を削除" => "Remove worktree copy pattern",
        ".worktreeinclude を開く" => "Open .worktreeinclude",
        "worktree 準備の失敗を開く" => "Open worktree setup error",
        "任意" => "Optional",
        "有効" => "Enabled",
        "一時停止" => "Pause",
        "再開" => "Resume",
        "モデル" => "Model",
        "承認方法" => "Approval mode",
        "保存" => "Save",
        "保存しました" => "Saved",
        "読み直す" => "Reload",
        "ブラウザで開く" => "Open in browser",
        "外部で開く" => "Open externally",
        "プレビュー" => "Preview",
        "開発プレビュー" => "Development preview",
        "起動コマンド" => "Launch commands",
        "要素・範囲を選ぶ" => "Select an element or area",
        "選択をやめる" => "Cancel selection",
        "再読み込み" => "Reload",
        "要素" => "Element",
        "範囲" => "Area",
        "抜粋" => "Excerpt",
        "コメント" => "Comment",
        "CSS を試す" => "Try CSS",
        "CSS を戻す" => "Reset CSS",
        "プレビューのコメントを下書きに追加しました" => "Added the preview comment to the draft",
        "この会話の下書きに追加できませんでした" => "Could not add to this conversation’s draft",
        "選んだ場所がありません" => "Select an element or area first",
        "CSS を反映中です" => "Applying CSS",
        "CSS を適用できませんでした" => "Could not apply CSS",
        "起動コマンドを停止できませんでした" => "Could not stop the launch command",
        "HTTP または HTTPS の URL を入力してください" => "Enter a URL starting with http:// or https://",
        "アプリ内でプレビューを開けませんでした" => "Could not open the preview in the app",
        "ブラウザを起動できません" => "Could not start the browser",
        "ブラウザを表示できません" => "Could not display the browser",
        "ブラウザの保存先を開けません" => "Could not open browser storage",
        "ページを開けません" => "Could not open the page",
        "URL が正しくありません" => "Invalid URL",
        "設定の「フォルダ」でこのフォルダを許可してください" => "Allow this folder in Folder settings",
        "ソース" => "Source",
        "前ページ" => "Previous page",
        "次ページ" => "Next page",
        "戻る" => "Back",
        "変更を破棄しますか？" => "Discard your changes?",
        "編集に戻る" => "Keep editing",
        "破棄する" => "Discard",
        "AI に修正を頼む" => "Ask AI to revise",
        "入力欄へ入れる" => "Add to composer",
        "修正メモ" => "Revision note",
        "ファイルを編集" => "Edit file",
        "表を読み取れませんでした" => "Could not read the table",
        "表は空です" => "The table is empty",
        "表の一部を表示しています" => "Showing part of the table",
        "ZIP は空です" => "The ZIP archive is empty",
        "ZIP 内のファイルをプレビューできませんでした" => "Could not preview this ZIP entry",
        "この PDF は外部ビューアで開けます" => "You can open this PDF in an external viewer",
        "次の箇所を修正してください。" => "Please revise the following location.",
        "プレビュー注釈" => "Preview note",
        "ZIP を読み取れませんでした" => "Could not read the ZIP archive",
        "ZIP 内のパスを安全に開けませんでした" => "Could not safely open a path in the ZIP archive",
        "ZIP の表示上限を超えました" => "The ZIP archive exceeds the preview limit",
        "ZIP の圧縮方式に対応していません" => "This ZIP compression method is unsupported",
        "一時停止中" => "Paused",
        "自動化" => "Automation",
        "自動化を管理" => "Manage automations",
        "この場所のファイルは編集できません" => "Files in this location cannot be edited",
        "ファイルが変更されています。開き直してください" => "The file changed. Reopen it to continue",
        "ファイルを保存できませんでした。ほかで保存中です" => "Could not save the file. Another save is in progress",
        "設定ファイルを開けませんでした" => "Could not open the configuration file",
        "設定ファイルを保存できませんでした" => "Could not save the configuration file",
        "設定の形式を確認してください" => "Check the configuration format",
        "この種類に対応するイベントを入力してください" => "Enter an event supported by this hook type",
        "コマンドかプロンプトを入力してください" => "Enter a command or prompt",
        "タイムアウトの秒数を確認してください" => "Check the timeout in seconds",
        "常に適用" => "Always apply",
        "手動で適用" => "Apply manually",
        "パスで適用" => "Apply by path",
        "説明で適用" => "Apply by description",
        "適用条件を確認できません" => "Application conditions are unavailable",
        "この AI の設定は編集できません" => "This AI’s configuration cannot be edited",
        "この AI のフックは画面から編集できません" => "This AI’s hooks cannot be edited here",
        "フックを編集" => "Edit hooks",
        "指示ファイルを編集" => "Edit instruction files",
        "ルール名" => "Rule name",
        "指示文" => "Instructions",
        "フックを追加" => "Add hook",
        "このフックを削除しますか？" => "Delete this hook?",
        "コマンド型" => "Command",
        "プロンプト型" => "Prompt",
        "フックのイベント" => "Hook event",
        "マッチャー" => "Matcher",
        "実行するコマンド" => "Command to run",
        "タイムアウト（秒）" => "Timeout (seconds)",
        "ユーザーの設定" => "User settings",
        "対象フォルダ" => "Folder",
        "コマンド型・プロンプト型" => "Command and prompt hooks",
        "コマンド型のみ" => "Command hooks only",
        "フォルダの設定" => "Folder settings",
        "この PC のフォルダ設定" => "Local folder settings",
        "設定を保存しました" => "Settings saved",
        "フックを削除しました" => "Hook deleted",
        "指示とフック" => "Instructions and hooks",
        "読み込み中" => "Loading",
        "名前" => "Name",
        "PR チェック失敗" => "PR check failed",
        "PR レビュー変更" => "PR review changed",
        "CI 失敗" => "CI failed",
        "Slack 受信" => "Slack event",
        "Webhook 受信" => "Webhook",
        "コマンドを実行" => "Run command",
        "人手の承認を待つ" => "Wait for approval",
        "フォルダの実行許可" => "Folder execution permission",
        "全体の同時実行数" => "Global concurrency limit",
        "テストイベントの文脈" => "Test event context",
        "今すぐテスト実行" => "Run test now",
        "受信 URL をコピー" => "Copy endpoint URL",
        "シークレットをコピー" => "Copy secret",
        "接続サーバーを起動してください" => "Start the connection server",
        "ルールの同時実行数" => "Rule concurrency limit",
        "きっかけ" => "Trigger",
        "Slack の署名シークレット" => "Slack signing secret",
        "シークレットを再発行" => "Rotate secret",
        "工程" => "Steps",
        "上へ" => "Move up",
        "プロンプト" => "Prompt",
        "工程を追加" => "Add step",
        "テスト実行" => "Test run",
        "続きから再開" => "Retry failed step",
        "承認して続ける" => "Approve and continue",
        "承認待ち" => "Waiting for approval",
        "定期実行を管理" => "Manage schedules",
        "予定の名前" => "Schedule name",
        "予定はありません" => "No schedules",
        "実行履歴" => "Run history",
        "実行履歴はありません" => "No run history",
        "PR が閉じたとき" => "When PR closes",
        "そのまま" => "Keep",
        "完了へ移す" => "Move to completed",
        "会話をアーカイブしますか？" => "Archive this conversation?",
        "作業中" => "Working",
        "承認を待っています" => "Waiting for approval",
        "回答を待っています" => "Waiting for answer",
        "変更の有無を確認できませんでした" => "Could not check for uncommitted changes",
        "他の PC が見つかりません" => "Other PC not found",
        "ピン留めされていません" => "Not pinned",
        "応答を読めません" => "Could not read response",
        "接続先が要求を受け付けません" => "Remote peer rejected the request",
        "AI に頼む" => "Ask AI",
        "分間隔" => "Minute interval",
        "毎日" => "Daily",
        "曜日指定" => "Selected weekdays",
        "1 回限り" => "Once",
        "実行日" => "Date",
        "間隔（分）" => "Interval (minutes)",
        "時刻（ローカル）" => "Local time",
        "予定時刻を過ぎたとき" => "Missed schedules",
        "埋め合わせ実行" => "Run once when available",
        "スキップして記録" => "Skip and record",
        "送り先の会話" => "Destination conversation",
        "現在の会話" => "Current conversation",
        "既存の会話を選ぶ" => "Choose an existing conversation",
        "会話を検索" => "Search conversations",
        "worktree を作る" => "Create a worktree",
        "次回実行" => "Next run",
        "分ごと" => "min interval",
        "今すぐ実行" => "Run now",
        "結果不明" => "Result unknown",
        "キューに追加しました" => "Added to queue",
        "スキップしました" => "Skipped",
        "実行しました" => "Ran",
        "実行できませんでした" => "Run failed",
        "会話を開く" => "Open conversation",
        "依頼文" => "Prompt",
        "依頼文を入力してください" => "Enter a prompt",
        "実行日時を確認してください" => "Check the scheduled date and time",
        "プロバイダーを選んでください" => "Choose a provider",
        "送り先の会話を選んでください" => "Choose a destination conversation",
        "アクションを選んでください" => "Choose an action",
        "アクションはありません" => "No actions",
        "予定がありません" => "Schedule not found",
        "予定が変更されました" => "The schedule changed",
        "実行履歴が見つかりませんでした" => "Run history entry not found",
        "予定時刻を過ぎたためスキップしました" => "Skipped because the scheduled time passed",
        "フォルダの実行許可がありません" => "Actions are disabled for this folder",
        "送り先の会話を開けませんでした" => "Could not open the destination conversation",
        "送り先の会話とプロバイダーが一致しません" => "The destination conversation uses a different provider",
        "会話を開けませんでした" => "Could not open the conversation",
        "予定を足す" => "Add scheduled action",
        "予定を消す" => "Remove scheduled action",
        "フォルダの表示名を編集" => "Edit folder display name",
        "フォルダのアイコンを編集" => "Edit folder icon",
        "フォルダをピン留め" => "Pin folder",
        "フォルダのピン解除" => "Unpin folder",
        "フォルダをアーカイブ" => "Archive folder",
        "フォルダのアーカイブ解除" => "Unarchive folder",
        "キーを割り当てる" => "Assign shortcut",
        "キーの割り当てを外す" => "Remove shortcut",
        "キー割り当てを戻す" => "Reset shortcuts",
        "キー割り当ての一覧" => "List shortcuts",
        "古い記録を消す" => "Delete old records",
        "サイドバーを折りたたむ" => "Collapse sidebar",
        "サーバーを常駐させる" => "Install background server",
        "サーバーの常駐を解除" => "Remove background server",
        "サーバーの常駐状態" => "Background server status",
        "上限リセットまでスヌーズ" => "Snooze until rate limit resets",
        "実行中の見出しを切り替え" => "Toggle active work headings",
        "送信キーを切り替え（Enter / Shift+Enter）" => {
            "Switch send key (Enter / Shift+Enter)"
        }
        "詳細カードを出す" => "Show detail card",
        "プリセットを保存" => "Save preset",
        "プリセットを適用" => "Apply preset",
        "プリセット一覧" => "List presets",
        "上限時の予備を設定" => "Set a rate-limit fallback",
        "上限時の予備一覧" => "List rate-limit fallbacks",
        "最近のフォルダ" => "Recent folders",
        "フォルダを選んでください" => "Select a folder",
        "送信先のモデルを選ぶ" => "Choose target models",
        "既定を見る" => "View defaults",
        "既定を設定" => "Set defaults",
        "会話に貼る" => "Paste into conversation",
        "プレビュー注釈を入れる" => "Insert preview annotation",
        "割り込み送信を切り替え" => "Toggle interrupt and send",
        "Claude の自動圧縮を切り替え" => "Toggle Claude automatic compaction",
        "速度を切り替え" => "Switch speed",
        "実行場所を選択" => "Choose execution location",
        "承認方法を選択" => "Choose approval mode",
        "計画モードを切り替え" => "Toggle plan mode",
        "計画を開く" => "Open plan",
        "確定した計画で作業を始める" => "Start work with the approved plan",
        "ブランチを選択" => "Choose branch",
        "入力欄の書式表示を切り替え" => "Toggle rich text input",
        "リセット後に再開" => "Resume after rate limit resets",
        "ターンの差分を見る" => "View changes from this turn",
        "ブランチを比較" => "Compare with branch",
        "ファイルを既読にする" => "Mark file as read",
        "既読を外す" => "Mark file as unread",
        "レビューを開く" => "Open review guide",
        "プロバイダーへログイン" => "Sign in to provider",
        "インスタンス一覧" => "List instances",
        "ACP の AI を登録" => "Add ACP agent",
        "ACP の AI の登録を外す" => "Remove ACP agent",
        "ACP の AI 一覧" => "List ACP agents",
        "インスタンスを保存" => "Save instance",
        "インスタンスを消す" => "Remove instance",
        "エディタで開く" => "Open in editor",
        "ファイルマネージャで表示" => "Show in file manager",
        "ジョブを作る" => "Create job",
        "ジョブを割り当てる" => "Assign job",
        "ジョブを完了にする" => "Complete job",
        "ジョブ一覧" => "List jobs",
        "モデル別の使用量" => "Usage by model",
        "環境設定を見る" => "View environment settings",
        "環境設定を変更" => "Change environment settings",
        "サイドバーを広げる" => "Widen sidebar",
        "サイドバーを狭める" => "Narrow sidebar",
        "更新を調べる" => "Check for updates",
        "更新を入れる" => "Install update",
        "ピンのドラッグを開始" => "Start dragging pin",
        "ピンをドロップ" => "Drop pin",
        "音声会話" => "Voice conversation",
        "録音を始める" => "Start recording",
        "録音を止める" => "Stop recording",
        "マイクを開いています" => "Opening the microphone",
        "文字にしています" => "Transcribing",
        "録音を始めました" => "Recording started",
        "録音をキャンセルしました" => "Recording canceled",
        "文字起こしのモデルを取得していません" => "Download a transcription model first",
        "音声を聞き取れませんでした" => "Could not understand the audio",
        "録音を始められませんでした" => "Could not start recording",
        "マイクが見つかりませんでした" => "No microphone found",
        "マイクを開けませんでした" => "Could not open the microphone",
        "このマイクの形式には対応できませんでした" => "This microphone format could not be used",
        "進捗を聞く" => "Hear progress",
        "読み上げを止める" => "Stop speaking",
        "もう一度読み上げる" => "Read aloud again",
        "読み上げられませんでした" => "Could not read aloud",
        "会話を選ぶ" => "Choose conversation",
        "会話を選んでください" => "Choose a conversation",
        "会話が見つかりませんでした" => "Could not find the conversation",
        "つながっている会話はありません" => "No conversations are available",
        "候補の会話を選んでください" => "Choose one of the matching conversations",
        "確認が終わってから送ってください" => "Send after the pending request has been handled",
        "音声会話で自動送信" => "Auto-send in voice conversations",
        "一部の進捗確認だけを自動で送る" => "Auto-send only supported status requests",
        "質問に答えてください" => "Waiting for an answer",
        "質問と承認を確認してください" => "Waiting for answers and approval",
        "利用上限に達しました" => "Usage limit reached",
        "会話が停止しています" => "Conversation stopped",
        "会話に接続できませんでした" => "Could not connect to the conversation",
        "返答はまだありません" => "There is no reply yet.",
        "返答は会話で確認できます" => "The reply is available in the conversation.",
        "最新の返答" => "Latest reply",
        "進捗を読み込んでいます" => "Loading progress",
        "文字起こしができませんでした" => "Could not transcribe the recording",
        "音声の指示を送信できませんでした" => "Could not send the spoken instruction",
        "指示を受け付けました" => "Instruction accepted",
        "音声入力の開始・停止" => "Start or stop voice input",
        "音声入力のモデルを取得" => "Download voice model",
        "音声入力の語彙を設定" => "Set voice vocabulary",
        "次の操作欄に移動" => "Focus next control",
        "一般" => "General",
        "CPU・メモリ" => "CPU and memory",
        "プロバイダー" => "Providers",
        "プラグイン" => "Plugins",
        "ショートカット" => "Shortcuts",
        "スマホ・他の PC" => "Phones and other PCs",
        "外部アプリ連携" => "External app integrations",
        "データと容量" => "Data and storage",
        "プロジェクト" => "Project",
        "フォルダ" => "Folder",
        "フォルダで並べる" => "Group by folder",
        "ワークスペース・フォルダ" => "Workspaces and folders",
        "アプリ情報" => "About",
        "基本" => "Basics",
        "AI と拡張" => "AI and extensions",
        "端末と外部連携" => "Devices and integrations",
        "管理" => "Administration",
        "表示" => "Appearance",
        "画面の表示言語を切り替える" => "Change the display language",
        "作業の開始・確認・完了・失敗を音声で知らせる" => {
            "Announce when work starts, needs attention, finishes, or fails"
        }
        "新規スレッドと入力" => "New threads and input",
        "スレッドの自動処理" => "Thread automation",
        "作業の継続" => "Work continuity",
        "自動アーカイブ" => "Automatic archiving",
        "会話の圧縮" => "Conversation compaction",
        "インストールとログイン" => "Installation and sign-in",
        "モデルと価格" => "Models and pricing",
        "サイドバー" => "Sidebar",
        "組み込み" => "Built-in",
        "Web プラグイン" => "Web plugins",
        "この PC" => "This PC",
        "ほかの端末" => "Other devices",
        "会話履歴" => "Conversation history",
        "保存領域" => "Storage",
        "設定…" => "Settings…",
        "サービス" => "Services",
        "ほかを隠す" => "Hide Others",
        "すべてを表示" => "Show All",
        "閉じる · Esc" => "Close · Esc",
        "設定を検索" => "Search settings",
        "検索をクリア" => "Clear search",
        "スレッドやフォルダを選ぶと、作業フォルダの設定が表示されます" => {
            "Select a thread or folder to see its folder settings"
        }
        "設定を変更できません" => "Could not change the setting",
        "キューを保存できません" => "Could not save the queue",
        "エラーの詳細" => "Error details",
        "エラーを閉じる" => "Dismiss error",
        "詳細" => "Details",
        "自動再開を止める" => "Stop auto-resume",
        "閉じる" => "Close",
        "ライト" => "Light",
        "ダーク" => "Dark",
        "OS に合わせる" => "Follow system",
        "小さめ" => "Small",
        "大きめ" => "Large",
        "広め" => "Wide",
        "全幅" => "Full width",
        "返答中心" => "Replies",
        "思考" => "Reasoning",
        "ツール詳細" => "Tool details",
        "別の会話のとき" => "When another conversation is open",
        "いつも" => "Always",
        "オン" => "On",
        "オフ" => "Off",
        "なし" => "None",
        "既定" => "Default",
        "編集" => "Edit",
        "取り込む" => "Import",
        "推奨値に戻す" => "Reset to recommended values",
        "コマンド" => "Commands",
        "接続" => "Connections",
        "その他" => "More",
        "会話" => "Conversation",
        "スレッド" => "Threads",
        "最近のスレッド" => "Recent threads",
        "スレッドを検索" => "Search threads",
        "コマンドやスレッドを検索" => "Search commands and threads",
        "表示言語を日本語にする" => "Set display language to Japanese",
        "表示言語を英語にする" => "Set display language to English",
        "既読にする" => "Mark as read",
        "未読にする" => "Mark as unread",
        "通知を再開" => "Resume notifications",
        "通知を止める" => "Mute notifications",
        "タイトル" => "Title",
        "会話リンク" => "Thread link",
        "スレッド参照" => "Thread reference",
        "セッション ID" => "Session ID",
        "作業フォルダーのパス" => "Working folder path",
        "CLI の再開コマンド" => "CLI resume command",
        "最新のリンク" => "Latest link",
        "会話中のリンクをすべて" => "All links in the conversation",
        "コピー" => "Copy",
        "サイドバーを開く" => "Expand sidebar",
        "スレッドとコマンドを検索" => "Search threads and commands",
        "検索" => "Search",
        "検索…" => "Search…",
        "未読" => "Unread",
        "要対応" => "Needs attention",
        "実行中" => "Running",
        "完了" => "Completed",
        "スヌーズ中" => "Snoozed",
        "新しい会話" => "New conversation",
        "アーカイブ済み" => "Archived",
        "上限" => "Limit",
        "利用枠が 80% 以上" => "80% or more of the usage limit used",
        "中断" => "Interrupt",
        "スレッドの操作" => "Thread actions",
        "ファイル・フォルダを添付（画像は未対応）" => {
            "Attach files or folders (images unavailable)"
        }
        "ファイル・フォルダを添付" => "Attach files or folders",
        "ファイルやフォルダを添付" => "Attach files or folders",
        "ウィンドウを添える" => "Attach a window",
        "画像" => "Image",
        "テキスト" => "Text",
        "両方" => "Both",
        "前面" => "Frontmost",
        "タイトルなし" => "Untitled",
        "ウィンドウ一覧を取得しています" => "Finding windows…",
        "ウィンドウを取得しています" => "Capturing window…",
        "選べるウィンドウはありません" => "No windows available",
        "このプロバイダーにはテキストだけ添えられます" => "This provider only accepts text",
        "この入力欄にはウィンドウを添えられません" => "Windows cannot be attached in this input",
        "この環境ではウィンドウを添えられません" => "Window capture is unavailable in this environment",
        "ウィンドウ一覧を取得できませんでした" => "Could not list windows",
        "ウィンドウの画像を取得できませんでした" => "Could not capture the window image",
        "ウィンドウのテキストを取得できませんでした" => "Could not capture the window text",
        "選んだウィンドウが変わりました。選び直してください" => "The selected window changed. Select it again",
        "ウィンドウの画像を保存できませんでした" => "Could not save the window image",
        "ウィンドウを添えるには X11 と xprop が必要です" => "Attaching windows requires X11 and xprop",
        "ウィンドウの画像を取得できませんでした。ImageMagick の import と画面へのアクセスを確認してください" => "Could not capture the window image. Check ImageMagick import and display access",
        "ウィンドウの画像を取得できませんでした。画面収録の許可を確認してください" => "Could not capture the window image. Check Screen Recording permission",
        "添付を外す" => "Remove attachment",
        "画像として送信 · クリックで書き込み" => {
            "Send as image · Click to annotate"
        }
        "送信中" => "Sending…",
        "今すぐ送る" => "Send now",
        "アップデート" => "Update",
        "送信を予約" => "Queue message",
        "作業中に送る" => "Send while working",
        "中断して送る" => "Interrupt and send",
        "この文をすぐ送ります" => "Send this message now",
        "送れるようになったら、ほかのキューより先にこの文を送ります" => "Send this message first once sending is possible",
        "作業を止めずに、進行中のターンへこの文を足します" => "Add this message to the running turn without stopping it",
        "進行中の作業を止めてから、この文を送ります" => "Stop the current work, then send this message",
        "フォルダなし" => "No folder",
        "モデルを選ぶ" => "Choose a model",
        "割り込み送信" => "Interrupt and send",
        "Enter で送信、Shift+Enter で改行" => "Enter to send, Shift+Enter for a new line",
        "Shift+Enter で送信、Enter で改行" => "Shift+Enter to send, Enter for a new line",
        "ピン" => "Pinned",
        "返答あり" => "Replied",
        "ターミナル（全画面）" => "Fullscreen terminal",
        "右パネルを開く" => "Open right panel",
        "右パネルを閉じる" => "Close right panel",
        "ほかの答えを入力" => "Enter another answer",
        "指示を入力" => "Enter a prompt",
        "スレッドを開いていません" => "No thread open",
        "スレッドがありません" => "No threads",
        "フォルダのパスを参照として送信" => "Send folder path as reference",
        "ファイルのパスを参照として送信" => "Send file path as reference",
        "新しいタイトルを入力" => "Enter a new title",
        "付けるラベルを入力" => "Enter a label to add",
        "外すラベルを入力" => "Enter a label to remove",
        "PR のタイトルを入力" => "Enter a pull request title",
        "ブランチ名を入力" => "Enter a branch name",
        "リモートブランチかコミットを入力" => "Enter a remote branch or commit",
        "ファイル:行（または開始-終了） コメントを入力" => {
            "Enter file:line (or start-end) and a comment"
        }
        "差分コメントの ID を入力" => "Enter the diff comment ID",
        "接続先の URL" => "Enter the connection URL",
        "外す PC の名前を入力" => "Enter the name of the PC to disconnect",
        "キーとコマンド ID を空白で区切って Enter" => {
            "Enter a key and command ID separated by a space"
        }
        "外すキーを入力して Enter" => "Enter a key binding to remove",
        "プロバイダー名を入力（WSL は wsl:名前 も可）" => {
            "Enter a provider name (or wsl:name)"
        }
        "スヌーズする時間を入力（時間単位）" => {
            "Enter the snooze duration in hours"
        }
        "スレッド ID を入力" => "Enter a thread ID",
        "送り先を空白かカンマで区切って入力（例 claude:opus, codex）" => {
            "Enter targets separated by spaces or commas (e.g. claude:opus, codex)"
        }
        "モデル ID、入力価格、出力価格を空白で区切って入力" => {
            "Enter model ID, input price, and output price separated by spaces"
        }
        "モデル ID を入力" => "Enter a model ID",
        "Git の URL と、必要なら複製先を入力" => {
            "Enter a Git URL and, optionally, a clone destination"
        }
        "リポジトリのフォルダを入力" => "Enter the repository folder",
        "リモートの URL を入力" => "Enter a remote URL",
        "リポジトリのパスを入力" => "Enter a repository path",
        "外すリポジトリのパスを入力" => "Enter the repository path to remove",
        "除外するパスを入力" => "Enter the path to exclude",
        "フォルダの表示名を入力" => "Enter the folder display name",
        "アイコンを入力" => "Enter an icon",
        "名前、コマンド、引数を空白で区切って入力" => {
            "Enter the name, command, and arguments separated by spaces"
        }
        "アクションの ID を入力" => "Enter an action ID",
        "起動するアクションの ID を入力" => "Enter the action ID to start",
        "止めるアクションの ID を入力" => "Enter the action ID to stop",
        "削除するアクションの ID を入力" => "Enter the action ID to remove",
        "アクションの ID とタイミング（settle / terminal / worktree）を入力" => {
            "Enter an action ID and trigger (settle / terminal / worktree)"
        }
        "コピー対象のパターンを入力" => "Enter a copy pattern",
        "消すパターンを入力" => "Enter the pattern to remove",
        "アクションの ID と実行間隔（分）を入力" => {
            "Enter the action ID and interval in minutes"
        }
        "消す予定の ID を入力" => "Enter the scheduled action ID",
        "Issue のタイトルを入力" => "Enter an issue title",
        "指摘番号と返信を入力" => "Enter a review comment number and reply",
        "解決する指摘番号を入力" => "Enter the review comment number to resolve",
        "既読にするファイルの相対パスを入力" => {
            "Enter the relative path of the file to mark as read"
        }
        "既読を外すファイルの相対パスを入力" => {
            "Enter the relative path of the file to mark as unread"
        }
        "開くファイルのパスを入力して Enter" => "Enter the path of the file to open",
        "自動圧縮を始める使用率（%）を数字で入力して Enter" => {
            "Enter the context usage percentage for automatic compaction"
        }
        "「3日」「12時間」のように入力して Enter（数字だけなら日）" => {
            "Enter a duration such as 3日 or 12時間 (a number alone means days)"
        }
        "タイトル生成の指示文を入力" => "Enter title generation instructions",
        "copilot / gemini / qwen / pi、または id=... command=... args=... の形で入力" => {
            "Enter copilot / gemini / qwen / pi or id=... command=... args=..."
        }
        "語彙をカンマ区切りで入力" => "Enter vocabulary separated by commas",
        "登録を外す名前を入力" => "Enter the agent name to remove",
        "ブランチ名の接頭辞を入力（例 feat/）" => {
            "Enter a branch name prefix (e.g. feat/)"
        }
        "ブランチ名の付け方を入力" => "Enter branch naming instructions",
        "id=... provider=... bin=... の形で入力" => "Enter id=... provider=... bin=...",
        "削除するインスタンス ID を入力" => "Enter the instance ID to remove",
        "プリセット名、または 名前=追加の指示 を入力" => {
            "Enter a preset name or name=additional instructions"
        }
        "プリセット名を入力" => "Enter the preset name",
        "claude accounts=名前,既定 models=モデル,モデル の形で入力" => {
            "Enter claude accounts=name,既定 models=model,model"
        }
        "model=... effort=... の形で入力" => "Enter model=... effort=...",
        "タイトルと内容を入力" => "Enter a job title and description",
        "ジョブ ID と担当を入力" => "Enter the job ID and assignee",
        "完了にするジョブ ID を入力" => "Enter the job ID to complete",
        "環境設定のキーと値を入力" => "Enter an environment setting key and value",
        "ワークスペース" => "Workspaces",
        "すべて開く" => "Expand all",
        "すべて折りたたむ" => "Collapse all",
        "サイドセッションをしまう" => "Close side session",
        "サイドバーを閉じる" => "Collapse sidebar",
        "絞り込み" => "Filter",
        "並べ替え" => "Sort",
        "下書きを退避" => "Stash draft",
        "退避した下書きを戻す" => "Restore stashed draft",
        "場所を選ぶ" => "Choose a location",
        "新規スレッドの場所を選ぶ" => "Choose a location for the new thread",
        "待機中" => "Idle",
        "終了" => "Quit",
        "送信方法" => "Send mode",
        "すぐ送る" => "Send immediately",
        "キュー" => "Queue",
        "反映" => "Apply",
        "保留" => "Pause",
        "下へ" => "Move down",
        "スキップ" => "Skip",
        "質問" => "Question",
        "承認" => "Approval",
        "権限" => "Permissions",
        "入力" => "Input",
        "実行コマンド" => "Command",
        "常に許可" => "Always allow",
        "接続先のスレッド" => "Threads on connected PCs",
        "コピーしました" => "Copied",
        "キューに戻す" => "Use queue",
        "割り込み送信にする" => "Interrupt and send",
        "Claude の自動圧縮" => "Claude automatic compaction",
        _ => app_control_label(ja),
    }
}

fn app_control_label(ja: &str) -> &str {
    match ja {
        "アプリ操作" => "App control",
        "アプリ操作を管理" => "Manage app control",
        "操作を引き取る" => "Take over app control",
        "AI 操作を再開" => "Resume AI app control",
        "操作を引き取っています" => "You have control",
        "AI 操作を中断しました" => "AI app control was interrupted",
        "このアプリの操作は許可されていません" => "This app is not approved for AI control",
        "このウィンドウは保護されています" => "This window is protected",
        "操作の入力を確認してください" => "Check the action arguments",
        "座標がウィンドウの外にあります" => "The coordinates are outside the window",
        "この環境ではアプリを操作できません" => "App control is unavailable in this environment",
        "デスクトップ版でアプリ操作を開いてください" => "Open App Control in the desktop app",
        "アプリを操作できませんでした" => "Could not control the app",
        "対象のウィンドウを手前に出してください" => "Bring the target window to the front",
        "アプリ操作の設定を保存できませんでした" => "Could not save app control settings",
        "操作画像を保存できませんでした" => "Could not save the app control screenshot",
        "クリック" => "Click",
        "右クリック" => "Right-click",
        "ダブルクリック" => "Double-click",
        "文字入力" => "Type text",
        "キー送信" => "Send key",
        "スクロール" => "Scroll",
        "画面の確認" => "Observe window",
        "AI がアプリを操作しています" => "AI is controlling an app",
        "アプリ操作を許可しています" => "AI app control is allowed",
        "アプリの操作許可" => "App permissions",
        "操作を許可できるアプリはありません" => "No apps available to approve",
        "許可を取り消す" => "Revoke permission",
        "操作を許可" => "Allow control",
        "操作履歴" => "Activity history",
        "操作履歴を消す" => "Clear activity history",
        "操作履歴はありません" => "No app activity yet",
        "操作が完了しました" => "Action completed",
        "画像を閉じる" => "Close screenshot",
        "操作画像を見る" => "View screenshot",
        "アプリ一覧を更新" => "Refresh app list",
        "権限がありません" => "Permission denied",
        "引数を確認" => "Check the arguments",
        _ => ja,
    }
}

pub fn project_threads_added(lang: UiLanguage, count: usize) -> String {
    match lang {
        UiLanguage::Ja => format!("{count} 件を追加しました"),
        UiLanguage::En if count == 1 => "Added 1 thread".into(),
        UiLanguage::En => format!("Added {count} threads"),
    }
}

pub fn queue_item_count(lang: UiLanguage, count: usize) -> String {
    match lang {
        UiLanguage::Ja => format!("{count} 件"),
        UiLanguage::En if count == 1 => "1 item".into(),
        UiLanguage::En => format!("{count} items"),
    }
}

pub fn queue_image_count(lang: UiLanguage, count: usize) -> String {
    match lang {
        UiLanguage::Ja => format!("画像 {count} 枚"),
        UiLanguage::En if count == 1 => "1 image".into(),
        UiLanguage::En => format!("{count} images"),
    }
}

pub fn approval_remaining(lang: UiLanguage, count: usize) -> String {
    match lang {
        UiLanguage::Ja => format!("承認 · あと {count} 件"),
        UiLanguage::En => format!("Approval · {count} more"),
    }
}

pub fn ui_label_str<'a>(lang: UiLanguage, ja: &'a str) -> Cow<'a, str> {
    if let Some((provider, label)) = ja.split_once(" · ") {
        let translated = match label {
            "モデル" => "Model",
            "思考量" => "Reasoning effort",
            "アカウント" => "Account",
            _ => return Cow::Borrowed(ja),
        };
        return if lang == UiLanguage::En {
            Cow::Owned(format!("{provider} · {translated}"))
        } else {
            Cow::Borrowed(ja)
        };
    }
    match (lang, ja) {
        (UiLanguage::En, "既定") => Cow::Borrowed("Default"),
        _ => Cow::Borrowed(ja),
    }
}

/// Translate an application error summary and preserve its diagnostic details.
pub fn format_error(lang: UiLanguage, message: &str) -> String {
    if lang == UiLanguage::Ja {
        return message.to_owned();
    }
    let (prefix, message) = message
        .strip_prefix("エラー: ")
        .map_or(("", message), |error| ("Error: ", error));
    if let Some(rest) = message.strip_prefix("別ウィンドウを開けませんでした: ") {
        return format!("{prefix}Could not open a separate window: {rest}");
    }
    if message == "指定された会話が見つかりませんでした" {
        return format!("{prefix}The requested conversation could not be found");
    }
    if message == "ログアウトできませんでした" {
        return format!("{prefix}Could not sign out");
    }
    if let Some(model) = message.strip_prefix("モデル「")
        .and_then(|text| text.strip_suffix("」はこのセッションで選べません"))
    {
        return format!("{prefix}Model “{model}” cannot be selected in this session");
    }
    if let Some(rest) = message.strip_prefix("利用上限に達しました。") {
        let rest = rest.replace("リセットされたら送り直してください", "resend after the limit resets")
            .replace("再開を試します", "will try again")
            .replace("リセットされます", "will reset")
            .replace("自動で再開します", "will resume automatically")
            .replace("時間", " hours").replace("分", " minutes").replace("秒", " seconds");
        return format!("{prefix}Usage limit reached. {rest}");
    }
    if let Some(code) = message.strip_prefix("アクションを実行できませんでした (")
        .and_then(|code| code.strip_suffix(')'))
        .and_then(|code| code.parse().ok())
    {
        return format!("{prefix}{}", schedule_action_exit(lang, code));
    }
    for heading in ["担当を起動できませんでした", "担当の結果を取得できませんでした"] {
        if let Some(detail) = message.strip_prefix(heading).and_then(|suffix| suffix.strip_prefix(" ("))
            .and_then(|suffix| suffix.strip_suffix(')'))
        {
            return format!("{prefix}{} ({})", format_error(lang, heading), format_error(lang, detail));
        }
    }
    if message == "接続が切れました。接続先を確認してください" {
        return format!("{prefix}Connection lost. Check the connection.");
    }
    let end = message.find(['\n', ':', '：']).unwrap_or(message.len());
    let (summary, details) = message.split_at(end);
    for error in [
        crate::browser_automation::SAVE_SITES_FAILED,
        "スクリーンショットを開けませんでした",
    ] {
        if summary == error {
            return format!("{prefix}{}{details}", ui_label(lang, error));
        }
    }
    let translated = if summary.starts_with("操作を許可できません") {
        "Action is not permitted"
    } else if summary.starts_with("応答が止まりました") {
        "The response stopped"
    } else { match summary {
        "名前を入力してください" => "Enter a name",
        "フォルダの許可を読めません" => "Could not read the folder permission",
        "起動できません" => "Could not start",
        "自動化を読み込めませんでした" => "Could not load automations",
        "自動化を保存できませんでした" => "Could not save automations",
        "工程と同時実行数を確認してください" => "Check the steps and concurrency limit",
        "自動化ルールが見つかりませんでした" => "Automation rule not found",
        "自動化ルールはすでにあります" => "Automation rule already exists",
        "モデル ID に制御文字は使えません" => "Model IDs cannot contain control characters",
        "承認先の会話に接続できませんでした" => "Could not connect to the conversation for approval",
        "承認を届けられませんでした" => "Could not deliver the approval",
        "実行状況が変わりました" => "The run state changed",
        "実行が中断されました" => "The run was interrupted",
        "自動化の待機上限に達しました" => "The automation queue is full",
        "AI の実行が失敗しました" => "The AI run failed",
        "アクションを実行できませんでした" => "Could not run the action",
        "会話を停止できませんでした" => "Could not stop the conversation",
        "ファイルが外部で変わったため保存できませんでした" => "Could not save because the file changed on disk",
        "ファイルが大きすぎるため保存できませんでした" => "Could not save because the file is too large",
        "ファイルを保存できませんでした" => "Could not save the file",
        "ファイルを読み直せませんでした" => "Could not reload the file",
        "ブラウザで開けませんでした" => "Could not open the file in a browser",
        "ZIP を読み取れませんでした" => "Could not read the ZIP archive",
        "ZIP 内のパスを安全に開けませんでした" => "Could not safely open a path in the ZIP archive",
        "ZIP の表示上限を超えました" => "The ZIP archive exceeds the preview limit",
        "外部ビューアがありません" => "No external viewer is available",
        "エラー" => "Error",
        "空" => "The message is empty",
        "送信できませんでした" | "送信できません" => "Could not send the message",
        "このスレッドはアプリから操作できません" => {
            "This thread cannot be controlled from the app"
        }
        "この会話には送信できません" => "Cannot send messages to this conversation",
        "この会話にはまだ送信できません" => {
            "This conversation is not ready to receive messages"
        }
        "プラグイン画面では送信できません" => {
            "Cannot send messages from a plugin view"
        }
        "切り替え先に送信できませんでした" => "Could not send to the new agent",
        "サイドセッションに送信できませんでした" => {
            "Could not send to the side session"
        }
        "スレッドの開始中は送信できません" => {
            "Wait for the thread to start before sending"
        }
        "送信先がありません" => "No message recipient",
        "送信中" => "A message is being sent",
        "会話を選んでください" | "未選択" => "Select a conversation",
        "スレッドを選んでください" => "Select a thread",
        "スレッドが見つかりません" => "Thread not found",
        "会話を読み込んでいない" => "The conversation has not loaded",
        "フォルダを選ぶ" => "Choose a folder",
        "この PC のフォルダを選ぶ" => "Choose a folder on this PC",
        "この会話は引き継げませんでした" => "This conversation could not be transferred",
        "移動元の PC に接続できませんでした" => "Could not connect to the source PC",
        "実行日時を確認してください" => ui_label(lang, "実行日時を確認してください"),
        "依頼文を入力してください" => ui_label(lang, "依頼文を入力してください"),
        "プロバイダーを選んでください" => ui_label(lang, "プロバイダーを選んでください"),
        "送り先の会話を選んでください" => ui_label(lang, "送り先の会話を選んでください"),
        "アクションを選んでください" => ui_label(lang, "アクションを選んでください"),
        "予定がありません" => ui_label(lang, "予定がありません"),
        "予定が変更されました" => ui_label(lang, "予定が変更されました"),
        "実行履歴が見つかりませんでした" => ui_label(lang, "実行履歴が見つかりませんでした"),
        "予定時刻を過ぎたためスキップしました" => ui_label(lang, "予定時刻を過ぎたためスキップしました"),
        "フォルダの実行許可がありません" => ui_label(lang, "フォルダの実行許可がありません"),
        "送り先の会話を開けませんでした" => ui_label(lang, "送り先の会話を開けませんでした"),
        "送り先の会話とプロバイダーが一致しません" => ui_label(lang, "送り先の会話とプロバイダーが一致しません"),
        "会話を開けませんでした" => ui_label(lang, "会話を開けませんでした"),
        "会話履歴を開けませんでした" => "Could not open the conversation history",
        "シェルを起動できませんでした。実行権限を確認してください" => "Could not start the shell. Check execute permissions",
        "シェルを起動できませんでした。もう一度試してください" => "Could not start the shell. Try again",
        "シェルが見つかりませんでした。別のシェルを選んでください" => "Shell not found. Choose another shell",
        "コマンドが見つかりませんでした。設定の「フォルダ」でコマンドを確認してください" => "Command not found. Check the command in Folder settings",
        "フォルダを選んでください" => "Select a folder",
        "この PC の作業フォルダを選んでください" => {
            "Select a working folder on this PC"
        }
        "作業分割案を読み込めませんでした" => "Could not read the work split draft",
        "作業分割を保存できませんでした" => "Could not save the work split",
        "担当を起動できませんでした" => "Could not launch the assignment",
        "担当の起動を確認できませんでした" => "Could not confirm that the assignment started",
        "担当の結果を取得できませんでした" => "Could not retrieve the assignment result",
        "作業を分ける親スレッドを選んでください" => "Select a parent thread to split work",
        "担当のフォルダを入力してください" => "Enter the folder for the assignment",
        "秘書から分割案を受け取れませんでした" => "Could not get a proposal from the secretary",
        "依頼文と各作業のタイトル・依頼内容・担当・順番を入力してください" => "Enter the request and each assignment’s title, task, assignee, and order",
        "任せる元のスレッドを選んでください" => "Select a parent thread to delegate from",
        "親スレッドの PC に接続できませんでした" => "Could not connect to the parent thread’s PC",
        "親スレッドの履歴がありません" => "Parent thread history was not found",
        "接続先 PC につながりませんでした" => "Could not connect to the selected PC",
        "フォルダがありません" => "Folder not found",
        "作業フォルダがありません" => "No working folder",
        "ローカルの会話を選んでください" => "Select a local conversation",
        "入力の要求がありません" => "No input requested",
        "承認の要求がありません" => "No approval requested",
        "質問または承認の要求が変わりました" => "The approval request or question has changed",
        "質問が変わりました" => "The question has changed",
        "質問がありません" => "No questions to answer",
        "確認するものがありません" => "Nothing to confirm",
        "項目がありません" => "Item not found",
        "キューに項目がありません" => "The queue is empty",
        "編集中の項目がありません" => "No queue item is being edited",
        "編集中のスレッドを選んでください" => "Select the thread containing the queue item being edited",
        "作業中はこの操作をすぐ送れません" => "This action cannot be sent while the agent is working",
        "作業の状態が変わった。もう一度押して" => "The agent's status changed. Try again",
        "キューを保存できません" => ui_label(lang, "キューを保存できません").into(),
        "退避した入力がありません" => "No stashed draft",
        "プロバイダーが分かりません" => "Unknown provider",
        "接続サーバーを起動できません" | "接続サーバーを起動できませんでした" => "Could not start the connection server",
        "Git リポジトリがありません" => "Git repository not found",
        "保管した worktree はありません" => "No archived worktree",
        "戻せる発言がありません" => "No messages available to roll back to",
        "巻き戻すターンがありません" => "No turn to roll back",
        "先にレビュー指摘を表示してください" => "Open the review comments first",
        "その番号の指摘がありません" => "Review comment not found",
        "SSH 設定を読めませんでした" => "Could not read SSH config",
        "SSH トンネルを開けませんでした" => "Could not open the SSH tunnel",
        "SSH の接続先を確認できませんでした" => "Could not validate the SSH destination",
        "SSH 用の接続 URL を作れませんでした" => "Could not create an SSH connection URL",
        "接続先の URL を読み取れませんでした" => "Could not read the connection URL",
        "接続サーバーのポートを読み取れませんでした" => "Could not read the remote server port",
        "接続経路が見つかりませんでした" => "Could not find the connection route",
        "同じ PC への経路か確認できませんでした" => "Could not verify that the route leads to the same PC",
        "PC の時刻を確認" => "Check the PC clock",
        "同じ接続経路を追加できませんでした" => "The connection route is already registered",
        "最後の接続経路は削除できませんでした" => "Could not remove the last connection route",
        "URL を確認" => "Check the URL",
        "リンク URL が必要" => "Enter a link URL",
        "http か https の URL を入力" => "Enter an HTTP or HTTPS URL",
        "他の PC につながりませんでした" => "Could not connect to the other PC",
        "リンクを発行できません（コードを確認）" => "Could not pair. Check the link code",
        "リンクを発行できません" => "Could not pair",
        "接続用の URL を確認" => "Check the connection URL",
        "つないだ PC が見つかりません" => "Connected PC not found",
        "同じ名前の PC が複数あります。設定の「つないだ PC」から外してください" => "Multiple connected PCs share that name. Remove it from Connected PCs in Settings",
        "接続先と確認できませんでした" => "Could not verify the destination server",
        "マージ対象がありません" => "Nothing to merge",
        "アクションがありません" => "Action not found",
        "ファイルがありません" => "File not found",
        "key=value の形で入力してください" => "Enter a value in key=value format",
        "作業フォルダが見つかりません" => "Working folder not found",
        "選べるプロバイダーがありません" => "No providers are available",
        "モデルを選んでください" => "Select a model",
        "添付ファイルがありません" => "Attachment not found",
        "ファイルまたはフォルダ以外は添付できません" => {
            "Only files and folders can be attached"
        }
        "添付が大きすぎます" => "The attachment is too large",
        "設定を保存できません" => "Could not save settings",
        "設定を変更できません" => "Could not change the setting",
        "設定値を確認" => "Check the setting value",
        "表示言語を選んでください" => "Select a display language",
        "保存先がありません" => "No save location",
        "サイドバーを保存できません" => "Could not save the sidebar",
        "スレッドを開始できません" => "Could not start the thread",
        "作業場所を作れませんでした" => "Could not create the working directory",
        "ブランチを切り替え中" => "Switching branches",
        "起動中のスレッドで使えます" => "This action requires a running thread",
        "この AI は CLI で再開できません" => "The CLI cannot resume this agent",
        "このプロバイダーは割り込み送信に未対応" => {
            "This provider does not support interrupting to send"
        }
        "つながりません" => "Could not connect",
        "新規スレッドに下書きがあります" => "The new thread already has a draft",
        "ラベルを入力してください" => "Enter a label",
        "パスを入力してください" => "Enter a path",
        "URLを入力してください" => "Enter a URL",
        "複製先を入力してください" => "Enter a clone destination",
        "本文を入力してください" => "Enter the message text",
        "ファイルを入力してください" => "Enter a file",
        "返信を入力してください" => "Enter a reply",
        "タイトルを入力してください" => "Enter a title",
        "テーマのファイルを開けませんでした" => "Could not open the theme file",
        "「ほかの端末からの接続を受け付ける」をオンにしてください" => "Enable “Allow connections from other devices”",
        "画像が大きすぎます" => "The image is too large",
        "画像を読み込めませんでした" => "Could not load the image",
        "貼り付けが大きすぎます" => "The paste is too large",
        "この PC のフォルダを選んでください" => "Select a folder on this PC",
        "フォルダが見つかりません" => "Folder not found",
        "ターミナルを開いてください" => "Open a terminal",
        "スレッドを再開できません" => "Could not resume the thread",
        "このスレッドは削除されています" => "This thread has been deleted",
        "この会話では AI を替えられません" => "Cannot switch agents in this conversation",
        "push できませんでした" => "Could not push",
        "差分がありません" => "No diff",
        "履歴を読めません" => "Could not read history",
        "保存できません" => "Could not save",
        "端末一覧を読めません" | "端末一覧を読めませんでした" => "Could not read the device list",
        "端末一覧を保存できませんでした" => "Could not save the device list",
        "選んだ IP が使えません" => "The selected IP address is unavailable",
        "接続設定を保存できません" => "Could not save the connection settings",
        "ペアリングファイルを作れません" => "Could not create the pairing file",
        "ゲストリンクを保存または読み込みできませんでした" => "Couldn’t save or load guest links",
        "ゲストリンクの鍵を作成できませんでした" => "Couldn’t generate the guest link key",
        "このリンクは期限切れまたは無効です" => "This link has expired or is invalid",
        "この返信はすでに確認されています" => "This reply has already been reviewed",
        "キューは50件まで" => "The queue can hold up to 50 items",
        "queue file" => "Could not save the queue",
        "この返信はすでに送信キューに入りました" => "This reply is already queued",
        "ネットワークに接続できるアドレスが見つかりません" => "No network address is available",
        "この会話の下書きに追加できませんでした" => ui_label(lang, "この会話の下書きに追加できませんでした"),
        "選んだ場所がありません" => ui_label(lang, "選んだ場所がありません"),
        "CSS を反映中です" => ui_label(lang, "CSS を反映中です"),
        "CSS を適用できませんでした" => ui_label(lang, "CSS を適用できませんでした"),
        "起動コマンドを停止できませんでした" => ui_label(lang, "起動コマンドを停止できませんでした"),
        "HTTP または HTTPS の URL を入力してください" => ui_label(lang, "HTTP または HTTPS の URL を入力してください"),
        "アプリ内でプレビューを開けませんでした" => ui_label(lang, "アプリ内でプレビューを開けませんでした"),
        "設定の「フォルダ」でこのフォルダを許可してください" => ui_label(lang, "設定の「フォルダ」でこのフォルダを許可してください"),
        "MCP を追加するフォルダを開いてください" => ui_label(lang, "MCP を追加するフォルダを開いてください"),
        "このフォルダでは使えないプロバイダーです" => ui_label(lang, "このフォルダでは使えないプロバイダーです"),
        _ => app_control_label(summary),
    }};
    if let Some(port) = summary.strip_prefix("ポート ").and_then(|s| s.strip_suffix(" は使用中です")) {
        return format!("{prefix}Port {port} is already in use{details}");
    }
    if matches!(summary, "AI の実行が失敗しました" | "アクションを実行できませんでした" | "会話を停止できませんでした") {
        if let Some(detail) = details.strip_prefix(": ") {
            return format!("{prefix}{translated}: {}", format_error(lang, detail));
        }
    }
    format!("{prefix}{translated}{details}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn window_capture_labels_and_errors_are_translated() {
        for (ja, en) in [
            ("ウィンドウを添える", "Attach a window"),
            ("画像", "Image"),
            ("テキスト", "Text"),
            ("両方", "Both"),
            ("前面", "Frontmost"),
            ("タイトルなし", "Untitled"),
            ("ウィンドウ一覧を取得しています", "Finding windows…"),
            ("ウィンドウを取得しています", "Capturing window…"),
            ("選べるウィンドウはありません", "No windows available"),
            ("このプロバイダーにはテキストだけ添えられます", "This provider only accepts text"),
            ("この入力欄にはウィンドウを添えられません", "Windows cannot be attached in this input"),
            ("この環境ではウィンドウを添えられません", "Window capture is unavailable in this environment"),
            ("ログイン", "Sign in"),
            ("ログアウト", "Sign out"),
            ("ログアウト中…", "Signing out…"),
            ("ウィンドウ一覧を取得できませんでした", "Could not list windows"),
            ("ウィンドウの画像を取得できませんでした", "Could not capture the window image"),
            ("ウィンドウのテキストを取得できませんでした", "Could not capture the window text"),
            ("選んだウィンドウが変わりました。選び直してください", "The selected window changed. Select it again"),
            ("ウィンドウの画像を保存できませんでした", "Could not save the window image"),
            ("ウィンドウを添えるには X11 と xprop が必要です", "Attaching windows requires X11 and xprop"),
            ("ウィンドウの画像を取得できませんでした。ImageMagick の import と画面へのアクセスを確認してください", "Could not capture the window image. Check ImageMagick import and display access"),
            ("ウィンドウの画像を取得できませんでした。画面収録の許可を確認してください", "Could not capture the window image. Check Screen Recording permission"),
        ] {
            assert_eq!(ui_label(Ja, ja), ja);
            assert_eq!(ui_label(En, ja), en);
        }
    }

    #[test]
    fn development_preview_labels_and_errors_are_translated() {
        for (ja, en) in [
            ("開発プレビュー", "Development preview"),
            ("起動コマンド", "Launch commands"),
            ("要素・範囲を選ぶ", "Select an element or area"),
            ("選択をやめる", "Cancel selection"),
            ("コメント", "Comment"),
            ("CSS を試す", "Try CSS"),
            ("CSS を戻す", "Reset CSS"),
            ("下書きに追加", "Add to draft"),
        ] {
            assert_eq!(ui_label(UiLanguage::Ja, ja), ja);
            assert_eq!(ui_label(UiLanguage::En, ja), en);
        }
        for (ja, en) in [
            ("ログアウトできませんでした", "Could not sign out"),
            ("CSS を適用できませんでした", "Could not apply CSS"),
            ("起動コマンドを停止できませんでした", "Could not stop the launch command"),
            ("アプリ内でプレビューを開けませんでした", "Could not open the preview in the app"),
            ("HTTP または HTTPS の URL を入力してください", "Enter a URL starting with http:// or https://"),
        ] {
            assert_eq!(format_error(UiLanguage::En, ja), en);
        }
    }

    #[test]
    fn model_selection_error_keeps_the_model_id_in_both_languages() {
        let message = "モデル「provider:model-v2」はこのセッションで選べません";
        assert_eq!(format_error(UiLanguage::Ja, message), message);
        assert_eq!(format_error(UiLanguage::En, message), "Model “provider:model-v2” cannot be selected in this session");
        assert_eq!(format_error(UiLanguage::En, "モデル ID に制御文字は使えません"), "Model IDs cannot contain control characters");
    }

    use crate::settings_catalog::{Group, Page};
    use crate::sidebar_layout::ThreadSort;
    use UiLanguage::{En, Ja};

    #[test]
    fn language_translates_ssh_routes_and_keeps_error_details() {
        for (ja, en) in [
            ("SSH 設定から候補を見る", "Find hosts in SSH config"),
            ("SSH 用の接続 URL", "Enter the SSH connection URL"),
            ("接続経路を切り替える", "Switch connection route"),
            ("この経路でつなぐ", "Connect via this route"),
            ("SSH 踏み台経由", "SSH via jump host"),
            ("リレー", "Relay"),
            ("接続中", "Connected"),
            ("再接続中", "Reconnecting"),
        ] {
            assert_eq!(ui_label(Ja, ja), ja);
            assert_eq!(ui_label(En, ja), en);
        }
        assert_eq!(format_error(En, "SSH トンネルを開けませんでした: exit status: 255"),
            "Could not open the SSH tunnel: exit status: 255");
    }

    #[test]
    fn language_translates_mcp_editor_controls_and_errors() {
        for (ja, en) in [
            ("MCP サーバーを追加", "Add MCP server"),
            ("ログイン中", "Signed in"),
            ("ログインしていません", "Not signed in"),
            ("設定あり", "Set"),
            ("認証解除", "Disconnect"),
            ("MCP のログイン応答を確認できませんでした", "Could not verify the MCP sign-in response"),
            (crate::mcp_selection::managed::SAVE_ERROR, "Could not save MCP settings"),
            (crate::mcp_selection::managed::EXISTS, "An MCP server with this name already exists"),
        ] {
            assert_eq!(ui_label(Ja, ja), ja);
            assert_eq!(ui_label(En, ja), en);
        }
    }

    #[test]
    fn language_translates_automation_errors_and_wrapped_permissions() {
        for (ja, en) in [
            ("名前を入力してください", "Enter a name"),
            ("自動化を読み込めませんでした: disk", "Could not load automations: disk"),
            ("自動化を保存できませんでした: disk", "Could not save automations: disk"),
            ("工程と同時実行数を確認してください", "Check the steps and concurrency limit"),
            ("自動化ルールが見つかりませんでした", "Automation rule not found"),
            ("実行状況が変わりました", "The run state changed"),
            ("実行が中断されました", "The run was interrupted"),
            ("自動化の待機上限に達しました", "The automation queue is full"),
            ("AI の実行が失敗しました: フォルダの実行許可がありません",
                "The AI run failed: Actions are disabled for this folder"),
            ("アクションを実行できませんでした: 起動できません: detail",
                "Could not run the action: Could not start: detail"),
            ("会話を停止できませんでした: detail", "Could not stop the conversation: detail"),
        ] {
            assert_eq!(format_error(Ja, ja), ja);
            assert_eq!(format_error(En, ja), en);
        }
    }

    #[test]
    fn language_translates_document_actions_and_save_conflicts() {
        for (ja, en) in [
            ("ソース", "Source"),
            ("外部で開く", "Open externally"),
            ("AI に修正を頼む", "Ask AI to revise"),
            ("入力欄へ入れる", "Add to composer"),
            ("保存しました", "Saved"),
        ] {
            assert_eq!(ui_label(Ja, ja), ja);
            assert_eq!(ui_label(En, ja), en);
        }
        assert_eq!(format_error(En, crate::file_view::SaveError::Conflict.message()),
            "Could not save because the file changed on disk");
    }

    #[test]
    fn i18n_translates_major_menus_and_settings() {
        assert_eq!(project_threads_added(Ja, 2), "2 件を追加しました");
        assert_eq!(project_threads_added(En, 1), "Added 1 thread");
        assert_eq!(project_threads_added(En, 2), "Added 2 threads");
        for sort in ThreadSort::ALL {
            assert!(ui_label(En, sort.label()).is_ascii(), "{}", sort.label());
        }
        assert_eq!(format_error(En, "キューを保存できません"), "Could not save the queue");
        for (ja, en) in [
            ("設定…", "Settings…"),
            ("新規スレッド", "New thread"),
            ("タイトルを書き換える", "Rename thread"),
            ("スレッドを追加", "Add threads"),
            ("題名やフォルダ名で絞り込む", "Filter by title or folder name"),
            ("追加できるスレッドがありません", "No threads to add"),
            ("スレッドを追加できませんでした", "Could not add threads"),
            ("画面の表示言語を切り替える", "Change the display language"),
            ("毎回確認", "Ask every time"),
            ("編集は自動", "Auto edit"),
            ("自動審査", "Auto review"),
            ("確認なし", "No confirmation"),
            ("短め", "Short"),
            ("長め", "Long"),
            ("取り込む", "Import"),
            ("承認が必要な操作は Codex が審査して許可または拒否", "Codex reviews actions that require approval"),
            ("5 分", "5 minutes"),
            ("60 分", "60 minutes"),
            ("開いているフォルダだけに保存", "Saved only to the open folder"),
            ("手動", "Manual"),
            ("最後の発言順", "Last message"),
            ("作成順", "Created"),
            ("ラベル", "Label"),
            ("ワークスペースを追加", "Add workspace"),
            ("ワークスペースを編集", "Edit workspace"),
            ("安定版", "Stable"),
            ("先行版", "Beta"),
            ("整理", "Clean up"),
            ("閉じる", "Close"),
            ("コピー", "Copy"),
            ("つないだスマホ", "Paired phones"),
            ("外す", "Remove"),
            ("保管中の worktree", "Archived worktrees"),
            ("古い worktree を整理", "Clean up old worktrees"),
            ("このフォルダでアクションと AI の定期実行や、PR・Webhook・Slack などをきっかけにした自動実行を許可しますか？", "Allow automatic execution in this folder, including scheduled actions and AI tasks and automations triggered by PRs, webhooks, or Slack?"),
            ("動かさない", "Don’t allow"),
            ("許可する", "Allow"),
            ("このフォルダで定期実行とイベントからの自動実行を許可", "Allow scheduled and event-triggered execution in this folder"),
            ("実行タイミングを変更", "Change when to run"),
            ("無制限", "Unlimited"),
            ("インストール", "Install"),
            ("待ち受け中", "Listening"),
            ("更新あり", "Update available"),
            ("接続用 URL を出す", "Show connection URL"),
            ("発言だけ", "Messages only"),
            ("書き出す", "Export"),
            ("除外", "Exclude"),
            ("リモートへ公開", "Publish to remote"),
            ("実行", "Run"),
            ("確認して入れる", "Ask before installing"),
            ("自動で入れる", "Install automatically"),
            ("自動再開を止める", "Stop auto-resume"),
        ] {
            assert_eq!(ui_label(Ja, ja), ja);
            assert_eq!(ui_label(En, ja), en);
        }
        assert_eq!(Page::General.title_for(En), "General");
        for page in Page::ALL {
            for group in page.groups() {
                assert!(group.title_for(En).is_ascii(), "{:?}", page);
                if let Group::Settings(_, rows) = group {
                    for row in *rows {
                        assert!(row.label(En).is_ascii(), "{}", row.0);
                        assert!(row.description(En).is_ascii(), "{}", row.0);
                    }
                }
            }
        }
    }

    #[test]
    fn i18n_translates_operation_errors_and_preserves_diagnostics() {
        for (ja, en) in [
            (
                "送信できませんでした: provider stderr\n外部ログ",
                "Could not send the message: provider stderr\n外部ログ",
            ),
            (
                "エラー: 会話を選んでください",
                "Error: Select a conversation",
            ),
            ("この PC の作業フォルダを選んでください", "Select a working folder on this PC"),
            ("接続サーバーを起動できませんでした", "Could not start the connection server"),
            ("画像が大きすぎます", "The image is too large"),
            ("画像を読み込めませんでした", "Could not load the image"),
            ("貼り付けが大きすぎます", "The paste is too large"),
            ("スレッドを再開できません", "Could not resume the thread"),
            ("接続が切れました。接続先を確認してください", "Connection lost. Check the connection."),
            ("この会話は引き継げませんでした", "This conversation could not be transferred"),
            ("移動元の PC に接続できませんでした", "Could not connect to the source PC"),
            ("会話履歴を開けませんでした", "Could not open the conversation history"),
            ("この PC のフォルダを選ぶ", "Choose a folder on this PC"),
            ("フォルダを選ぶ", "Choose a folder"),
            ("シェルを起動できませんでした。実行権限を確認してください", "Could not start the shell. Check execute permissions"),
            ("シェルを起動できませんでした。もう一度試してください", "Could not start the shell. Try again"),
            ("シェルが見つかりませんでした。別のシェルを選んでください", "Shell not found. Choose another shell"),
            ("利用上限に達しました。リセットされたら送り直してください", "Usage limit reached. resend after the limit resets"),
            (
                "切り替え先に送信できませんでした\n外部ログ",
                "Could not send to the new agent\n外部ログ",
            ),
            ("キューは50件まで", "The queue can hold up to 50 items"),
            ("queue file", "Could not save the queue"),
            ("ゲストリンクを保存または読み込みできませんでした", "Couldn’t save or load guest links"),
            ("ゲストリンクの鍵を作成できませんでした", "Couldn’t generate the guest link key"),
            ("この返信はすでに送信キューに入りました", "This reply is already queued"),
            ("git: 失敗: remote stderr", "git: 失敗: remote stderr"),
            ("端末一覧を読めませんでした", "Could not read the device list"),
            ("端末一覧を保存できませんでした", "Could not save the device list"),
            ("ポート 4321 は使用中です", "Port 4321 is already in use"),
            ("選んだ IP が使えません", "The selected IP address is unavailable"),
            ("接続設定を保存できません", "Could not save the connection settings"),
            ("ペアリングファイルを作れません", "Could not create the pairing file"),
            ("ネットワークに接続できるアドレスが見つかりません", "No network address is available"),
        ] {
            assert_eq!(format_error(Ja, ja), ja);
            assert_eq!(format_error(En, ja), en);
        }
    }

    #[test]
    fn i18n_translates_guest_lan_note() {
        assert_eq!(ui_label(En, "同じネットワーク内で使えます"), "Available on the same network");
    }

    #[test]
    fn i18n_translates_provider_default_labels_and_headings() {
        for (ja, en) in [
            ("既定", "Default"),
            ("Claude · モデル", "Claude · Model"),
            ("Claude · 思考量", "Claude · Reasoning effort"),
            ("Claude · アカウント", "Claude · Account"),
        ] {
            assert_eq!(ui_label_str(Ja, ja), ja);
            assert_eq!(ui_label_str(En, ja), en);
        }
    }
}
