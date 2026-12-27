use super::*;

#[derive(Clone, Copy)]
pub(super) struct Tool {
    pub(super) name: &'static str,
    pub(super) description: &'static str,
    pub(super) scope: Scope,
}

pub(super) const TOOLS: &[Tool] = &[
    Tool {
        name: "browser_state",
        description: "この PC のブラウザの許可サイトと操作状況を読む。",
        scope: Scope::Read,
    },
    Tool {
        name: "browser_logs",
        description: "この PC のブラウザで実行した AI 操作の履歴を読む。",
        scope: Scope::Read,
    },
    Tool {
        name: "browser_open",
        description: "利用者が許可した HTTP(S) サイトを開発プレビューで開く。",
        scope: Scope::Supervised,
    },
    Tool {
        name: "browser_act",
        description: "開発プレビューでクリック、入力、キー、スクロール、観察、要素の状態確認を行う。",
        scope: Scope::Supervised,
    },
    Tool {
        name: "workspace_list",
        description: "ワークスペースと実行場所を一覧する。",
        scope: Scope::Read,
    },
    Tool {
        name: "thread_list",
        description: "所有スレッドを新しい順に一覧する。プロジェクトのスレッドから呼ぶと、同じプロジェクトのスレッドだけを返す。ほかも要るときは project に all かプロジェクト名を指定する。workspace を指定するとそのワークスペースのスレッドに絞る。各行の project と project_name は所属するプロジェクト（所属なしは null）。アーカイブしたスレッドは include_archived を true にしたときだけ含める。各行に pinned、archived、model、effort、speed（Codex の保存速度、null は指定なし）、account（null は既定のアカウント）、account_name（表示名）を返す。effort が null なら指定なし。",
        scope: Scope::Read,
    },
    Tool {
        name: "thread_read",
        description: "スレッドの状態、要対応の承認・質問、会話を読む。offset がなければ直近のターンを返す。長いコマンド出力は途中を省き、量が多いと limit より少ないターンで区切る。前は offset より小さい offset、続きは next_offset で読む。pinned、archived、model、effort、speed（Codex の保存速度、null は指定なし）、account（null は既定のアカウント）、account_name（表示名）も返す。",
        scope: Scope::Read,
    },
    Tool {
        name: "project_memory_read",
        description: "プロジェクトに入っているスレッドだけが使える。同じプロジェクトの記憶を読む。ids を省略すると見出しを一覧する。",
        scope: Scope::Read,
    },
    Tool {
        name: "project_memory_save",
        description: "プロジェクトに入っているスレッドだけが使える。同じプロジェクトに記憶を保存する。id があれば上書きする。",
        scope: Scope::Supervised,
    },
    Tool {
        name: "project_memory_delete",
        description: "プロジェクトに入っているスレッドだけが使える。同じプロジェクトの記憶を削除する。",
        scope: Scope::Supervised,
    },
    Tool {
        name: "project_status",
        description: "調整役のプロジェクトと仕事の状況を読む。limited にある AI を避けて別の AI を選べる。AI のモデルとアカウントは providers_list で見られる。",
        scope: Scope::Read,
    },
    Tool {
        name: "project_task_start",
        description: "仕事を別のスレッドで始める。終わると報告が調整役に自動で届く。確認する設定なら提案として残す。",
        scope: Scope::Supervised,
    },
    Tool {
        name: "project_task_send",
        description: "仕事のスレッドに続きを頼む。終わりにした仕事は再開する。",
        scope: Scope::Supervised,
    },
    Tool {
        name: "project_task_close",
        description: "仕事を終わりにして、まだ届いていない報告を消す。",
        scope: Scope::Supervised,
    },
    Tool {
        name: "thread_launch",
        description: "指定のワークスペースまたはフォルダで新しいスレッドを開始する。呼び出し元のスレッドがあれば、一覧でその下に並ぶ。プロジェクトの調整役は代わりに project_task_start を使う。",
        scope: Scope::Supervised,
    },
    Tool {
        name: "thread_send",
        description: "スレッドへメッセージを送る。返された after_seq を thread_wait に渡せる。",
        scope: Scope::Supervised,
    },
    Tool {
        name: "thread_wait",
        description: "ターン終了または承認・質問まで待機し、after_seq より後のイベントを読む。after_seq がなければ直近のターンのイベントを返す。",
        scope: Scope::Read,
    },
    Tool {
        name: "work_split_draft",
        description: "親スレッドに編集用の作業分割案を保存する。開始はデスクトップで確認する。",
        scope: Scope::Supervised,
    },
    Tool {
        name: "work_split_list",
        description: "親スレッドの作業分割案、各担当の状態と結果を読む。",
        scope: Scope::Read,
    },
    Tool {
        name: "thread_stop",
        description: "所有スレッドの実行を停止する。",
        scope: Scope::Supervised,
    },
    Tool {
        name: "thread_archive",
        description: "所有スレッドをアーカイブする。",
        scope: Scope::Supervised,
    },
    Tool {
        name: "thread_unarchive",
        description: "アーカイブしたスレッドを一覧に戻す。アーカイブしていないスレッドではエラーになる。",
        scope: Scope::Supervised,
    },
    Tool {
        name: "thread_pin",
        description: "スレッドをピン留めする。デスクトップのピン留めと同じ状態になる。",
        scope: Scope::Supervised,
    },
    Tool {
        name: "thread_unpin",
        description: "スレッドのピン留めを外す。",
        scope: Scope::Supervised,
    },
    Tool {
        name: "thread_rename",
        description: "スレッドのタイトルを変える。",
        scope: Scope::Supervised,
    },
    Tool {
        name: "thread_set_speed",
        description: "Codex の速度だけを次のターンから変更する。normal は通常、priority は高速、ultrafast は超高速。モデルや思考量はそのまま。",
        scope: Scope::Supervised,
    },
    Tool {
        name: "thread_set_permission",
        description: "スレッドの承認方法を変える。動作中のスレッドにもすぐ適用し、停止中は次に送ったときから使う。",
        scope: Scope::Supervised,
    },
    Tool {
        name: "approval_respond",
        description: "承認リクエストへの判断、または質問への回答を送る。「すべて許可」権限が必要。",
        scope: Scope::Full,
    },
    Tool {
        name: "settings_list",
        description: "設定画面のカテゴリ、項目 ID、現在値、安全に変更できる範囲を読む。認証情報は返さない。",
        scope: Scope::Read,
    },
    Tool {
        name: "settings_set",
        description: "指定した設定を変更して値を読み直す。settings_list の writable 項目のみ。「すべて許可」権限が必要。",
        scope: Scope::Full,
    },
    Tool {
        name: "providers_list",
        description: "プロバイダー、実行場所、モデル、思考量を確認する。",
        scope: Scope::Read,
    },
    Tool {
        name: "app_windows",
        description: "List user-approved apps and their windows on this desktop, including ID, PID and bounds.",
        scope: Scope::Read,
    },
    Tool {
        name: "app_observe",
        description: "Read a screenshot and available accessibility text from a user-approved window.",
        scope: Scope::Read,
    },
    Tool {
        name: "app_act",
        description: "Click, type, send a key, or scroll in a user-approved foreground window. Coordinates are relative to the window bounds. Scale screenshot pixels to these bounds before using them.",
        scope: Scope::Full,
    },
];

