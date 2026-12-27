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
    desktop::app_control::{self, Action},
    event_replay::{self, History, ThreadMeta, live_meta},
    session::{PermissionMode, Session, Turn, TurnItem},
    threads::ThreadKey,
    usage::usage_history::LimitCache,
    project::work_split::UuidString,
    project::workspaces::Workspaces,
};
use serde::{de::DeserializeOwned, Deserialize};
use serde_json::{json, Value};

use crate::mcp::mcp_auth::Scope;

mod project;
mod threads;
mod tools;

use project::{call_project_memory, call_project_task};
use threads::{
    caller_permission, display_status, last_error, launch, list, live_thread, lookup_caller, read, resolve_launch,
    send_to_thread, set_thread_permission, state_with_error, visible_thread_permission, wait, Launch,
    LaunchPermission, Read, SendPrompt, Thread, WorkSplitDraft,
};
#[cfg(test)]
use threads::{check_send_permission, with_sender, Wait};
use tools::{TOOLS, app_tool, call_app, coordinator_tool, may_coordinate, schema};

pub mod mcp_auth;
pub(crate) mod mcp_http;
pub(crate) mod mcp_settings;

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
/// PC, scope, tool, arguments, and whether a thread rather than a connected app made the call.
pub type RemoteCall = Arc<dyn Fn(&str, Scope, &str, Value, bool) -> Result<Value, String> + Send + Sync>;
pub fn supports_version(version: &str) -> bool {
    VERSIONS.contains(&version)
}

#[cfg(test)]
mod schema_tests;

fn rpc_error(id: Value, code: i64, message: &str) -> Value {
    json!({"jsonrpc":"2.0","id":id,"error":{"code":code,"message":message}})
}

pub(crate) fn rpc(
    supervisor: Option<&Supervisor>,
    home: &Path,
    scope: Scope,
    body: &[u8],
    remotes: Option<&RemoteCall>,
    settings: crate::mcp::mcp_settings::Context<'_>,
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
                crate::mcp::mcp_settings::call(home, tool.name, scope, args, active, settings)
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
    use hisyocode_core::desktop::browser_automation::{self as browser, Action};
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
    /// A thread on the linked PC made the call, not an app connected to it.
    #[serde(default)]
    from_thread: bool,
}

pub(crate) fn call_linked(
    supervisor: &Supervisor,
    home: &Path,
    request: Value,
    active: impl Fn() -> bool,
    sidebar: Option<&crate::phone::phone_sidebar::PhoneSidebar>,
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
    if tool.name == "thread_send" {
        return send_prompt(supervisor, home, request.scope, request.arguments, request.from_thread, None);
    }
    call(supervisor, home, request.scope, tool.name, request.arguments, active, None)
}

fn send_prompt(
    supervisor: &Supervisor, home: &Path, scope: Scope, args: Value, from_thread: bool,
    caller_mode: Option<&PermissionMode>,
) -> Result<Value, String> {
    let SendPrompt { thread_id, prompt, from } = parse(args)?;
    let thread_id = ThreadId(thread_id);
    let after = send_to_thread(supervisor, home, scope, &thread_id, &prompt, from.as_deref(), from_thread, caller_mode)?;
    Ok(json!({"thread_id":thread_id,"after_seq":after}))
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
    sidebar: Option<&crate::phone::phone_sidebar::PhoneSidebar>,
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
        let from_thread = name == "thread_send" && lookup_caller(supervisor, caller)?.is_some();
        let mut result = forward(remote_id, scope, name, args, from_thread)?;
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
            hisyocode_core::text::links::remotes()?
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
            let plan = hisyocode_core::project::work_split::Plan::new(parent, draft.request, draft.proposal);
            plan.validate()?;
            hisyocode_core::project::work_split::save(home, &plan)?;
            Ok(json!({"plan_id":plan.id,"parent":draft.thread_id}))
        }
        "work_split_list" => {
            let args: Read = parse(args)?;
            let parent = work_split_parent(supervisor, home, args.thread_id)?;
            Ok(json!({"plans":work_split_values(home, &parent)?}))
        }
        "thread_launch" => launch(supervisor, home, scope, parse(args)?, caller),
        "thread_set_speed" => {
            #[derive(Deserialize)]
            struct SetSpeed {
                thread_id: String,
                speed: hisyocode_core::agent::CodexSpeed,
            }
            let SetSpeed { thread_id, speed } = parse(args)?;
            let key = work_split_parent(supervisor, home, thread_id.clone())?;
            if key != ThreadKey::for_runtime("codex", &thread_id) {
                return Err("速度を変更できるのは Codex だけです".into());
            }
            hisyocode_core::threads::MetaStore::edit_saved(home, |store| {
                let meta = store.threads.entry(key.clone()).or_default();
                let changed = meta.service_tier.replace(speed) != Some(speed);
                ((), changed)
            }).map_err(str::to_owned)?;
            Ok(json!({"thread_id":thread_id,"speed":speed}))
        }
        "thread_set_permission" => {
            let caller_mode = caller_permission(supervisor, home, lookup_caller(supervisor, caller)?)?;
            set_thread_permission(supervisor, home, scope, parse(args)?, caller_mode.as_ref())
        }
        "thread_send" => {
            let caller = lookup_caller(supervisor, caller)?;
            let from_thread = caller.is_some();
            let caller_mode = caller_permission(supervisor, home, caller)?;
            send_prompt(supervisor, home, scope, args, from_thread, caller_mode.as_ref())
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
            let now = hisyocode_core::sys::now_ms();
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
            let now = hisyocode_core::sys::now_ms();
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
            let now = hisyocode_core::sys::now_ms();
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
                providers::model_catalog,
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
                    "accounts":hisyocode_core::providers::account_profiles::names(home, &id).unwrap_or_default(),
                    "default_account":hisyocode_core::providers::account_profiles::launch_choice(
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
    Ok(hisyocode_core::project::work_split::load_new(home, |_| false)?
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
    sidebar: Option<&crate::phone::phone_sidebar::PhoneSidebar>,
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
    shared: Option<crate::phone::phone_sidebar::ReadHistory>,
    own: Option<History>,
    /// ログがまだない起動直後のスレッド。
    unsaved: Option<Session>,
}

impl<'a> ThreadPages<'a> {
    fn open(
        supervisor: &'a Supervisor, home: &'a Path, id: &'a ThreadId, info: Option<&ThreadInfo>,
        sidebar: Option<&crate::phone::phone_sidebar::PhoneSidebar>,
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

#[cfg(test)]
mod project_memory_tests;

#[cfg(test)]
mod project_task_tests;

#[cfg(test)]
mod work_split_tests;

#[cfg(test)]
mod sender_tests;

#[cfg(test)]
mod resume_permissions_tests;

#[cfg(test)]
mod archive_tests;

#[cfg(test)]
mod thread_rename_tests;

#[cfg(test)]
mod thread_access_tests;
