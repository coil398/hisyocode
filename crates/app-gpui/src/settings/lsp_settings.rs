//! Settings page for read-only LSP execution preferences, per-environment server management,
//! update checks, and custom `servers.toml` / `.hisyocode/lsp.toml` configuration.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

use gpui::prelude::*;
use gpui::{AnyElement, ClickEvent, Context, MouseButton, SharedString, div, rgb};
use hisyocode_core::agent::location::{self, HostOs, Location};
use hisyocode_core::lsp::{
    LspProvenance, ManagedUpdateInfo, ServerDetection, ServerSourceKind, ServerSpec, catalog,
    manager,
};
use hisyocode_core::ui_prefs::LspStartMode;

use crate::root::{Focus, RootView, lsp_source_kind_label, settings_filter_field_with_hint};
use crate::settings::{
    Page, control_button, divided_rows, hint, section_label, setting_row, toggle_switch,
};
use crate::theme::{self, Theme};
use crate::ui::{self, ButtonVariant};

const FORM_NAME_KEY: &str = "lsp-custom-name";
const FORM_EXT_KEY: &str = "lsp-custom-extensions";
const FORM_CMD_KEY: &str = "lsp-custom-command";
const FORM_ARGS_KEY: &str = "lsp-custom-args";
const FORM_MARKERS_KEY: &str = "lsp-custom-markers";

#[derive(Default)]
pub(crate) struct State {
    pub(crate) location: Location,
    pub(crate) wsl_distros: Vec<String>,
    pub(crate) detected: Vec<ServerDetection>,
    pub(crate) wsl_detected: Vec<(String, Vec<ServerDetection>)>,
    pub(crate) loading: bool,
    pub(crate) loaded_location: Option<Location>,
    pub(crate) checking_updates: bool,
    pub(crate) updates: BTreeMap<String, ManagedUpdateInfo>,
    pub(crate) busy: BTreeSet<String>,
    pub(crate) preview_path: Option<PathBuf>,
    pub(crate) preview_text: Option<String>,
    pub(crate) error: Option<String>,
    pub(crate) note: Option<String>,
}

fn path_origin_hint(path: &std::path::Path) -> Option<&'static str> {
    let norm = path.to_string_lossy().replace('\\', "/").to_ascii_lowercase();
    if norm.contains("/.venv/") || norm.contains("/venv/") {
        Some(".venv")
    } else if norm.contains("/node_modules/") {
        Some("node_modules")
    } else {
        None
    }
}

fn provenance_badge(
    provenance: Option<&LspProvenance>,
    fallback_source: ServerSourceKind,
    fallback_path: Option<&std::path::Path>,
) -> (String, String) {
    match provenance {
        Some(LspProvenance::Managed { path, .. }) => ("管理".to_owned(), path.display().to_string()),
        Some(LspProvenance::ProjectLocal { path }) => (
            path_origin_hint(path).unwrap_or("プロジェクト").to_owned(),
            path.display().to_string(),
        ),
        Some(LspProvenance::External { path, manager, .. }) => {
            let label = path_origin_hint(path).map(str::to_owned).unwrap_or_else(|| {
                match manager.as_deref() {
                    Some("OS 標準 PATH") | None => "PATH".to_owned(),
                    Some(name) => name.to_owned(),
                }
            });
            (label, path.display().to_string())
        }
        None => (
            fallback_path
                .and_then(path_origin_hint)
                .unwrap_or_else(|| lsp_source_kind_label(fallback_source))
                .to_owned(),
            fallback_path
                .map(|p| p.display().to_string())
                .unwrap_or_else(|| "見つかりませんでした".into()),
        ),
    }
}

fn location_label(loc: &Location) -> String {
    match loc {
        Location::Native => "この PC".into(),
        Location::Wsl { distro } => format!("WSL: {distro}"),
    }
}

fn location_key(loc: &Location) -> String {
    match loc {
        Location::Native => "native".into(),
        Location::Wsl { distro } => format!("wsl-{distro}"),
    }
}

