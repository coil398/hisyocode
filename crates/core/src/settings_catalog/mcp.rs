//! Desktop settings discovery for MCP. Never serialize a whole preference or credential file.
use super::{update, Choice, Field, Group, Page, Row, Snapshot, PHONE_REVISION};
use crate::ui_prefs::{self, UiPrefs};
use serde::Serialize;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::sync::atomic::Ordering;

#[derive(Clone, Copy, Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum McpAccess {
    Writable,
    ReadOnly,
    DesktopOnly,
    RequiresWorkspace,
}

#[derive(Debug, Serialize)]
pub struct McpField {
    pub category: &'static str,
    pub category_name: &'static str,
    pub group: &'static str,
    pub id: String,
    pub name: String,
    pub kind: &'static str,
    pub access: McpAccess,
    pub value: Value,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub choices: Vec<Choice>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub layer: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<&'static str>,
}

const MANUAL: &str = "デスクトップで操作";
const CONFIDENTIAL: &str = "内容は返さず設定の有無だけ表示";
const WORKSPACE: &str = "対象のワークスペース ID を指定";
const STATUS: &str = "保存された設定または確認できる状態。更新・連携操作はデスクトップで行います";

fn shared_field(page: Page, group: &Group, field: Field) -> McpField {
    let mut access = McpAccess::Writable;
    let mut value = field.value;
    let mut note = None;
    match field.id.as_str() {
        "default-permission" | "settings.resetProject" | "project.identity.archive" => {
            access = McpAccess::DesktopOnly;
            note = Some(MANUAL);
        }
        "titles.setInstructions" | "git.setBranchInstructions" => {
            value = json!({"configured":value.as_str().is_some_and(|text| !text.is_empty())});
            note = Some(CONFIDENTIAL);
        }
        _ => {}
    }
    McpField {
        category: page.id(),
        category_name: page.title(),
        group: group.title(),
        id: field.id,
        name: field.name,
        kind: field.kind,
        access,
        value,
        choices: field.choices,
        layer: Some(field.layer),
        note,
    }
}

fn row_field(
    page: Page,
    group: &Group,
    row: Row,
    kind: &'static str,
    access: McpAccess,
    value: Value,
    choices: Vec<Choice>,
    note: Option<&'static str>,
) -> McpField {
    McpField {
        category: page.id(),
        category_name: page.title(),
        group: group.title(),
        id: row.0.into(),
        name: row.1.into(),
        kind,
        access,
        value,
        choices,
        layer: None,
        note,
    }
}

