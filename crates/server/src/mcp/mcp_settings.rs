//! Authenticated, deliberately projected access to the desktop settings catalog.
use hisyocode_core::{
    agent::location::Location,
    mcp_selection, providers::model_catalog, project::project_files,
    settings_catalog::{self, McpAccess, McpField, Snapshot},
    ui_prefs,
    project::workspaces::Workspaces,
};
use serde::Deserialize;
use serde_json::{json, Value};
use std::{
    path::{Path, PathBuf},
    time::SystemTime,
};

use crate::{
    mcp::mcp_auth::{Authorization, Scope},
    phone::phone_sidebar::PhoneSidebar,
};

pub(crate) struct Context<'a> {
    pub auth: &'a Authorization,
    pub now: SystemTime,
    pub sidebar: Option<&'a PhoneSidebar>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Query {
    category: Option<String>,
    id: Option<String>,
    workspace: Option<u64>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Change {
    id: String,
    value: Value,
    workspace: Option<u64>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GrantChange {
    grant_id: String,
    scope: Option<Scope>,
    #[serde(default)]
    revoke: bool,
}

fn workspace(home: &Path, id: Option<u64>) -> Result<Option<(PathBuf, String)>, String> {
    let Some(id) = id else {
        return Ok(None);
    };
    let all = Workspaces::load(home)?;
    let entry = all.get(id).ok_or("ワークスペースが見つかりません")?;
    if entry.remote.is_some() {
        return Err("設定は対象 PC の MCP に直接接続して操作します".into());
    }
    let project = hisyocode_core::terminal::ProjectDirectory::new(
        Path::new(&entry.folder),
        entry.location.clone(),
    )?;
    let key = project
        .cwd
        .file_name()
        .unwrap_or(project.cwd.as_os_str())
        .to_string_lossy()
        .into_owned();
    let path = project_files::filesystem_root(&project)?;
    if !path.is_dir() {
        return Err("ワークスペースのフォルダが見つかりません".into());
    }
    Ok(Some((path, key)))
}

fn enrich(
    home: &Path,
    fields: &mut [McpField],
    project: Option<&Path>,
    models: &model_catalog::ModelCatalog,
    scope: Scope,
    context: Context<'_>,
) {
    let live = context.sidebar.and_then(PhoneSidebar::settings);
    for row in fields {
        let value = match row.id.as_str() {
            "server" => Some(json!({"running":true})),
            "phone-apns" => Some(json!({"configured":crate::phone::phone_push::configured(home)})),
            "phone-devices" => crate::phone::phone_auth::list(home).ok().map(|devices| json!(
                devices.into_iter().map(|d| json!({"name":d.name,"kind":d.kind,"last_seen":d.last_seen})).collect::<Vec<_>>()
            )),
            "linked-pcs" => {
                let inbound = hisyocode_core::text::links::list_at_home(home);
                let outbound = hisyocode_core::text::links::remotes_at_home(home);
                inbound.ok().zip(outbound.ok()).map(|(inbound,outbound)| json!({
                    "inbound":inbound.into_iter().map(|l| l.name).collect::<Vec<_>>(),
                    "outbound":outbound.into_iter().map(|r| r.name).collect::<Vec<_>>(),
                }))
            }
            "mcp" => context.auth.grants(context.now).ok().map(|grants| {
                if scope == Scope::Full {
                    row.access = McpAccess::Writable;
                }
                json!({
                    "running":true,
                    "clients":grants.into_iter().map(|g| {
                        let mut client = json!({"name":g.client_name,"scope":g.scope.as_str(),"oauth":g.oauth});
                        if scope == Scope::Full {
                            client["grant_id"] = json!(g.id);
                        }
                        client
                    }).collect::<Vec<_>>()
                })
            }),
            "agent-mcp" => {
                let prefs = ui_prefs::load(home).mcp;
                mcp_selection::discover(home, &Location::Native, project).ok().map(|inventory| {
                    use mcp_selection::Provider;
                    let rows = |provider, servers: Vec<mcp_selection::Server>| servers.into_iter()
                        .map(|server| json!({"name":server.name,"source":server.source,"enabled":prefs.enabled(provider,&server)}))
                        .collect::<Vec<_>>();
                    json!({"claude_ai_connectors":prefs.claude_ai,
                        "claude":rows(Provider::Claude, inventory.claude),
                        "codex":rows(Provider::Codex, inventory.codex)})
                })
            }
            "schedule" => project.map(|p| json!(hisyocode_core::automation::schedule::load(home, p).jobs)),
            "repository" => project.map(|p| json!({
                "configured":hisyocode_core::project::project_repos::load(p),
                "detected":hisyocode_core::project::project_repos::list(p).into_iter()
                    .map(|r| json!({"path":r.path,"excluded":r.excluded,"submodules":r.submodules})).collect::<Vec<_>>(),
            })),
            "project-actions" => project.map(|p| {
                let permitted = hisyocode_core::terminal::ProjectDirectory::new(p, Location::Native).ok()
                    .and_then(|project| hisyocode_core::project::project_actions::permission(home, &project).ok().flatten());
                json!({"allowed":permitted,
                    "actions":hisyocode_core::project::project_actions::load(p).actions.into_iter()
                        .map(|a| json!({"id":a.id,"label":a.label,"when":a.when})).collect::<Vec<_>>()})
            }),
            "running-servers" => project.zip(live.as_ref())
                .map(|(p,live)| json!({"running_count":live.running_servers.get(p).copied().unwrap_or_default()})),
            "provider-status" | "provider-versions" => Some(json!({
                "checked":live.as_ref().filter(|d| !d.providers.is_empty()).map(|d| &d.providers),
                "model_catalog":models.entries.iter()
                    .map(|e| json!({"provider":e.provider,"location":e.location,"status":e.state,"fetched_at_ms":e.fetched_at_ms})).collect::<Vec<_>>(),
            })),
            "resources" => Some(json!({"supported":hisyocode_core::desktop::resources::Sampler::SUPPORTED,
                "last_sample":live.as_ref().and_then(|d| d.resources.as_ref())})),
            "usage" => live.as_ref().and_then(|desktop| desktop.usage.as_ref()).map(|usage| json!(usage)),
            "custom-theme" => live.as_ref().map(|desktop| json!({"themes":desktop.custom_themes})),
            "history" => {
                let usage = hisyocode_core::event_replay::usage(home);
                Some(json!({"files":usage.files,"bytes":usage.bytes}))
            }
            "plugin.notion" => (home == hisyocode_core::sys::home_dir()).then(||
                json!({"connected":!hisyocode_core::secretary::notion::token().is_empty()})) ,
            _ => None,
        };
        if let Some(value) = value {
            row.value = value;
            row.note = Some(match row.id.as_str() {
                "provider-status" | "provider-versions" => {
                    "デスクトップで最後に確認した状態。未確認なら checked は null"
                }
                "resources" => "デスクトップの直近サンプル。未取得なら last_sample は null",
                _ => "設定の値または状態を表示。資格情報やコマンドの内容は含みません",
            });
        }
    }
}

pub(crate) fn call(
    home: &Path,
    name: &str,
    scope: Scope,
    args: Value,
    active: impl Fn() -> bool,
    context: Context<'_>,
) -> Result<Value, String> {
    if !active() || (name == "settings_set" && scope < Scope::Full) {
        return Err("権限がありません".into());
    }
    let invalid = |error: serde_json::Error| format!("引数を確認してください: {error}");
    let (query, change) = if name == "settings_list" {
        (
            serde_json::from_value::<Query>(args).map_err(invalid)?,
            None,
        )
    } else if name == "settings_set" {
        let change: Change = serde_json::from_value(args).map_err(invalid)?;
        if change.id == "mcp" {
            if change.workspace.is_some() {
                return Err("この設定にフォルダーは指定できません".into());
            }
            let update: GrantChange = serde_json::from_value(change.value).map_err(invalid)?;
            if !active() {
                return Err("権限がありません".into());
            }
            let value = match (update.scope, update.revoke) {
                (Some(scope), false) => {
                    if !context.auth.set_grant_scope(&update.grant_id, scope, context.now)
                        .map_err(|_| "接続の権限を保存できませんでした".to_owned())?
                    {
                        return Err("接続が見つかりません".into());
                    }
                    json!({"grant_id":update.grant_id,"scope":scope.as_str()})
                }
                (None, true) => {
                    context.auth.revoke(&update.grant_id)
                        .map_err(|_| "接続を取り消せませんでした".to_owned())?;
                    json!({"grant_id":update.grant_id,"revoked":true})
                }
                _ => return Err("権限の変更か接続の取り消しを指定してください".into()),
            };
            return Ok(json!({"workspace":null,"setting":{"id":"mcp","value":value},"saved":true}));
        }
        (
            Query {
                category: None,
                id: None,
                workspace: change.workspace,
            },
            Some(change),
        )
    } else {
        return Err("ツールが見つかりません".into());
    };
    if query
        .category
        .as_deref()
        .is_some_and(|id| !settings_catalog::Page::ALL.iter().any(|p| p.id() == id))
    {
        return Err("設定カテゴリが見つかりません".into());
    }
    let project = workspace(home, query.workspace)?;
    let providers = settings_catalog::PROVIDERS.map(str::to_owned);
    let models = model_catalog::snapshot(None).unwrap_or_default();
    let snapshot = Snapshot {
        home,
        providers: &providers,
        models: &models,
        project: project
            .as_ref()
            .map(|(path, key)| settings_catalog::Project { path, key }),
    };
    if let Some(change) = change {
        if !active() {
            return Err("権限がありません".into());
        }
        let setting = snapshot.mcp_set(&change.id, change.value)?;
        return Ok(json!({"workspace":query.workspace,"setting":setting,"saved":true}));
    }
    let mut fields = snapshot.mcp_fields(query.category.as_deref());
    if let Some(id) = query.id {
        fields.retain(|row| row.id == id);
        if fields.is_empty() {
            return Err("設定がありません".into());
        }
    }
    enrich(
        home,
        &mut fields,
        project.as_ref().map(|(path, _)| path.as_path()),
        &models,
        scope,
        context,
    );
    if scope < Scope::Full {
        for field in &mut fields {
            if field.access == McpAccess::Writable {
                field.access = McpAccess::ReadOnly;
                field.note = Some("この接続にはすべて許可の権限がありません");
            }
        }
    }
    let categories = settings_catalog::Page::ALL
        .iter()
        .filter(|p| fields.iter().any(|f| f.category == p.id()))
        .map(|p| json!({"id":p.id(),"name":p.title(),"group":p.nav_group()}))
        .collect::<Vec<_>>();
    let count = |name| {
        fields
            .iter()
            .filter(|row| classification(row) == name)
            .count()
    };
    let coverage = json!({
        "values":count("value"),"groups":count("group"),"actions":count("action"),
        "requires_workspace":count("workspace"),"desktop_only_without_value":count("desktop"),
    });
    Ok(
        json!({"workspace":query.workspace,"categories":categories,"settings":fields,"coverage":coverage}),
    )
}

fn classification(row: &McpField) -> &'static str {
    if row.access == McpAccess::RequiresWorkspace {
        "workspace"
    } else if row.kind == "group" {
        "group"
    } else if row.kind == "action" {
        "action"
    } else if row.value.is_null() {
        "desktop"
    } else {
        "value"
    }
}
