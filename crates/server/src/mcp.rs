//! 外部アプリ向けの MCP ツール。アプリが所有するスレッドだけを扱う。

use std::path::{Path, PathBuf};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

use hisyocode_core::{
    agent::{
        location::Location, AgentEvent, ApprovalDecision, ApprovalKind, Availability,
        ProviderId, SessionStatus, StartParams, Supervisor, ThreadEvent, ThreadId, ThreadInfo, TurnOutcome,
    },
    agent_projects::{self, accounts, memory, tasks},
    app_control::{self, Action},
    event_replay::{self, History, ThreadMeta, live_meta},
    session::{PermissionMode, Session, Turn, TurnItem},
    threads::ThreadKey,
    usage_history::LimitCache,
    work_split::UuidString,
    workspaces::Workspaces,
};
use serde::{de::DeserializeOwned, Deserialize};
use serde_json::{json, Value};

use crate::mcp_auth::Scope;

pub const VERSION: &str = "2025-11-25";
const CURRENT: &str = "2026-07-28";
const VERSIONS: [&str; 4] = [CURRENT, VERSION, "2025-06-18", "2025-03-26"];
const NOT_FOUND: &str = "スレッドが見つかりません";
const NO_THREAD_ID: &str = "thread_id を指定してください";
const PROJECT_MEMORY_CALLER: &str = "プロジェクトに入っているスレッドから使ってください";
const PROJECT_COORDINATOR_CALLER: &str = "このスレッドは調整役ではありません。スレッドの状況は hisyocode_thread_list で見られます";
/// 会話とイベントを返すときの合計の目安。超えた分は次のページで返す。
const PAGE_BYTES: usize = 200_000;
/// 省くときに残すコマンド出力の、先頭と末尾それぞれのバイト数。
const OUTPUT_EDGE: usize = 1_000;
pub type RemoteCall = Arc<dyn Fn(&str, Scope, &str, Value) -> Result<Value, String> + Send + Sync>;
pub fn supports_version(version: &str) -> bool {
    VERSIONS.contains(&version)
}

#[derive(Clone, Copy)]
struct Tool {
    name: &'static str,
    description: &'static str,
    scope: Scope,
}

