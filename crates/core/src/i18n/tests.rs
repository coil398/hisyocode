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
use crate::settings::sidebar_layout::ThreadSort;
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
    assert_eq!(format_error(En, crate::text::file_view::SaveError::Conflict.message()),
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