pub(crate) fn sync(root: &mut RootView, cx: &mut Context<RootView>) {
    if !root.settings.open || root.settings.page() != Page::Lsp {
        return;
    }
    if root.settings.lsp.loading
        || root.settings.lsp.loaded_location.as_ref() == Some(&root.settings.lsp.location)
    {
        return;
    }
    let home = root.lsp_home();
    let prefs = root.fill.prefs.lsp.clone();
    let project_root = root.lsp_project_root();
    let loaded_marker = root.settings.lsp.location.clone();
    root.settings.lsp.loading = true;
    cx.spawn(async move |view, cx| {
        let res = cx
            .background_executor()
            .spawn(async move {
                let distros: Vec<String> = if HostOs::current() == HostOs::Windows {
                    location::list_distros(HostOs::Windows)
                        .unwrap_or_default()
                        .into_iter()
                        .filter(|d| location::is_user_distro(&d.name))
                        .map(|d| d.name)
                        .collect()
                } else {
                    Vec::new()
                };
                let native = manager::detect_servers_with_prefs(
                    &home,
                    project_root.as_deref(),
                    &Location::Native,
                    &prefs,
                    true,
                );
                let mut wsl_detected = Vec::with_capacity(distros.len());
                for distro in &distros {
                    let loc = Location::Wsl {
                        distro: distro.clone(),
                    };
                    let rows = manager::detect_servers_with_prefs(
                        &home,
                        project_root.as_deref(),
                        &loc,
                        &prefs,
                        true,
                    );
                    wsl_detected.push((distro.clone(), rows));
                }
                (distros, native, wsl_detected)
            })
            .await;
        let _ = view.update(cx, |root, cx| {
            let state = &mut root.settings.lsp;
            state.loading = false;
            state.wsl_distros = res.0;
            state.detected = res.1;
            state.wsl_detected = res.2;
            for det in &mut state.detected {
                if let Some(info) = state.updates.get(&det.server_id) {
                    if info.update_available {
                        det.update_available = info.latest_version.clone();
                    }
                }
            }
            state.loaded_location = Some(loaded_marker);
            cx.notify();
        });
    })
    .detach();
}

fn save_lsp_prefs(root: &mut RootView, cx: &mut Context<RootView>) {
    root.sync_lsp_config();
    root.last_error = root.save_ui_preferences().err();
    root.invalidate_lsp_cache();
    cx.notify();
}

fn check_updates(root: &mut RootView, cx: &mut Context<RootView>) {
    if root.settings.lsp.checking_updates {
        return;
    }
    let home = root.lsp_home();
    root.settings.lsp.checking_updates = true;
    root.settings.lsp.error = None;
    root.settings.lsp.note = None;
    cx.notify();
    cx.spawn(async move |view, cx| {
        let infos = cx
            .background_executor()
            .spawn(async move { manager::check_managed_updates(&home, &Location::Native) })
            .await;
        let _ = view.update(cx, |root, cx| {
            let state = &mut root.settings.lsp;
            state.checking_updates = false;
            let mut available = 0usize;
            for info in infos {
                if info.update_available {
                    available += 1;
                }
                if let Some(det) = state
                    .detected
                    .iter_mut()
                    .find(|d| d.server_id == info.server_id)
                {
                    det.update_available = info
                        .update_available
                        .then(|| info.latest_version.clone())
                        .flatten();
                }
                state.updates.insert(info.server_id.clone(), info);
            }
            state.note = Some(if available == 0 {
                "更新できる言語サーバーはありません".into()
            } else {
                format!("{available} 件の更新があります")
            });
            cx.notify();
        });
    })
    .detach();
}