const TOOLS: &[Tool] = &[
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
        description: "所有スレッドを新しい順に一覧する。プロジェクトのスレッドから呼ぶと、同じプロジェクトのスレッドだけを返す。ほかも要るときは project に all かプロジェクト名を指定する。workspace を指定したときはそのワークスペースの全スレッドが対象。各行の project と project_name は所属するプロジェクト（所属なしは null）。アーカイブしたスレッドは include_archived を true にしたときだけ含める。各行に pinned、archived、model、effort、account（null は既定のアカウント）、account_name（表示名）を返す。effort が null なら指定なし。",
        scope: Scope::Read,
    },
    Tool {
        name: "thread_read",
        description: "スレッドの状態、要対応の承認・質問、会話を読む。offset がなければ直近のターンを返す。長いコマンド出力は途中を省き、量が多いと limit より少ないターンで区切る。前は offset より小さい offset、続きは next_offset で読む。pinned、archived、model、effort、account（null は既定のアカウント）、account_name（表示名）も返す。",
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

fn coordinator_tool(name: &str) -> bool {
    name == "project_status" || name.starts_with("project_task_")
}

/// 調整役の道具を一覧に出すか。起動直後でまだ引けないスレッドには出しておく。
fn may_coordinate(supervisor: Option<&Supervisor>, caller: Option<&str>) -> bool {
    let (Some(supervisor), Some(caller)) = (supervisor, caller) else { return false };
    let Ok(Some((thread, _))) = lookup_caller(supervisor, Some(caller)) else { return true };
    supervisor.start_meta_current(&thread).ok().flatten()
        .is_none_or(|(_, params, _)| params.project.is_some_and(|project| project.coordinator))
}

fn app_tool(name: &str) -> bool {
    matches!(name, "app_windows" | "app_observe" | "app_act")
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AppWindow {
    id: u64,
    pid: u32,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AppAct {
    id: u64,
    pid: u32,
    action: Action,
    #[serde(default = "observe_by_default")]
    observe_after: bool,
}

fn observe_by_default() -> bool { true }

fn call_app(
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

fn schema(name: &str) -> Value {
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
                "provider":{"type":"string"}, "model":{"type":"string"}, "effort":{"type":"string"},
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

#[cfg(test)]
mod schema_tests {
    use super::*;

    #[test]
    fn tool_schemas_are_flat_objects_at_the_top_level() {
        for tool in TOOLS {
            let input = schema(tool.name);
            assert_eq!(input["type"], "object", "{}", tool.name);
            assert!(input["properties"].is_object(), "{}", tool.name);
            for keyword in ["oneOf", "anyOf", "allOf"] {
                assert!(input.get(keyword).is_none(), "{} uses {keyword}", tool.name);
            }
        }
        assert_eq!(schema("browser_act")["required"], json!(["action"]));
    }
}

fn rpc_error(id: Value, code: i64, message: &str) -> Value {
    json!({"jsonrpc":"2.0","id":id,"error":{"code":code,"message":message}})
}

pub(crate) fn rpc(
    supervisor: Option<&Supervisor>,
    home: &Path,
    scope: Scope,
    body: &[u8],
    remotes: Option<&RemoteCall>,
    settings: crate::mcp_settings::Context<'_>,
    headers: Option<(Option<&str>, Option<&str>, Option<&str>)>,
    active: impl Fn() -> bool,
    caller: Option<&str>,
) -> Option<(u16, Value)> {
    let request = match serde_json::from_slice::<Value>(body) {
        Ok(request) => request,
        Err(_) => return Some((400, rpc_error(Value::Null, -32700, "Parse error"))),
    };
    let id = request.get("id").cloned().unwrap_or(Value::Null);
    let valid_id = request.get("id").is_none() || id.is_string() || id.is_i64() || id.is_u64();
    let Some(method) = request.get("method").and_then(Value::as_str).filter(|_| {
        request["jsonrpc"] == "2.0"
            && valid_id
            && request.get("params").is_none_or(Value::is_object)
    }) else {
        return Some((400, rpc_error(Value::Null, -32600, "Invalid Request")));
    };
    let params = &request["params"];
    let meta = &params["_meta"];
    let envelope = meta["io.modelcontextprotocol/protocolVersion"].as_str();
    let header_version = headers.and_then(|headers| headers.0);
    if let Some(requested) = header_version
        .or(envelope)
        .filter(|value| !supports_version(value))
    {
        let mut error = rpc_error(id, -32022, "Unsupported protocol version");
        error["error"]["data"] = json!({"supported":VERSIONS,"requested":requested});
        return Some((400, error));
    }
    let modern =
        method == "server/discover" || envelope == Some(CURRENT) || header_version == Some(CURRENT);
    if modern {
        if let Some((version, header_method, header_name)) = headers {
            let name = match method {
                "tools/call" | "prompts/get" => params["name"].as_str(),
                "resources/read" => params["uri"].as_str(),
                _ => None,
            };
            if version != Some(CURRENT)
                || envelope != version
                || header_method != Some(method)
                || header_name != name
            {
                return Some((
                    400,
                    rpc_error(id, -32020, "MCP HTTP headers do not match the request"),
                ));
            }
        }
        if !meta["io.modelcontextprotocol/clientCapabilities"].is_object() {
            return Some((400, rpc_error(id, -32602, "Missing client capabilities")));
        }
    }
    if request.get("id").is_none() {
        return None;
    }
    let server_info = json!({"name":"hisyocode","version":env!("CARGO_PKG_VERSION")});
    let mut result = match method {
        "server/discover" => json!({
            "supportedVersions":VERSIONS, "capabilities":{"tools":{"listChanged":false}},
            "ttlMs":0,"cacheScope":"private"
        }),
        "initialize" if !modern => json!({
            "protocolVersion": params["protocolVersion"].as_str().filter(|v| *v != CURRENT && supports_version(v)).unwrap_or(VERSION),
            "serverInfo": server_info,
            "capabilities": {"tools":{"listChanged":false}}
        }),
        "ping" if !modern => json!({}),
        "tools/list" => {
            let coordinator = may_coordinate(supervisor, caller);
            json!({"tools":TOOLS.iter().filter(|tool| scope >= tool.scope && (!app_tool(tool.name) || app_control::desktop(home).is_some())
                && (coordinator || !coordinator_tool(tool.name))).map(|tool| json!({
            "name":format!("hisyocode_{}",tool.name), "description":tool.description, "inputSchema":schema(tool.name),
            "annotations":{"readOnlyHint":tool.scope == Scope::Read}
        })).collect::<Vec<_>>()})
        }
        "tools/call" => {
            let tool = params["name"]
                .as_str()
                .and_then(|name| name.strip_prefix("hisyocode_"))
                .and_then(|name| TOOLS.iter().find(|tool| tool.name == name));
            let Some(tool) = tool else {
                return Some((200, rpc_error(id, -32602, "Unknown tool")));
            };
            if modern && scope < tool.scope {
                let lang = hisyocode_core::ui_prefs::load(home).language;
                let message = if app_tool(tool.name) { hisyocode_core::i18n::ui_label(lang, "権限がありません") } else { "権限がありません" };
                let mut error = rpc_error(id, -32000, message);
                error["error"]["data"] = json!({"requiredScope":tool.scope.as_str()});
                return Some((403, error));
            }
            let args = params
                .get("arguments")
                .cloned()
                .unwrap_or_else(|| json!({}));
            let started = Instant::now();
            let mut screenshot = None;
            let output = if scope < tool.scope || !active() {
                Err("権限がありません".into())
            } else if !args.is_object() {
                Err("引数はオブジェクトで渡してください".into())
            } else if app_tool(tool.name) {
                call_app(home, tool.name, args, &active).map(|(value, png)| {
                    screenshot = png;
                    value
                })
            } else if matches!(tool.name, "settings_list" | "settings_set") {
                crate::mcp_settings::call(home, tool.name, scope, args, active, settings)
            } else if tool.name.starts_with("browser_") {
                browser_call(home, tool.name, args, &active)
            } else if let Some(supervisor) = supervisor {
                call_external(supervisor, home, scope, tool.name, args, remotes, active, caller, settings.sidebar)
            } else if tool.name.starts_with("project_memory_") {
                Err(PROJECT_MEMORY_CALLER.into())
            } else if tool.name.starts_with("project_") {
                Err(PROJECT_COORDINATOR_CALLER.into())
            } else {
                Err("スレッドに接続できません".into())
            };
            hisyocode_core::dlog::kv(
                "mcp.tool",
                &[
                    ("tool", tool.name),
                    ("scope", scope.as_str()),
                    ("ok", if output.is_ok() { "true" } else { "false" }),
                    ("elapsed_ms", &started.elapsed().as_millis().to_string()),
                ],
            );
            match output {
                Ok(value) => {
                    let mut content = vec![json!({"type":"text","text":value.to_string()})];
                    if let Some(png) = screenshot {
                        use base64::Engine as _;
                        content.push(json!({"type":"image","mimeType":"image/png","data":base64::engine::general_purpose::STANDARD.encode(png)}));
                    }
                    let mut result = json!({"content":content,"isError":false});
                    // 会話の本文は大きいので、同じ内容を2回載せない。
                    if !matches!(tool.name, "thread_read" | "thread_wait") {
                        result["structuredContent"] = value;
                    }
                    result
                }
                Err(error) => {
                    let error = if app_tool(tool.name) {
                        let lang = hisyocode_core::ui_prefs::load(home).language;
                        hisyocode_core::i18n::format_error(lang, &error)
                    } else {
                        error
                    };
                    json!({"content":[{"type":"text","text":error}],"isError":true})
                },
            }
        }
        _ => {
            return Some((
                if modern { 404 } else { 200 },
                rpc_error(id, -32601, "Method not found"),
            ))
        }
    };
    if modern {
        result["resultType"] = json!("complete");
        if method == "tools/list" {
            result["ttlMs"] = json!(0);
            result["cacheScope"] = json!("private");
        }
        result["_meta"] = json!({"io.modelcontextprotocol/serverInfo":server_info});
    }
    Some((200, json!({"jsonrpc":"2.0","id":id,"result":result})))
}

fn browser_call(
    home: &Path, name: &str, args: Value, active: impl Fn() -> bool,
) -> Result<Value, String> {
    use hisyocode_core::browser_automation::{self as browser, Action};
    let desktop = browser::Browser::desktop(home).ok_or(browser::UNAVAILABLE)?;
    match name {
        "browser_state" => return Ok(json!(desktop.state())),
        "browser_logs" => return Ok(json!({"operations":desktop.history()})),
        _ => {}
    }
    let action = if name == "browser_open" {
        let url = args["url"].as_str().ok_or(browser::BAD_URL)?;
        Action::Navigate { url: browser::web_url(url)?.into() }
    } else {
        let action: Action = parse(args)?;
        match &action {
            Action::Navigate { .. } => return Err(browser::FAILED.into()),
            Action::Click { selector } | Action::Evaluate { selector, .. }
                if selector.len() > 1024 => return Err(browser::FAILED.into()),
            Action::Fill { selector, text }
                if selector.len() > 1024 || text.len() > 16384 => return Err(browser::FAILED.into()),
            _ => {}
        }
        action
    };
    desktop.submit(action, active).map(|report| json!(report)).map_err(str::to_owned)
}

#[derive(Deserialize)]
struct List {
    workspace: Option<u64>,
    project: Option<String>,
    state: Option<State>,
    limit: Option<usize>,
    workspace_folder: Option<String>,
    workspace_location: Option<Location>,
    #[serde(default)]
    include_archived: bool,
}

#[derive(Clone, Copy, PartialEq, Eq, serde::Serialize, Deserialize)]
enum State {
    #[serde(rename = "実行中")]
    Running,
    #[serde(rename = "要対応")]
    Action,
    #[serde(rename = "完了")]
    Done,
}

impl State {
    fn from_status(status: SessionStatus) -> Self {
        match status {
            SessionStatus::Running => Self::Running,
            SessionStatus::WaitingApproval => Self::Action,
            SessionStatus::Idle | SessionStatus::Exited { .. } => Self::Done,
        }
    }
}

#[derive(Deserialize)]
struct Launch {
    workspace: Option<u64>,
    folder: Option<PathBuf>,
    location: Option<Location>,
    provider: String,
    #[serde(default)]
    account: Option<String>,
    #[serde(default)]
    parent_thread_id: Option<String>,
    model: Option<String>,
    effort: Option<String>,
    permission_mode: Option<LaunchPermission>,
    prompt: String,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    from: Option<String>,
    #[serde(default)]
    additional_folders: Vec<String>,
}

#[derive(Clone, Copy, serde::Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum LaunchPermission {
    Supervised,
    AutoEdits,
    AutoReview,
    Auto,
    FullAccess,
}

impl From<LaunchPermission> for PermissionMode {
    fn from(permission: LaunchPermission) -> Self {
        match permission {
            LaunchPermission::Supervised => Self::Supervised,
            LaunchPermission::AutoEdits => Self::AutoEdits,
            LaunchPermission::AutoReview => Self::AutoReview,
            LaunchPermission::Auto => Self::Auto,
            LaunchPermission::FullAccess => Self::FullAccess,
        }
    }
}

#[derive(Deserialize)]
struct SetThreadPermission {
    thread_id: String,
    permission_mode: LaunchPermission,
}

#[derive(Deserialize)]
struct Read {
    thread_id: String,
    offset: Option<usize>,
    limit: Option<usize>,
}
#[derive(Deserialize)]
struct WorkSplitDraft {
    thread_id: String,
    request: String,
    #[serde(flatten)]
    proposal: hisyocode_core::work_split::Proposal,
}

#[derive(Deserialize)]
struct SendPrompt {
    thread_id: String,
    prompt: String,
    #[serde(default)]
    from: Option<String>,
}

/// 送り主の名前があれば、受け手に分かるよう本文の先頭に付ける。
fn with_sender(prompt: String, from: Option<&str>) -> String {
    match from.map(str::trim).filter(|name| !name.is_empty()) {
        Some(name) => format!("[{name} からの依頼]\n{prompt}"),
        None => prompt,
    }
}
#[derive(Deserialize)]
struct Wait {
    thread_id: String,
    after_seq: Option<u64>,
    timeout_ms: Option<u64>,
}
#[derive(Deserialize)]
struct Thread {
    thread_id: String,
}
#[derive(Deserialize)]
struct Respond {
    thread_id: String,
    approval_id: String,
    decision: Option<ApprovalDecision>,
    answers: Option<std::collections::BTreeMap<String, Vec<String>>>,
}

fn parse<T: DeserializeOwned>(args: Value) -> Result<T, String> {
    serde_json::from_value(args).map_err(|error| format!("引数を確認してください: {error}"))
}

#[derive(Deserialize)]
struct LinkedCall {
    scope: Scope,
    tool: String,
    arguments: Value,
}

pub(crate) fn call_linked(
    supervisor: &Supervisor,
    home: &Path,
    request: Value,
    active: impl Fn() -> bool,
    sidebar: Option<&crate::phone_sidebar::PhoneSidebar>,
) -> Result<Value, String> {
    let request: LinkedCall = parse(request)?;
    let tool = TOOLS
        .iter()
        .find(|tool| tool.name == request.tool)
        .ok_or("ツールが見つかりません")?;
    if request.scope < tool.scope || !active() {
        return Err("権限がありません".into());
    }
    if tool.name.starts_with("browser_") {
        return Err("ブラウザを操作する PC の MCP に接続してください".into());
    }
    if matches!(tool.name, "settings_list" | "settings_set") {
        return Err("設定は対象 PC の MCP に直接接続して操作します".into());
    }
    if tool.name == "thread_archive" {
        let id = request.arguments.get("thread_id").and_then(Value::as_str).ok_or(NO_THREAD_ID)?;
        return archive_on_desktop(supervisor, home, id, None, sidebar);
    }
    if tool.name == "thread_read" {
        return read(supervisor, home, parse(request.arguments)?, sidebar);
    }
    call(supervisor, home, request.scope, tool.name, request.arguments, active, None)
}

/// 画面や記録で見える `codex/h-…` の形も受ける。
fn owned_thread_id(id: &str) -> &str {
    id.split_once('/').map(|(_, id)| id).filter(|id| id.starts_with("h-")).unwrap_or(id)
}

fn call_external(
    supervisor: &Supervisor,
    home: &Path,
    scope: Scope,
    name: &str,
    mut args: Value,
    remotes: Option<&RemoteCall>,
    active: impl Fn() -> bool,
    caller: Option<&str>,
    sidebar: Option<&crate::phone_sidebar::PhoneSidebar>,
) -> Result<Value, String> {
    if name.starts_with("project_") {
        return call(supervisor, home, scope, name, args, active, caller);
    }
    let explicit_remote = args["remote"].as_str().map(str::to_owned);
    let remote_thread = args["thread_id"]
        .as_str()
        .and_then(|id| id.strip_prefix('@'))
        .and_then(|id| id.rsplit_once(':'))
        .map(|(remote, id)| (remote.to_owned(), owned_thread_id(id).to_owned()));
    if remote_thread.is_none() {
        for key in ["thread_id", "parent_thread_id"] {
            if let Some(id) = args[key].as_str().map(|id| owned_thread_id(id).to_owned()) {
                args[key] = json!(id);
            }
        }
    }
    let explicit_workspace = args["workspace"]
        .as_u64()
        .filter(|_| matches!(name, "thread_launch" | "thread_list"));
    let remote_workspace = if let Some(id) = explicit_workspace {
        Workspaces::load(home)?
            .get(id)
            .filter(|w| w.remote.is_some())
            .cloned()
    } else {
        None
    };
    if let Some(object) = args.as_object_mut() {
        for key in [
            "additional_folders",
            "workspace_folder",
            "workspace_location",
        ] {
            object.remove(key);
        }
    }
    let remote = remote_thread
        .as_ref()
        .map(|(remote, _)| remote.as_str())
        .or_else(|| remote_workspace.as_ref().and_then(|w| w.remote.as_deref()))
        .or(explicit_remote.as_deref());
    if let Some(remote_id) = remote {
        let forward = remotes.ok_or("つないだ PC が見つかりません")?;
        if let Some((_, id)) = &remote_thread {
            args["thread_id"] = json!(id);
        }
        if let Some(ws) = &remote_workspace {
            let object = args.as_object_mut().ok_or("引数はオブジェクトで渡してください")?;
            object.remove("workspace");
            match name {
                "thread_launch" => {
                    if object.get("folder").is_none_or(Value::is_null) {
                        object.insert("folder".into(), json!(ws.folder));
                    }
                    if object.get("location").is_none_or(Value::is_null) {
                        object.insert("location".into(), json!(ws.location));
                    }
                    object.insert("additional_folders".into(), json!(ws.additional_folders));
                }
                "thread_list" => {
                    object.insert("workspace_folder".into(), json!(ws.folder));
                    object.insert("workspace_location".into(), json!(ws.location));
                }
                _ => {}
            }
        } else if explicit_workspace.is_some() {
            return Err("ワークスペースの場所を確認".into());
        }
        // 転送先には呼び出し元が届かない。呼び出し元のスレッドがある起動は、前回値を引き継がずこれまでどおり「毎回確認」にする。
        if name == "thread_launch" && args.get("permission_mode").is_none_or(Value::is_null)
            && lookup_caller(supervisor, caller)?.is_some()
        {
            args["permission_mode"] = json!("supervised");
        }
        let local_parent = (name == "work_split_list").then(|| {
            args["thread_id"].as_str().map(|id| ThreadKey(format!("@{remote_id}:{id}")))
        }).flatten();
        let mut result = forward(remote_id, scope, name, args)?;
        if let Some((parent, plans)) = local_parent.as_ref().zip(result.get_mut("plans").and_then(Value::as_array_mut)) {
            plans.extend(work_split_values(home, parent)?);
        }
        let add_origin = |row: &mut Value| {
            if let Some(id) = row["thread_id"].as_str() {
                row["thread_id"] = json!(format!("@{remote_id}:{id}"));
                row["remote"] = json!(remote_id);
            }
        };
        if let Some(rows) = result.get_mut("threads").and_then(Value::as_array_mut) {
            for row in rows {
                add_origin(row);
                if let Some(ws) = &remote_workspace {
                    row["workspace"] = json!(ws.id);
                }
            }
        } else {
            add_origin(&mut result);
        }
        return Ok(result);
    }
    let mut result = if name == "thread_archive" {
        archive_on_desktop(supervisor, home,
            args.get("thread_id").and_then(Value::as_str).ok_or(NO_THREAD_ID)?, caller, sidebar)?
    } else if name == "thread_read" {
        read(supervisor, home, parse(args)?, sidebar)?
    } else {
        call(supervisor, home, scope, name, args, active, caller)?
    };
    if name == "workspace_list" {
        let computers = if remotes.is_some() {
            hisyocode_core::links::remotes()?
                .into_iter()
                .map(|remote| json!({"id":remote.id,"name":remote.name}))
                .collect()
        } else {
            Vec::<Value>::new()
        };
        result["computers"] = json!(computers);
    }
    Ok(result)
}

fn call(
    supervisor: &Supervisor,
    home: &Path,
    scope: Scope,
    name: &str,
    args: Value,
    active: impl Fn() -> bool,
    caller: Option<&str>,
) -> Result<Value, String> {
    match name {
        "project_memory_read" | "project_memory_save" | "project_memory_delete" => {
            call_project_memory(supervisor, home, name, args, caller)
        }
        "project_status" | "project_task_start" | "project_task_send" | "project_task_close" => {
            call_project_task(supervisor, home, scope, name, args, caller)
        }
        "workspace_list" => Ok(json!({"workspaces": Workspaces::load(home)?.workspaces})),
        "thread_list" => list(supervisor, home, parse(args)?, caller),
        "thread_read" => read(supervisor, home, parse(args)?, None),
        "work_split_draft" => {
            let draft: WorkSplitDraft = parse(args)?;
            let parent = work_split_parent(supervisor, home, draft.thread_id.clone())?;
            let plan = hisyocode_core::work_split::Plan::new(parent, draft.request, draft.proposal);
            plan.validate()?;
            hisyocode_core::work_split::save(home, &plan)?;
            Ok(json!({"plan_id":plan.id,"parent":draft.thread_id}))
        }
        "work_split_list" => {
            let args: Read = parse(args)?;
            let parent = work_split_parent(supervisor, home, args.thread_id)?;
            Ok(json!({"plans":work_split_values(home, &parent)?}))
        }
        "thread_launch" => launch(supervisor, home, scope, parse(args)?, caller),
        "thread_set_permission" => {
            let caller_mode = caller_permission(supervisor, home, lookup_caller(supervisor, caller)?)?;
            set_thread_permission(supervisor, home, scope, parse(args)?, caller_mode.as_ref())
        }
        "thread_send" => {
            let caller_mode = caller_permission(supervisor, home, lookup_caller(supervisor, caller)?)?;
            let SendPrompt { thread_id, prompt, from } = parse(args)?;
            let thread_id = ThreadId(thread_id);
            let after = send_to_thread(supervisor, home, scope, &thread_id, &prompt, from.as_deref(), caller_mode.as_ref())?;
            Ok(json!({"thread_id":thread_id,"after_seq":after}))
        }
        "thread_wait" => wait(supervisor, home, parse(args)?, active),
        "thread_stop" => {
            let Thread { thread_id } = parse(args)?;
            supervisor
                .stop(&ThreadId(thread_id))
                .map_err(|e| e.to_string())?;
            Ok(json!({"ok":true}))
        }
        "thread_unarchive" => {
            let Thread { thread_id } = parse(args)?;
            let key = work_split_parent(supervisor, home, thread_id)?;
            let now = hisyocode_core::storage::now_ms();
            hisyocode_core::threads::MetaStore::edit_saved(home, |store| {
                if !hisyocode_core::threads::is_archived(store.threads.get(&key)) {
                    return (Err("アーカイブされていません".to_owned()), false);
                }
                let undo = store.unarchive(key.clone(), now);
                let changed = store.threads.get(&key) != undo.previous.as_ref();
                (Ok(()), changed)
            }).map_err(str::to_owned)??;
            Ok(json!({"ok":true}))
        }
        "thread_pin" | "thread_unpin" => {
            let Thread { thread_id } = parse(args)?;
            let key = work_split_parent(supervisor, home, thread_id)?;
            let change = if name == "thread_pin" { hisyocode_core::threads::ThreadPin::Pin } else { hisyocode_core::threads::ThreadPin::Unpin };
            let now = hisyocode_core::storage::now_ms();
            hisyocode_core::threads::MetaStore::edit_saved(home, |store| {
                let before = store.threads.get(&key).cloned();
                store.change_pin(key.clone(), change, now);
                ((), store.threads.get(&key) != before.as_ref())
            }).map_err(str::to_owned)?;
            Ok(json!({"ok":true}))
        }
        "thread_rename" => {
            let thread_id = args.get("thread_id").and_then(Value::as_str).ok_or(NO_THREAD_ID)?.to_owned();
            let title = args.get("title").and_then(Value::as_str).ok_or("title を指定してください")?.trim();
            if title.is_empty() {
                return Err("タイトルを入力してください".into());
            }
            let key = work_split_parent(supervisor, home, thread_id.clone())?;
            let now = hisyocode_core::storage::now_ms();
            let saved_title = hisyocode_core::threads::MetaStore::edit_saved(home, |store| {
                let undo = store.set_title(key.clone(), title, now);
                let changed = store.threads.get(&key) != undo.previous.as_ref();
                (store.threads.get(&key).and_then(|meta| meta.title.clone()), changed)
            }).map_err(str::to_owned)?;
            Ok(json!({"thread_id":thread_id,"title":saved_title}))
        }
        "approval_respond" => {
            let Respond {
                thread_id,
                approval_id,
                decision,
                answers,
            } = parse(args)?;
            let thread_id = ThreadId(thread_id);
            match (decision, answers) {
                (Some(decision), None) => supervisor.approve(&thread_id, &approval_id, decision),
                (None, Some(answers)) => {
                    supervisor.answer_input(&thread_id, &approval_id, &answers)
                }
                _ => return Err("decision か answers を指定".into()),
            }
            .map_err(|e| e.to_string())?;
            Ok(json!({"ok":true}))
        }
        "providers_list" => {
            use hisyocode_core::{
                agent::location::{list_location_choices, HostOs},
                model_catalog,
            };
            #[cfg(not(test))]
            model_catalog::request_refresh(false);
            let catalog = model_catalog::snapshot(None).unwrap_or_default();
            let providers = supervisor.providers().into_iter().map(|provider| {
                let id = provider.id.0.clone();
                json!({
                    "id":provider.id,
                    "capabilities":provider.capabilities,
                    "availability":provider.availability,
                    "accounts":hisyocode_core::account_profiles::names(home, &id).unwrap_or_default(),
                    "default_account":hisyocode_core::account_profiles::launch_choice(
                        home, &id, &hisyocode_core::agent::location::Location::Native,
                    ),
                })
            }).collect::<Vec<_>>();
            Ok(json!({"providers":providers,
                "locations":list_location_choices(HostOs::current()), "models":catalog.entries,
                "refreshing":catalog.refreshing}))
        }
        _ => Err("ツールが見つかりません".into()),
    }
}

fn work_split_values(home: &Path, parent: &ThreadKey) -> Result<Vec<Value>, String> {
    let lang = hisyocode_core::ui_prefs::load(home).language;
    Ok(hisyocode_core::work_split::load_new(home, |_| false)?
        .into_iter().filter(|plan| &plan.parent == parent)
        .map(|plan| json!({"summary":plan.settled().then(|| plan.summary(lang)), "plan":plan}))
        .collect())
}

fn work_split_parent(supervisor: &Supervisor, home: &Path, id: String) -> Result<ThreadKey, String> {
    let id = ThreadId(id);
    let info = live_thread(supervisor, &id);
    let session = thread_header(supervisor, home, &id, info.as_ref()).ok_or(NOT_FOUND)?;
    visible_thread_permission(home, &session, Some(&id))?;
    Ok(ThreadKey::with_id(&session, &id.0))
}

fn archive_on_desktop(
    supervisor: &Supervisor,
    home: &Path,
    id: &str,
    caller: Option<&str>,
    sidebar: Option<&crate::phone_sidebar::PhoneSidebar>,
) -> Result<Value, String> {
    let key = work_split_parent(supervisor, home, id.to_owned())?;
    let own_thread = lookup_caller(supervisor, caller)?
        .is_some_and(|(thread, _)| thread.0 == id);
    sidebar.ok_or("デスクトップでアーカイブしてください")?.edit_mcp_archive(key, own_thread)?;
    Ok(json!({"ok":true}))
}

/// 会話を読まずに、保存先のキー・場所・モデルだけを組む。送信や名前の変更をログの長さで待たせない。
fn thread_header(
    supervisor: &Supervisor, home: &Path, id: &ThreadId, info: Option<&ThreadInfo>,
) -> Option<Session> {
    let meta = info.and_then(|info| live_meta(supervisor, info)).or_else(|| event_replay::load_meta(home, &id.0))?;
    let mut session = event_replay::session_from_events(&id.0, Some(&meta), &[]);
    if meta.native_session_id.is_none() {
        if let Some(native) = event_replay::native_session_id(home, &id.0) {
            session.id = hisyocode_core::session::SessionId(native);
        }
    }
    Some(session)
}

/// 必要な範囲だけを読む会話の履歴。
struct ThreadPages<'a> {
    supervisor: &'a Supervisor,
    home: &'a Path,
    id: &'a ThreadId,
    /// デスクトップが持つ索引。
    shared: Option<crate::phone_sidebar::ReadHistory>,
    own: Option<History>,
    /// ログがまだない起動直後のスレッド。
    unsaved: Option<Session>,
}

impl<'a> ThreadPages<'a> {
    fn open(
        supervisor: &'a Supervisor, home: &'a Path, id: &'a ThreadId, info: Option<&ThreadInfo>,
        sidebar: Option<&crate::phone_sidebar::PhoneSidebar>,
    ) -> Result<Self, String> {
        let unsaved = if hisyocode_core::events::log_path(home, &id.0)?.is_file() {
            None
        } else {
            let meta = info.and_then(|info| live_meta(supervisor, info)).ok_or(NOT_FOUND)?;
            let events = supervisor.events_since(id, 0).map_err(|error| error.to_string())?.events;
            Some(event_replay::session_from_events(&id.0, Some(&meta), &events))
        };
        let shared = sidebar.and_then(|sidebar| sidebar.snapshot()).and_then(|snapshot| snapshot.history.clone());
        Ok(Self { supervisor, home, id, shared, own: None, unsaved })
    }

    /// `before` 番目より前の `limit` 件と、全体のターン数。
    fn read(&mut self, before: Option<usize>, limit: usize) -> Result<(Session, usize), String> {
        if let Some(session) = &self.unsaved {
            let total = session.turns.len();
            let end = before.unwrap_or(total).min(total);
            let mut page = session.clone();
            page.turns = page.turns.drain(end.saturating_sub(limit)..end).collect();
            return Ok((page, total));
        }
        let before = before.map(|before| before as u64);
        if let Some(page) = self.shared.as_ref().and_then(|read| read(&self.id.0, before, limit)) {
            return Ok(page);
        }
        if self.own.is_none() {
            let mut history = History::new(self.home, &self.id.0);
            history.refresh()?;
            self.own = Some(history);
        }
        let history = self.own.as_ref().unwrap();
        let unread = event_replay::unread_events(Some(self.supervisor), &self.id.0, history.seq());
        let (mut session, total, process_started_seq) = history.snapshot_page_with(&unread, before, limit)?;
        event_replay::finish_live(Some(self.supervisor), &self.id.0, &mut session, process_started_seq);
        Ok((session, total))
    }
}

fn display_status(info: &ThreadInfo) -> SessionStatus {
    if info.pending_approvals_count > 0 {
        SessionStatus::WaitingApproval
    } else {
        info.status
    }
}

fn call_project_memory(
    supervisor: &Supervisor,
    home: &Path,
    name: &str,
    args: Value,
    caller: Option<&str>,
) -> Result<Value, String> {
    let (thread, _) = lookup_caller(supervisor, caller)?
        .ok_or(PROJECT_MEMORY_CALLER)?;
    let (provider, _, _) = supervisor.start_meta_current(&thread).map_err(|error| error.to_string())?.ok_or(PROJECT_MEMORY_CALLER)?;
    let source = ThreadKey::for_runtime(provider.as_str(), &thread.0);
    let project = agent_projects::project_of(home, &source)?.ok_or(PROJECT_MEMORY_CALLER)?;
    agent_projects::load(home, &project)?.ok_or(PROJECT_MEMORY_CALLER)?;

    let result = match name {
        "project_memory_read" => {
            #[derive(Deserialize)]
            struct ReadMemory {
                ids: Option<Vec<UuidString>>,
            }
            let ReadMemory { ids } = parse(args)?;
            let memory = memory::load(home, &project)?;
            let row = |note: &memory::Note| {
                let mut row = json!({
                    "id": note.id,
                    "title": note.title,
                    "thread_id": note.source.as_ref().and_then(|key| key.0.split_once('/').map(|(_, id)| id)),
                    "updated_at": note.updated_at,
                });
                if ids.is_some() {
                    row["body"] = json!(note.body);
                }
                row
            };
            let notes = if let Some(ids) = &ids {
                ids.iter()
                    .map(|id| {
                        memory.notes.iter().find(|note| &note.id == id)
                            .map(&row).ok_or("記憶が見つかりません")
                    })
                    .collect::<Result<Vec<_>, _>>()?
            } else {
                memory.notes.iter().map(row).collect()
            };
            hisyocode_core::dlog::kv("mcp.project_memory_read", &[
                ("project", &project.to_string()), ("thread", &thread.0), ("count", &notes.len().to_string()),
            ]);
            json!({"notes": notes})
        }
        "project_memory_save" => {
            #[derive(Deserialize)]
            struct SaveMemory {
                id: Option<UuidString>,
                title: String,
                body: String,
            }
            let SaveMemory { id, title, body } = parse(args)?;
            let id = memory::save(home, &project, id, title, body, Some(source))?;
            hisyocode_core::dlog::kv("mcp.project_memory_save", &[
                ("project", &project.to_string()), ("thread", &thread.0), ("note", &id.to_string()),
            ]);
            json!({"id": id})
        }
        "project_memory_delete" => {
            #[derive(Deserialize)]
            struct DeleteMemory {
                id: UuidString,
            }
            let DeleteMemory { id } = parse(args)?;
            memory::delete(home, &project, &id)?;
            hisyocode_core::dlog::kv("mcp.project_memory_delete", &[
                ("project", &project.to_string()), ("thread", &thread.0), ("note", &id.to_string()),
            ]);
            json!({"id": id})
        }
        _ => unreachable!(),
    };
    Ok(result)
}

fn call_project_task(
    supervisor: &Supervisor,
    home: &Path,
    scope: Scope,
    name: &str,
    args: Value,
    caller: Option<&str>,
) -> Result<Value, String> {
    let (coordinator, _) = lookup_caller(supervisor, caller)?
        .ok_or(PROJECT_COORDINATOR_CALLER)?;
    let (provider, params, _) = supervisor
        .start_meta_current(&coordinator).map_err(|error| error.to_string())?
        .ok_or(PROJECT_COORDINATOR_CALLER)?;
    let key = ThreadKey::for_runtime(provider.as_str(), coordinator.as_str());
    let members = agent_projects::members(home)?;
    let project_id = members.get(&key)
        .filter(|member| member.coordinator)
        .and_then(|member| member.project.as_ref())
        .ok_or(PROJECT_COORDINATOR_CALLER)?;
    let project = agent_projects::load(home, project_id)?.ok_or(PROJECT_COORDINATOR_CALLER)?;

    let task = match name {
        "project_status" => {
            let providers = supervisor.providers().into_iter()
                .filter(|provider| matches!(provider.availability, Availability::Ready { .. }))
                .map(|provider| provider.id)
                .collect::<Vec<_>>();
            let location = project.local_folders().next().map_or(&params.location, |folder| &folder.location);
            let limits = LimitCache::load(home);
            let now = hisyocode_core::storage::now_ms();
            let limited = providers.iter().filter_map(|target| {
                let default;
                let allowed = match project.accounts.get(target.as_str()).filter(|names| !names.is_empty()) {
                    Some(names) => names.as_slice(),
                    None => {
                        let account = if target == &provider {
                            params.account_profile.clone()
                        } else {
                            hisyocode_core::account_profiles::launch_choice(home, target.as_str(), location)
                        };
                        default = [account.unwrap_or_default()];
                        &default
                    }
                };
                accounts::choose(allowed, &limits.local, location, target, None, now)
                    .filter(|selection| selection.all_limited)
                    .map(|selection| json!({"provider":target,"resets_at_ms":selection.resets_at_ms}))
            }).collect::<Vec<_>>();
            let folders = project.local_folders().map(|folder| {
                json!({"path":folder.path,"location":folder.location})
            }).collect::<Vec<_>>();
            let live = supervisor.list();
            let rows = tasks::load(home, project_id)?.tasks.iter().map(|task| {
                project_task_row(supervisor, home, &live, task)
            }).collect::<Vec<_>>();
            hisyocode_core::dlog::kv("mcp.project_status", &[
                ("project", &project_id.to_string()),
                ("thread", coordinator.as_str()),
                ("count", &rows.len().to_string()),
            ]);
            return Ok(json!({
                "name":project.name,"goal":project.goal,"folders":folders,
                "confirm_tasks":project.confirm_tasks,"providers":providers,"tasks":rows,"limited":limited,
                "roles":project.roles
            }));
        }
        "project_task_start" => {
            #[derive(Deserialize)]
            struct Start {
                title: String,
                prompt: String,
                role: Option<String>,
                provider: Option<String>,
                model: Option<String>,
                effort: Option<String>,
                account: Option<String>,
                folder: Option<PathBuf>,
                location: Option<Location>,
                permission_mode: Option<LaunchPermission>,
                #[serde(default)]
                worktree: bool,
            }
            let start: Start = parse(args)?;
            let role = start.role.as_deref().map(|name| {
                project.roles.iter().find(|role| role.name == name).ok_or_else(|| {
                    format!("担当が見つかりません。使える担当: {}", project.roles.iter()
                        .map(|role| role.name.as_str()).collect::<Vec<_>>().join("、"))
                })
            }).transpose()?;
            let target_provider = start.provider.clone().unwrap_or_else(|| {
                role.map_or_else(|| provider.0.clone(), |role| role.provider.0.clone())
            });
            let use_role_settings = role.is_some_and(|role| role.provider.as_str() == target_provider);
            let model = start.model.clone().or_else(|| {
                use_role_settings.then(|| role.and_then(|role| role.model.clone())).flatten()
            });
            let effort = start.effort.clone().or_else(|| {
                use_role_settings.then(|| role.and_then(|role| role.effort.clone())).flatten()
            });
            let allowed = project.accounts.get(&target_provider).filter(|names| !names.is_empty());
            if let (Some(names), Some(account)) = (allowed, start.account.as_ref()) {
                if !names.contains(account) {
                    return Err(format!(
                        "使えるアカウント: {}（空文字は既定のアカウント）",
                        json!(names)
                    ));
                }
            }
            let auto_account = allowed.is_some() && start.account.is_none();
            let folder = start.folder
                .or_else(|| project.local_folders().next().map(|folder| PathBuf::from(&folder.path)))
                .unwrap_or(params.cwd);
            let location = start.location.unwrap_or_else(|| {
                project.local_folders().find(|entry| Path::new(&entry.path) == folder)
                    .map_or(params.location, |entry| entry.location.clone())
            });
            let additional_folders = project.local_folders()
                .filter(|entry| entry.location == location
                    && !hisyocode_core::workspaces::same_folder(
                        &entry.path, &folder.to_string_lossy(), &location,
                    ))
                .map(|entry| entry.path.clone())
                .collect();
            let launch_args = Launch {
                workspace: None,
                folder: Some(folder),
                location: Some(location),
                parent_thread_id: (target_provider == provider.0).then_some(coordinator.0.clone()),
                provider: target_provider,
                account: start.account,
                model,
                effort,
                permission_mode: start.permission_mode,
                prompt: start.prompt,
                title: None,
                from: None,
                additional_folders,
            };
            let mode = caller_permission(supervisor, home, lookup_caller(supervisor, caller)?)?;
            let mut launch = resolve_launch(supervisor, home, scope, &launch_args, mode.as_ref(), false)?;
            launch.auto_account = auto_account;
            launch.worktree = start.worktree;
            let request = tasks::TaskRequest { title: start.title, prompt: launch_args.prompt, launch };
            if project.confirm_tasks {
                tasks::propose(home, project_id, request)?
            } else {
                tasks::start(supervisor, home, project_id, tasks::StartTask::New(request)).map_err(|error| error.to_string())?
            }
        }
        "project_task_send" => {
            #[derive(Deserialize)]
            struct Send {
                id: UuidString,
                prompt: String,
            }
            let Send { id, prompt } = parse(args)?;
            let mode = caller_permission(supervisor, home, lookup_caller(supervisor, caller)?)?;
            let (thread, reopened) = tasks::reopen_for_send(supervisor, home, project_id, &id)?;
            if let Err(error) = send_to_thread(supervisor, home, scope, &thread, &prompt, None, mode.as_ref()) {
                hisyocode_core::dlog::kv("mcp.project_task_send_failed", &[
                    ("project", &project_id.to_string()), ("task", &id.to_string()),
                    ("thread", thread.as_str()), ("reopened", &reopened.to_string()),
                ]);
                if reopened {
                    tasks::close(home, project_id, &id).map_err(|rollback| {
                        format!("{error}（仕事の記録を戻せませんでした: {rollback}）")
                    })?;
                }
                return Err(error);
            }
            hisyocode_core::dlog::kv("mcp.project_task_send", &[
                ("project", &project_id.to_string()), ("task", &id.to_string()),
                ("thread", thread.as_str()), ("reopened", &reopened.to_string()),
            ]);
            return Ok(json!({"id":id,"state":tasks::TaskState::Open,"thread_id":thread}));
        }
        "project_task_close" => {
            #[derive(Deserialize)]
            struct Close {
                id: UuidString,
            }
            let Close { id } = parse(args)?;
            tasks::close(home, project_id, &id)?
        }
        _ => unreachable!(),
    };
    hisyocode_core::dlog::kv("mcp.project_task", &[
        ("tool", name), ("project", &project_id.to_string()),
        ("task", &task.id.to_string()), ("state", &format!("{:?}", task.state)),
    ]);
    let mut result = json!({"id":task.id,"state":task.state});
    if let Some(thread) = task.thread {
        result["thread_id"] = json!(thread);
    }
    Ok(result)
}

fn project_task_row(
    supervisor: &Supervisor,
    home: &Path,
    live: &[ThreadInfo],
    task: &tasks::Task,
) -> Value {
    if task.state == tasks::TaskState::Closed {
        return json!({"id":task.id,"title":task.title,"state":task.state,"thread_id":task.thread});
    }
    let mut state = None;
    let mut waiting_approval = false;
    let mut waiting_question = false;
    let mut last_reply = None;
    if let Some(thread) = &task.thread {
        let info = live.iter().find(|info| &info.thread_id == thread);
        let status = info.map_or(SessionStatus::Exited { code: None }, display_status);
        state = Some(state_with_error(status, hisyocode_core::events::last_turn_error(home, thread.as_str()).is_some()));
        for request in supervisor.pending_requests(thread) {
            if matches!(request.kind, ApprovalKind::UserInput { .. }) {
                waiting_question = true;
            } else {
                waiting_approval = true;
            }
        }
        if info.is_some() || event_replay::load_meta(home, thread.as_str()).is_some() {
            match ThreadPages::open(supervisor, home, thread, info, None).and_then(|mut pages| pages.read(None, 10)) {
                Ok((history, _)) => {
                    last_reply = history.turns.iter().rev().flat_map(|turn| turn.items.iter().rev())
                        .find_map(|item| match item {
                            TurnItem::AssistantMessage { text } if !text.trim().is_empty() => {
                                Some(text.trim_start().chars().take(240).collect::<String>())
                            }
                            _ => None,
                        });
                }
                Err(error) => hisyocode_core::dlog::err(
                    "mcp.project_status_reply",
                    &format!("task={} thread={} {error}", task.id, thread.as_str()),
                ),
            }
        }
    }
    json!({
        "id":task.id,"title":task.title,"state":task.state,"provider":task.launch.provider,
        "account":task.launch.account,"thread_id":task.thread,"thread_state":state,
        "waiting_approval":waiting_approval,"waiting_question":waiting_question,"last_reply":last_reply
    })
}

fn live_thread(supervisor: &Supervisor, id: &ThreadId) -> Option<ThreadInfo> {
    supervisor
        .list()
        .into_iter()
        .find(|info| info.thread_id == *id)
}

struct ThreadSettings {
    model: Option<String>,
    effort: Option<String>,
    account: Option<String>,
    account_name: Option<String>,
}

fn thread_settings(
    supervisor: &Supervisor, home: &Path, meta: &ThreadMeta, saved: Option<&hisyocode_core::threads::ThreadMeta>,
) -> ThreadSettings {
    use hisyocode_core::account_profiles::{self, AccountHome};
    let location = meta.location.clone().unwrap_or_default();
    let account_name = account_profiles::supported(&meta.agent).then(|| {
        let labels = AccountHome::for_location(home, &location)
            .map(|accounts| accounts.labels(&meta.agent)).unwrap_or_default();
        account_profiles::display_name(&labels, meta.account_profile.as_deref())
    });
    ThreadSettings {
        model: event_replay::current_model(home, meta),
        effort: saved.and_then(|saved| saved.effort.clone()).or_else(|| {
            supervisor.start_meta(&ThreadId(meta.thread_id.clone())).and_then(|(_, params, _)| params.effort)
        }),
        account: meta.account_profile.clone(),
        account_name,
    }
}

fn list(supervisor: &Supervisor, home: &Path, args: List, caller: Option<&str>) -> Result<Value, String> {
    use hisyocode_core::agent_projects;
    let projects = agent_projects::list(home)?;
    let members = agent_projects::members(home)?;
    let project_of = |key: &ThreadKey| {
        let id = members.get(key)?.project.as_ref()?;
        projects.iter().find(|project| &project.id == id)
    };
    // 作業フォルダではなく所属の記録で決める。プロジェクト外のフォルダで動くスレッドも含む。
    let only = match args.project.as_deref() {
        Some("all") => None,
        Some(name) => Some(projects.iter().find(|project| project.id.to_string() == name)
            .or_else(|| projects.iter().find(|project| project.name == name))
            .ok_or_else(|| format!("プロジェクト「{name}」が見つかりません"))?),
        None if args.workspace.is_some() => None,
        None => lookup_caller(supervisor, caller)?
            .and_then(|(thread, _)| live_thread(supervisor, &thread))
            .and_then(|info| project_of(&ThreadKey::of_agent(&info))),
    };
    let override_workspace =
        args.workspace_folder
            .as_ref()
            .map(|folder| hisyocode_core::workspaces::Workspace {
                id: 1,
                folder: folder.clone(),
                location: args.workspace_location.clone().unwrap_or_default(),
                ..Default::default()
            });
    let workspaces = if let Some(workspace) = override_workspace {
        Workspaces {
            workspaces: vec![workspace],
            ..Default::default()
        }
    } else {
        Workspaces::load(home)?
    };
    let store = hisyocode_core::threads::MetaStore::load(home).map_err(str::to_owned)?;
    let mut live = supervisor.list();
    live.sort_by_key(|info| std::cmp::Reverse(info.started_at_ms));
    let mut rows = Vec::new();
    let limit = args.limit.unwrap_or(50).clamp(1, 200);
    let mut append = |meta: ThreadMeta, status: SessionStatus, last_error: Option<String>| {
        let state = state_with_error(status, last_error.is_some());
        let mut key = event_replay::session_from_events(&meta.thread_id, Some(&meta), &[]);
        let thread_key = ThreadKey::with_id(&key, &meta.thread_id);
        let saved = store.threads.get(&thread_key);
        if hisyocode_core::threads::is_deleted(saved) {
            return false;
        }
        let project = project_of(&thread_key);
        if only.is_some_and(|only| project.is_none_or(|project| project.id != only.id)) {
            return false;
        }
        let archived = hisyocode_core::threads::is_archived(saved);
        let pinned = saved.is_some_and(|meta| meta.pin.is_some());
        let workspace = workspaces
            .membership(
                &thread_key,
                key.cwd.as_deref(),
                &key.location.clone().unwrap_or_default(),
                None,
            )
            .map(|ws| ws.id);
        if !archived || args.include_archived {
            if (args.workspace_folder.is_none() || workspace.is_some())
                && args.workspace.is_none_or(|id| Some(id) == workspace)
                && args.state.is_none_or(|s| s == state)
            {
                let title = event_replay::presented_title(home, &meta.thread_id, &mut key, saved)
                    .or(meta.title.clone());
                let settings = thread_settings(supervisor, home, &meta, saved);
                rows.push(json!({
                    "thread_id":meta.thread_id,"provider":meta.agent,"title":title,"folder":meta.cwd,
                    "model":settings.model,"effort":settings.effort,
                    "account":settings.account,"account_name":settings.account_name,
                    "location":meta.location,"workspace":workspace,"state":state,"status":status,
                    "project":project.map(|project| &project.id),"project_name":project.map(|project| &project.name),
                    "last_error":last_error,"pinned":pinned,"archived":archived
                }));
            }
        }
        rows.len() >= limit
    };
    let mut stopped: Vec<_> = event_replay::list_thread_ids(home)
        .into_iter()
        .filter(|id| !live.iter().any(|info| &info.thread_id.0 == id))
        .map(|id| {
            let updated = hisyocode_core::events::log_path(home, &id).ok()
                .and_then(|path| path.metadata().ok()?.modified().ok());
            (std::cmp::Reverse(updated), id)
        })
        .collect();
    stopped.sort();
    for (meta, status) in live
        .iter()
        .filter_map(|info| live_meta(supervisor, info).map(|meta| (meta, display_status(info))))
        .chain(stopped.into_iter().filter_map(|(_, id)| {
            event_replay::load_meta(home, &id).map(|meta| (meta, SessionStatus::Exited { code: None }))
        }))
    {
        let last_error = hisyocode_core::events::last_turn_error(home, &meta.thread_id);
        if append(meta, status, last_error) {
            break;
        }
    }
    Ok(json!({"threads":rows}))
}

fn read(
    supervisor: &Supervisor, home: &Path, args: Read, sidebar: Option<&crate::phone_sidebar::PhoneSidebar>,
) -> Result<Value, String> {
    // 1ターンが大きいこともあるので、少しずつ読んで上限で止める。
    const CHUNK: usize = 10;
    let id = ThreadId(args.thread_id);
    let info = live_thread(supervisor, &id);
    let mut pages = ThreadPages::open(supervisor, home, &id, info.as_ref(), sidebar)?;
    let limit = args.limit.unwrap_or(20).clamp(1, 200);
    let (mut session, total) = pages.read(args.offset.map(|offset| offset.saturating_add(limit.min(CHUNK))), limit.min(CHUNK))?;
    ensure_visible(home, &session)?;
    let mut turns = std::collections::VecDeque::new();
    let mut bytes = 0;
    let (mut offset, mut end) = args.offset.map_or((total, total), |offset| (offset.min(total), offset.min(total)));
    let mut page = std::mem::take(&mut session.turns);
    loop {
        let mut full = page.is_empty();
        if args.offset.is_some() {
            page.retain(|turn| turn.index as usize >= end);
        } else {
            page.reverse();
        }
        for turn in page {
            let (turn, size) = read_turn(turn);
            if turns.len() == limit || (!turns.is_empty() && bytes + size > PAGE_BYTES) {
                full = true;
                break;
            }
            bytes += size;
            if args.offset.is_some() {
                turns.push_back(turn);
                end += 1;
            } else {
                turns.push_front(turn);
                offset -= 1;
            }
        }
        if full || turns.len() == limit || if args.offset.is_some() { end == total } else { offset == 0 } {
            break;
        }
        let count = (limit - turns.len()).min(CHUNK);
        page = pages.read(Some(if args.offset.is_some() { end + count } else { offset }), count)?.0.turns;
    }
    let key = ThreadKey::with_id(&session, &id.0);
    let store = hisyocode_core::threads::MetaStore::load(home).map_err(str::to_owned)?;
    let saved = store.threads.get(&key);
    let pinned = saved.is_some_and(|meta| meta.pin.is_some());
    let archived = hisyocode_core::threads::is_archived(saved);
    let title = event_replay::presented_title(home, &id.0, &mut session, saved)
        .or(session.title.clone());
    let status = info
        .as_ref()
        .map_or(SessionStatus::Exited { code: None }, display_status);
    let last_error = hisyocode_core::events::last_turn_error(home, &id.0);
    let settings = info.as_ref().and_then(|info| live_meta(supervisor, info))
        .or_else(|| event_replay::load_meta(home, &id.0))
        .map(|meta| thread_settings(supervisor, home, &meta, saved));
    if let Some(model) = settings.as_ref().and_then(|settings| settings.model.clone()) {
        session.model.model = Some(model);
    }
    Ok(json!({
        "thread_id":id,"title":title,"folder":session.cwd,"model":session.model,
        "effort":settings.as_ref().and_then(|settings| settings.effort.as_ref()),
        "account":settings.as_ref().and_then(|settings| settings.account.as_ref()),
        "account_name":settings.as_ref().and_then(|settings| settings.account_name.as_ref()),
        "pinned":pinned,"archived":archived,
        "status":status,"state":state_with_error(status, last_error.is_some()),"last_error":last_error,"pending_approvals":supervisor.pending_requests(&id),
        "turns":turns,"offset":offset,"total":total,"next_offset":(end < total).then_some(end)
    }))
}

fn state_with_error(status: SessionStatus, has_error: bool) -> State {
    if has_error && matches!(status, SessionStatus::Idle | SessionStatus::Exited { .. }) {
        State::Action
    } else {
        State::from_status(status)
    }
}

/// 会話を読むための形にしたターンと、その大きさ。画面用の付随情報は載せない。
fn read_turn(mut turn: Turn) -> (Value, usize) {
    use hisyocode_core::agent::HookStatus;

    turn.item_times.clear();
    turn.tool_updates.clear();
    turn.event_ids = Default::default();
    turn.reported_usage.clear();
    turn.items.retain(|item| match item {
        TurnItem::Hook(hook) => !matches!(hook.status, HookStatus::Running | HookStatus::Succeeded),
        TurnItem::HookContext(_) => false,
        _ => true,
    });
    for item in &mut turn.items {
        if let TurnItem::Command { output: Some(output), .. } = item {
            shorten_output(output);
        }
    }
    let mut sizes: Vec<_> = turn.items.iter().map(|item| json!(item).to_string().len()).collect();
    let mut size: usize = sizes.iter().sum();
    let count = turn.items.len();
    let request = turn.items.iter().position(|item| matches!(item, TurnItem::UserMessage { .. }));
    // 1ターンだけで上限を超えるときは、古い道具の記録、古い発言の順に省く。
    for messages in [false, true] {
        for (index, item) in turn.items.iter().enumerate() {
            let message = matches!(item, TurnItem::UserMessage { .. } | TurnItem::AssistantMessage { .. });
            if size > PAGE_BYTES && message == messages && Some(index) != request && index + 1 != count {
                size -= std::mem::take(&mut sizes[index]);
            }
        }
    }
    let mut kept = sizes.iter().map(|size| *size > 0);
    turn.items.retain(|_| kept.next().unwrap());
    let omitted = count - turn.items.len();
    let mut value = json!(turn);
    if omitted > 0 {
        value["omitted_items"] = json!(omitted);
    }
    (value, size)
}

fn shorten_output(output: &mut String) {
    let head = output.floor_char_boundary(OUTPUT_EDGE);
    let tail = output.ceil_char_boundary(output.len().saturating_sub(OUTPUT_EDGE));
    if tail > head {
        output.replace_range(head..tail, &format!("\n…（{} バイトを省略）…\n", tail - head));
    }
}

/// 毎回確認のスレッドと、呼び出し元と同じかそれより確認の多い承認方法は使える。
fn permitted(scope: Scope, mode: &PermissionMode, caller_mode: Option<&PermissionMode>) -> bool {
    scope == Scope::Full || *mode == PermissionMode::Supervised || caller_mode.is_some_and(|caller| caller >= mode)
}

fn mode_name(mode: &PermissionMode) -> &'static str {
    hisyocode_core::settings_catalog::provider_permission_text(None, mode).0
}

fn check_permission_scope(scope: Scope, mode: &PermissionMode, caller_mode: Option<&PermissionMode>) -> Result<(), String> {
    if permitted(scope, mode, caller_mode) {
        return Ok(());
    }
    Err(match caller_mode {
        Some(caller) => format!("この承認方法（{}）は、このスレッド（{}）より広いため使えません", mode_name(mode), mode_name(caller)),
        None => "この承認方法には「すべて許可」権限が必要です".into(),
    })
}

fn set_thread_permission(
    supervisor: &Supervisor,
    home: &Path,
    scope: Scope,
    args: SetThreadPermission,
    caller_mode: Option<&PermissionMode>,
) -> Result<Value, String> {
    let thread_id = ThreadId(args.thread_id.clone());
    let key = work_split_parent(supervisor, home, args.thread_id.clone())?;
    let info = live_thread(supervisor, &thread_id);
    let live = info.as_ref().is_some_and(|info| !info.status.is_exited());
    let provider = if live {
        supervisor.start_meta(&thread_id).map(|(provider, _, _)| provider.0)
    } else {
        event_replay::load_meta(home, &thread_id.0).map(|meta| meta.agent)
    }
    .ok_or("プロバイダーが見つかりません")?;
    let permission_mode = args.permission_mode;
    let mode = PermissionMode::from(permission_mode);
    check_permission_scope(scope, &mode, caller_mode)?;
    let allowed = hisyocode_core::mode_filter::allowed(hisyocode_core::mode_filter::declared_for(&provider).as_deref());
    if !allowed.contains(&mode) {
        return Err("このスレッドでは選べない承認方法です".into());
    }
    let now = hisyocode_core::storage::now_ms();
    hisyocode_core::threads::MetaStore::edit_saved(home, |store| {
        let meta = store.threads.entry(key.clone()).or_default();
        let changed = meta.permission_mode.as_ref() != Some(&mode);
        if changed {
            meta.permission_mode = Some(mode.clone());
            meta.changed_at = now;
        }
        ((), changed)
    })
    .map_err(str::to_owned)?;
    if live {
        supervisor.set_permission_mode(&thread_id, &mode).map_err(|error| error.to_string())?;
    }
    hisyocode_core::dlog::kv("mcp.thread_set_permission", &[
        ("thread", &thread_id.0), ("mode", &format!("{mode:?}")), ("live", if live { "true" } else { "false" }),
    ]);
    Ok(json!({"thread_id":thread_id,"permission_mode":permission_mode,"applied_live":live}))
}

fn launch(
    supervisor: &Supervisor,
    home: &Path,
    scope: Scope,
    args: Launch,
    caller: Option<&str>,
) -> Result<Value, String> {
    let caller = lookup_caller(supervisor, caller)?;
    let launcher = caller.as_ref().and_then(|(thread, _)| live_thread(supervisor, thread))
        .map(|info| ThreadKey::of_agent(&info));
    let project = launcher.as_ref()
        .and_then(|key| hisyocode_core::agent_projects::launch_for_thread(home, key));
    let has_caller_thread = caller.is_some();
    let caller_mode = caller_permission(supervisor, home, caller)?;
    let spec = resolve_launch(supervisor, home, scope, &args, caller_mode.as_ref(), !has_caller_thread)?;
    let prompt = with_sender(args.prompt, args.from.as_deref());
    let id = hisyocode_core::agent::launch::start_thread(
        supervisor,
        home,
        &spec.provider,
        StartParams {
            project,
            side_session: false,
            account_profile: spec.account.clone(),
            cwd: spec.folder,
            location: spec.location.clone(),
            additional_folders: spec.additional_folders,
            model: spec.model,
            effort: spec.effort,
            permission_mode: spec.permission,
            initial_prompt: None,
            resume_native_id: None,
            service_tier: None,
            fork_from_native_id: None,
        },
        prompt,
        args.title.as_deref(),
        None,
        launcher,
    ).map_err(|error| error.to_string())?;
    hisyocode_core::account_profiles::remember_launch(
        home, spec.provider.as_str(), &spec.location, spec.account.as_deref(),
    );
    Ok(json!({"thread_id":id,"after_seq":0,"account":spec.account}))
}

fn resolve_launch(
    supervisor: &Supervisor,
    home: &Path,
    scope: Scope,
    args: &Launch,
    caller_mode: Option<&PermissionMode>,
    inherit_previous: bool,
) -> Result<tasks::TaskLaunch, String> {
    let provider = ProviderId(args.provider.clone());
    let allowed_permissions = hisyocode_core::mode_filter::allowed(
        hisyocode_core::mode_filter::declared_for(&provider.0).as_deref(),
    );
    let chosen_permission = args.permission_mode.map(PermissionMode::from).or_else(|| caller_mode.cloned())
        .map(|mode| if allowed_permissions.contains(&mode) { mode } else { PermissionMode::Supervised });
    if let Some(mode) = &chosen_permission {
        check_permission_scope(scope, mode, caller_mode)?;
    }
    let (cwd, location, additional_folders) = match (args.workspace, args.folder.as_ref()) {
        (Some(id), folder) => {
            let workspaces = Workspaces::load(home)?;
            let ws = workspaces.get(id).ok_or("ワークスペースが見つかりません")?;
            if ws.remote.is_some() {
                return Err("そのワークスペースがある PC の MCP に接続が必要".into());
            }
            (
                folder.cloned().unwrap_or_else(|| PathBuf::from(&ws.folder)),
                args.location.clone().unwrap_or_else(|| ws.location.clone()),
                ws.additional_folders.clone(),
            )
        }
        (None, Some(cwd)) => (
            cwd.clone(),
            args.location.clone().unwrap_or_default(),
            args.additional_folders.clone(),
        ),
        (None, None) => return Err("workspace か folder のどちらかを指定してください".into()),
    };
    if cwd.as_os_str().is_empty() || args.prompt.trim().is_empty() {
        return Err("フォルダとメッセージを入力".into());
    }
    let additional_folders = if hisyocode_core::workspaces::supports_additional_folders(&provider.0)
    {
        additional_folders
    } else {
        Vec::new()
    };
    let account_profile = if let Some(name) = args.account.as_ref() {
        (!name.trim().is_empty()).then(|| name.clone())
    } else if let Some(parent_thread_id) = args.parent_thread_id.as_deref() {
        let meta = event_replay::load_meta(home, parent_thread_id)
            .ok_or("親スレッドが見つかりません")?;
        if meta.agent != provider.0 {
            return Err("親スレッドとプロバイダーが違います".into());
        }
        meta.account_profile
    } else {
        hisyocode_core::account_profiles::launch_choice(home, &provider.0, &location)
    };
    // 指定も呼び出し元もなければ、同じ対象で前回動いたスレッドの承認方法を引き継ぐ。権限の範囲は超えない。
    let permission = chosen_permission.unwrap_or_else(|| {
        inherit_previous.then(|| hisyocode_core::agent::launch::previous_permission(
            supervisor, home, &provider.0, &cwd, &location, account_profile.as_deref(),
        )).flatten()
            .filter(|mode| allowed_permissions.contains(mode))
            .filter(|mode| scope == Scope::Full || *mode == PermissionMode::Supervised)
            .unwrap_or(PermissionMode::Supervised)
    });
    if permission == PermissionMode::Supervised {
        require_approvals(supervisor, &provider)?;
    }
    Ok(tasks::TaskLaunch {
        provider, account: account_profile, auto_account: false, model: args.model.clone(), effort: args.effort.clone(),
        permission, location, folder: cwd, additional_folders, worktree: false,
    })
}

fn send_to_thread(
    supervisor: &Supervisor,
    home: &Path,
    scope: Scope,
    thread_id: &ThreadId,
    prompt: &str,
    from: Option<&str>,
    caller_mode: Option<&PermissionMode>,
) -> Result<u64, String> {
    if prompt.trim().is_empty() {
        return Err("メッセージを入力".into());
    }
    let prompt = with_sender(prompt.to_owned(), from);
    let info = live_thread(supervisor, thread_id);
    let meta = supervisor.start_meta_current(thread_id).map_err(|error| error.to_string())?;
    let saved = thread_header(supervisor, home, thread_id, info.as_ref()).ok_or(NOT_FOUND)?;
    let saved_mode = visible_thread_permission(home, &saved, Some(thread_id))?;
    let (provider, target_mode, live_mode) = if supervisor.status_current(thread_id).map_err(|error| error.to_string())?.is_none_or(|status| status.is_exited()) {
        let provider = event_replay::load_meta(home, thread_id.as_str())
            .map(|meta| ProviderId(meta.agent))
            .or_else(|| meta.as_ref().map(|(provider, _, _)| provider.clone()))
            .ok_or("プロバイダーが見つかりません")?;
        let permission = saved_mode.unwrap_or(PermissionMode::Supervised);
        check_send_permission(scope, &permission, caller_mode)?;
        if permission == PermissionMode::Supervised { require_approvals(supervisor, &provider)?; }
        hisyocode_core::dlog::kv("mcp.send_resume", &[
            ("thread", thread_id.as_str()),
            ("scope", scope.as_str()),
            ("mode", &format!("{permission:?}")),
        ]);
        let (params, seq) = event_replay::owned_start_params(
            home,
            thread_id,
            &saved,
            permission.clone(),
            &Default::default(),
            true,
        )?;
        supervisor
            .resume_owned(&provider, params, thread_id.clone(), seq)
            .map_err(|e| e.to_string())?;
        (provider, permission.clone(), permission)
    } else {
        let (provider, params, _) = meta.ok_or(NOT_FOUND)?;
        let target_mode = saved_mode.unwrap_or_else(|| params.permission_mode.clone());
        check_send_permission(scope, &target_mode, caller_mode)?;
        if target_mode == PermissionMode::Supervised {
            require_approvals(supervisor, &provider)?;
        }
        (provider, target_mode, params.permission_mode)
    };
    let after = supervisor.last_event_seq(thread_id).map_err(|error| error.to_string())?.unwrap_or(0);
    if live_mode != target_mode {
        supervisor.set_permission_mode(thread_id, &target_mode).map_err(|error| error.to_string())?;
        hisyocode_core::dlog::kv("mcp.send_restore", &[
            ("thread", &thread_id.0),
            ("scope", scope.as_str()),
            ("previous_mode", &format!("{live_mode:?}")),
            ("mode", &format!("{target_mode:?}")),
        ]);
        supervisor.send(thread_id, &prompt)
    } else if scope == Scope::Supervised && matches!(provider.as_str(), "claude" | "codex")
        && target_mode == PermissionMode::Supervised && caller_mode != Some(&target_mode)
    {
        supervisor.send_prompt_with_options(
            thread_id,
            &[hisyocode_core::agent::PromptPart::Text(prompt)],
            &hisyocode_core::agent::TurnOptions {
                permission_mode: Some(PermissionMode::Supervised),
                ..Default::default()
            },
        )
    } else {
        supervisor.send(thread_id, &prompt)
    }
    .map_err(|error| error.to_string())?;
    Ok(after)
}

fn require_approvals(supervisor: &Supervisor, provider: &ProviderId) -> Result<(), String> {
    if supervisor
        .provider_capabilities(provider)
        .is_some_and(|caps| caps.approvals)
    {
        Ok(())
    } else {
        Err("このプロバイダーは承認付きの実行に未対応".into())
    }
}

fn lookup_caller(supervisor: &Supervisor, caller: Option<&str>) -> Result<Option<(ThreadId, PermissionMode)>, String> {
    caller.map_or(Ok(None), |key| supervisor.thread_for_mcp_caller(key))
        .map_err(|error| error.to_string())
}

fn caller_permission(
    supervisor: &Supervisor, home: &Path, caller: Option<(ThreadId, PermissionMode)>,
) -> Result<Option<PermissionMode>, String> {
    let Some((id, running_mode)) = caller else { return Ok(None) };
    let saved = saved_permission(supervisor, home, &id, live_thread(supervisor, &id).as_ref())?;
    Ok(match saved {
        Some(PermissionMode::FullAccess) if running_mode != PermissionMode::FullAccess => None,
        saved => saved.or(Some(running_mode)),
    })
}

fn saved_permission(
    supervisor: &Supervisor, home: &Path, id: &ThreadId, info: Option<&ThreadInfo>,
) -> Result<Option<PermissionMode>, String> {
    let Some(session) = thread_header(supervisor, home, id, info) else { return Ok(None) };
    visible_thread_permission(home, &session, Some(id))
}

fn visible_thread_permission(
    home: &Path, session: &Session, owned_thread: Option<&ThreadId>,
) -> Result<Option<PermissionMode>, String> {
    let store = hisyocode_core::threads::MetaStore::load(home).map_err(str::to_owned)?;
    let native = store.threads.get(&ThreadKey::of(session));
    let owned = owned_thread.and_then(|thread| {
        // The desktop stores the selection under its owned ID, not Claude's resume ID.
        store.threads.get(&ThreadKey::with_id(session, &thread.0))
    });
    if hisyocode_core::threads::is_deleted(owned) || hisyocode_core::threads::is_deleted(native) {
        return Err(NOT_FOUND.into());
    }
    Ok(owned.and_then(|meta| meta.permission_mode.clone())
        .or_else(|| native.and_then(|meta| meta.permission_mode.clone())))
}

fn ensure_visible(home: &Path, session: &Session) -> Result<(), String> {
    visible_thread_permission(home, session, None).map(|_| ())
}

fn check_send_permission(scope: Scope, target: &PermissionMode, caller_mode: Option<&PermissionMode>) -> Result<(), String> {
    if permitted(scope, target, caller_mode) {
        return Ok(());
    }
    let target = mode_name(target);
    Err(match caller_mode {
        Some(caller) => format!("送り先の承認方法（{target}）が、このスレッド（{}）より広いため送れません", mode_name(caller)),
        None => format!("「操作（承認は手動）」権限では「{}」のスレッドにしか送れません（送り先は「{target}」）", mode_name(&PermissionMode::Supervised)),
    })
}

#[cfg(test)]
mod project_memory_tests {
    use super::*;
    use hisyocode_core::agent::{FakeAdapter, FakeScript};

    #[test]
    fn claude_and_codex_share_memory_only_inside_their_project() {
        let home = tempfile::tempdir().unwrap();
        let home = home.path();
        let adapter = |provider: &str| {
            let mut script = FakeScript::new(provider);
            script.provider_id = Some(provider.into());
            Arc::new(FakeAdapter::new(script))
        };
        let supervisor = Supervisor::new(vec![adapter("claude"), adapter("codex")]);
        event_replay::persist_supervised(home.to_owned(), &supervisor);
        let project = agent_projects::create(home, "課題".into(), String::new(), String::new(), vec![]).unwrap();
        let start = |provider: &str, member: bool| {
            let id = supervisor.start(&ProviderId(provider.into()), StartParams {
                project: member.then(|| hisyocode_core::agent::ProjectLaunch { id: project.id.to_string(), instructions: None, coordinator: false }),
                side_session: false, account_profile: None, cwd: home.to_owned(), location: Location::Native,
                additional_folders: Vec::new(), model: None, effort: None,
                permission_mode: PermissionMode::Supervised, initial_prompt: None, resume_native_id: None,
                service_tier: None, fork_from_native_id: None,
            }).unwrap();
            let caller = supervisor.mcp_caller(&id).unwrap();
            (id, caller)
        };
        let (claude, author) = start("claude", true);
        let (_, reader) = start("codex", true);
        let (_, outsider) = start("codex", false);
        let auth = crate::mcp_auth::Authorization::memory();
        let remote: RemoteCall = Arc::new(|_, _, _, _| panic!("project memory was forwarded"));
        let invoke = |name: &str, scope, caller, args: Value| {
            let request = json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{
                "name":format!("hisyocode_project_memory_{name}"),"arguments":args
            }});
            let (status, value) = rpc(Some(&supervisor), home, scope, request.to_string().as_bytes(),
                Some(&remote), crate::mcp_settings::Context {auth: &auth, sidebar: None, now: std::time::SystemTime::now()}, None, || true, caller).unwrap();
            assert_eq!(status, 200);
            value["result"].clone()
        };
        let read = |args| invoke("read", Scope::Read, Some(reader.as_str()), args);
        assert_eq!(read(json!({}))["structuredContent"]["notes"], json!([]));
        let saved = invoke("save", Scope::Supervised, Some(author.as_str()), json!({
            "title":"  決定\r\n理由  ", "body":"今後のスレッドへの決定", "remote":"another-pc"
        }));
        assert_eq!(saved["isError"], false, "{saved}");
        let id = &saved["structuredContent"]["id"];
        let listed = &read(json!({}))["structuredContent"]["notes"][0];
        assert_eq!(listed["id"], *id);
        assert_eq!(listed["title"], "決定 理由");
        assert!(listed.get("body").is_none());
        let detail = &read(json!({"ids":[id]}))["structuredContent"]["notes"][0];
        assert_eq!(detail["body"], "今後のスレッドへの決定");
        assert_eq!(detail["thread_id"], json!(claude));
        assert!(detail["updated_at"].is_u64());

        for caller in [Some(outsider.as_str()), None] {
            let denied = invoke("read", Scope::Read, caller, json!({"ids":[id]}));
            assert_eq!(denied["isError"], true);
            assert_eq!(denied["content"][0]["text"], PROJECT_MEMORY_CALLER);
        }
        let no_change = invoke("save", Scope::Supervised, Some(reader.as_str()), json!({
            "id":id, "title":"決定 理由", "body":"今後のスレッドへの決定"
        }));
        assert_eq!(no_change["structuredContent"]["id"], *id);
        assert_eq!(memory::load(home, &project.id).unwrap().revision, 1);
        assert_eq!(read(json!({"ids":[id]}))["structuredContent"]["notes"][0]["thread_id"], json!(claude));

        let updated = invoke("save", Scope::Supervised, Some(reader.as_str()), json!({
            "id":id, "title":"決定 理由", "body":"更新した決定"
        }));
        assert_eq!(updated["structuredContent"]["id"], *id);
        assert_eq!(memory::load(home, &project.id).unwrap().revision, 2);
        assert_eq!(read(json!({"ids":[id]}))["structuredContent"]["notes"][0]["body"], "更新した決定");

        assert_eq!(invoke("delete", Scope::Read, Some(reader.as_str()), json!({"id":id}))["isError"], true);
        assert_eq!(invoke("delete", Scope::Supervised, Some(reader.as_str()), json!({"id":id}))["isError"], false);
        assert_eq!(read(json!({}))["structuredContent"]["notes"], json!([]));
        assert_eq!(read(json!({"ids":[id]}))["content"][0]["text"], "記憶が見つかりません");
    }
}