fn scoped_ui_field(id: &str, prefs: &UiPrefs) -> Option<(&'static str, Value, Vec<Choice>)> {
    macro_rules! bool_fields {
        ($($key:literal => $value:expr),+ $(,)?) => {
            match id { $( $key => Some(("toggle", json!($value), Vec::new())), )+
                _ => None }
        }
    }
    let choices = |options: &[(&str, &str)]| {
        options
            .iter()
            .map(|&(value, name)| Choice::new(value, name))
            .collect()
    };
    match id {
        "language" => Some((
            "select",
            json!(prefs.language.code()),
            ui_prefs::UiLanguage::ALL.into_iter()
                .map(|lang| Choice::new(lang.code(), lang.native_label()))
                .collect(),
        )),
        "features.toggleFinishArchive" => Some(("toggle", json!(prefs.finish_archive.enabled), Vec::new())),
        "finish-archive-judge" => Some((
            "select",
            json!(prefs.finish_archive.judge),
            crate::finish_judge::Provider::ALL.into_iter().map(|provider| {
                Choice::new(json!(provider).as_str().unwrap(), provider.label())
            }).collect(),
        )),
        "closed-pr-action" => Some((
            "select",
            json!(prefs.closed_pr_action),
            ui_prefs::ClosedPrAction::ALL.into_iter().map(|action| {
                Choice::new(json!(action).as_str().unwrap(), action.label())
            }).collect(),
        )),
        "text-size" => Some((
            "select",
            json!(prefs.text_size),
            choices(&[("small", "小"), ("standard", "標準"), ("large", "大")]),
        )),
        "chat-width" => Some((
            "select",
            json!(prefs.chat_width),
            choices(&[("standard", "標準"), ("wide", "広め"), ("full", "全幅")]),
        )),
        "transcript-detail" => Some((
            "select",
            json!(prefs.transcript_detail),
            crate::ui_prefs::TranscriptDetail::ALL.into_iter().map(|mode| {
                Choice::new(json!(mode).as_str().unwrap(), mode.label())
            }).collect(),
        )),
        "reduced-motion" => Some((
            "select",
            json!(prefs.reduced_motion),
            choices(&[("system", "システム"), ("on", "オン"), ("off", "オフ")]),
        )),
        "body-font" => Some(("text", json!(prefs.body_font), Vec::new())),
        "code-font" => Some(("text", json!(prefs.code_font), Vec::new())),
        "notify-sound" => Some((
            "select",
            json!(prefs.notify_sound),
            choices(crate::notify::sound_choices()),
        )),
        "hibernate-after" => Some(("number", json!(prefs.hibernate_minutes), Vec::new())),
        "cache-compact-claude-ttl" => Some((
            "number",
            json!(prefs.cache_compact.claude_minutes),
            Vec::new(),
        )),
        "cache-compact-codex-ttl" => Some((
            "number",
            json!(prefs.cache_compact.codex_minutes),
            Vec::new(),
        )),
        "cache-compact-opencode-ttl" => Some((
            "number",
            json!(prefs.cache_compact.opencode_minutes),
            Vec::new(),
        )),
        "cache-compact-tokens" => {
            Some(("number", json!(prefs.cache_compact.min_tokens), Vec::new()))
        }
        _ => bool_fields!(
            "notify.toggleScreenReader" => prefs.screen_reader_announce,
            "settings.toggleResources" => prefs.show_resources,
            "settings.toggleKeepAwake" => prefs.keep_awake,
            "settings.toggleKeepRunning" => prefs.keep_running,
            "settings.toggleResumeWork" => prefs.resume_work,
            "settings.toggleHibernate" => prefs.hibernate,
            "features.toggleSendKey" => prefs.shift_enter_sends,
            "composer.toggleAutoCompact" => prefs.claude_auto_compact,
            "features.toggleCacheCompact" => prefs.cache_compact.enabled,
            "features.toggleCodexCacheCompact" => prefs.cache_compact.codex_enabled,
            "features.toggleOpenCodeCacheCompact" => prefs.cache_compact.opencode_enabled,
        ),
    }
}

/// Apply only settings exposed for MCP editing, preserving run/session-local desktop preferences.
pub fn sync_mcp_ui_prefs(target: &mut UiPrefs, saved: &UiPrefs) -> bool {
    let previous = target.clone();
    target.language = saved.language;
    target.closed_pr_action = saved.closed_pr_action;
    target.finish_archive = saved.finish_archive;
    target.text_size = saved.text_size;
    target.chat_width = saved.chat_width;
    target.transcript_detail = saved.transcript_detail;
    target.body_font.clone_from(&saved.body_font);
    target.code_font.clone_from(&saved.code_font);
    target.reduced_motion = saved.reduced_motion;
    target.notify_sound.clone_from(&saved.notify_sound);
    target.screen_reader_announce = saved.screen_reader_announce;
    target.show_working = saved.show_working;
    target.show_resources = saved.show_resources;
    target.keep_awake = saved.keep_awake;
    target.keep_running = saved.keep_running;
    target.resume_work = saved.resume_work;
    target.hibernate = saved.hibernate;
    target.hibernate_minutes = saved.hibernate_minutes;
    target.shift_enter_sends = saved.shift_enter_sends;
    target.claude_auto_compact = saved.claude_auto_compact;
    target.cache_compact = saved.cache_compact;
    target.keep_default_fresh = saved.keep_default_fresh;
    target.strip_ai_coauthors = saved.strip_ai_coauthors;
    previous != *target
}