fn run_server_package_action(
    root: &mut RootView,
    location: Location,
    server_id: String,
    action: PackageAction,
    cx: &mut Context<RootView>,
) {
    let home = root.lsp_home();
    let busy_key = format!("{}:{server_id}", location_key(&location));
    if !root.settings.lsp.busy.insert(busy_key.clone()) {
        return;
    }
    root.sync_lsp_config();
    let pool_opt = root.lsp_running_pool();
    root.settings.lsp.error = None;
    root.settings.lsp.note = None;
    cx.notify();
    let verb = match action {
        PackageAction::Install => "導入",
        PackageAction::Update => "更新",
        PackageAction::Remove => "削除",
    };
    cx.spawn(async move |view, cx| {
        let sid = server_id.clone();
        let loc = location.clone();
        let res = cx
            .background_executor()
            .spawn(async move {
                match action {
                    PackageAction::Install => {
                        if let Some(pool) = &pool_opt {
                            pool.clear_install_failure(&loc, &sid);
                        }
                        manager::install_server(&sid, &home, &loc)
                            .map(|p| format!("{sid} を導入しました ({})", p.display()))
                            .map_err(|e| e.to_string())
                    }
                    PackageAction::Update => {
                        if let Some(pool) = pool_opt {
                            return pool
                                .hot_swap_update(loc, sid.clone(), None, None)
                                .await
                                .map(|p| format!("{sid} を更新しました ({})", p.display()))
                                .map_err(|e| e.to_string());
                        }
                        manager::update_server(&sid, &home, &loc)
                            .map(|p| format!("{sid} を更新しました ({})", p.display()))
                            .map_err(|e| e.to_string())
                    }
                    PackageAction::Remove => manager::remove_managed_server(&sid, &home, &loc)
                        .map(|()| format!("{sid} を削除しました"))
                        .map_err(|e| e.to_string()),
                }
            })
            .await;
        let _ = view.update(cx, |root, cx| {
            let state = &mut root.settings.lsp;
            state.busy.remove(&busy_key);
            match res {
                Ok(msg) => {
                    state.note = Some(msg);
                    if matches!(action, PackageAction::Update | PackageAction::Remove) {
                        state.updates.remove(&server_id);
                    }
                    state.loaded_location = None;
                    root.invalidate_lsp_cache();
                }
                Err(err) => {
                    state.error = Some(format!("{server_id} を{verb}できませんでした: {err}"));
                }
            }
            sync(root, cx);
            cx.notify();
        });
    })
    .detach();
}

#[derive(Clone, Copy)]
enum PackageAction {
    Install,
    Update,
    Remove,
}

fn open_toml_in_editor(root: &mut RootView, path: PathBuf, ensure_global: bool, cx: &mut Context<RootView>) {
    let home = root.lsp_home();
    let editor = root.fill.prefs.editor.clone();
    cx.spawn(async move |view, cx| {
        let res = cx
            .background_executor()
            .spawn(async move {
                let target = if ensure_global {
                    manager::ensure_servers_toml_template(&home).map_err(|e| e.to_string())?
                } else {
                    if let Some(parent) = path.parent() {
                        std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
                    }
                    if !path.exists() {
                        std::fs::write(&path, "# .hisyocode/lsp.toml\n")
                            .map_err(|e| e.to_string())?;
                    }
                    path
                };
                hisyocode_core::text::file_view::open_in_editor_at(&target, None, None, &editor)
                    .map(|_| target)
            })
            .await;
        let _ = view.update(cx, |root, cx| {
            match res {
                Ok(path) => {
                    root.settings.lsp.note = Some(format!("{} を開きました", path.display()));
                    root.settings.lsp.error = None;
                }
                Err(err) => {
                    root.settings.lsp.error = Some(format!("設定ファイルを開けませんでした: {err}"));
                }
            }
            cx.notify();
        });
    })
    .detach();
}

fn toggle_toml_preview(root: &mut RootView, path: PathBuf, ensure_global: bool, cx: &mut Context<RootView>) {
    if root.settings.lsp.preview_path.as_deref() == Some(path.as_path()) {
        root.settings.lsp.preview_path = None;
        root.settings.lsp.preview_text = None;
        cx.notify();
        return;
    }
    let home = root.lsp_home();
    cx.spawn(async move |view, cx| {
        let res = cx
            .background_executor()
            .spawn(async move {
                let target = if ensure_global {
                    manager::ensure_servers_toml_template(&home).map_err(|e| e.to_string())?
                } else {
                    path
                };
                if !target.exists() {
                    return Ok((target, "まだ作成されていません".to_owned()));
                }
                std::fs::read_to_string(&target)
                    .map(|text| (target, text))
                    .map_err(|e| e.to_string())
            })
            .await;
        let _ = view.update(cx, |root, cx| {
            match res {
                Ok((target, text)) => {
                    root.settings.lsp.preview_path = Some(target);
                    root.settings.lsp.preview_text = Some(text);
                    root.settings.lsp.error = None;
                }
                Err(err) => {
                    root.settings.lsp.error = Some(format!("設定ファイルを読めませんでした: {err}"));
                }
            }
            cx.notify();
        });
    })
    .detach();
}

fn parse_csv(raw: &str) -> Vec<String> {
    raw.split([',', ' ', '　'])
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .collect()
}

fn parse_args(raw: &str) -> Vec<String> {
    raw.split_whitespace().map(str::to_owned).collect()
}