#[cfg(test)]
mod project_task_tests {
    use super::*;
    use hisyocode_core::agent::{
        FakeAdapter, FakeRule, FakeScript, ItemKind, ItemPhase, LocatedLimit, ProjectLaunch,
        RateLimitSnapshot, RateWindow, UsageState,
    };
    use hisyocode_core::agent_projects::{runner::Runner, AgentProject, ProjectFolder};

    struct Fixture {
        supervisor: Supervisor,
        home: tempfile::TempDir,
        project: AgentProject,
        coordinator: String,
    }

    impl Fixture {
        fn new(folders: bool) -> Self {
            let home = tempfile::tempdir().unwrap();
            let project_folders = if folders {
                ["primary", "additional"].into_iter().map(|name| {
                    let path = home.path().join(name);
                    std::fs::create_dir(&path).unwrap();
                    ProjectFolder {
                        path: path.to_string_lossy().into_owned(),
                        location: Location::Native,
                        remote: None,
                    }
                }).collect()
            } else {
                Vec::new()
            };
            let project = agent_projects::create(
                home.path(), "課題".into(), "目標".into(), String::new(), project_folders,
            ).unwrap();
            let mut script = FakeScript::new("native-task");
            script.provider_id = Some("codex".into());
            script.rules = [
                ("/hold", None),
                ("/one", Some("最初の返答")),
                ("/two", Some("別の仕事の返答")),
                ("/next", Some("続きの返答")),
                ("/closed", Some("閉じている間の返答")),
            ].into_iter().map(|(text, reply)| {
                let mut events = vec![AgentEvent::TurnStarted { turn_id: text.into() }];
                if let Some(reply) = reply {
                    events.push(AgentEvent::Item {
                        turn_id: text.into(), item_id: "reply".into(),
                        kind: ItemKind::AgentMessage, phase: ItemPhase::Completed,
                        text: reply.into(), exit_code: None, outcome: None,
                    });
                    events.push(AgentEvent::TurnCompleted {
                        turn_id: text.into(), outcome: TurnOutcome::Completed,
                    });
                }
                FakeRule { text: text.into(), events }
            }).collect();
            let supervisor = Supervisor::new(vec![Arc::new(FakeAdapter::new(script))]);
            event_replay::persist_supervised(home.path().to_owned(), &supervisor);
            let mut fixture = Self { supervisor, home, project, coordinator: String::new() };
            let (thread, caller) = fixture.member(&fixture.project, true);
            fixture.supervisor.send(&thread, "/hold").unwrap();
            fixture.coordinator = caller;
            fixture
        }