fn patch_ui(id: &str, value: Value, prefs: &mut UiPrefs) -> Result<(), String> {
    let invalid = "設定値を確認";
    let flag = || value.as_bool().ok_or(invalid);
    let number = || {
        value
            .as_u64()
            .and_then(|number| u32::try_from(number).ok())
            .ok_or(invalid)
    };
    let text = || {
        value
            .as_str()
            .filter(|text| text.len() <= 160 && !text.chars().any(char::is_control))
            .map(str::to_owned)
            .ok_or(invalid)
    };
    match id {
        "language" => {
            prefs.language = value.as_str()
                .and_then(ui_prefs::UiLanguage::from_code)
                .ok_or(invalid)?;
        }
        "features.toggleFinishArchive" => prefs.finish_archive.enabled = flag()?,
        "finish-archive-judge" => prefs.finish_archive.judge = serde_json::from_value(value).map_err(|_| invalid)?,
        "closed-pr-action" => prefs.closed_pr_action = serde_json::from_value(value).map_err(|_| invalid)?,
        "text-size" => prefs.text_size = serde_json::from_value(value).map_err(|_| invalid)?,
        "chat-width" => prefs.chat_width = serde_json::from_value(value).map_err(|_| invalid)?,
        "transcript-detail" => prefs.transcript_detail = serde_json::from_value(value).map_err(|_| invalid)?,
        "reduced-motion" => {
            prefs.reduced_motion = serde_json::from_value(value).map_err(|_| invalid)?
        }
        "body-font" => prefs.body_font = text()?,
        "code-font" => prefs.code_font = text()?,
        "notify-sound" => prefs.notify_sound = text()?,
        "notify.toggleScreenReader" => prefs.screen_reader_announce = flag()?,
        "settings.toggleResources" => prefs.show_resources = flag()?,
        "settings.toggleKeepAwake" => prefs.keep_awake = flag()?,
        "settings.toggleKeepRunning" => prefs.keep_running = flag()?,
        "settings.toggleResumeWork" => prefs.resume_work = flag()?,
        "settings.toggleHibernate" => prefs.hibernate = flag()?,
        "hibernate-after" => {
            let minutes = number()?;
            if !ui_prefs::HIBERNATE_STEPS.contains(&minutes) {
                return Err(invalid.into());
            }
            prefs.hibernate_minutes = minutes;
        }
        "features.toggleSendKey" => prefs.shift_enter_sends = flag()?,
        "composer.toggleAutoCompact" => prefs.claude_auto_compact = flag()?,
        "features.toggleCacheCompact" => prefs.cache_compact.enabled = flag()?,
        "features.toggleCodexCacheCompact" => prefs.cache_compact.codex_enabled = flag()?,
        "features.toggleOpenCodeCacheCompact" => prefs.cache_compact.opencode_enabled = flag()?,
        "cache-compact-claude-ttl" => {
            let minutes = number()?;
            if ![5, 60].contains(&minutes) {
                return Err(invalid.into());
            }
            prefs.cache_compact.claude_minutes = minutes;
        }
        "cache-compact-codex-ttl" | "cache-compact-opencode-ttl" => {
            let minutes = number()?;
            if !(1..=1440).contains(&minutes) {
                return Err(invalid.into());
            }
            if id == "cache-compact-codex-ttl" {
                prefs.cache_compact.codex_minutes = minutes;
            } else {
                prefs.cache_compact.opencode_minutes = minutes;
            }
        }
        "cache-compact-tokens" => {
            let tokens = value.as_u64().ok_or(invalid)?;
            if ![100_000, 200_000, 400_000].contains(&tokens) {
                return Err(invalid.into());
            }
            prefs.cache_compact.min_tokens = tokens;
        }
        _ => return Err("この設定は変更できません".into()),
    }
    Ok(())
}