fn custom_server_id(name: &str, command: &str) -> String {
    let slug = |raw: &str| -> String {
        raw.chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                    c.to_ascii_lowercase()
                } else {
                    '-'
                }
            })
            .collect::<String>()
            .trim_matches('-')
            .to_owned()
    };
    let id = slug(name);
    if !id.is_empty() {
        return id;
    }
    let stem = std::path::Path::new(command)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or(command);
    slug(stem)
}

fn add_custom_server(root: &mut RootView, cx: &mut Context<RootView>) {
    let field = |key: &str| {
        root.settings
            .group_filters
            .get(key)
            .map(|s| s.trim().to_owned())
            .unwrap_or_default()
    };
    let name = field(FORM_NAME_KEY);
    let extensions = parse_csv(&field(FORM_EXT_KEY));
    let command = field(FORM_CMD_KEY);
    let args = parse_args(&field(FORM_ARGS_KEY));
    let root_markers = parse_csv(&field(FORM_MARKERS_KEY));

    if name.is_empty() {
        root.settings.lsp.error = Some("名前を入力してください".into());
        cx.notify();
        return;
    }
    if command.is_empty() {
        root.settings.lsp.error = Some("コマンドを入力してください".into());
        cx.notify();
        return;
    }
    let spec = ServerSpec {
        id: custom_server_id(&name, &command),
        display_name: name.clone(),
        command,
        args,
        extensions: extensions
            .into_iter()
            .map(|e| e.trim_start_matches('.').to_ascii_lowercase())
            .collect(),
        language_ids: BTreeMap::new(),
        default_language_id: None,
        root_markers,
        initialization_options: None,
        install: hisyocode_core::lsp::InstallRecipe::SystemOnly,
    };
    let home = root.lsp_home();
    let preview_path = root.settings.lsp.preview_path.clone();
    root.settings.lsp.error = None;
    root.settings.lsp.note = None;
    cx.spawn(async move |view, cx| {
        let added_id = spec.id.clone();
        let res = cx
            .background_executor()
            .spawn(async move {
                let path = manager::ensure_servers_toml_template(&home)
                    .map_err(|e| e.to_string())?;
                catalog::append_custom_server_to_toml(&path, &spec).map_err(|e| e.to_string())?;
                let preview = (preview_path.as_deref() == Some(path.as_path()))
                    .then(|| std::fs::read_to_string(&path).ok());
                Ok::<_, String>((path, preview))
            })
            .await;
        let _ = view.update(cx, |root, cx| {
            match res {
                Ok((path, preview)) => {
                    for key in [
                        FORM_NAME_KEY,
                        FORM_EXT_KEY,
                        FORM_CMD_KEY,
                        FORM_ARGS_KEY,
                        FORM_MARKERS_KEY,
                    ] {
                        root.settings.group_filters.remove(key);
                    }
                    root.settings.focused_filter = None;
                    root.settings.lsp.note = Some(format!("{added_id} を追加しました"));
                    if let Some(text) = preview {
                        if root.settings.lsp.preview_path.as_deref() == Some(path.as_path()) {
                            root.settings.lsp.preview_text = text;
                        }
                    }
                    root.settings.lsp.loaded_location = None;
                    root.invalidate_lsp_cache();
                    sync(root, cx);
                }
                Err(err) => {
                    root.settings.lsp.error =
                        Some(format!("カスタムサーバーを追加できませんでした: {err}"));
                }
            }
            cx.notify();
        });
    })
    .detach();
}