        fn member(&self, project: &AgentProject, coordinator: bool) -> (ThreadId, String) {
            let thread = self.supervisor.start(&ProviderId("codex".into()), StartParams {
                project: Some(ProjectLaunch { id: project.id.to_string(), instructions: None, coordinator }),
                side_session: false, account_profile: Some("project-account".into()),
                cwd: self.home.path().to_owned(), location: Location::Native,
                additional_folders: Vec::new(), model: None, effort: None,
                permission_mode: PermissionMode::Supervised, initial_prompt: None,
                resume_native_id: None, service_tier: None, fork_from_native_id: None,
            }).unwrap();
            let caller = self.supervisor.mcp_caller(&thread).unwrap();
            (thread, caller)
        }

        fn invoke(&self, name: &str, caller: &str, args: Value) -> Result<Value, String> {
            let request = json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{
                "name":format!("hisyocode_project_{name}"),"arguments":args
            }});
            let scope = if name == "status" { Scope::Read } else { Scope::Supervised };
            let auth = crate::mcp_auth::Authorization::memory();
            let remote: RemoteCall = Arc::new(|_, _, _, _| panic!("project tool was forwarded"));
            let (status, value) = rpc(
                Some(&self.supervisor), self.home.path(), scope, request.to_string().as_bytes(),
                Some(&remote), crate::mcp_settings::Context {
                    auth: &auth, sidebar: None, now: std::time::SystemTime::now(),
                }, None, || true, Some(caller),
            ).unwrap();
            assert_eq!(status, 200);
            let result = &value["result"];
            if result["isError"] == true {
                Err(result["content"][0]["text"].as_str().unwrap().to_owned())
            } else {
                Ok(result["structuredContent"].clone())
            }
        }

        fn call(&self, name: &str, args: Value) -> Value {
            self.invoke(name, &self.coordinator, args).unwrap()
        }

        fn board(&self) -> tasks::Board {
            tasks::load(self.home.path(), &self.project.id).unwrap()
        }

        fn save_limits(&self, default: f32, work: f32, reset: u64) {
            LimitCache {
                local: [(None, default), (Some("work".to_owned()), work)].into_iter()
                    .enumerate().map(|(index, (account, used_percent))| LocatedLimit {
                        location: Location::Native,
                        provider: ProviderId("codex".into()),
                        account,
                        state: UsageState::Known {
                            at_ms: hisyocode_core::storage::now_ms(),
                            snapshot: RateLimitSnapshot {
                                plan: None,
                                windows: vec![RateWindow {
                                    label: "5h".into(), used_percent, window_minutes: Some(300),
                                    resets_at_ms: Some(reset + index as u64),
                                }],
                            },
                        },
                    }).collect(),
                ..Default::default()
            }.save(self.home.path()).unwrap();
        }

        fn runner(&self) -> Runner {
            Runner::start(self.home.path().to_owned(), &self.supervisor, Default::default()).unwrap()
        }

        fn wait_for(&self, ready: impl Fn(&tasks::Board) -> bool) -> tasks::Board {
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                let board = self.board();
                if ready(&board) {
                    return board;
                }
                assert!(Instant::now() < deadline, "project board did not settle");
                std::thread::sleep(Duration::from_millis(5));
            }
        }
    }

    #[test]
    fn mcp_starts_tasks_with_an_available_allowed_account() {
        let fixture = Fixture::new(false);
        let home = fixture.home.path();
        let config = agent_projects::update(home, &fixture.project.id, |project| {
            project.accounts.insert("codex".into(), vec![String::new(), "work".into()]);
            project.roles.push(hisyocode_core::agent_projects::ProjectRole {
                name: "実装".into(),
                provider: ProviderId("codex".into()),
                model: Some("role-model".into()),
                effort: Some("high".into()),
            });
        }).unwrap();
        assert_eq!(config.revision, fixture.project.revision + 1);
        assert_eq!(fixture.call("status", json!({}))["roles"][0], json!({
            "name":"実装","provider":"codex","model":"role-model","effort":"high"
        }));
        let reset = hisyocode_core::storage::now_ms() + 60_000;
        fixture.save_limits(100.0, 10.0, reset);
        assert_eq!(fixture.call("status", json!({}))["limited"], json!([]));

        let args = json!({"title":"仕事","prompt":"/hold","role":"実装"});
        let mut rejected = args.clone();
        rejected["account"] = json!("project-account");
        let error = fixture.invoke("task_start", &fixture.coordinator, rejected).unwrap_err();
        assert!(error.contains(r#"["","work"]"#), "{error}");

        let result = fixture.call("task_start", args.clone());
        let thread = ThreadId(result["thread_id"].as_str().unwrap().into());
        assert_eq!(fixture.supervisor.start_meta(&thread).unwrap().1.account_profile.as_deref(), Some("work"));
        let params = &fixture.supervisor.start_meta(&thread).unwrap().1;
        assert_eq!(params.model.as_deref(), Some("role-model"));
        assert_eq!(params.effort.as_deref(), Some("high"));
        assert_eq!(fixture.board().tasks[0].launch.provider.as_str(), "codex");
        assert_eq!(fixture.board().tasks[0].launch.account.as_deref(), Some("work"));

        let mut explicit = args.clone();
        explicit["model"] = json!("requested-model");
        explicit["effort"] = json!("low");
        let result = fixture.call("task_start", explicit);
        let thread = ThreadId(result["thread_id"].as_str().unwrap().into());
        let params = &fixture.supervisor.start_meta(&thread).unwrap().1;
        assert_eq!(params.model.as_deref(), Some("requested-model"));
        assert_eq!(params.effort.as_deref(), Some("low"));

        let missing_role = fixture.invoke("task_start", &fixture.coordinator, json!({
            "title":"不明な担当","prompt":"/hold","role":"未登録"
        })).unwrap_err();
        assert!(missing_role.contains("実装"), "{missing_role}");

        let mut explicit_default = args.clone();
        explicit_default["account"] = json!("");
        fixture.call("task_start", explicit_default);
        assert_eq!(fixture.board().tasks[2].launch.account, None);
        assert!(!fixture.board().tasks[2].launch.auto_account);

        fixture.save_limits(100.0, 100.0, reset);
        assert_eq!(fixture.call("status", json!({}))["limited"], json!([
            {"provider":"codex","resets_at_ms":reset}
        ]));
        let result = fixture.call("task_start", args);
        assert_eq!(result["state"], "Open");
        assert_eq!(fixture.board().tasks[3].launch.account, None);

        agent_projects::update(home, &fixture.project.id, |project| project.accounts.clear()).unwrap();
        assert_eq!(fixture.call("status", json!({}))["limited"], json!([]));
    }

    #[test]
    fn mcp_proposal_chooses_account_when_started() {
        let fixture = Fixture::new(false);
        let home = fixture.home.path();
        assert_eq!(fixture.call("status", json!({}))["roles"], json!([]));
        agent_projects::update(home, &fixture.project.id, |project| {
            project.confirm_tasks = true;
            project.accounts.insert("codex".into(), vec![String::new(), "work".into()]);
        }).unwrap();
        let reset = hisyocode_core::storage::now_ms() + 60_000;
        fixture.save_limits(10.0, 100.0, reset);
        let result = fixture.call("task_start", json!({"title":"仕事","prompt":"/hold"}));
        assert_eq!(result["state"], "Proposed");
        let proposal = fixture.board().tasks.remove(0);
        assert!(proposal.launch.auto_account);
        assert_eq!(proposal.launch.account.as_deref(), Some("project-account"));

        fixture.save_limits(100.0, 10.0, reset);
        let task = tasks::start(&fixture.supervisor, home, &fixture.project.id, tasks::StartTask::Proposed(proposal.id)).unwrap();
        assert_eq!(task.state, tasks::TaskState::Open);
        let thread = task.thread.unwrap();
        assert_eq!(fixture.supervisor.start_meta(&thread).unwrap().1.account_profile.as_deref(), Some("work"));
        assert_eq!(fixture.board().tasks[0].launch.account.as_deref(), Some("work"));

        fixture.call("task_start", json!({"title":"次の仕事","prompt":"/hold"}));
        let proposal = fixture.board().tasks.remove(1);
        agent_projects::update(home, &fixture.project.id, |project| {
            project.accounts.get_mut("codex").unwrap().clear();
        }).unwrap();
        let task = tasks::start(&fixture.supervisor, home, &fixture.project.id, tasks::StartTask::Proposed(proposal.id)).unwrap();
        assert_eq!(task.launch.account.as_deref(), Some("project-account"));
    }

    #[test]
    fn coordinator_starts_sends_and_closes_tasks_through_mcp() {
        let fixture = Fixture::new(true);
        agent_projects::update(fixture.home.path(), &fixture.project.id, |project| project.folders.insert(0,
            ProjectFolder {
                path: "/other-pc/project".into(),
                location: Location::Native,
                remote: Some("other-pc".into()),
            },
        )).unwrap();
        let _runner = fixture.runner();
        let one = fixture.call("task_start", json!({"title":"一件目","prompt":"/one","remote":"other"}));
        let two = fixture.call("task_start", json!({"title":"二件目","prompt":"/two","account":""}));
        let board = fixture.wait_for(|board| board.tasks.iter().all(|task| task.reports.len() == 1));
        assert_eq!(board.tasks.len(), 2);
        let spec = &board.tasks[0].launch;
        assert_eq!(spec.folder, PathBuf::from(&fixture.project.folders[0].path));
        assert_eq!(spec.location, Location::Native);
        assert_eq!(spec.additional_folders, [fixture.project.folders[1].path.clone()]);
        assert_eq!(spec.permission, PermissionMode::Supervised);
        assert_eq!(spec.account.as_deref(), Some("project-account"));
        assert_eq!(board.tasks[1].launch.account, None);
        assert_eq!(one["state"], "Open");
        assert_eq!(two["state"], "Open");

        fixture.call("task_send", json!({"id":one["id"],"prompt":"/next"}));
        fixture.call("task_close", json!({"id":two["id"]}));
        let board = fixture.wait_for(|board| board.tasks[0].reports.len() == 2);
        assert_eq!(board.tasks[0].reports[0].body, "最初の返答");
        assert_eq!(board.tasks[0].reports[1].body, "続きの返答");
        assert_eq!(board.tasks[1].state, tasks::TaskState::Closed);
        assert!(board.tasks[1].reports.is_empty());

        let status = fixture.call("status", json!({}));
        assert_eq!(status["name"], "課題");
        assert_eq!(status["goal"], "目標");
        assert_eq!(status["confirm_tasks"], false);
        assert_eq!(status["providers"], json!(["codex"]));
        assert_eq!(status["folders"], json!(fixture.project.folders.iter()
            .map(|folder| json!({"path":folder.path,"location":folder.location})).collect::<Vec<_>>()));
        assert_eq!(status["tasks"], json!([
            {
                "id":one["id"],"title":"一件目","state":"Open","provider":"codex",
                "account":"project-account","thread_id":one["thread_id"],"thread_state":"完了",
                "waiting_approval":false,"waiting_question":false,"last_reply":"続きの返答"
            },
            {
                "id":two["id"],"title":"二件目","state":"Closed","thread_id":two["thread_id"]
            }
        ]));
    }

    #[test]
    fn project_status_keeps_other_rows_when_a_task_history_cannot_be_read() {
        let fixture = Fixture::new(false);
        let broken = fixture.call("task_start", json!({"title":"読めない仕事","prompt":"/hold"}));
        let other = fixture.call("task_start", json!({"title":"別の仕事","prompt":"/two"}));
        let other_thread = ThreadId(other["thread_id"].as_str().unwrap().into());
        let reply = wait(
            &fixture.supervisor, fixture.home.path(),
            Wait { thread_id: other_thread.0, after_seq: Some(0), timeout_ms: Some(5000) },
            || true,
        ).unwrap();
        assert_eq!(reply["reason"], "turn_end");

        let broken_id = broken["thread_id"].as_str().unwrap();
        let log = hisyocode_core::events::log_path(fixture.home.path(), broken_id).unwrap();
        if log.exists() {
            std::fs::remove_file(&log).unwrap();
        }
        std::fs::create_dir(&log).unwrap();
        let rows = fixture.call("status", json!({}))["tasks"].as_array().unwrap().clone();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0]["id"], broken["id"]);
        assert_eq!(rows[0]["title"], "読めない仕事");
        assert_eq!(rows[0]["provider"], "codex");
        assert_eq!(rows[0]["thread_id"], broken_id);
        assert_eq!(rows[0]["last_reply"], Value::Null);
        assert_eq!(rows[1]["id"], other["id"]);
        assert_eq!(rows[1]["last_reply"], "別の仕事の返答");

        fixture.call("task_close", json!({"id":broken["id"]}));
        assert_eq!(fixture.call("status", json!({}))["tasks"][0], json!({
            "id":broken["id"],"title":"読めない仕事","state":"Closed","thread_id":broken_id
        }));
    }

    #[test]
    fn reopening_reports_only_the_new_reply_and_recloses_on_send_failure() {
        let fixture = Fixture::new(false);
        let _runner = fixture.runner();
        let started = fixture.call("task_start", json!({"title":"仕事","prompt":"/one"}));
        let args = |prompt| json!({"id":started["id"],"prompt":prompt});
        let board = fixture.wait_for(|board| board.tasks[0].reports.len() == 1);
        let task = &board.tasks[0];
        let thread = task.thread.as_ref().unwrap();
        assert_eq!(task.launch.folder, fixture.home.path());
        fixture.call("task_close", json!({"id":started["id"]}));
        fixture.supervisor.send(thread, "/closed").unwrap();
        let wait_after = |after_seq| wait(
            &fixture.supervisor, fixture.home.path(),
            Wait { thread_id: thread.0.clone(), after_seq: Some(after_seq), timeout_ms: Some(5000) },
            || true,
        ).unwrap();
        let closed_reply = wait_after(task.seen);
        assert_eq!(closed_reply["reason"], "turn_end");
        let cursor = closed_reply["next_seq"].as_u64().unwrap();
        fixture.supervisor.stop(thread).unwrap();
        assert_eq!(wait_after(cursor)["reason"], "exited");

        let error = fixture.invoke("task_send", &fixture.coordinator, args(" ")).unwrap_err();
        assert_eq!(error, "メッセージを入力");
        assert_eq!(fixture.board().tasks[0].state, tasks::TaskState::Closed);
        let resumed = fixture.call("task_send", args("/next"));
        assert_eq!(resumed["state"], "Open");
        assert_eq!(resumed["thread_id"], started["thread_id"]);
        let board = fixture.wait_for(|board| !board.tasks[0].reports.is_empty());
        assert_eq!(board.tasks[0].state, tasks::TaskState::Open);
        assert_eq!(board.tasks[0].reports.len(), 1);
        assert_eq!(board.tasks[0].reports[0].body, "続きの返答");
    }

    #[test]
    fn proposals_and_project_boundaries_are_enforced_through_mcp() {
        let fixture = Fixture::new(false);
        agent_projects::update(fixture.home.path(), &fixture.project.id, |project| {
            project.confirm_tasks = true;
        }).unwrap();
        let before = fixture.supervisor.list().len();
        let proposal = fixture.call("task_start", json!({"title":"提案","prompt":"/one"}));
        assert_eq!(proposal["state"], "Proposed");
        assert!(proposal.get("thread_id").is_none());
        assert_eq!(fixture.supervisor.list().len(), before);
        let status = fixture.call("status", json!({}));
        assert_eq!(status["confirm_tasks"], true);
        assert_eq!(status["tasks"][0]["id"], proposal["id"]);
        assert_eq!(status["tasks"][0]["thread_state"], Value::Null);
        let send = json!({"id":proposal["id"],"prompt":"/next"});
        assert_eq!(fixture.invoke("task_send", &fixture.coordinator, send.clone()).unwrap_err(), "まだ始めていません");

        let (_, member) = fixture.member(&fixture.project, false);
        for (name, args) in [
            ("status", json!({})),
            ("task_start", json!({"title":"仕事","prompt":"/one"})),
            ("task_send", send.clone()),
            ("task_close", json!({"id":proposal["id"]})),
        ] {
            assert_eq!(fixture.invoke(name, &member, args).unwrap_err(), PROJECT_COORDINATOR_CALLER);
        }

        let other = agent_projects::create(
            fixture.home.path(), "別の課題".into(), String::new(), String::new(), vec![],
        ).unwrap();
        let (_, outsider) = fixture.member(&other, true);
        assert_eq!(fixture.invoke("status", &outsider, json!({})).unwrap()["tasks"], json!([]));
        for (name, args) in [("task_send", send), ("task_close", json!({"id":proposal["id"]}))] {
            assert_eq!(fixture.invoke(name, &outsider, args).unwrap_err(), "仕事が見つかりません");
        }
        assert_eq!(fixture.board().tasks[0].state, tasks::TaskState::Proposed);
    }
}