impl Snapshot<'_> {
    /// UI catalog is the inventory; MCP adds only explicitly projected desktop values.
    /// Content-capable fields and actions are deliberately not a generic filesystem API.
    pub fn mcp_fields(&self, category: Option<&str>) -> Vec<McpField> {
        let prefs = ui_prefs::load(self.home);
        let base = self.home.join(".hisyocode");
        let connection = std::fs::read(base.join("connection.json"))
            .ok()
            .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
            .unwrap_or_default();
        let saved_theme =
            std::fs::read_to_string(base.join("ui-theme")).unwrap_or_else(|_| "dark".into());
        let (mode, preset) = saved_theme
            .trim()
            .split_once(':')
            .unwrap_or((saved_theme.trim(), ""));
        let preset = if preset.is_empty() { mode } else { preset };
        let project = self.project.as_ref();
        let app_update = crate::release_update::load_prefs(self.home);
        let mut shared: BTreeMap<String, Field> = self
            .categories()
            .into_iter()
            .flat_map(|page| page.groups)
            .flat_map(|group| group.rows)
            .map(|field| (field.id.clone(), field))
            .collect();
        let mut rows = Vec::new();
        for page in Page::ALL
            .into_iter()
            .filter(|page| category.is_none_or(|id| page.id() == id))
        {
            for group in page.groups() {
                let Group::Settings(_, settings) = group else {
                    let builtins = crate::sidebar_plugins::all_builtins();
                    for builtin in builtins {
                        let id = format!("plugin.{}", builtin.id);
                        if let Some(field) = shared.remove(&id) {
                            rows.push(shared_field(page, group, field));
                        } else {
                            let mut field = row_field(
                                page,
                                group,
                                Row("plugin", "", ""),
                                "status",
                                McpAccess::DesktopOnly,
                                Value::Null,
                                Vec::new(),
                                Some(MANUAL),
                            );
                            field.id = id;
                            field.name = super::plugin_name(&builtin).into();
                            rows.push(field);
                        }
                    }
                    continue;
                };
                for &row in *settings {
                    let mut children = Vec::new();
                    if let Some(field) = shared.remove(row.0) {
                        children.push(shared_field(page, group, field));
                    }
                    let prefix = format!("{}.", row.0);
                    let ids = shared
                        .keys()
                        .filter(|id| {
                            id.starts_with(&prefix)
                                || (row.0 == "plugins-custom" && id.starts_with("plugin."))
                        })
                        .cloned()
                        .collect::<Vec<_>>();
                    for id in ids {
                        if let Some(field) = shared.remove(&id) {
                            children.push(shared_field(page, group, field));
                        }
                    }
                    if let Some((kind, value, choices)) = scoped_ui_field(row.0, &prefs) {
                        rows.push(row_field(
                            page,
                            group,
                            Row(row.0, row.1, row.2),
                            kind,
                            McpAccess::Writable,
                            value,
                            choices,
                            None,
                        ));
                        continue;
                    }
                    // For expandable groups keep the UI row as well as its actionable children.
                    let aggregate =
                        !children.is_empty() && children.iter().all(|field| field.id != row.0);
                    if !children.is_empty() && !aggregate {
                        rows.extend(children);
                        continue;
                    }
                    use McpAccess::*;
                    let (kind, access, value, note) = match row.0 {
                        "theme" => (
                            "status",
                            ReadOnly,
                            json!(match mode {
                                "light" => "light",
                                "system" => "system",
                                _ => "dark",
                            }),
                            Some(STATUS),
                        ),
                        "color-theme" => (
                            "status",
                            ReadOnly,
                            json!(match preset {
                                "claude" | "codex" | "antigravity" | "grok" => preset,
                                "agy" => "antigravity",
                                "" | "default" | "dark" | "light" | "system" => "default",
                                _ => "custom",
                            }),
                            Some(STATUS),
                        ),
                        "custom-theme" => ("status", DesktopOnly, Value::Null, Some(MANUAL)),
                        "os-notify" => (
                            "status",
                            ReadOnly,
                            json!(crate::extra::get_in(self.home).notify),
                            Some(STATUS),
                        ),
                        "editor" => (
                            "status",
                            DesktopOnly,
                            json!({"configured":!prefs.editor.is_empty()}),
                            Some(CONFIDENTIAL),
                        ),
                        "finish-archive-key" => (
                            "status",
                            DesktopOnly,
                            json!({"configured":prefs.finish_archive.judge.has_env_key() || prefs.finish_archive.judge.has_saved_key(self.home)}),
                            Some(CONFIDENTIAL),
                        ),
                        "workspace.toggleGrouping" => (
                            "status",
                            ReadOnly,
                            crate::workspaces::Workspaces::load(self.home)
                                .map_or(Value::Null, |ws| json!(ws.grouped())),
                            Some(STATUS),
                        ),
                        "voice-input" => (
                            "status",
                            DesktopOnly,
                            json!({
                                "model":prefs.voice.model, "language":prefs.voice.language,
                                "custom_vocabulary_configured":!prefs.voice.vocabulary.is_empty(),
                            }),
                            Some(STATUS),
                        ),
                        "compaction-details" | "connection-details" => {
                            ("group", ReadOnly, Value::Null, None)
                        }
                        "model-visibility" => (
                            "status",
                            ReadOnly,
                            json!(crate::model_prefs::load_from(self.home).hidden),
                            Some(STATUS),
                        ),
                        "model-prices" => (
                            "status",
                            ReadOnly,
                            json!(crate::model_prefs::load_from(self.home).prices),
                            Some(STATUS),
                        ),
                        "keys.list" => {
                            let keys = crate::keybindings::load(self.home);
                            (
                                "status",
                                ReadOnly,
                                json!({
                                    "unassigned":keys.unassign,
                                    "custom":keys.bindings.into_iter().map(|binding| {
                                        let command = binding.command.chars().all(|c| c.is_ascii_alphanumeric() || "._-".contains(c))
                                            .then_some(binding.command);
                                        json!({"keys":binding.keys,"command":command,"when":binding.when})
                                    }).collect::<Vec<_>>(),
                                }),
                                Some("ユーザーの上書き設定。既定の一覧はデスクトップに表示"),
                            )
                        }
                        "listen-scope" => (
                            "status",
                            DesktopOnly,
                            json!(if connection["lan"].as_bool().unwrap_or(true) {
                                "network"
                            } else {
                                "local"
                            }),
                            Some(STATUS),
                        ),
                        "connection-autostart" => (
                            "status",
                            DesktopOnly,
                            json!(connection["enabled"].as_bool().unwrap_or(true)),
                            Some(STATUS),
                        ),
                        "listen-address" => (
                            "status",
                            DesktopOnly,
                            json!({
                                "configured": connection["address"].as_str().and_then(|address| address.parse::<std::net::IpAddr>().ok()),
                                "available": crate::sys::listen_ips(),
                            }),
                            Some(STATUS),
                        ),
                        "login-startup" => {
                            let resident = crate::resident::status(self.home);
                            (
                                "status",
                                DesktopOnly,
                                json!({"registered": resident.registered, "applied": resident.applied}),
                                Some(STATUS),
                            )
                        }
                        "desktop-background" => (
                            "status",
                            DesktopOnly,
                            json!(crate::resident::desktop_installed(self.home)),
                            Some(STATUS),
                        ),
                        "agent-mcp" => (
                            "status",
                            DesktopOnly,
                            json!({"claude_ai_connectors":prefs.mcp.claude_ai}),
                            Some(STATUS),
                        ),
                        "storage.organize" => (
                            "status",
                            DesktopOnly,
                            json!({"auto_cleanup":prefs.storage_auto_cleanup,"last_cleanup_ms":prefs.storage_cleanup_at}),
                            Some(STATUS),
                        ),
                        "update-channel" => {
                            ("status", ReadOnly, json!(app_update.channel), Some(STATUS))
                        }
                        "update-apply" => {
                            ("status", ReadOnly, json!(app_update.apply), Some(STATUS))
                        }
                        "version" => (
                            "status",
                            ReadOnly,
                            json!(env!("CARGO_PKG_VERSION")),
                            Some(STATUS),
                        ),
                        "log-path" => (
                            "status",
                            DesktopOnly,
                            json!("~/.hisyocode/debug"),
                            Some(STATUS),
                        ),
                        "diff-comments" if project.is_some() => (
                            "status",
                            ReadOnly,
                            json!({"count": crate::diff_comments::list(self.home, project.unwrap().path).len()}),
                            Some(STATUS),
                        ),
                        "project.identity" | "project-providers" if aggregate => {
                            ("group", ReadOnly, Value::Null, None)
                        }
                        "plugins-custom" if !aggregate => {
                            ("status", DesktopOnly, json!({"count":0}), Some(STATUS))
                        }
                        "provider-defaults" | "plugins-custom" if aggregate => {
                            ("group", ReadOnly, Value::Null, None)
                        }
                        _ if page == Page::Project && project.is_none() => {
                            ("status", RequiresWorkspace, Value::Null, Some(WORKSPACE))
                        }
                        "keys.reset"
                        | "thread.export"
                        | "diagnostics.export"
                        | "phone-pair"
                        | "link-url"
                        | "settings.resetProject" => {
                            ("action", DesktopOnly, Value::Null, Some(MANUAL))
                        }
                        _ => ("status", DesktopOnly, Value::Null, Some(MANUAL)),
                    };
                    rows.push(row_field(
                        page,
                        group,
                        row,
                        kind,
                        access,
                        value,
                        Vec::new(),
                        note,
                    ));
                    rows.extend(children);
                }
            }
        }
        rows
    }

    pub fn mcp_set(&self, id: &str, value: Value) -> Result<McpField, String> {
        let found = self
            .mcp_fields(None)
            .into_iter()
            .find(|row| row.id == id)
            .ok_or("設定がありません")?;
        if found.access != McpAccess::Writable {
            return Err("この設定は MCP から変更できません".into());
        }
        if self.project.is_some()
            && found.category != Page::Project.id()
            && Row::from_id(id).and_then(Row::layered).is_none()
        {
            return Err("この項目はユーザー設定です。workspace を省略してください".into());
        }
        if found.kind == "select"
            && !found
                .choices
                .iter()
                .any(|c| value.as_str() == Some(c.value.as_str()))
        {
            return Err("設定値を確認".into());
        }
        if value.as_str().is_some_and(|text| text.len() > 8_192) {
            return Err("設定値が長すぎます".into());
        }
        if scoped_ui_field(id, &UiPrefs::default()).is_some() {
            update(|| {
                let mut prefs = ui_prefs::load(self.home);
                patch_ui(id, value, &mut prefs)?;
                ui_prefs::save(self.home, &prefs)?;
                PHONE_REVISION.fetch_add(1, Ordering::Release);
                Ok(())
            })?;
        } else {
            self.set(id, value)?;
        }
        self.mcp_fields(Some(found.category))
            .into_iter()
            .find(|row| row.id == id)
            .ok_or_else(|| "保存後の設定が見つかりません".into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn project_meta_default_permission_is_scoped_and_writable() {
        let home = tempfile::tempdir().unwrap();
        let path = home.path().join("project");
        let snapshot = Snapshot {
            home: home.path(), project: Some(super::super::Project { path: &path, key: "project" }),
            providers: &[], models: &Default::default(),
        };
        let id = "project-default-permission";
        let field = snapshot.mcp_fields(Some(Page::Project.id())).into_iter()
            .find(|field| field.id == id).unwrap();
        assert_eq!(field.value, json!("inherit"));
        assert_eq!(field.access, McpAccess::Writable);
        assert_eq!(field.choices.iter().map(|choice| choice.value.as_str()).collect::<Vec<_>>(),
            ["inherit", "Supervised", "AutoEdits", "AutoReview", "Auto", "FullAccess"]);
        assert_eq!(snapshot.mcp_set(id, json!("AutoReview")).unwrap().value, json!("AutoReview"));
        for invalid in [json!("auto_review"), json!("invalid"), json!(true), Value::Null] {
            assert!(snapshot.mcp_set(id, invalid).is_err());
        }
        assert_eq!(crate::project_meta::get(&crate::project_meta::load(home.path()), &path)
            .unwrap().default_permission, Some(crate::session::PermissionMode::AutoReview));
        assert_eq!(snapshot.mcp_set(id, json!("inherit")).unwrap().value, json!("inherit"));
        let unscoped = Snapshot { project: None, ..snapshot };
        assert!(unscoped.mcp_set(id, json!("AutoReview")).is_err());
    }

    #[test]
    fn language_is_writable_and_rejects_invalid_values() {
        use ui_prefs::UiLanguage;
        let home = tempfile::tempdir().unwrap();
        let snapshot = Snapshot {
            home: home.path(), project: None, providers: &[], models: &Default::default(),
        };
        let field = snapshot.mcp_fields(Some(Page::General.id())).into_iter()
            .find(|field| field.id == "language").unwrap();
        assert_eq!(field.access, McpAccess::Writable);
        assert_eq!(field.value, json!("ja"));
        let choices: Vec<_> = field.choices.iter()
            .map(|choice| (choice.value.as_str(), choice.label.as_str())).collect();
        assert_eq!(choices, [("ja", "日本語"), ("en", "English")]);
        assert_eq!(snapshot.mcp_set("language", json!("en")).unwrap().value, json!("en"));
        for invalid in [json!("fr"), json!("English"), json!(false), Value::Null] {
            assert!(snapshot.mcp_set("language", invalid).is_err());
        }
        let saved = ui_prefs::load(home.path());
        assert_eq!(saved.language, UiLanguage::En);
        let mut desktop = UiPrefs::default();
        assert!(sync_mcp_ui_prefs(&mut desktop, &saved));
        assert_eq!(desktop.language, UiLanguage::En);
        assert_eq!(snapshot.mcp_set("language", json!("ja")).unwrap().value, json!("ja"));
        assert_eq!(ui_prefs::load(home.path()).language, UiLanguage::Ja);
    }

    #[test]
    fn finish_archive_preferences_are_writable_without_exposing_keys() {
        use crate::finish_judge::Provider;

        let home = tempfile::tempdir().unwrap();
        let snapshot = Snapshot { home: home.path(), project: None, providers: &[], models: &Default::default() };
        let mut desktop: UiPrefs = serde_json::from_str("{}").unwrap();
        assert_eq!(desktop.finish_archive, crate::finish_judge::Prefs::default());
        Provider::Google.save_key(home.path(), "fixture-credential").unwrap();
        assert!(snapshot.mcp_set("finish-archive-key", json!("replacement")).is_err());
        assert_eq!(snapshot.mcp_set("features.toggleFinishArchive", json!(true)).unwrap().value, json!(true));
        assert_eq!(snapshot.mcp_set("finish-archive-judge", json!("Google")).unwrap().value, json!("Google"));
        let fields = snapshot.mcp_fields(None);
        let key = fields.iter().find(|field| field.id == "finish-archive-key").unwrap();
        assert_eq!(key.access, McpAccess::DesktopOnly);
        assert_eq!(key.value["configured"], json!(true));
        assert!(!serde_json::to_string(&fields).unwrap().contains("fixture-credential"));
        assert!(snapshot.mcp_set("finish-archive-judge", json!("other")).is_err());
        assert!(sync_mcp_ui_prefs(&mut desktop, &ui_prefs::load(home.path())));
        assert!(desktop.finish_archive.enabled);
        assert_eq!(desktop.finish_archive.judge, Provider::Google);
    }

    #[test]
    fn closed_pr_action_is_writable_and_persists() {
        let home = tempfile::tempdir().unwrap();
        let snapshot = Snapshot { home: home.path(), project: None, providers: &[], models: &Default::default() };
        let id = "closed-pr-action";
        let mut desktop: UiPrefs = serde_json::from_str("{}").unwrap();
        assert_eq!(desktop.closed_pr_action, ui_prefs::ClosedPrAction::Keep);
        let field = snapshot.mcp_fields(Some(Page::General.id())).into_iter().find(|field| field.id == id).unwrap();
        assert_eq!(field.kind, "select");
        assert_eq!(field.value, json!("keep"));
        for value in ["settle", "archive", "keep"] {
            assert_eq!(snapshot.mcp_set(id, json!(value)).unwrap().value, json!(value));
            let saved = ui_prefs::load(home.path());
            assert!(sync_mcp_ui_prefs(&mut desktop, &saved));
            assert_eq!(json!(desktop.closed_pr_action), json!(value));
        }
        assert!(snapshot.mcp_set(id, json!("delete")).is_err());
    }

    #[test]
    fn ui_prefs_screen_reader_announce_is_writable_and_syncs_to_desktop() {
        let home = tempfile::tempdir().unwrap();
        let snapshot = Snapshot {
            home: home.path(), project: None, providers: &[], models: &Default::default(),
        };
        let id = "notify.toggleScreenReader";
        let field = snapshot.mcp_fields(Some(Page::General.id())).into_iter()
            .find(|field| field.id == id).unwrap();
        assert_eq!(field.value, json!(false));
        assert_eq!(field.kind, "toggle");
        let mut desktop = UiPrefs::default();
        for enabled in [true, false] {
            assert_eq!(snapshot.mcp_set(id, json!(enabled)).unwrap().value, json!(enabled));
            let saved = ui_prefs::load(home.path());
            assert!(sync_mcp_ui_prefs(&mut desktop, &saved));
            assert_eq!(desktop.screen_reader_announce, enabled);
        }
    }
}