fn render_env_server_rows(
    root: &RootView,
    location: &Location,
    rows: &[ServerDetection],
    theme: Theme,
    cx: &mut Context<RootView>,
) -> Vec<gpui::Div> {
    let prefs = &root.fill.prefs.lsp;
    let state = &root.settings.lsp;
    let loc_key = location_key(location);
    let is_native = *location == Location::Native;

    rows.iter()
        .map(|det| {
            let sid = det.server_id.clone();
            let enabled = !prefs.disabled_servers.contains(&sid);
            let busy_key = format!("{loc_key}:{sid}");
            let busy = state.busy.contains(&busy_key);
            let (prov_label, prov_tip) = provenance_badge(
                det.provenance.as_ref(),
                det.source,
                det.resolved_path.as_deref(),
            );
            let update_ver = det.update_available.as_deref().or_else(|| {
                if is_native {
                    state
                        .updates
                        .get(&sid)
                        .filter(|u| u.update_available)
                        .and_then(|u| u.latest_version.as_deref())
                } else {
                    None
                }
            });
            let mut desc = if det.installed {
                let mut parts = vec![prov_label.clone()];
                match (&det.version, update_ver) {
                    (Some(ver), Some(latest)) => parts.push(format!("{ver} → {latest}")),
                    (Some(ver), None) => parts.push(ver.clone()),
                    (None, Some(latest)) => parts.push(format!("更新あり: {latest}")),
                    (None, None) => {}
                }
                if let Some(p) = &det.resolved_path {
                    parts.push(p.display().to_string());
                }
                parts.join(" · ")
            } else if let Some(reason) = &det.skip_reason {
                format!("未導入 · {reason}")
            } else {
                "未導入".to_owned()
            };
            if !det.languages.is_empty() {
                desc = format!("{} — {desc}", det.languages.join(", "));
            }

            let mut actions = div()
                .flex()
                .flex_wrap()
                .justify_end()
                .items_center()
                .gap(theme::SP_2);
            if !det.installed && det.can_install {
                let loc = location.clone();
                let s = sid.clone();
                actions = actions.child(
                    ui::compact_button(
                        SharedString::from(format!("settings-lsp-install-{loc_key}-{sid}")),
                        "導入",
                        ButtonVariant::Secondary,
                        false,
                        !busy,
                        theme,
                    )
                    .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                        run_server_package_action(
                            root,
                            loc.clone(),
                            s.clone(),
                            PackageAction::Install,
                            cx,
                        );
                    })),
                );
            }
            if det.installed && det.source == ServerSourceKind::Managed && det.can_install {
                let loc = location.clone();
                let s_upd = sid.clone();
                actions = actions.child(
                    ui::compact_button(
                        SharedString::from(format!("settings-lsp-update-{loc_key}-{sid}")),
                        if update_ver.is_some() { "更新あり" } else { "更新" },
                        if update_ver.is_some() {
                            ButtonVariant::Primary
                        } else {
                            ButtonVariant::Secondary
                        },
                        false,
                        !busy,
                        theme,
                    )
                    .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                        run_server_package_action(
                            root,
                            loc.clone(),
                            s_upd.clone(),
                            PackageAction::Update,
                            cx,
                        );
                    })),
                );
            }
            if det.installed && det.can_remove {
                let loc = location.clone();
                let s_rm = sid.clone();
                actions = actions.child(
                    ui::compact_button(
                        SharedString::from(format!("settings-lsp-remove-{loc_key}-{sid}")),
                        "削除",
                        ButtonVariant::Ghost,
                        false,
                        !busy,
                        theme,
                    )
                    .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                        run_server_package_action(
                            root,
                            loc.clone(),
                            s_rm.clone(),
                            PackageAction::Remove,
                            cx,
                        );
                    })),
                );
            }
            let toggle_selector = if is_native {
                format!("settings-lsp-toggle-{sid}")
            } else {
                format!("settings-lsp-toggle-{loc_key}-{sid}")
            };
            actions = actions.child(
                toggle_switch(
                    SharedString::from(toggle_selector.clone()),
                    &det.display_name,
                    enabled,
                    theme,
                )
                .debug_selector(move || toggle_selector.clone())
                .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                    let list = &mut root.fill.prefs.lsp.disabled_servers;
                    if let Some(pos) = list.iter().position(|x| x == &sid) {
                        list.remove(pos);
                    } else {
                        list.push(sid.clone());
                    }
                    save_lsp_prefs(root, cx);
                })),
            );

            setting_row(
                div()
                    .flex()
                    .items_center()
                    .gap(theme::SP_2)
                    .min_w_0()
                    .child(det.display_name.clone())
                    .when(det.installed, |title| {
                        title.child(
                            div()
                                .id(SharedString::from(format!(
                                    "settings-lsp-prov-{loc_key}-{}",
                                    det.server_id
                                )))
                                .px(theme::SP_1)
                                .rounded(theme::R_SM)
                                .bg(rgb(theme.bg[2]))
                                .text_size(theme::TEXT_MICRO)
                                .text_color(rgb(theme.fg[1]))
                                .tooltip(theme::tooltip(prov_tip))
                                .child(prov_label),
                        )
                    }),
                &desc,
                actions,
                theme,
            )
        })
        .collect()
}