#[cfg(test)]
mod work_split_tests {
    use super::*;

    #[test]
    fn mcp_work_split_summary_waits_for_parallel_and_blocked_steps() {
        use hisyocode_core::work_split::{self, Assignment, Plan, Proposal, State};
        let home = tempfile::tempdir().unwrap();
        let parent = ThreadKey("codex/parent".into());
        let item = Assignment {
            title: "Work".into(), task: "Do work".into(), provider: ProviderId("codex".into()),
            model: None, remote: None, folder: None, order: 1,
        };
        let mut plan = Plan::new(parent.clone(), "Request".into(), Proposal {
            instructions: String::new(), steps: vec![item; 3],
        });
        plan.start().unwrap();
        plan.steps[0].state = State::Failed;
        plan.steps[1].state = State::Approval;
        plan.steps[2].assignment.order = 2;
        work_split::save(home.path(), &plan).unwrap();
        assert!(work_split_values(home.path(), &parent).unwrap()[0]["summary"].is_null());
        work_split::update(home.path(), &plan.id, |saved| {
            saved.steps[1].state = State::Done;
            Ok(())
        }).unwrap();
        assert!(work_split_values(home.path(), &parent).unwrap()[0]["summary"].is_null());
        work_split::update(home.path(), &plan.id, |saved| {
            saved.stop();
            Ok(())
        }).unwrap();
        assert!(work_split_values(home.path(), &parent).unwrap()[0]["summary"].is_string());
    }

    #[test]
    fn linked_listing_includes_plans_started_from_this_desktop() {
        use hisyocode_core::work_split::{self, Plan, Proposal};
        let home = tempfile::tempdir().unwrap();
        let local = Plan::new(ThreadKey("@pc:h-parent".into()), "Local plan".into(), Proposal::default());
        let unrelated = Plan::new(ThreadKey("@other:h-parent".into()), "Other plan".into(), Proposal::default());
        work_split::save(home.path(), &local).unwrap();
        work_split::save(home.path(), &unrelated).unwrap();
        let remote: RemoteCall = Arc::new(|pc, scope, tool, args| {
            assert_eq!(pc, "pc");
            assert_eq!(scope, Scope::Read);
            assert_eq!(tool, "work_split_list");
            assert_eq!(args["thread_id"], "h-parent");
            Ok(json!({"plans":[{"plan":{"id":"remote"}}]}))
        });
        let result = call_external(&Supervisor::new(Vec::new()), home.path(), Scope::Read, "work_split_list",
            json!({"thread_id":"@pc:h-parent"}), Some(&remote), || true, None, None).unwrap();
        let plans = result["plans"].as_array().unwrap();
        assert_eq!(plans.len(), 2);
        assert_eq!(plans[0]["plan"]["id"], "remote");
        assert_eq!(plans[1]["plan"]["id"], json!(local.id));
    }
}

#[cfg(test)]
mod sender_tests {
    #[test]
    fn sender_name_prefixes_the_prompt() {
        assert_eq!(super::with_sender("やって".into(), Some("Claude")), "[Claude からの依頼]\nやって");
        assert_eq!(super::with_sender("やって".into(), Some(" ")), "やって");
        assert_eq!(super::with_sender("やって".into(), None), "やって");
    }
}

#[cfg(test)]
mod resume_permissions_tests {
    use super::*;

    #[test]
    fn cold_send_checks_saved_auto_before_starting_a_manual_process() {
        let auto = &PermissionMode::Auto;
        assert!(check_send_permission(Scope::Supervised, auto, None).is_err());
        assert!(check_send_permission(Scope::Supervised, auto, Some(&PermissionMode::AutoReview)).is_err());
        assert!(check_send_permission(Scope::Supervised, auto, Some(auto)).is_ok());
        assert!(check_send_permission(Scope::Supervised, auto, Some(&PermissionMode::FullAccess)).is_ok());
        assert!(check_send_permission(Scope::Supervised, &PermissionMode::Supervised, None).is_ok());
        assert!(check_send_permission(Scope::Full, auto, None).is_ok());
    }

    #[test]
    fn cold_mcp_send_preserves_auto_after_a_manual_connector_attempt() {
        assert_cold_mcp_send_preserves_permission("auto", PermissionMode::Auto);
    }

    #[test]
    fn cold_mcp_send_preserves_claude_full_access_after_a_manual_connector_attempt() {
        assert_cold_mcp_send_preserves_permission("full_access", PermissionMode::FullAccess);
    }

    fn assert_cold_mcp_send_preserves_permission(launch_mode: &str, mode: PermissionMode) {
        use hisyocode_core::agent::{FakeAdapter, FakeScript};
        let home = tempfile::tempdir().unwrap();
        let make_supervisor = || {
            let mut script = FakeScript::new("native");
            script.provider_id = Some("claude".into());
            let supervisor = Supervisor::new(vec![Arc::new(FakeAdapter::new(script))]);
            event_replay::persist_supervised(home.path().to_owned(), &supervisor);
            supervisor
        };
        let first = make_supervisor();
        let started = call(&first, home.path(), Scope::Full, "thread_launch", json!({
            "folder":home.path(), "provider":"claude", "permission_mode":launch_mode, "prompt":"before"
        }), || true, None).unwrap();
        let id = ThreadId(started["thread_id"].as_str().unwrap().to_owned());
        first.shutdown();
        let store = hisyocode_core::threads::MetaStore::load(home.path()).unwrap();
        assert_eq!(store.threads[&ThreadKey(format!("claude/{}", id.0))].permission_mode.as_ref(), Some(&mode));
        let mut meta = event_replay::load_meta(home.path(), &id.0).unwrap();
        meta.native_session_id = Some("resume-fixture".into());
        event_replay::save_meta(home.path(), &meta).unwrap();

        let after = make_supervisor();
        let args = json!({"thread_id":id,"prompt":"after"});
        let error = call(&after, home.path(), Scope::Supervised, "thread_send", args.clone(), || true, None).unwrap_err();
        assert!(error.contains("承認は手動"), "{error}");
        assert!(after.list().is_empty(), "the denied send must not start a manual process");
        call(&after, home.path(), Scope::Full, "thread_send", args, || true, None).unwrap();
        assert_eq!(after.start_meta(&id).unwrap().1.permission_mode, mode);
    }

    #[test]
    fn auto_review_launch_requires_full_scope_and_persists_the_codex_selection() {
        use hisyocode_core::agent::{FakeAdapter, FakeScript};
        let home = tempfile::tempdir().unwrap();
        let mut script = FakeScript::new("native");
        script.provider_id = Some("codex".into());
        let supervisor = Supervisor::new(vec![Arc::new(FakeAdapter::new(script))]);
        event_replay::persist_supervised(home.path().to_owned(), &supervisor);
        let args = json!({"folder": home.path(), "provider": "codex", "permission_mode": "auto_review", "prompt": "hello"});
        assert!(launch(&supervisor, home.path(), Scope::Supervised, parse(args.clone()).unwrap(), None).is_err());
        let started = launch(&supervisor, home.path(), Scope::Full, parse(args).unwrap(), None).unwrap();
        let id = started["thread_id"].as_str().unwrap();
        let store = hisyocode_core::threads::MetaStore::load(home.path()).unwrap();
        assert_eq!(store.threads[&ThreadKey(format!("codex/{id}"))].permission_mode, Some(PermissionMode::AutoReview));
    }

    #[test]
    fn explicit_launch_permission_is_filtered_by_provider_support() {
        use hisyocode_core::agent::{FakeAdapter, FakeScript};
        let home = tempfile::tempdir().unwrap();
        let launch_for = |provider: &str, permission_mode: &str| {
            let mut script = FakeScript::new("native");
            script.provider_id = Some(provider.into());
            let supervisor = Supervisor::new(vec![Arc::new(FakeAdapter::new(script))]);
            event_replay::persist_supervised(home.path().to_owned(), &supervisor);
            let started = launch(&supervisor, home.path(), Scope::Full, parse(json!({
                "folder":home.path(), "provider":provider, "permission_mode":permission_mode, "prompt":"hello"
            })).unwrap(), None).unwrap();
            let id = ThreadId(started["thread_id"].as_str().unwrap().to_owned());
            let mode = supervisor.start_meta(&id).unwrap().1.permission_mode;
            supervisor.shutdown();
            mode
        };

        assert_eq!(launch_for("grok", "auto"), PermissionMode::Supervised);
        assert_eq!(launch_for("claude", "full_access"), PermissionMode::FullAccess);
    }

    #[test]
    fn fresh_codex_full_access_is_saved_for_an_authorized_resume() {
        use hisyocode_core::agent::{FakeAdapter, FakeScript};
        let home = tempfile::tempdir().unwrap();
        let make_supervisor = |native_id| {
            let mut script = FakeScript::new(native_id);
            script.provider_id = Some("codex".into());
            let supervisor = Supervisor::new(vec![Arc::new(FakeAdapter::new(script))]);
            event_replay::persist_supervised(home.path().to_owned(), &supervisor);
            supervisor
        };
        let launch_full = |supervisor: &Supervisor| {
            let args = json!({
                "folder": home.path(), "provider": "codex",
                "permission_mode": "full_access", "prompt": "hello"
            });
            let started = call(supervisor, home.path(), Scope::Full, "thread_launch", args, || true, None).unwrap();
            ThreadId(started["thread_id"].as_str().unwrap().into())
        };
        let stop = |supervisor: &Supervisor, id: &ThreadId| {
            let (exited, wait_for_exit) = mpsc::channel();
            let target = id.clone();
            let subscription = supervisor.subscribe(Arc::new(move |event| {
                if event.thread_id == target && matches!(event.event, AgentEvent::Exited { .. }) {
                    let _ = exited.send(());
                }
            }));
            call(supervisor, home.path(), Scope::Supervised, "thread_stop", json!({"thread_id": id}), || true, None).unwrap();
            wait_for_exit.recv_timeout(Duration::from_secs(3)).unwrap();
            supervisor.unsubscribe(subscription);
        };

        let first = make_supervisor("target-native");
        let target = launch_full(&first);
        stop(&first, &target);
        first.shutdown();

        let supervisor = make_supervisor("caller-native");
        let saved_mode = || {
            let saved = event_replay::replay_with_supervisor(home.path(), &target.0, Some(&supervisor)).unwrap();
            visible_thread_permission(home.path(), &saved, Some(&target)).unwrap()
        };
        assert_eq!(saved_mode(), Some(PermissionMode::FullAccess));
        let sender = launch_full(&supervisor);
        let caller = supervisor.mcp_caller(&sender).unwrap();
        let send = |scope, caller| {
            // The message label is independent of the caller key.
            let args = json!({"thread_id": target, "prompt": "resume", "from": "PM"});
            call(&supervisor, home.path(), scope, "thread_send", args, || true, caller)
        };

        let error = send(Scope::Supervised, None).unwrap_err();
        assert!(error.contains("承認は手動"), "{error}");
        assert!(supervisor.start_meta(&target).is_none());
        send(Scope::Supervised, Some(&caller)).unwrap();
        let (_, params, _) = supervisor.start_meta(&target).unwrap();
        assert_eq!(params.resume_native_id.as_deref(), Some("target-native"));
        assert_eq!(params.permission_mode, PermissionMode::FullAccess);

        stop(&supervisor, &target);
        send(Scope::Full, None).unwrap();
        assert_eq!(supervisor.start_meta(&target).unwrap().1.permission_mode, PermissionMode::FullAccess);
        assert_eq!(saved_mode(), Some(PermissionMode::FullAccess));

        // Recreate a process left in manual mode with a still-saved full-access selection.
        stop(&supervisor, &target);
        let saved = event_replay::replay_with_supervisor(home.path(), &target.0, Some(&supervisor)).unwrap();
        let (params, seq) = event_replay::owned_start_params(
            home.path(), &target, &saved, PermissionMode::Supervised, &Default::default(), true,
        ).unwrap();
        supervisor.resume_owned(&ProviderId("codex".into()), params, target.clone(), seq).unwrap();
        let restricted_caller = supervisor.mcp_caller(&target).unwrap();
        let args = json!({"thread_id": sender, "prompt": "send from the resumed thread"});
        let error = call(&supervisor, home.path(), Scope::Supervised, "thread_send", args, || true, Some(&restricted_caller)).unwrap_err();
        assert!(error.contains("承認は手動"), "{error}");
    }