pub(super) fn coordinator_tool(name: &str) -> bool {
    name == "project_status" || name.starts_with("project_task_")
}

/// 調整役の道具を一覧に出すか。起動直後でまだ引けないスレッドには出しておく。
pub(super) fn may_coordinate(supervisor: Option<&Supervisor>, caller: Option<&str>) -> bool {
    let (Some(supervisor), Some(caller)) = (supervisor, caller) else { return false };
    let Ok(Some((thread, _))) = lookup_caller(supervisor, Some(caller)) else { return true };
    supervisor.start_meta_current(&thread).ok().flatten()
        .is_none_or(|(_, params, _)| params.project.is_some_and(|project| project.coordinator))
}

pub(super) fn app_tool(name: &str) -> bool {
    matches!(name, "app_windows" | "app_observe" | "app_act")
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct AppWindow {
    pub(super) id: u64,
    pub(super) pid: u32,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct AppAct {
    pub(super) id: u64,
    pub(super) pid: u32,
    pub(super) action: Action,
    #[serde(default = "observe_by_default")]
    pub(super) observe_after: bool,
}

fn observe_by_default() -> bool { true }

pub(super) fn call_app(
    home: &Path, name: &str, args: Value, active: &dyn Fn() -> bool,
) -> Result<(Value, Option<Vec<u8>>), String> {
    let lang = hisyocode_core::ui_prefs::load(home).language;
    let localized = |error| hisyocode_core::i18n::ui_label(lang, error).to_owned();
    let control = app_control::desktop(home).ok_or_else(|| localized(app_control::NOT_READY))?;
    if name == "app_windows" {
        let (apps, windows) = control.windows(active).map_err(localized)?;
        return Ok((json!({"apps":apps.into_iter().map(|(id, name)| json!({"id":id, "name":name, "allowed":true})).collect::<Vec<_>>(),
            "windows":windows}), None));
    }
    let result = if name == "app_observe" {
        let AppWindow { id, pid } = parse(args)?;
        control.run(id, pid, None, false, active).map_err(localized)?
    } else {
        let AppAct { id, pid, action, observe_after } = parse(args)?;
        control.run(id, pid, Some(&action), observe_after, active).map_err(localized)?
    };
    let mut value = json!({"operation":result.entry, "text":result.text, "bounds":result.bounds, "observation_error":result.entry.observation_error});
    if result.png.is_some() {
        value["screenshot_mime_type"] = json!("image/png");
    }
    Ok((value, result.png))
}

pub(super) fn schema(name: &str) -> Value {
    let thread = json!({"type":"string", "description":"thread_list / thread_launch の thread_id"});
    let note = json!({"type":"string","description":"project_memory_read の id"});
    let task = json!({"type":"string","description":"project_status / project_task_start の仕事の ID"});
    let location = json!({"oneOf":[
        {"type":"object","properties":{"type":{"const":"native"}},"required":["type"]},
        {"type":"object","properties":{"type":{"const":"wsl"},"distro":{"type":"string"}},"required":["type","distro"]}
    ]});
    let limit = json!({"type":"integer","minimum":1,"maximum":200});
    const PERMISSION_MODES: [&str; 5] = ["supervised", "auto_edits", "auto_review", "auto", "full_access"];
    let from = json!({"type":"string","description":"送り主の名前。受け手に依頼の送り主として伝わる"});
    let (properties, required) = match name {
        "project_memory_read" => (json!({
            "ids":{"type":"array","items":{"type":"string"},"description":"本文を読む記憶の ID"}
        }), &[][..]),
        "project_memory_save" => (json!({
            "id":note,
            "title":{"type":"string","description":"1 行の見出し"},
            "body":{"type":"string","description":"記憶の本文"}
        }), &["title", "body"][..]),
        "project_memory_delete" => (json!({"id":note}), &["id"][..]),
        "project_status" => (json!({}), &[][..]),
        "project_task_start" => (json!({
            "title":{"type":"string"},
            "prompt":{"type":"string","minLength":1},
            "role":{"type":"string","description":"担当の名前"},
            "provider":{"type":"string","description":"省略時は調整役と同じ"},
            "model":{"type":"string"}, "effort":{"type":"string"},
            "account":{"type":"string","description":"アカウント名。空文字で既定アカウント"},
            "folder":{"type":"string","description":"省略時はプロジェクトの最初のフォルダ"},
            "location":location,
            "permission_mode":{"enum":PERMISSION_MODES,"description":"省略時は調整役と同じ"},
            "worktree":{"type":"boolean","default":false}
        }), &["title", "prompt"][..]),
        "project_task_send" => (json!({"id":task,"prompt":{"type":"string","minLength":1}}), &["id", "prompt"][..]),
        "project_task_close" => (json!({"id":task}), &["id"][..]),
        "app_observe" => (json!({
            "id":{"type":"integer","minimum":1}, "pid":{"type":"integer","minimum":1}
        }), &["id", "pid"][..]),
        "app_act" => {
            let coord = json!({"type":"integer","minimum":0});
            let delta = json!({"type":"integer","minimum":-20,"maximum":20});
            let variant = |kind, fields: Value, required: &[&str]| {
                let mut properties = fields.as_object().cloned().unwrap();
                properties.insert("type".into(), json!({"const":kind}));
                let required = std::iter::once("type").chain(required.iter().copied()).collect::<Vec<_>>();
                json!({"type":"object", "properties":properties, "required":required, "additionalProperties":false})
            };
            (json!({
                "id":{"type":"integer","minimum":1}, "pid":{"type":"integer","minimum":1},
                "observe_after":{"type":"boolean","default":true},
                "action":{"type":"object","oneOf":[
                    variant("click", json!({"x":coord,"y":coord,"button":{"enum":["left","right","double"]}}), &["x","y","button"]),
                    variant("text", json!({"text":{"type":"string","minLength":1,"maxLength":4096,
                        "description":"Up to 4096 UTF-8 bytes. Control characters are rejected."}}), &["text"]),
                    variant("key", json!({"key":{"type":"string","description":"Enter, Tab, Escape, Backspace, Delete, Space, Left, Right, Up, Down, Home, End, PageUp, PageDown, or Ctrl + A, C, V, X, Z, Y, F, S. Cmd is also available on macOS."}}), &["key"]),
                    variant("scroll", json!({"x":coord,"y":coord,"dx":delta,"dy":delta}), &["x","y","dx","dy"])
                ]}
            }), &["id", "pid", "action"][..])
        }
        "browser_open" => (json!({"url":{"type":"string","format":"uri"}}), &["url"][..]),
        "browser_act" => (
            json!({
                "action":{"type":"string","enum":["click","fill","type","press","scroll","observe","snapshot","evaluate"]},
                "selector":{"type":"string","maxLength":1024,"description":"click、fill、evaluate で指定"},
                "text":{"type":"string","maxLength":16384,"description":"fill で指定"},
                "key":{"type":"string","enum":["Enter","Tab","Escape","Space","ArrowUp","ArrowDown"],"description":"press で指定"},
                "x":{"type":"integer","description":"scroll の横方向の移動量（ピクセル）"},
                "y":{"type":"integer","description":"scroll の縦方向の移動量（ピクセル）"},
                "property":{"type":"string","enum":["text","visible","enabled","checked","count"],"description":"evaluate で指定"}
            }),
            &["action"][..],
        ),
        "thread_list" => (
            json!({
                "workspace": {"type":"integer","minimum":1},
                "project": {"type":"string","description":"プロジェクトの名前か ID。all で全プロジェクトと所属のないスレッド。省略すると呼び出し元のプロジェクト"},
                "remote": {"type":"string","description":"workspace_list の computers にある ID"},
                "state": {"enum":["実行中","要対応","完了"]},
                "limit": limit,
                "include_archived":{"type":"boolean","default":false,"description":"true でアーカイブしたスレッドも含める"}
            }),
            &[][..],
        ),
        "thread_read" => (
            json!({
                "thread_id": thread, "offset":{"type":"integer","minimum":0}, "limit":limit
            }),
            &["thread_id"][..],
        ),
        "thread_launch" => (
            json!({
                "workspace":{"type":"integer","minimum":1},
                "folder":{"type":"string","description":"作業フォルダ。workspace と一緒に渡すと、そのワークスペースの場所でこのフォルダを使う"},
                "remote":{"type":"string","description":"workspace_list の computers にある ID"},
                "location":location,
                "provider":{"type":"string"},
                "model":{"type":"string","description":"同じ PC の Codex から Codex を起動するときは、省くと呼び出し元のモデルを使う"},
                "effort":{"type":"string","description":"モデルに対応する思考量。Codex でモデルを引き継ぐときは、省くと思考量も引き継ぐ"},
                "account":{"type":"string","description":"アカウント名。空文字で既定アカウント。省略時は親スレッド、なければ同じプロバイダーで前回使ったアカウント、なければ設定の既定"},
                "parent_thread_id":{"type":"string","description":"このスレッドと同じアカウントで起動する。account を指定したときはそちらを使う"},
                "permission_mode":{"enum":PERMISSION_MODES,"description":"省略時は呼び出し元のスレッドと同じ（hisyocode から起動したエージェントのとき）。呼び出し元がなければ、同じフォルダ・場所・プロバイダー・アカウントで前回動いたスレッドと同じ（「すべて許可」権限の接続のとき）。auto_review は Codex 専用"},
                "prompt":{"type":"string","minLength":1},
                "title":{"type":"string","minLength":1,"maxLength":200,"description":"一覧に表示するタイトル。省略時は依頼文から付く"},
                "from":from
            }),
            &["provider", "prompt"][..],
        ),
        "thread_send" => (
            json!({"thread_id":thread, "prompt":{"type":"string","minLength":1}, "from":from}),
            &["thread_id", "prompt"][..],
        ),
        "thread_wait" => (
            json!({
                "thread_id":thread, "after_seq":{"type":"integer","minimum":0},
                "timeout_ms":{"type":"integer","minimum":0,"maximum":30000}
            }),
            &["thread_id"][..],
        ),
        "work_split_draft" => (
            json!({"thread_id":thread, "request":{"type":"string","minLength":1},
                "instructions":{"type":"string"}, "steps":{"type":"array","items":{
                    "type":"object","required":["title","task","provider","order"],
                    "properties":{"title":{"type":"string"},"task":{"type":"string"},
                        "provider":{"type":"string"},"model":{"type":"string"},"remote":{"type":"string"},
                        "folder":{"type":"string"},"order":{"type":"integer","minimum":1}}
                }}}),
            &["thread_id", "request", "steps"][..],
        ),
        "work_split_list" => (json!({"thread_id":thread}), &["thread_id"][..]),
        "thread_stop" | "thread_archive" | "thread_unarchive" | "thread_pin" | "thread_unpin" => (json!({"thread_id":thread}), &["thread_id"][..]),
        "thread_rename" => (
            json!({"thread_id":thread, "title":{"type":"string","minLength":1,"maxLength":200}}),
            &["thread_id", "title"][..],
        ),
        "thread_set_speed" => (
            json!({"thread_id":thread, "speed":{"type":"string","enum":["normal","priority","ultrafast"]}}),
            &["thread_id", "speed"][..],
        ),
        "thread_set_permission" => (
            json!({"thread_id":thread, "permission_mode":{"type":"string","enum":PERMISSION_MODES,"description":"auto_review は Codex 専用"}}),
            &["thread_id", "permission_mode"][..],
        ),
        "approval_respond" => (
            json!({
                "thread_id":thread, "approval_id":{"type":"string"},
                "decision":{"enum":["accept","accept_for_session","decline","cancel"]},
                "answers":{"type":"object","additionalProperties":{"type":"array","items":{"type":"string"}}}
            }),
            &["thread_id", "approval_id"][..],
        ),
        "settings_list" => (
            json!({"category":{"type":"string","description":"設定カテゴリ ID。省略時は全カテゴリ"},
                "id":{"type":"string","description":"完全一致の設定項目 ID"},
                "workspace":{"type":"integer","minimum":1,"description":"workspace_list にあるこの PC のワークスペース ID"}}),
            &[][..],
        ),
        "settings_set" => (
            json!({"id":{"type":"string"}, "value":{"description":"settings_list の型と選択肢に合わせる"},
                "workspace":{"type":"integer","minimum":1,"description":"フォルダ設定の対象。省略時はユーザー設定"}}),
            &["id", "value"][..],
        ),
        "providers_list" => (
            json!({"remote":{"type":"string","description":"workspace_list の computers にある ID"}}),
            &[][..],
        ),
        _ => (json!({}), &[][..]),
    };
    json!({"type":"object","properties":properties,"required":required})
}