fn form_input_row(
    root: &RootView,
    key: &'static str,
    label: &'static str,
    desc: &'static str,
    hint: &'static str,
    theme: Theme,
    cx: &mut Context<RootView>,
) -> gpui::Div {
    let value = root
        .settings
        .group_filters
        .get(key)
        .map_or("", String::as_str);
    let active = root.settings.focused_filter.as_deref() == Some(key);
    let shell_id = format!("settings-{key}");
    let control = ui::input_shell(SharedString::from(shell_id.clone()), active, true, theme)
        .debug_selector(move || shell_id.clone())
        .w(gpui::px(240.))
        .h(theme::CONTROL_H)
        .px(theme::SP_2)
        .flex()
        .items_center()
        .child(div().flex_1().min_w_0().child(settings_filter_field_with_hint(
            &root.text_input,
            key,
            value,
            hint,
            cx,
        )))
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(move |root, _, window, cx| {
                root.settings.search_focused = false;
                root.settings.focused_filter = Some(key.to_owned());
                root.focus = Focus::Settings;
                root.ensure_focus(cx).focus(window);
                cx.notify();
            }),
        );
    setting_row(label, desc, control, theme)
}

pub(crate) fn element(root: &RootView, theme: Theme, cx: &mut Context<RootView>) -> AnyElement {
    let prefs = &root.fill.prefs.lsp;
    let state = &root.settings.lsp;

    // 1. 動作とメモリ
    let auto_install_switch = toggle_switch(
        "settings-lsp-auto-install",
        "未導入の言語サーバーを自動で入れる",
        prefs.auto_install,
        theme,
    )
    .debug_selector(|| "settings-lsp-auto-install".into())
    .on_click(cx.listener(|root, _: &ClickEvent, _, cx| {
        root.fill.prefs.lsp.auto_install = !root.fill.prefs.lsp.auto_install;
        save_lsp_prefs(root, cx);
    }));

    let prefer_managed_switch = toggle_switch(
        "settings-lsp-prefer-managed",
        "常に hisyocode 管理版を優先",
        prefs.prefer_managed,
        theme,
    )
    .debug_selector(|| "settings-lsp-prefer-managed".into())
    .on_click(cx.listener(|root, _: &ClickEvent, _, cx| {
        root.fill.prefs.lsp.prefer_managed = !root.fill.prefs.lsp.prefer_managed;
        root.settings.lsp.loaded_location = None;
        save_lsp_prefs(root, cx);
        sync(root, cx);
    }));

    let start_mode = ui::segment_control("settings-lsp-start-mode", theme);
    let start_control = start_mode.row(
        [
            (LspStartMode::OnDemand, "ジャンプ・ホバー時"),
            (LspStartMode::OnOpen, "ファイルを開いた時"),
            (LspStartMode::Manual, "手動のみ"),
        ]
        .map(|(mode, label)| {
            start_mode
                .item(
                    SharedString::from(format!("{mode:?}")),
                    label,
                    prefs.start_mode == mode,
                    true,
                )
                .debug_selector(move || format!("settings-lsp-start-{mode:?}"))
                .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                    root.fill.prefs.lsp.start_mode = mode;
                    save_lsp_prefs(root, cx);
                }))
        }),
    );

    let idle_ctrl = ui::segment_control("settings-lsp-idle-timeout", theme);
    let idle_control = idle_ctrl.row(
        [(5u32, "5分"), (10, "10分"), (30, "30分"), (0, "止めない")].map(|(mins, label)| {
            idle_ctrl
                .item(
                    SharedString::from(format!("{mins}")),
                    label,
                    prefs.idle_timeout_minutes == mins,
                    true,
                )
                .debug_selector(move || format!("settings-lsp-idle-{mins}"))
                .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                    root.fill.prefs.lsp.idle_timeout_minutes = mins;
                    save_lsp_prefs(root, cx);
                }))
        }),
    );

    let max_ctrl = ui::segment_control("settings-lsp-max-running", theme);
    let max_control = max_ctrl.row([1usize, 3, 5].map(|limit| {
        max_ctrl
            .item(
                SharedString::from(format!("{limit}")),
                format!("{limit}"),
                prefs.max_running == limit,
                true,
            )
            .debug_selector(move || format!("settings-lsp-max-{limit}"))
            .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                root.fill.prefs.lsp.max_running = limit;
                save_lsp_prefs(root, cx);
            }))
    }));

    let exec_section = div()
        .flex()
        .flex_col()
        .gap(theme::SP_2)
        .child(section_label("動作とメモリ", theme))
        .children(divided_rows(
            [
                setting_row(
                    "未導入の言語サーバーを自動で入れる",
                    "必要なときに ~/.hisyocode/lsp/ へ自動で取得",
                    auto_install_switch,
                    theme,
                ),
                setting_row(
                    "常に hisyocode 管理版を優先",
                    "PATH の言語サーバーより管理領域の版を先に使う",
                    prefer_managed_switch,
                    theme,
                ),
                setting_row(
                    "起動のタイミング",
                    "メモリを抑えるため既定はジャンプ・ホバー時",
                    start_control,
                    theme,
                ),
                setting_row(
                    "自動停止までの時間",
                    "操作がない言語サーバーを自動停止",
                    idle_control,
                    theme,
                ),
                setting_row(
                    "同時に動かす上限",
                    "上限を超えたら古い順に停止",
                    max_control,
                    theme,
                ),
            ],
            theme,
        ));

    // 2. 言語サーバーの管理（環境別セクション: この PC + 検出済み WSL ディストロ）
    let mut env_sections = div()
        .flex()
        .flex_col()
        .gap(theme::SP_3)
        .child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .gap(theme::SP_2)
                .child(section_label("言語サーバーの管理", theme))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(theme::SP_2)
                        .child(
                            ui::compact_button(
                                "settings-lsp-check-updates",
                                if state.checking_updates {
                                    "確認中…"
                                } else {
                                    "一括で更新を確認"
                                },
                                ButtonVariant::Secondary,
                                false,
                                !state.checking_updates,
                                theme,
                            )
                            .debug_selector(|| "settings-lsp-check-updates".into())
                            .on_click(cx.listener(|root, _: &ClickEvent, _, cx| {
                                check_updates(root, cx);
                            })),
                        )
                        .child(
                            control_button("settings-lsp-refresh", "再確認", state.loading, theme)
                                .on_click(cx.listener(|root, _: &ClickEvent, _, cx| {
                                    root.settings.lsp.loaded_location = None;
                                    sync(root, cx);
                                    cx.notify();
                                })),
                        ),
                ),
        )
        .when_some(state.error.as_ref(), |el, err| {
            el.child(ui::error_banner_shell(theme).child(err.clone()))
        })
        .when_some(state.note.as_ref(), |el, note| {
            el.child(hint(note.clone(), theme))
        });

    let native_rows = render_env_server_rows(root, &Location::Native, &state.detected, theme, cx);
    env_sections = env_sections.child(
        div()
            .flex()
            .flex_col()
            .gap(theme::SP_1)
            .child(hint(location_label(&Location::Native), theme))
            .when(native_rows.is_empty() && state.loading, |el| {
                el.child(hint("確認中…", theme))
            })
            .when(!native_rows.is_empty(), |el| {
                el.children(divided_rows(native_rows, theme))
            }),
    );

    for (distro, rows) in &state.wsl_detected {
        let loc = Location::Wsl {
            distro: distro.clone(),
        };
        let env_rows = render_env_server_rows(root, &loc, rows, theme, cx);
        if !env_rows.is_empty() {
            env_sections = env_sections.child(
                div()
                    .flex()
                    .flex_col()
                    .gap(theme::SP_1)
                    .child(hint(location_label(&loc), theme))
                    .children(divided_rows(env_rows, theme)),
            );
        }
    }

    // 3. カスタムサーバー設定
    let global_toml_path = manager::servers_toml_path(&root.lsp_home());
    let global_toml_display = global_toml_path.display().to_string();
    let project_toml_path = root
        .lsp_project_root()
        .map(|r| r.join(".hisyocode").join("lsp.toml"));

    let mut file_rows = vec![setting_row(
        "servers.toml",
        &global_toml_display,
        div()
            .flex()
            .items_center()
            .gap(theme::SP_2)
            .child({
                let p = global_toml_path.clone();
                ui::compact_button(
                    "settings-lsp-preview-toml",
                    "プレビュー",
                    ButtonVariant::Ghost,
                    state.preview_path.as_deref() == Some(global_toml_path.as_path()),
                    true,
                    theme,
                )
                .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                    toggle_toml_preview(root, p.clone(), true, cx);
                }))
            })
            .child({
                let p = global_toml_path.clone();
                ui::compact_button(
                    "settings-lsp-open-toml",
                    "外部エディタで開く",
                    ButtonVariant::Secondary,
                    false,
                    true,
                    theme,
                )
                .debug_selector(|| "settings-lsp-open-toml".into())
                .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                    open_toml_in_editor(root, p.clone(), true, cx);
                }))
            }),
        theme,
    )];

    if let Some(proj_path) = project_toml_path {
        let proj_display = proj_path.display().to_string();
        let proj_preview = proj_path.clone();
        let proj_open = proj_path.clone();
        let active = state.preview_path.as_deref() == Some(proj_path.as_path());
        file_rows.push(setting_row(
            ".hisyocode/lsp.toml",
            &proj_display,
            div()
                .flex()
                .items_center()
                .gap(theme::SP_2)
                .child(
                    ui::compact_button(
                        "settings-lsp-preview-project-toml",
                        "プレビュー",
                        ButtonVariant::Ghost,
                        active,
                        true,
                        theme,
                    )
                    .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                        toggle_toml_preview(root, proj_preview.clone(), false, cx);
                    })),
                )
                .child(
                    ui::compact_button(
                        "settings-lsp-open-project-toml",
                        "外部エディタで開く",
                        ButtonVariant::Secondary,
                        false,
                        true,
                        theme,
                    )
                    .debug_selector(|| "settings-lsp-open-project-toml".into())
                    .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                        open_toml_in_editor(root, proj_open.clone(), false, cx);
                    })),
                ),
            theme,
        ));
    }

    let preview_box = state.preview_text.as_ref().map(|text| {
        div()
            .id("settings-lsp-toml-preview")
            .debug_selector(|| "settings-lsp-toml-preview".into())
            .w_full()
            .min_w_0()
            .max_h(gpui::px(220.))
            .overflow_y_scroll()
            .p(theme::SP_2)
            .rounded(theme::R_MD)
            .bg(rgb(theme.log))
            .border_1()
            .border_color(rgb(theme.line))
            .font_family(theme::font_mono())
            .text_size(theme::TEXT_MICRO)
            .text_color(rgb(theme.fg[1]))
            .child(text.clone())
    });

    let custom_form = div()
        .flex()
        .flex_col()
        .gap(theme::SP_1)
        .children(divided_rows(
            [
                form_input_row(root, FORM_NAME_KEY, "名前", "サーバー ID / 表示名（例: zls）", "zls", theme, cx),
                form_input_row(
                    root,
                    FORM_EXT_KEY,
                    "対象拡張子",
                    "カンマ区切り（例: zig, zon）",
                    "zig, zon",
                    theme,
                    cx,
                ),
                form_input_row(
                    root,
                    FORM_CMD_KEY,
                    "コマンド",
                    "実行ファイル名またはパス（例: zls）",
                    "zls",
                    theme,
                    cx,
                ),
                form_input_row(
                    root,
                    FORM_ARGS_KEY,
                    "引数",
                    "空白区切り（例: --stdio）",
                    "--stdio",
                    theme,
                    cx,
                ),
                form_input_row(
                    root,
                    FORM_MARKERS_KEY,
                    "ルート目印ファイル",
                    "カンマ区切り（例: build.zig）",
                    "build.zig",
                    theme,
                    cx,
                ),
            ],
            theme,
        ))
        .child(
            div()
                .flex()
                .justify_end()
                .pt(theme::SP_2)
                .child(
                    ui::compact_button(
                        "settings-lsp-custom-add",
                        "追加",
                        ButtonVariant::Primary,
                        false,
                        true,
                        theme,
                    )
                    .debug_selector(|| "settings-lsp-custom-add".into())
                    .on_click(cx.listener(|root, _: &ClickEvent, _, cx| {
                        add_custom_server(root, cx);
                    })),
                ),
        );

    let custom_section = div()
        .flex()
        .flex_col()
        .gap(theme::SP_2)
        .child(section_label("カスタムサーバー設定", theme))
        .children(divided_rows(file_rows, theme))
        .children(preview_box)
        .child(hint("新規カスタムサーバーを追加", theme))
        .child(custom_form);

    div()
        .id("settings-lsp-page")
        .debug_selector(|| "settings-lsp-page".into())
        .flex()
        .flex_col()
        .gap(theme::SP_4)
        .child(exec_section)
        .child(env_sections)
        .child(custom_section)
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::custom_server_id;

    #[test]
    fn custom_server_id_falls_back_to_command_stem_for_non_ascii_names() {
        assert_eq!(custom_server_id("日本語サーバー", "/usr/local/bin/my-lsp.exe"), "my-lsp");
        assert_eq!(custom_server_id("Custom Server", "zls"), "custom-server");
    }
}