    #[test]
    fn supervised_caller_inherits_permission_for_launch_and_send() {
        use hisyocode_core::agent::{FakeAdapter, FakeScript};
        let home = tempfile::tempdir().unwrap();
        let mut script = FakeScript::new("native");
        script.provider_id = Some("claude".into());
        let supervisor = Supervisor::new(vec![Arc::new(FakeAdapter::new(script))]);
        event_replay::persist_supervised(home.path().to_owned(), &supervisor);
        let provider = ProviderId("claude".into());
        let parent = supervisor.start(&provider, StartParams {
            project: None,
            side_session: false, account_profile: None, cwd: home.path().to_owned(), location: Location::Native,
            additional_folders: Vec::new(), model: None, effort: None,
            permission_mode: PermissionMode::Auto, initial_prompt: None, resume_native_id: None,
            service_tier: None, fork_from_native_id: None,
        }).unwrap();
        let project = hisyocode_core::agent_projects::create(
            home.path(), "課題".into(), "".into(), "共通の指示".into(), vec![],
        ).unwrap();
        let parent_key = ThreadKey::for_runtime(provider.as_str(), &parent.0);
        hisyocode_core::agent_projects::set_project(home.path(), &parent_key, Some(project.id.clone())).unwrap();
        let caller = supervisor.mcp_caller(&parent).unwrap();
        let launch_args = |permission_mode| {
            let mut args = json!({"folder":home.path(), "provider":"claude", "prompt":"hello"});
            if let Some(mode) = permission_mode { args["permission_mode"] = json!(mode); }
            args
        };
        let started = call(&supervisor, home.path(), Scope::Supervised, "thread_launch", launch_args(None), || true, Some(&caller)).unwrap();
        let child = ThreadId(started["thread_id"].as_str().unwrap().to_owned());
        assert_eq!(supervisor.start_meta(&child).unwrap().1.permission_mode, PermissionMode::Auto);
        let child_key = ThreadKey::for_runtime(provider.as_str(), &child.0);
        assert_eq!(hisyocode_core::agent_projects::project_of(home.path(), &child_key).unwrap(), Some(project.id));
        let launched_by = |key: &ThreadKey| hisyocode_core::threads::MetaStore::load(home.path()).unwrap()
            .threads.get(key).and_then(|meta| meta.launched_by.clone());
        assert_eq!(launched_by(&child_key), Some(parent_key));
        let info = live_thread(&supervisor, &child).unwrap();
        assert!(info.parent.is_none() && !info.delegated);
        let standalone = call(&supervisor, home.path(), Scope::Supervised, "thread_launch", launch_args(None), || true, None).unwrap();
        let standalone = ThreadId(standalone["thread_id"].as_str().unwrap().to_owned());
        assert_eq!(supervisor.start_meta(&standalone).unwrap().1.permission_mode, PermissionMode::Supervised);
        let standalone_key = ThreadKey::for_runtime(provider.as_str(), &standalone.0);
        assert_eq!(hisyocode_core::agent_projects::project_of(home.path(), &standalone_key).unwrap(), None);
        assert_eq!(launched_by(&standalone_key), None);
        assert!(call(&supervisor, home.path(), Scope::Supervised, "thread_launch", launch_args(Some("full_access")), || true, Some(&caller)).is_err());
        assert!(call(&supervisor, home.path(), Scope::Supervised, "thread_send", json!({"thread_id":child,"prompt":"again"}), || true, Some(&caller)).is_ok());
    }

    #[test]
    fn launch_without_mode_inherits_the_previous_thread_for_the_same_target_only() {
        use hisyocode_core::agent::{FakeAdapter, FakeScript};
        let home = tempfile::tempdir().unwrap();
        let folder = home.path().join("game");
        let other_folder = home.path().join("other");
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::create_dir_all(&other_folder).unwrap();
        let make_supervisor = |provider: &str| {
            let mut script = FakeScript::new("native");
            script.provider_id = Some(provider.into());
            let supervisor = Supervisor::new(vec![Arc::new(FakeAdapter::new(script))]);
            event_replay::persist_supervised(home.path().to_owned(), &supervisor);
            supervisor
        };
        let launch_with = |supervisor: &Supervisor, scope, args: Value, caller: Option<&str>| {
            // 起動の順がイベントの時刻に表れるよう、同じミリ秒に重ねない。
            std::thread::sleep(Duration::from_millis(5));
            let started = call(supervisor, home.path(), scope, "thread_launch", args, || true, caller).unwrap();
            let id = ThreadId(started["thread_id"].as_str().unwrap().to_owned());
            let mode = supervisor.start_meta(&id).unwrap().1.permission_mode;
            // 起動時のイベントが記録されてから次へ進む。「毎回確認」では最初の依頼のターンが終わるまで。
            let settled = |event: &AgentEvent| if mode == PermissionMode::Supervised {
                matches!(event, AgentEvent::TurnCompleted { .. })
            } else {
                matches!(event, AgentEvent::Started { .. })
            };
            let deadline = Instant::now() + Duration::from_secs(5);
            while !supervisor.events_since(&id, 0).unwrap().events.iter().any(|entry| settled(&entry.event)) {
                assert!(Instant::now() < deadline, "the launch events did not arrive");
                std::thread::sleep(Duration::from_millis(5));
            }
            (id, mode)
        };
        // 画面で承認方法を変えたときと同じく、スレッドの設定に保存する。
        let save_mode = |id: &ThreadId, mode: PermissionMode| {
            hisyocode_core::threads::MetaStore::edit_saved(home.path(), |store| {
                let meta = store.threads.entry(ThreadKey::for_runtime("claude", &id.0)).or_default();
                meta.permission_mode = Some(mode);
                meta.changed_at = hisyocode_core::storage::now_ms();
                ((), true)
            }).unwrap();
        };
        let claude = make_supervisor("claude");
        let args = |folder: &Path| json!({"folder":folder, "provider":"claude", "prompt":"hello"});

        // 前回がなければ既存の初期値。
        let (oldest, mode) = launch_with(&claude, Scope::Full, args(&folder), None);
        assert_eq!(mode, PermissionMode::Supervised);
        // 本人があとから全許可に変えたスレッドが前回値になる。
        save_mode(&oldest, PermissionMode::FullAccess);
        let (_, mode) = launch_with(&claude, Scope::Full, args(&folder), None);
        assert_eq!(mode, PermissionMode::FullAccess, "same target inherits the previous thread");

        // 明示した指定が前回値より優先される。
        let mut explicit = args(&folder);
        explicit["permission_mode"] = json!("supervised");
        assert_eq!(launch_with(&claude, Scope::Full, explicit, None).1, PermissionMode::Supervised);
        // 一番新しい1件だけを見る。古いスレッドの設定をあとから変えても、新しいスレッドが優先される。
        save_mode(&oldest, PermissionMode::Auto);
        assert_eq!(launch_with(&claude, Scope::Full, args(&folder), None).1, PermissionMode::Supervised,
            "the newest thread wins over an older edited one");

        let mut full = args(&folder);
        full["permission_mode"] = json!("full_access");
        assert_eq!(launch_with(&claude, Scope::Full, full, None).1, PermissionMode::FullAccess);
        // 古いスレッドがあとから終了しても、終了は会話の動きに数えない。
        call(&claude, home.path(), Scope::Full, "thread_stop", json!({"thread_id":oldest}), || true, None).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while !claude.events_since(&oldest, 0).unwrap().events.iter()
            .any(|entry| matches!(entry.event, AgentEvent::Exited { .. }))
        {
            assert!(Instant::now() < deadline, "the old thread did not exit");
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(launch_with(&claude, Scope::Full, args(&folder), None).1, PermissionMode::FullAccess,
            "an old thread that exits later stays older");
        // 古いスレッドを開き直しただけでは、会話が動いたことにならない。
        let saved = event_replay::replay_with_supervisor(home.path(), &oldest.0, Some(&claude)).unwrap();
        let (params, seq) = event_replay::owned_start_params(
            home.path(), &oldest, &saved, PermissionMode::Auto, &Default::default(), true,
        ).unwrap();
        claude.resume_owned(&ProviderId("claude".into()), params, oldest.clone(), seq).unwrap();
        std::thread::sleep(Duration::from_millis(20));
        assert_eq!(launch_with(&claude, Scope::Full, args(&folder), None).1, PermissionMode::FullAccess,
            "a reopened old thread stays older");

        // 別のフォルダ・アカウントには引き継がない。
        assert_eq!(launch_with(&claude, Scope::Full, args(&other_folder), None).1, PermissionMode::Supervised);
        let mut other_account = args(&folder);
        other_account["account"] = json!("work");
        assert_eq!(launch_with(&claude, Scope::Full, other_account, None).1, PermissionMode::Supervised);
        // 別の場所（WSL）はこの PC で起動できないので、解決だけを確かめる。
        assert_eq!(hisyocode_core::agent::launch::previous_permission(
            &claude, home.path(), "claude", &folder, &Location::Wsl { distro: "Ubuntu".into() }, None,
        ), None, "another machine location is isolated");
        assert_eq!(hisyocode_core::agent::launch::previous_permission(
            &claude, home.path(), "claude", &folder, &Location::Native, None,
        ), Some(PermissionMode::FullAccess));

        // 呼び出し元のスレッドがあれば、その承認方法が優先される。
        let start_parent = |mode: PermissionMode| claude.start(&ProviderId("claude".into()), StartParams {
            project: None, side_session: false, account_profile: None, cwd: other_folder.clone(), location: Location::Native,
            additional_folders: Vec::new(), model: None, effort: None,
            permission_mode: mode, initial_prompt: None, resume_native_id: None,
            service_tier: None, fork_from_native_id: None,
        }).unwrap();
        let parent = start_parent(PermissionMode::Auto);
        let caller = claude.mcp_caller(&parent).unwrap();
        assert_eq!(launch_with(&claude, Scope::Full, args(&folder), Some(&caller)).1, PermissionMode::Auto);
        // 他の PC へ送る起動には呼び出し元が届かないので、呼び出し元があれば「毎回確認」を付けて送る。
        let forwarded = Arc::new(std::sync::Mutex::new(Vec::new()));
        let sent = forwarded.clone();
        let remote: RemoteCall = Arc::new(move |_, _, _, args| {
            sent.lock().unwrap().push(args["permission_mode"].clone());
            Ok(json!({"thread_id":"h-remote"}))
        });
        let remote_args = |mode: Option<&str>| {
            let mut args = json!({"remote":"pc", "folder":"/work", "provider":"claude", "prompt":"hello"});
            if let Some(mode) = mode { args["permission_mode"] = json!(mode); }
            args
        };
        for (mode, caller) in [(None, Some(caller.as_str())), (None, None), (Some("auto"), Some(caller.as_str()))] {
            call_external(&claude, home.path(), Scope::Full, "thread_launch", remote_args(mode), Some(&remote), || true, caller, None).unwrap();
        }
        assert_eq!(*forwarded.lock().unwrap(), vec![json!("supervised"), Value::Null, json!("auto")]);
        // 呼び出し元の全許可が実際には効いていないときは、前回の全許可も引き継がない。
        let withheld = start_parent(PermissionMode::Supervised);
        save_mode(&withheld, PermissionMode::FullAccess);
        let caller = claude.mcp_caller(&withheld).unwrap();
        assert_eq!(launch_with(&claude, Scope::Full, args(&folder), Some(&caller)).1, PermissionMode::Supervised);

        // 「操作（承認は手動）」の接続は全許可を引き継がず、エラーにもしない。
        let mut full = args(&folder);
        full["permission_mode"] = json!("full_access");
        launch_with(&claude, Scope::Full, full, None);
        assert_eq!(launch_with(&claude, Scope::Supervised, args(&folder), None).1, PermissionMode::Supervised);
        claude.shutdown();

        // 別のプロバイダーには引き継がない。
        let codex = make_supervisor("codex");
        let codex_args = json!({"folder":folder, "provider":"codex", "prompt":"hello"});
        assert_eq!(launch_with(&codex, Scope::Full, codex_args, None).1, PermissionMode::Supervised);
    }
}

#[cfg(test)]
mod archive_tests {
    use super::*;

    fn fixture() -> (tempfile::TempDir, Supervisor) {
        use hisyocode_core::agent::{FakeAdapter, FakeScript};
        let home = tempfile::tempdir().unwrap();
        let mut script = FakeScript::new("native");
        script.provider_id = Some("codex".into());
        let supervisor = Supervisor::new(vec![Arc::new(FakeAdapter::new(script))]);
        event_replay::persist_supervised(home.path().to_owned(), &supervisor);
        (home, supervisor)
    }

    fn launch_thread(supervisor: &Supervisor, home: &Path) -> String {
        call(supervisor, home, Scope::Full, "thread_launch", json!({
            "folder":home, "provider":"codex", "permission_mode":"supervised", "prompt":"hello"
        }), || true, None).unwrap()["thread_id"].as_str().unwrap().to_owned()
    }

    #[test]
    fn archive_tools_are_registered_as_supervised() {
        for name in ["thread_archive", "thread_unarchive", "thread_pin", "thread_unpin"] {
            assert_eq!(TOOLS.iter().find(|tool| tool.name == name).unwrap().scope, Scope::Supervised);
            assert_eq!(schema(name)["required"], json!(["thread_id"]));
        }
    }

    #[test]
    fn local_archive_identifies_only_the_callers_own_thread() {
        use crate::phone_sidebar::{Edit, PhoneSidebar};
        let (home, supervisor) = fixture();
        let target = launch_thread(&supervisor, home.path());
        let other = launch_thread(&supervisor, home.path());
        let caller = supervisor.mcp_caller(&ThreadId(target.clone())).unwrap();
        let other_caller = supervisor.mcp_caller(&ThreadId(other)).unwrap();
        let sidebar = PhoneSidebar::default();
        for (caller, expected) in [(Some(caller.as_str()), true), (Some(other_caller.as_str()), false), (None, false)] {
            std::thread::scope(|scope| {
                let request = scope.spawn(|| call_external(&supervisor, home.path(), Scope::Supervised,
                    "thread_archive", json!({"thread_id":target}), None, || true, caller, Some(&sidebar)));
                while !request.is_finished() {
                    sidebar.apply_edits(|key, edit, reply| {
                        assert_eq!(key, ThreadKey(format!("codex/{target}")));
                        assert!(matches!(edit, Edit::McpArchive { own_thread } if own_thread == expected));
                        reply.complete(Ok(()));
                        Ok(())
                    });
                    std::thread::park_timeout(Duration::from_millis(1));
                }
                assert_eq!(request.join().unwrap().unwrap(), json!({"ok":true}));
            });
        }
        supervisor.shutdown();
    }

    #[test]
    fn archive_and_unarchive_round_trip() {
        use hisyocode_core::{agent::{FakeAdapter, FakeScript}, threads::Placement};
        use crate::phone_sidebar::{Edit, PhoneSidebar};
        let home = tempfile::tempdir().unwrap();
        let mut script = FakeScript::new("native");
        script.provider_id = Some("codex".into());
        let supervisor = Supervisor::new(vec![Arc::new(FakeAdapter::new(script))]);
        event_replay::persist_supervised(home.path().to_owned(), &supervisor);
        let started = launch(&supervisor, home.path(), Scope::Full, parse(json!({
            "folder":home.path(), "provider":"codex", "permission_mode":"supervised", "prompt":"hello"
        })).unwrap(), None).unwrap();
        let id = started["thread_id"].as_str().unwrap().to_owned();
        let key = ThreadKey(format!("codex/{id}"));

        let sidebar = PhoneSidebar::default();
        let result = std::thread::scope(|scope| {
            let request = scope.spawn(|| call_linked(&supervisor, home.path(), json!({"scope":"supervised",
                "tool":"thread_archive", "arguments":{"thread_id":id}}), || true, Some(&sidebar)));
            while !request.is_finished() {
                sidebar.apply_edits(|received, edit, reply| {
                    assert_eq!(received, key);
                    assert!(matches!(edit, Edit::McpArchive { own_thread: false }));
                    reply.complete(Ok(()));
                    Ok(())
                });
                std::thread::park_timeout(std::time::Duration::from_millis(1));
            }
            request.join().unwrap()
        });
        result.unwrap();
        let store = hisyocode_core::threads::MetaStore::load(home.path()).unwrap();
        assert!(!matches!(store.threads.get(&key).map(|meta| &meta.placement), Some(Placement::Archived { .. })));
        assert_eq!(call_linked(&supervisor, home.path(), json!({"scope":"read", "tool":"thread_archive",
            "arguments":{"thread_id":id}}), || true, Some(&sidebar)).unwrap_err(), "権限がありません");
        assert_eq!(call_linked(&supervisor, home.path(), json!({"scope":"supervised", "tool":"thread_archive",
            "arguments":{"thread_id":"h-missing"}}), || true, Some(&sidebar)).unwrap_err(), "スレッドが見つかりません");
        let after_rejections = hisyocode_core::threads::MetaStore::load(home.path()).unwrap();
        assert_eq!(after_rejections.threads, store.threads);

        hisyocode_core::threads::MetaStore::edit_saved(home.path(), |store| {
            let undo = store.archive(key.clone(), 1);
            ((), store.threads.get(&key) != undo.previous.as_ref())
        }).unwrap();
        call(&supervisor, home.path(), Scope::Supervised, "thread_unarchive", json!({"thread_id":id}), || true, None).unwrap();
        let store = hisyocode_core::threads::MetaStore::load(home.path()).unwrap();
        assert_eq!(store.threads[&key].placement, Placement::Active);
        assert!(call(&supervisor, home.path(), Scope::Supervised, "thread_unarchive", json!({"thread_id":id}), || true, None).is_err());

        let before = store.threads.len();
        assert!(call(&supervisor, home.path(), Scope::Supervised, "thread_archive", json!({"thread_id":"h-missing"}), || true, None).is_err());
        let after = hisyocode_core::threads::MetaStore::load(home.path()).unwrap();
        assert_eq!(after.threads.len(), before);
        supervisor.shutdown();
    }

    #[test]
    fn pin_and_unpin_share_the_desktop_pin_state() {
        let (home, supervisor) = fixture();
        let id = launch_thread(&supervisor, home.path());
        let other = launch_thread(&supervisor, home.path());
        let key = ThreadKey(format!("codex/{id}"));
        let other_key = ThreadKey(format!("codex/{other}"));
        let pinned = |id: &str| call(&supervisor, home.path(), Scope::Read, "thread_read", json!({"thread_id":id}), || true, None)
            .unwrap()["pinned"].as_bool().unwrap();

        assert_eq!(call_linked(&supervisor, home.path(), json!({"scope":"supervised", "tool":"thread_pin",
            "arguments":{"thread_id":id}}), || true, None).unwrap(), json!({"ok":true}));
        assert!(pinned(&id));
        call(&supervisor, home.path(), Scope::Supervised, "thread_unpin", json!({"thread_id":id}), || true, None).unwrap();
        assert!(!pinned(&id));
        assert_eq!(call_linked(&supervisor, home.path(), json!({"scope":"read", "tool":"thread_pin",
            "arguments":{"thread_id":id}}), || true, None).unwrap_err(), "権限がありません");
        assert!(!pinned(&id));

        call(&supervisor, home.path(), Scope::Supervised, "thread_pin", json!({"thread_id":id}), || true, None).unwrap();
        call(&supervisor, home.path(), Scope::Supervised, "thread_pin", json!({"thread_id":id}), || true, None).unwrap();
        let first = hisyocode_core::threads::MetaStore::load(home.path()).unwrap().threads[&key].pin;
        assert!(first.is_some());
        // デスクトップで付けたピンも MCP から外せる。
        hisyocode_core::threads::MetaStore::edit_saved(home.path(), |store| {
            store.change_pin(other_key.clone(), hisyocode_core::threads::ThreadPin::Pin, 1);
            ((), true)
        }).unwrap();
        assert!(pinned(&other));
        let rows = call(&supervisor, home.path(), Scope::Read, "thread_list", json!({}), || true, None).unwrap();
        assert!(rows["threads"].as_array().unwrap().iter().all(|row| row["pinned"] == true));
        call_linked(&supervisor, home.path(), json!({"scope":"supervised", "tool":"thread_unpin",
            "arguments":{"thread_id":other}}), || true, None).unwrap();
        let store = hisyocode_core::threads::MetaStore::load(home.path()).unwrap();
        assert_eq!(store.threads[&key].pin, first);
        assert_eq!(store.threads[&other_key].pin, None);

        let before = store.threads.len();
        assert!(call(&supervisor, home.path(), Scope::Supervised, "thread_pin", json!({"thread_id":"h-missing"}), || true, None).is_err());
        assert_eq!(hisyocode_core::threads::MetaStore::load(home.path()).unwrap().threads.len(), before);
        supervisor.shutdown();
    }

    #[test]
    fn list_and_read_report_pin_archive_and_filter_archived_threads() {
        let (home, supervisor) = fixture();
        let pinned_id = launch_thread(&supervisor, home.path());
        let archived_id = launch_thread(&supervisor, home.path());
        let pinned_key = ThreadKey(format!("codex/{pinned_id}"));
        let archived_key = ThreadKey(format!("codex/{archived_id}"));
        hisyocode_core::threads::MetaStore::edit_saved(home.path(), |store| {
            store.pin(pinned_key.clone(), 1);
            store.archive(archived_key.clone(), 1);
            ((), true)
        }).unwrap();

        for args in [json!({}), json!({"include_archived":false})] {
            let threads = call(&supervisor, home.path(), Scope::Read, "thread_list", args, || true, None).unwrap();
            let rows = threads["threads"].as_array().unwrap();
            assert_eq!(rows.len(), 1);
            assert_eq!(rows[0]["thread_id"], pinned_id);
            assert_eq!(rows[0]["pinned"], true);
            assert_eq!(rows[0]["archived"], false);
        }
        let threads = call(&supervisor, home.path(), Scope::Read, "thread_list", json!({"include_archived":true}), || true, None).unwrap();
        let rows = threads["threads"].as_array().unwrap();
        assert_eq!(rows.len(), 2);
        let archived = rows.iter().find(|row| row["thread_id"] == archived_id).unwrap();
        assert_eq!(archived["archived"], true);
        assert_eq!(archived["pinned"], false);

        for (id, pinned, archived) in [(&pinned_id, true, false), (&archived_id, false, true)] {
            let result = call(&supervisor, home.path(), Scope::Read, "thread_read", json!({"thread_id":id}), || true, None).unwrap();
            assert_eq!(result["pinned"], pinned);
            assert_eq!(result["archived"], archived);
        }
        supervisor.shutdown();
    }

