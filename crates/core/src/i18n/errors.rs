use super::*;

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
        crate::desktop::browser_automation::SAVE_SITES_FAILED,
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