    #[test]
    fn list_stays_in_the_callers_project_even_from_an_outside_folder() {
        use hisyocode_core::agent_projects;
        let (home, supervisor) = fixture();
        let home = home.path();
        let start = |folder: &str| {
            let folder = home.join(folder);
            std::fs::create_dir_all(&folder).unwrap();
            call(&supervisor, home, Scope::Full, "thread_launch", json!({
                "folder":folder, "provider":"codex", "permission_mode":"supervised", "prompt":"hello"
            }), || true, None).unwrap()["thread_id"].as_str().unwrap().to_owned()
        };
        let project = |name: &str, folder: &str| agent_projects::create(home, name.into(), "".into(), "".into(), vec![
            agent_projects::ProjectFolder { location: Location::Native, remote: None, path: home.join(folder).display().to_string() },
        ]).unwrap();
        let (mine, other) = (project("企画", "plan"), project("別件", "other"));
        // 呼び出し元はプロジェクトのフォルダの外で動き、`stray` は同じフォルダにいるが所属がない。
        let (caller, member, outsider, stray) = (start("api"), start("plan"), start("other"), start("plan"));
        for (id, project) in [(&caller, &mine), (&member, &mine), (&outsider, &other)] {
            agent_projects::set_project(home, &ThreadKey(format!("codex/{id}")), Some(project.id.clone())).unwrap();
        }
        let list = |args: Value, from: Option<&String>| {
            let key = from.map(|id| supervisor.mcp_caller(&ThreadId(id.clone())).unwrap());
            let result = call(&supervisor, home, Scope::Read, "thread_list", args, || true, key.as_deref())?;
            Ok::<_, String>(result["threads"].as_array().unwrap().iter().map(|row| {
                (row["thread_id"].as_str().unwrap().to_owned(), row["project_name"].as_str().map(str::to_owned))
            }).collect::<std::collections::BTreeMap<_, _>>())
        };
        let rows = |threads: &[(&String, Option<&str>)]| threads.iter()
            .map(|(id, project)| ((*id).clone(), project.map(str::to_owned))).collect::<std::collections::BTreeMap<_, _>>();
        let in_mine = rows(&[(&caller, Some("企画")), (&member, Some("企画"))]);
        let everything = rows(&[(&caller, Some("企画")), (&member, Some("企画")), (&outsider, Some("別件")), (&stray, None)]);

        assert_eq!(list(json!({}), Some(&caller)).unwrap(), in_mine);
        assert_eq!(list(json!({"project":"all"}), Some(&caller)).unwrap(), everything);
        assert_eq!(list(json!({"project":"別件"}), Some(&caller)).unwrap(), rows(&[(&outsider, Some("別件"))]));
        assert_eq!(list(json!({"project":mine.id}), Some(&outsider)).unwrap(), in_mine);
        assert_eq!(list(json!({}), Some(&stray)).unwrap(), everything);
        assert_eq!(list(json!({}), None).unwrap(), everything);
        assert_eq!(list(json!({"project":"なし"}), Some(&caller)).unwrap_err(), "プロジェクト「なし」が見つかりません");
        supervisor.shutdown();
    }

    #[test]
    fn archive_tool_updates_default_and_inclusive_lists() {
        use crate::phone_sidebar::{Edit, PhoneSidebar};
        let (home, supervisor) = fixture();
        let id = launch_thread(&supervisor, home.path());
        let key = ThreadKey(format!("codex/{id}"));
        let sidebar = PhoneSidebar::default();
        let result = std::thread::scope(|scope| {
            let request = scope.spawn(|| call_linked(&supervisor, home.path(), json!({"scope":"supervised",
                "tool":"thread_archive", "arguments":{"thread_id":id}}), || true, Some(&sidebar)));
            while !request.is_finished() {
                sidebar.apply_edits(|received, edit, reply| {
                    assert_eq!(received, key);
                    assert!(matches!(edit, Edit::McpArchive { own_thread: false }));
                    hisyocode_core::threads::MetaStore::edit_saved(home.path(), |store| {
                        let undo = store.archive(key.clone(), 1);
                        ((), store.threads.get(&key) != undo.previous.as_ref())
                    }).unwrap();
                    reply.complete(Ok(()));
                    Ok(())
                });
                std::thread::park_timeout(Duration::from_millis(1));
            }
            request.join().unwrap()
        });
        result.unwrap();
        let default = call(&supervisor, home.path(), Scope::Read, "thread_list", json!({}), || true, None).unwrap();
        assert!(default["threads"].as_array().unwrap().is_empty());
        let inclusive = call(&supervisor, home.path(), Scope::Read, "thread_list", json!({"include_archived":true}), || true, None).unwrap();
        assert_eq!(inclusive["threads"][0]["thread_id"], id);
        assert_eq!(inclusive["threads"][0]["archived"], true);
        supervisor.shutdown();
    }

    #[test]
    fn list_and_read_report_model_effort_and_account() {
        let (home, supervisor) = fixture();
        let id = launch_thread(&supervisor, home.path());
        supervisor.shutdown();
        let accounts = hisyocode_core::account_profiles::AccountHome::for_location(home.path(), &Location::Native).unwrap();
        accounts.create("codex", "work").unwrap();
        accounts.set_label("codex", Some("work"), "仕事用").unwrap();
        hisyocode_core::threads::MetaStore::edit_saved(home.path(), |store| {
            store.threads.entry(ThreadKey(format!("codex/{id}"))).or_default().effort = Some("high".into());
            ((), true)
        }).unwrap();
        let (_, supervisor) = fixture();
        for (account, name) in [(None, "既定のアカウント"), (Some("work"), "仕事用")] {
            let mut meta = event_replay::load_meta(home.path(), &id).unwrap();
            meta.model = Some("gpt-6.3-astra".into());
            meta.account_profile = account.map(str::to_owned);
            event_replay::save_meta(home.path(), &meta).unwrap();
            let listed = call(&supervisor, home.path(), Scope::Read, "thread_list", json!({}), || true, None).unwrap();
            let read = call(&supervisor, home.path(), Scope::Read, "thread_read", json!({"thread_id":id}), || true, None).unwrap();
            assert_eq!(listed["threads"][0]["model"], "gpt-6.3-astra");
            assert_eq!(read["model"]["model"], "gpt-6.3-astra");
            for row in [&listed["threads"][0], &read] {
                assert_eq!(row["effort"], "high");
                assert_eq!(row["account"], json!(account));
                assert_eq!(row["account_name"], name);
            }
        }
        supervisor.shutdown();
    }

    #[test]
    fn list_and_read_use_sidebar_title_precedence() {
        let (home, supervisor) = fixture();
        let manual_id = launch_thread(&supervisor, home.path());
        let generated_id = launch_thread(&supervisor, home.path());
        let manual_key = ThreadKey(format!("codex/{manual_id}"));
        let generated_key = ThreadKey(format!("codex/{generated_id}"));
        hisyocode_core::threads::MetaStore::edit_saved(home.path(), |store| {
            store.set_title(manual_key.clone(), "手動の名前", 1);
            store.threads.entry(generated_key.clone()).or_default().generated_title.title = Some("生成した名前".into());
            ((), true)
        }).unwrap();
        let listed = call(&supervisor, home.path(), Scope::Read, "thread_list", json!({}), || true, None).unwrap();
        for (id, expected) in [(&manual_id, "手動の名前"), (&generated_id, "生成した名前")] {
            let row = listed["threads"].as_array().unwrap().iter().find(|row| row["thread_id"] == *id).unwrap();
            assert_eq!(row["title"], expected);
            let result = call(&supervisor, home.path(), Scope::Read, "thread_read", json!({"thread_id":id}), || true, None).unwrap();
            assert_eq!(result["title"], expected);
        }
        supervisor.shutdown();
    }
}

#[cfg(test)]
mod thread_rename_tests {
    use super::*;

    struct PermissionAdapter {
        provider: ProviderId,
        inner: hisyocode_core::agent::FakeAdapter,
    }

    impl PermissionAdapter {
        fn new(script: hisyocode_core::agent::FakeScript) -> Self {
            Self {
                provider: ProviderId(script.provider_id.clone().unwrap_or_else(|| "fake".into())),
                inner: hisyocode_core::agent::FakeAdapter::new(script),
            }
        }
    }

    impl hisyocode_core::agent::Adapter for PermissionAdapter {
        fn id(&self) -> ProviderId { self.provider.clone() }
        fn capabilities(&self) -> hisyocode_core::agent::Capabilities { self.inner.capabilities() }
        fn probe(&self) -> hisyocode_core::agent::Availability { self.inner.probe() }
        fn start(
            &self,
            params: hisyocode_core::agent::StartParams,
            events: std::sync::mpsc::Sender<AgentEvent>,
        ) -> Result<Box<dyn hisyocode_core::agent::Live>, hisyocode_core::agent::AgentError> {
            self.inner.start(params, events).map(|live| Box::new(PermissionLive(live)) as _)
        }
    }

    struct PermissionLive(Box<dyn hisyocode_core::agent::Live>);

    impl hisyocode_core::agent::Live for PermissionLive {
        fn native_session_id(&self) -> Option<String> { self.0.native_session_id() }
        fn send(&self, text: &str) -> Result<(), hisyocode_core::agent::AgentError> { self.0.send(text) }
        fn steer(&self, text: &str) -> Result<(), hisyocode_core::agent::AgentError> { self.0.steer(text) }
        fn interrupt(&self) -> Result<(), hisyocode_core::agent::AgentError> { self.0.interrupt() }
        fn respond(&self, id: &str, decision: hisyocode_core::agent::ApprovalDecision) -> Result<(), hisyocode_core::agent::AgentError> {
            self.0.respond(id, decision)
        }
        fn stop(&self) -> Result<(), hisyocode_core::agent::AgentError> { self.0.stop() }
        fn set_permission_mode(&self, _mode: &PermissionMode) -> Result<(), hisyocode_core::agent::AgentError> { Ok(()) }
    }

    fn fixture() -> (tempfile::TempDir, Supervisor) {
        use hisyocode_core::agent::FakeScript;
        let home = tempfile::tempdir().unwrap();
        let mut script = FakeScript::new("native");
        script.provider_id = Some("codex".into());
        let supervisor = Supervisor::new(vec![Arc::new(PermissionAdapter::new(script))]);
        event_replay::persist_supervised(home.path().to_owned(), &supervisor);
        (home, supervisor)
    }

    fn launch_thread(supervisor: &Supervisor, home: &Path, title: Option<&str>) -> String {
        let mut args = json!({"folder":home, "provider":"codex", "permission_mode":"supervised", "prompt":"hello"});
        if let Some(title) = title { args["title"] = json!(title); }
        call(supervisor, home, Scope::Full, "thread_launch", args, || true, None).unwrap()["thread_id"]
            .as_str().unwrap().to_owned()
    }

    #[test]
    fn mcp_thread_rename_tool_is_supervised_and_requires_thread_id_and_title() {
        assert_eq!(TOOLS.iter().find(|tool| tool.name == "thread_rename").unwrap().scope, Scope::Supervised);
        assert_eq!(schema("thread_rename")["required"], json!(["thread_id", "title"]));
        assert_eq!(schema("thread_rename")["properties"]["title"]["maxLength"], 200);
    }

    #[test]
    fn full_send_repairs_a_live_runtime_that_lost_its_saved_mode() {
        let (home, supervisor) = fixture();
        let id = ThreadId(launch_thread(&supervisor, home.path(), None));
        call(&supervisor, home.path(), Scope::Full, "thread_set_permission",
            json!({"thread_id":id,"permission_mode":"auto_review"}), || true, None).unwrap();
        supervisor.set_permission_mode(&id, &PermissionMode::Supervised).unwrap();
        let mode = || supervisor.start_meta(&id).unwrap().1.permission_mode;
        assert_eq!(mode(), PermissionMode::Supervised);
        let send = |scope| call(&supervisor, home.path(), scope, "thread_send", json!({"thread_id":id,"prompt":"続き"}), || true, None);
        assert!(send(Scope::Supervised).is_err());
        assert_eq!(mode(), PermissionMode::Supervised);
        send(Scope::Full).unwrap();
        assert_eq!(mode(), PermissionMode::AutoReview);
        supervisor.shutdown();
    }

    #[test]
    fn mcp_thread_set_permission_is_registered_and_checks_scope_and_arguments() {
        assert_eq!(TOOLS.iter().find(|tool| tool.name == "thread_set_permission").unwrap().scope, Scope::Supervised);
        assert_eq!(schema("thread_set_permission")["required"], json!(["thread_id", "permission_mode"]));
        let (home, supervisor) = fixture();
        let id = launch_thread(&supervisor, home.path(), None);
        let args = json!({"thread_id":id,"permission_mode":"supervised"});
        assert_eq!(call_linked(&supervisor, home.path(), json!({"scope":"read","tool":"thread_set_permission","arguments":args.clone()}), || true, None).unwrap_err(), "権限がありません");
        assert_eq!(call(&supervisor, home.path(), Scope::Supervised, "thread_set_permission", json!({"thread_id":id}), || true, None).unwrap_err(), "引数を確認してください: missing field `permission_mode`");
        let result = call(&supervisor, home.path(), Scope::Supervised, "thread_set_permission", args, || true, None).unwrap();
        assert_eq!(result["permission_mode"], "supervised");
        supervisor.shutdown();
    }

    #[test]
    fn mcp_thread_set_permission_applies_to_live_claude_even_when_saved_mode_matches() {
        use hisyocode_core::agent::FakeScript;
        let home = tempfile::tempdir().unwrap();
        let mut script = FakeScript::new("native");
        script.provider_id = Some("claude".into());
        let supervisor = Supervisor::new(vec![Arc::new(PermissionAdapter::new(script))]);
        event_replay::persist_supervised(home.path().to_owned(), &supervisor);
        let id = call(&supervisor, home.path(), Scope::Full, "thread_launch", json!({
            "folder":home.path(), "provider":"claude", "permission_mode":"auto", "prompt":"hello"
        }), || true, None).unwrap()["thread_id"].as_str().unwrap().to_owned();
        let key = ThreadKey(format!("claude/{id}"));
        let set_full_access = || call(&supervisor, home.path(), Scope::Full, "thread_set_permission", json!({
            "thread_id":id, "permission_mode":"full_access"
        }), || true, None).unwrap();

        let result = set_full_access();
        let store = hisyocode_core::threads::MetaStore::load(home.path()).unwrap();
        assert_eq!(store.threads[&key].permission_mode, Some(PermissionMode::FullAccess));
        assert_eq!(supervisor.start_meta(&ThreadId(id.clone())).unwrap().1.permission_mode, PermissionMode::FullAccess);
        assert_eq!(result["permission_mode"], "full_access");
        assert_eq!(result["applied_live"], true);

        supervisor.set_permission_mode(&ThreadId(id.clone()), &PermissionMode::Auto).unwrap();
        assert_eq!(supervisor.start_meta(&ThreadId(id.clone())).unwrap().1.permission_mode, PermissionMode::Auto);
        let result = set_full_access();
        assert_eq!(hisyocode_core::threads::MetaStore::load(home.path()).unwrap().threads[&key].permission_mode, Some(PermissionMode::FullAccess));
        assert_eq!(supervisor.start_meta(&ThreadId(id)).unwrap().1.permission_mode, PermissionMode::FullAccess);
        assert_eq!(result["permission_mode"], "full_access");
        assert_eq!(result["applied_live"], true);
        supervisor.shutdown();
    }

    #[test]
    fn mcp_thread_set_permission_saves_while_stopped_and_full_send_resumes_with_selection() {
        use hisyocode_core::agent::FakeScript;
        let home = tempfile::tempdir().unwrap();
        let make_supervisor = || {
            let mut script = FakeScript::new("native");
            script.provider_id = Some("claude".into());
            let supervisor = Supervisor::new(vec![Arc::new(PermissionAdapter::new(script))]);
            event_replay::persist_supervised(home.path().to_owned(), &supervisor);
            supervisor
        };
        let first = make_supervisor();
        let id = call(&first, home.path(), Scope::Full, "thread_launch", json!({
            "folder":home.path(), "provider":"claude", "permission_mode":"auto", "prompt":"before"
        }), || true, None).unwrap()["thread_id"].as_str().unwrap().to_owned();
        first.shutdown();
        let mut meta = event_replay::load_meta(home.path(), &id).unwrap();
        meta.native_session_id = Some("resume-fixture".into());
        event_replay::save_meta(home.path(), &meta).unwrap();

        let supervisor = make_supervisor();
        let result = call(&supervisor, home.path(), Scope::Full, "thread_set_permission", json!({
            "thread_id":id, "permission_mode":"full_access"
        }), || true, None).unwrap();
        let key = ThreadKey(format!("claude/{id}"));
        assert_eq!(hisyocode_core::threads::MetaStore::load(home.path()).unwrap().threads[&key].permission_mode, Some(PermissionMode::FullAccess));
        assert_eq!(result["permission_mode"], "full_access");
        assert_eq!(result["applied_live"], false);
        call(&supervisor, home.path(), Scope::Full, "thread_send", json!({"thread_id":id,"prompt":"after"}), || true, None).unwrap();
        assert_eq!(supervisor.start_meta(&ThreadId(id)).unwrap().1.permission_mode, PermissionMode::FullAccess);
        supervisor.shutdown();
    }

    #[test]
    fn mcp_thread_set_permission_enforces_modes_and_provider_support() {
        let (home, supervisor) = fixture();
        let target = launch_thread(&supervisor, home.path(), None);
        let caller = launch_thread(&supervisor, home.path(), None);
        let caller_key = supervisor.mcp_caller(&ThreadId(caller)).unwrap();
        let target_key = ThreadKey(format!("codex/{target}"));
        let full = json!({"thread_id":target,"permission_mode":"full_access"});
        assert_eq!(call(&supervisor, home.path(), Scope::Supervised, "thread_set_permission", full.clone(), || true, None).unwrap_err(), "この承認方法には「すべて許可」権限が必要です");
        assert_eq!(hisyocode_core::threads::MetaStore::load(home.path()).unwrap().threads[&target_key].permission_mode, Some(PermissionMode::Supervised));
        assert_eq!(call(&supervisor, home.path(), Scope::Supervised, "thread_set_permission", full.clone(), || true, Some(&caller_key)).unwrap_err(), "この承認方法（確認なし）は、このスレッド（毎回確認）より広いため使えません");
        let same = json!({"thread_id":target,"permission_mode":"supervised"});
        assert!(call(&supervisor, home.path(), Scope::Supervised, "thread_set_permission", same, || true, Some(&caller_key)).is_ok());
        let mut claude_script = hisyocode_core::agent::FakeScript::new("native");
        claude_script.provider_id = Some("claude".into());
        let claude = Supervisor::new(vec![Arc::new(PermissionAdapter::new(claude_script))]);
        let claude_id = call(&claude, home.path(), Scope::Full, "thread_launch", json!({"folder":home.path(),"provider":"claude","permission_mode":"supervised","prompt":"hello"}), || true, None).unwrap()["thread_id"].as_str().unwrap().to_owned();
        let bad = json!({"thread_id":claude_id,"permission_mode":"auto_review"});
        assert_eq!(call(&claude, home.path(), Scope::Full, "thread_set_permission", bad, || true, None).unwrap_err(), "このスレッドでは選べない承認方法です");
        assert!(call(&supervisor, home.path(), Scope::Full, "thread_set_permission", json!({"thread_id":"h-missing","permission_mode":"supervised"}), || true, None).is_err());
        supervisor.shutdown();
        claude.shutdown();
    }

    #[test]
    fn mcp_thread_set_permission_allows_callers_auto_mode_and_rejects_full_access() {
        use hisyocode_core::agent::FakeScript;
        let home = tempfile::tempdir().unwrap();
        let mut script = FakeScript::new("native");
        script.provider_id = Some("claude".into());
        let supervisor = Supervisor::new(vec![Arc::new(PermissionAdapter::new(script))]);
        event_replay::persist_supervised(home.path().to_owned(), &supervisor);
        let launch_auto = || call(&supervisor, home.path(), Scope::Full, "thread_launch", json!({
            "folder":home.path(), "provider":"claude", "permission_mode":"auto", "prompt":"hello"
        }), || true, None).unwrap()["thread_id"].as_str().unwrap().to_owned();
        let caller = launch_auto();
        let target = launch_auto();
        let caller_key = supervisor.mcp_caller(&ThreadId(caller)).unwrap();
        let args = json!({"thread_id":target,"permission_mode":"auto"});
        let result = call(&supervisor, home.path(), Scope::Supervised, "thread_set_permission", args, || true, Some(&caller_key)).unwrap();
        assert_eq!(result["permission_mode"], "auto");
        assert_eq!(result["applied_live"], true);
        let denied = call(&supervisor, home.path(), Scope::Supervised, "thread_set_permission", json!({
            "thread_id":target,"permission_mode":"full_access"
        }), || true, Some(&caller_key)).unwrap_err();
        assert_eq!(denied, "この承認方法（確認なし）は、このスレッド（自動判定）より広いため使えません");
        assert_eq!(hisyocode_core::threads::MetaStore::load(home.path()).unwrap().threads[&ThreadKey(format!("claude/{target}"))].permission_mode, Some(PermissionMode::Auto));
        supervisor.shutdown();
    }

    #[test]
    fn mcp_thread_rename_updates_list_read_and_saved_title_and_validates_input() {
        let (home, supervisor) = fixture();
        let id = launch_thread(&supervisor, home.path(), None);
        let key = ThreadKey(format!("codex/{id}"));
        let args = json!({"thread_id":id,"title":"  新しい題  "});
        assert_eq!(call_linked(&supervisor, home.path(), json!({"scope":"read","tool":"thread_rename","arguments":args}), || true, None).unwrap_err(), "権限がありません");
        let result = call(&supervisor, home.path(), Scope::Supervised, "thread_rename", args, || true, None).unwrap();
        assert_eq!(result, json!({"thread_id":id,"title":"新しい題"}));
        let listed = call(&supervisor, home.path(), Scope::Read, "thread_list", json!({}), || true, None).unwrap();
        assert!(listed["threads"].as_array().unwrap().iter().any(|row| row["thread_id"] == id && row["title"] == "新しい題"));
        let read = call(&supervisor, home.path(), Scope::Read, "thread_read", json!({"thread_id":id}), || true, None).unwrap();
        assert_eq!(read["title"], "新しい題");
        assert_eq!(hisyocode_core::threads::MetaStore::load(home.path()).unwrap().threads[&key].title.as_deref(), Some("新しい題"));
        assert_eq!(call(&supervisor, home.path(), Scope::Supervised, "thread_rename", json!({"thread_id":id,"title":"  "}), || true, None).unwrap_err(), "タイトルを入力してください");
        assert_eq!(hisyocode_core::threads::MetaStore::load(home.path()).unwrap().threads[&key].title.as_deref(), Some("新しい題"));
        assert!(call(&supervisor, home.path(), Scope::Supervised, "thread_rename", json!({"thread_id":"h-missing","title":"題"}), || true, None).is_err());
        supervisor.shutdown();
    }

    #[test]
    fn mcp_launch_title_is_saved_and_blank_or_missing_title_is_ignored() {
        let (home, supervisor) = fixture();
        let titled = launch_thread(&supervisor, home.path(), Some("指定タイトル"));
        let blank = launch_thread(&supervisor, home.path(), Some("  \n "));
        let omitted = launch_thread(&supervisor, home.path(), None);
        let listed = call(&supervisor, home.path(), Scope::Read, "thread_list", json!({}), || true, None).unwrap();
        assert!(listed["threads"].as_array().unwrap().iter().any(|row| row["thread_id"] == titled && row["title"] == "指定タイトル"));
        let store = hisyocode_core::threads::MetaStore::load(home.path()).unwrap();
        assert_eq!(store.threads[&ThreadKey(format!("codex/{titled}"))].title.as_deref(), Some("指定タイトル"));
        for id in [blank, omitted] {
            let meta = &store.threads[&ThreadKey(format!("codex/{id}"))];
            assert_eq!(meta.title, None);
            assert_eq!(meta.permission_mode, Some(PermissionMode::Supervised));
        }
        assert_eq!(store.threads[&ThreadKey(format!("codex/{titled}"))].permission_mode, Some(PermissionMode::Supervised));
        supervisor.shutdown();
    }
}

fn wait(
    supervisor: &Supervisor,
    home: &Path,
    args: Wait,
    active: impl Fn() -> bool,
) -> Result<Value, String> {
    let id = ThreadId(args.thread_id);
    let (sender, receiver) = mpsc::sync_channel(1);
    let target = id.clone();
    let subscription = supervisor.subscribe(Arc::new(move |event| {
        if event.thread_id == target {
            let _ = sender.try_send(());
        }
    }));
    let deadline =
        Instant::now() + Duration::from_millis(args.timeout_ms.unwrap_or(20_000).min(30_000));
    let result = (|| loop {
        if !active() {
            return Err("接続が終了".into());
        }
        let expired = Instant::now() >= deadline;
        let Some(info) = live_thread(supervisor, &id) else {
            thread_header(supervisor, home, &id, None).ok_or(NOT_FOUND)?;
            return Ok(
                json!({"reason":"exited","events":[],"next_seq":args.after_seq.unwrap_or(0)}),
            );
        };
        let after = args.after_seq.unwrap_or(0);
        let window = supervisor
            .events_since(&id, after)
            .map_err(|e| e.to_string())?;
        let events = &window.events;
        let reason = if info.status.is_exited() {
            Some("exited")
        } else if info.pending_approvals_count > 0 {
            let pending = supervisor.pending_requests(&id);
            Some(
                if pending
                    .iter()
                    .any(|req| matches!(req.kind, ApprovalKind::UserInput { .. }))
                {
                    "question"
                } else {
                    "approval"
                },
            )
        } else if info.status == SessionStatus::Idle
            && (args.after_seq.is_none()
                || events
                    .iter()
                    .any(|event| matches!(event.event, AgentEvent::TurnCompleted { .. })))
        {
            Some("turn_end")
        } else if expired {
            Some("timeout")
        } else {
            None
        };
        if let Some(reason) = reason {
            let last_error = events.iter().rev().find_map(|event| match &event.event {
                AgentEvent::TurnCompleted { outcome, .. } => Some(outcome),
                _ => None,
            }).and_then(|outcome| match outcome {
                TurnOutcome::Failed { message } => Some(message.clone()),
                TurnOutcome::Completed | TurnOutcome::Interrupted => None,
            });
            let (page, next_seq, truncated) = wait_page(events, args.after_seq);
            return Ok(
                json!({"reason":reason, "status":display_status(&info), "events":page,
                "last_error":last_error, "next_seq":next_seq,
                "has_more":events.last().is_some_and(|event| event.seq > next_seq),
                "truncated":window.truncated || truncated}),
            );
        }
        let _ = receiver.recv_timeout(
            deadline
                .saturating_duration_since(Instant::now())
                .min(Duration::from_millis(200)),
        );
    })();
    supervisor.unsubscribe(subscription);
    result
}

/// 返すイベントと、次に渡す `after_seq`、省いた分があるか。`after` がなければ直近のターンの新しい側を返す。
fn wait_page(events: &[ThreadEvent], after: Option<u64>) -> (Vec<&ThreadEvent>, u64, bool) {
    const COUNT: usize = 200;
    let shown = |event: &&ThreadEvent| !matches!(event.event,
        AgentEvent::AvailableCommands { .. } | AgentEvent::Delta { .. } | AgentEvent::ContextWindow { .. }
            | AgentEvent::RateLimits { .. } | AgentEvent::Usage { .. } | AgentEvent::ReportedUsage { .. });
    let mut bytes = 0;
    let mut fits = |count: usize, event: &ThreadEvent| {
        bytes += json!(event).to_string().len();
        count == 0 || (count < COUNT && bytes <= PAGE_BYTES)
    };
    let newest = events.last().map_or(after.unwrap_or(0), |event| event.seq);
    let mut page = Vec::new();
    if after.is_none() {
        let start = events.iter().rposition(|event| matches!(event.event, AgentEvent::TurnStarted { .. })).unwrap_or(0);
        for event in events[start..].iter().rev().filter(shown) {
            if !fits(page.len(), event) {
                page.reverse();
                return (page, newest, true);
            }
            page.push(event);
        }
        page.reverse();
        return (page, newest, false);
    }
    for event in events.iter().filter(shown) {
        if !fits(page.len(), event) {
            let next = page.last().map_or(newest, |event: &&ThreadEvent| event.seq);
            return (page, next, false);
        }
        page.push(event);
    }
    (page, newest, false)
}

#[cfg(test)]
mod thread_access_tests {
    use super::*;
    use hisyocode_core::agent::{FakeAdapter, FakeRule, FakeScript, ItemKind, ItemPhase, ProjectLaunch};

    fn item(turn: &str, id: &str, kind: ItemKind, text: String) -> AgentEvent {
        AgentEvent::Item {
            turn_id: turn.into(), item_id: id.into(), kind, phase: ItemPhase::Completed, text,
            exit_code: None, outcome: None,
        }
    }

    fn turn(prompt: &str, items: Vec<AgentEvent>, outcome: TurnOutcome) -> FakeRule {
        let mut events = vec![
            AgentEvent::TurnStarted { turn_id: prompt.into() },
            item(prompt, &format!("{prompt}-request"), ItemKind::UserMessage, prompt.into()),
        ];
        events.extend(items);
        events.push(AgentEvent::TurnCompleted { turn_id: prompt.into(), outcome });
        events.push(AgentEvent::Status { status: hisyocode_core::agent::RunStatus::Idle });
        FakeRule { text: prompt.into(), events }
    }

    fn fixture(provider: &str, rules: Vec<FakeRule>) -> (tempfile::TempDir, Supervisor) {
        let home = tempfile::tempdir().unwrap();
        let mut script = FakeScript::new("native");
        script.provider_id = Some(provider.into());
        script.rules = rules;
        let supervisor = Supervisor::new(vec![Arc::new(FakeAdapter::new(script))]);
        event_replay::persist_supervised(home.path().to_owned(), &supervisor);
        (home, supervisor)
    }

    fn start(supervisor: &Supervisor, home: &Path, provider: &str, mode: &str, prompt: &str) -> String {
        call(supervisor, home, Scope::Full, "thread_launch", json!({
            "folder":home, "provider":provider, "permission_mode":mode, "prompt":prompt
        }), || true, None).unwrap()["thread_id"].as_str().unwrap().to_owned()
    }

    fn settled(home: &Path, id: &str, turns: usize) {
        let deadline = Instant::now() + Duration::from_secs(20);
        while !event_replay::replay(home, id).is_ok_and(|session| {
            session.turns.iter().filter(|turn| turn.completed_at.is_some()).count() == turns
        }) {
            assert!(Instant::now() < deadline, "turn {turns} was not persisted");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn request(supervisor: &Supervisor, home: &Path, caller: Option<&str>, method: &str, params: Value) -> Value {
        let auth = crate::mcp_auth::Authorization::memory();
        let body = json!({"jsonrpc":"2.0","id":1,"method":method,"params":params}).to_string();
        let context = crate::mcp_settings::Context { auth: &auth, sidebar: None, now: std::time::SystemTime::now() };
        rpc(Some(supervisor), home, Scope::Full, body.as_bytes(), None, context, None, || true, caller).unwrap().1["result"].clone()
    }

    #[test]
    fn reading_a_large_thread_is_split_into_pages_that_reach_every_turn() {
        let rules = (0..12).map(|index| {
            let prompt = format!("turn-{index}");
            let mut items: Vec<_> = (0..if index == 5 { 400 } else { 40 }).map(|command| {
                item(&prompt, &format!("command-{command}"), ItemKind::Command, "x".repeat(16_000))
            }).collect();
            items.push(item(&prompt, "reply", ItemKind::AgentMessage, format!("reply-{index}")));
            turn(&prompt, items, TurnOutcome::Completed)
        }).collect();
        let (home, supervisor) = fixture("codex", rules);
        let id = start(&supervisor, home.path(), "codex", "supervised", "turn-0");
        for index in 0..12 {
            if index > 0 { supervisor.send(&ThreadId(id.clone()), &format!("turn-{index}")).unwrap(); }
            settled(home.path(), &id, index + 1);
        }
        let read = |args: Value| {
            let result = request(&supervisor, home.path(), None, "tools/call", json!({"name":"hisyocode_thread_read","arguments":args}));
            assert_eq!(result["isError"], false, "{}", result["content"][0]["text"]);
            assert!(result.to_string().len() < 600_000, "{}", result.to_string().len());
            serde_json::from_str::<Value>(result["content"][0]["text"].as_str().unwrap()).unwrap()
        };
        let latest = read(json!({"thread_id":id}));
        // 最初の送信は、ターンが始まる前の1件に入る。
        assert_eq!(latest["total"], 13);
        assert!(latest["turns"].as_array().unwrap().last().unwrap().to_string().contains("reply-11"));
        assert_eq!(latest["offset"].as_u64().unwrap() + latest["turns"].as_array().unwrap().len() as u64, 13);

        let (mut offset, mut seen) = (0, Vec::new());
        loop {
            let page = read(json!({"thread_id":id,"offset":offset}));
            assert_eq!(page["offset"], offset);
            for turn in page["turns"].as_array().unwrap() {
                let text = turn.to_string();
                let index = turn["index"].as_u64().unwrap();
                seen.push(index);
                if index > 0 {
                    assert!(text.contains(&format!("reply-{}", index - 1)) && text.contains(&format!("\"turn-{}\"", index - 1)));
                }
            }
            let Some(next) = page["next_offset"].as_u64() else { break };
            offset = next;
        }
        assert_eq!(seen, (0..13).collect::<Vec<_>>());
        supervisor.shutdown();
    }

    #[cfg(unix)]
    #[test]
    fn reading_and_sending_do_not_load_the_whole_log() {
        use std::os::unix::fs::PermissionsExt;
        use crate::phone_sidebar::{PhoneSidebar, SidebarSnapshot};

        let (home, supervisor) = fixture("codex", vec![turn("one", vec![], TurnOutcome::Completed)]);
        let id = start(&supervisor, home.path(), "codex", "supervised", "one");
        settled(home.path(), &id, 1);
        let page = event_replay::replay(home.path(), &id).unwrap();
        let limits = Arc::new(std::sync::Mutex::new(Vec::new()));
        let sidebar = PhoneSidebar::default();
        sidebar.publish(SidebarSnapshot {
            sections: Vec::new(), collapsed_sections: Default::default(), host_pins: false, groups: Vec::new(),
            projects: Vec::new(), sessions: Arc::new(Vec::new()), thread_keys: Default::default(), project_boards: Default::default(),
            history: Some(Arc::new({
                let limits = limits.clone();
                move |_: &str, _, limit| { limits.lock().unwrap().push(limit); Some((page.clone(), 1)) }
            })),
        });
        // ログを読めば失敗する。
        let log = hisyocode_core::events::log_path(home.path(), &id).unwrap();
        std::fs::set_permissions(&log, std::fs::Permissions::from_mode(0o000)).unwrap();
        let run = |tool: &str, args: Value| {
            call_external(&supervisor, home.path(), Scope::Full, tool, args, None, || true, None, Some(&sidebar))
                .unwrap_or_else(|error| panic!("{tool}: {error}"))
        };
        assert_eq!(run("thread_read", json!({"thread_id":id,"limit":1}))["total"], 1);
        assert_eq!(*limits.lock().unwrap(), [1]);
        run("thread_pin", json!({"thread_id":id}));
        run("thread_rename", json!({"thread_id":id,"title":"題"}));
        run("thread_send", json!({"thread_id":id,"prompt":"続き"}));
        std::fs::set_permissions(&log, std::fs::Permissions::from_mode(0o600)).unwrap();
        supervisor.shutdown();
    }

    #[test]
    fn a_wider_caller_sends_without_lowering_the_target() {
        let (home, supervisor) = fixture("claude", Vec::new());
        let caller = start(&supervisor, home.path(), "claude", "full_access", "hello");
        let auto = ThreadId(start(&supervisor, home.path(), "claude", "auto", "hello"));
        let key = |id: &str| supervisor.mcp_caller(&ThreadId(id.into())).unwrap();
        let send = |target: &str, caller: &str| call(&supervisor, home.path(), Scope::Supervised, "thread_send",
            json!({"thread_id":target,"prompt":"続き"}), || true, Some(&key(caller)));
        send(&auto.0, &caller).unwrap();
        assert_eq!(supervisor.start_meta(&auto).unwrap().1.permission_mode, PermissionMode::Auto);
        let error = send(&caller, &auto.0).unwrap_err();
        assert!(error.contains("確認なし") && error.contains("自動判定"), "{error}");
        supervisor.shutdown();
    }

    #[test]
    fn a_folder_can_be_chosen_inside_a_workspace() {
        let (home, supervisor) = fixture("codex", Vec::new());
        let workspace = home.path().join("workspace");
        let mut workspaces = Workspaces::default();
        workspaces.put(hisyocode_core::workspaces::Workspace {
            folder: workspace.to_string_lossy().into_owned(), additional_folders: vec!["/extra".into()], ..Default::default()
        });
        workspaces.save(home.path()).unwrap();
        let launch = |args| call_external(&supervisor, home.path(), Scope::Full, "thread_launch", args, None, || true, None, None);
        let started = launch(json!({
            "workspace":1, "folder":workspace.join("inner"), "provider":"codex", "prompt":"hello"
        })).unwrap();
        let (_, params, _) = supervisor.start_meta(&ThreadId(started["thread_id"].as_str().unwrap().into())).unwrap();
        assert_eq!(params.cwd, workspace.join("inner"));
        assert_eq!(params.location, Location::Native);
        assert_eq!(params.additional_folders, ["/extra"]);
        assert!(launch(json!({"provider":"codex","prompt":"hello"})).unwrap_err().contains("どちらか"));
        supervisor.shutdown();
    }

    #[test]
    fn ids_with_an_agent_name_reach_the_same_thread() {
        let (home, supervisor) = fixture("codex", vec![turn("one", vec![], TurnOutcome::Completed)]);
        let id = start(&supervisor, home.path(), "codex", "supervised", "one");
        settled(home.path(), &id, 1);
        for tool in ["thread_read", "thread_pin", "thread_wait"] {
            let result = call_external(&supervisor, home.path(), Scope::Full, tool,
                json!({"thread_id":format!("codex/{id}"),"timeout_ms":0}), None, || true, None, None)
                .unwrap_or_else(|error| panic!("{tool}: {error}"));
            if tool == "thread_read" { assert_eq!(result["thread_id"], id); }
        }
        supervisor.shutdown();
    }

    #[test]
    fn stopped_threads_are_listed_from_the_latest() {
        let (home, supervisor) = fixture("codex", vec![turn("one", vec![], TurnOutcome::Completed)]);
        let mut ids: Vec<_> = (0..3).map(|_| start(&supervisor, home.path(), "codex", "supervised", "one")).collect();
        for id in &ids { settled(home.path(), id, 1); }
        supervisor.shutdown();
        ids.sort();
        for (age, id) in ids.iter().rev().enumerate() {
            let log = std::fs::File::options().append(true)
                .open(hisyocode_core::events::log_path(home.path(), id).unwrap()).unwrap();
            log.set_modified(std::time::SystemTime::now() - Duration::from_secs(60 * (age as u64 + 1))).unwrap();
        }
        let after = Supervisor::new(Vec::new());
        let rows = call(&after, home.path(), Scope::Read, "thread_list", json!({"limit":1}), || true, None).unwrap();
        assert_eq!(rows["threads"][0]["thread_id"], ids[2]);
    }

    #[test]
    fn waiting_reports_the_latest_turn_and_its_failure() {
        let noise = AgentEvent::AvailableCommands { commands: Vec::new() };
        let mut items: Vec<_> = (0..260).map(|index| item("many", &index.to_string(), ItemKind::AgentMessage, "text".into())).collect();
        items.push(noise);
        let (home, supervisor) = fixture("codex", vec![
            turn("one", vec![item("one", "reply", ItemKind::AgentMessage, "前の返答".into())], TurnOutcome::Completed),
            turn("many", items, TurnOutcome::Failed { message: "上限です".into() }),
        ]);
        let id = start(&supervisor, home.path(), "codex", "supervised", "one");
        settled(home.path(), &id, 1);
        supervisor.send(&ThreadId(id.clone()), "many").unwrap();
        settled(home.path(), &id, 2);
        let wait = |args: Value| call(&supervisor, home.path(), Scope::Read, "thread_wait", args, || true, None).unwrap();
        let first = wait(json!({"thread_id":id,"after_seq":0,"timeout_ms":2000}));
        assert_eq!(first["last_error"], "上限です");
        assert_eq!(first["has_more"], true);
        let rest = wait(json!({"thread_id":id,"after_seq":first["next_seq"],"timeout_ms":2000}));
        assert_eq!(rest["has_more"], false);

        let latest = wait(json!({"thread_id":id,"timeout_ms":2000}));
        assert_eq!(latest["next_seq"], rest["next_seq"]);
        assert_eq!(latest["last_error"], "上限です");
        let text = latest["events"].to_string();
        assert!(!text.contains("前の返答") && !text.contains("available_commands"), "{text}");
        assert!(text.contains("上限です"));
        supervisor.shutdown();
    }

    #[test]
    fn coordinator_tools_are_listed_only_for_the_coordinator() {
        let (home, supervisor) = fixture("codex", Vec::new());
        let project = agent_projects::create(home.path(), "課題".into(), String::new(), String::new(), vec![]).unwrap();
        let member = |coordinator| {
            let id = supervisor.start(&ProviderId("codex".into()), StartParams {
                project: Some(ProjectLaunch { id: project.id.to_string(), instructions: None, coordinator }),
                side_session: false, account_profile: None, cwd: home.path().to_owned(), location: Location::Native,
                additional_folders: Vec::new(), model: None, effort: None, permission_mode: PermissionMode::Supervised,
                initial_prompt: None, resume_native_id: None, service_tier: None, fork_from_native_id: None,
            }).unwrap();
            supervisor.mcp_caller(&id).unwrap()
        };
        let (coordinator, worker) = (member(true), member(false));
        let listed = |caller: Option<&str>| {
            let names = request(&supervisor, home.path(), caller, "tools/list", json!({}))["tools"].as_array().unwrap().iter()
                .map(|tool| tool["name"].as_str().unwrap().to_owned()).collect::<Vec<_>>();
            assert!(names.iter().any(|name| name == "hisyocode_project_memory_read"));
            names.iter().any(|name| name == "hisyocode_project_status")
        };
        assert!(listed(Some(&coordinator)));
        assert!(!listed(Some(&worker)));
        assert!(!listed(None));
        // 起動直後で、まだ引けないキー。
        assert!(listed(Some("starting")));
        supervisor.shutdown();
    }

    #[test]
    fn argument_errors_name_the_problem() {
        let (home, supervisor) = fixture("codex", Vec::new());
        for (tool, args, expected) in [
            ("thread_list", json!({"limit":"40"}), "invalid type: string \"40\""),
            ("thread_list", json!({"state":"running"}), "unknown variant `running`"),
            ("thread_launch", json!({"prompt":"hello"}), "missing field `provider`"),
        ] {
            let error = call(&supervisor, home.path(), Scope::Full, tool, args, || true, None).unwrap_err();
            assert!(error.contains(expected), "{error}");
        }
    }
}
