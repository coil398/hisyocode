//! Settings page for read-only LSP execution preferences, server management, and `servers.toml`.

use std::collections::BTreeSet;

use gpui::prelude::*;
use gpui::{AnyElement, ClickEvent, Context, SharedString, div};
use hisyocode_core::agent::location::{self, HostOs, Location};
use hisyocode_core::lsp::{ServerDetection, ServerSourceKind, manager};
use hisyocode_core::ui_prefs::LspStartMode;

use crate::root::{RootView, lsp_source_kind_label};
use crate::settings::{Page, control_button, divided_rows, hint, section_label, setting_row, toggle_switch};
use crate::theme::{self, Theme};
use crate::ui::{self, ButtonVariant};

#[derive(Default)]
pub(crate) struct State {
    pub(crate) location: Location,
    pub(crate) wsl_distros: Vec<String>,
    pub(crate) detected: Vec<ServerDetection>,
    pub(crate) loading: bool,
    pub(crate) loaded_location: Option<Location>,
    pub(crate) busy: BTreeSet<String>,
    pub(crate) error: Option<String>,
    pub(crate) note: Option<String>,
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
    let location = root.settings.lsp.location.clone();
    let home = root.lsp_home();
    let disabled = root.fill.prefs.lsp.disabled_servers.clone();
    root.settings.lsp.loading = true;
    cx.spawn(async move |view, cx| {
        let loc = location.clone();
        let res = cx
            .background_executor()
            .spawn(async move {
                let distros = if HostOs::current() == HostOs::Windows {
                    location::list_distros(HostOs::Windows)
                        .unwrap_or_default()
                        .into_iter()
                        .filter(|d| location::is_user_distro(&d.name))
                        .map(|d| d.name)
                        .collect()
                } else {
                    Vec::new()
                };
                let detected =
                    manager::detect_servers_with_versions(&home, None, &loc, &disabled);
                (distros, detected)
            })
            .await;
        let _ = view.update(cx, |root, cx| {
            let state = &mut root.settings.lsp;
            state.loading = false;
            state.wsl_distros = res.0;
            if state.location == location {
                state.detected = res.1;
                state.loaded_location = Some(location);
            }
            cx.notify();
        });
    })
    .detach();
}

fn save_lsp_prefs(root: &mut RootView, cx: &mut Context<RootView>) {
    root.sync_lsp_config();
    root.last_error = root.save_ui_preferences().err();
    cx.notify();
}

fn run_server_package_action(
    root: &mut RootView,
    server_id: String,
    action: PackageAction,
    cx: &mut Context<RootView>,
) {
    let location = root.settings.lsp.location.clone();
    let home = root.lsp_home();
    if !root.settings.lsp.busy.insert(server_id.clone()) {
        return;
    }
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
        let res = cx
            .background_executor()
            .spawn(async move {
                match action {
                    PackageAction::Install => manager::install_server(&sid, &home, &location)
                        .map(|p| format!("{sid} を導入しました ({})", p.display()))
                        .map_err(|e| e.to_string()),
                    PackageAction::Update => manager::update_server(&sid, &home, &location)
                        .map(|p| format!("{sid} を更新しました ({})", p.display()))
                        .map_err(|e| e.to_string()),
                    PackageAction::Remove => manager::remove_managed_server(&sid, &home, &location)
                        .map(|()| format!("{sid} を削除しました"))
                        .map_err(|e| e.to_string()),
                }
            })
            .await;
        let _ = view.update(cx, |root, cx| {
            let state = &mut root.settings.lsp;
            state.busy.remove(&server_id);
            match res {
                Ok(msg) => {
                    state.note = Some(msg);
                    state.loaded_location = None;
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

fn open_servers_toml(root: &mut RootView, cx: &mut Context<RootView>) {
    let home = root.lsp_home();
    let editor = root.fill.prefs.editor.clone();
    cx.spawn(async move |view, cx| {
        let res = cx
            .background_executor()
            .spawn(async move {
                let path = manager::ensure_servers_toml_template(&home)
                    .map_err(|e| e.to_string())?;
                hisyocode_core::text::file_view::open_in_editor_at(&path, None, None, &editor)
                    .map(|_| path)
            })
            .await;
        let _ = view.update(cx, |root, cx| {
            match res {
                Ok(path) => {
                    root.settings.lsp.note =
                        Some(format!("{} を開きました", path.display()));
                    root.settings.lsp.error = None;
                }
                Err(err) => {
                    root.settings.lsp.error =
                        Some(format!("servers.toml を開けませんでした: {err}"));
                }
            }
            cx.notify();
        });
    })
    .detach();
}

pub(crate) fn element(root: &RootView, theme: Theme, cx: &mut Context<RootView>) -> AnyElement {
    let prefs = &root.fill.prefs.lsp;
    let state = &root.settings.lsp;

    // 1. Execution settings
    let start_mode = ui::segment_control("settings-lsp-start-mode", theme);
    let start_control = start_mode.row(
        [
            (LspStartMode::OnDemand, "ジャンプ・ホバー時に起動"),
            (LspStartMode::OnOpen, "ファイルを開いた時に起動"),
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
        [(5u32, "5分"), (10, "10分"), (30, "30分"), (0, "オフ")].map(|(mins, label)| {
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
        .child(section_label("実行設定", theme))
        .children(divided_rows(
            [
                setting_row(
                    "起動タイミング",
                    "不要なメモリ消費を抑えるため既定はオンデマンド起動",
                    start_control,
                    theme,
                ),
                setting_row(
                    "アイドル自動停止",
                    "指定時間操作がないサーバーを自動停止",
                    idle_control,
                    theme,
                ),
                setting_row(
                    "同時稼働数の上限",
                    "超過したサーバーは古い順に停止",
                    max_control,
                    theme,
                ),
            ],
            theme,
        ));

    // 2. Location switcher + server list
    let mut locations = vec![Location::Native];
    for distro in &state.wsl_distros {
        locations.push(Location::Wsl {
            distro: distro.clone(),
        });
    }
    let loc_control = (locations.len() > 1).then(|| {
        let seg = ui::segment_control("settings-lsp-location", theme);
        seg.row(locations.into_iter().map(|loc| {
            let selected = state.location == loc;
            let label = location_label(&loc);
            let key = location_key(&loc);
            seg.item(SharedString::from(key.clone()), label, selected, true)
                .debug_selector(move || format!("settings-lsp-loc-{key}"))
                .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                    root.settings.lsp.location = loc.clone();
                    root.settings.lsp.loaded_location = None;
                    sync(root, cx);
                    cx.notify();
                }))
        }))
    });

    let server_rows: Vec<gpui::Div> = state
        .detected
        .iter()
        .map(|det| {
            let sid = det.server_id.clone();
            let enabled = !prefs.disabled_servers.contains(&sid);
            let busy = state.busy.contains(&sid);
            let source_label = lsp_source_kind_label(det.source);
            let mut desc = if det.installed {
                match (&det.version, &det.resolved_path) {
                    (Some(ver), Some(p)) => format!("{source_label} · {ver} · {}", p.display()),
                    (None, Some(p)) => format!("{source_label} · {}", p.display()),
                    (Some(ver), None) => format!("{source_label} · {ver}"),
                    (None, None) => source_label.to_owned(),
                }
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
                let s = sid.clone();
                actions = actions.child(
                    ui::compact_button(
                        SharedString::from(format!("settings-lsp-install-{sid}")),
                        "導入",
                        ButtonVariant::Secondary,
                        false,
                        !busy,
                        theme,
                    )
                    .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                        run_server_package_action(root, s.clone(), PackageAction::Install, cx);
                    })),
                );
            }
            if det.installed && det.source == ServerSourceKind::Managed && det.can_install {
                let s_upd = sid.clone();
                actions = actions.child(
                    ui::compact_button(
                        SharedString::from(format!("settings-lsp-update-{sid}")),
                        "更新",
                        ButtonVariant::Secondary,
                        false,
                        !busy,
                        theme,
                    )
                    .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                        run_server_package_action(root, s_upd.clone(), PackageAction::Update, cx);
                    })),
                );
            }
            if det.installed && det.can_remove {
                let s_rm = sid.clone();
                actions = actions.child(
                    ui::compact_button(
                        SharedString::from(format!("settings-lsp-remove-{sid}")),
                        "削除",
                        ButtonVariant::Ghost,
                        false,
                        !busy,
                        theme,
                    )
                    .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                        run_server_package_action(root, s_rm.clone(), PackageAction::Remove, cx);
                    })),
                );
            }
            let s_toggle = sid.clone();
            actions = actions.child(
                toggle_switch(
                    SharedString::from(format!("settings-lsp-toggle-{sid}")),
                    &det.display_name,
                    enabled,
                    theme,
                )
                .debug_selector(move || format!("settings-lsp-toggle-{s_toggle}"))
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

            setting_row(det.display_name.clone(), &desc, actions, theme)
        })
        .collect();

    let server_section = div()
        .flex()
        .flex_col()
        .gap(theme::SP_2)
        .child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .gap(theme::SP_2)
                .child(section_label("言語サーバー", theme))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(theme::SP_2)
                        .children(loc_control)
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
        })
        .when(server_rows.is_empty() && state.loading, |el| {
            el.child(hint("確認中…", theme))
        })
        .when(!server_rows.is_empty(), |el| el.children(divided_rows(server_rows, theme)));

    // 3. Custom servers.toml
    let toml_path = manager::servers_toml_path(&root.lsp_home());
    let toml_display = toml_path.display().to_string();
    let custom_section = div()
        .flex()
        .flex_col()
        .gap(theme::SP_2)
        .child(section_label("カスタム設定", theme))
        .children(divided_rows(
            [setting_row(
                "servers.toml",
                &toml_display,
                ui::compact_button(
                    "settings-lsp-open-toml",
                    "servers.toml を開く",
                    ButtonVariant::Secondary,
                    false,
                    true,
                    theme,
                )
                .debug_selector(|| "settings-lsp-open-toml".into())
                .on_click(cx.listener(|root, _: &ClickEvent, _, cx| {
                    open_servers_toml(root, cx);
                })),
                theme,
            )],
            theme,
        ));

    div()
        .id("settings-lsp-page")
        .debug_selector(|| "settings-lsp-page".into())
        .flex()
        .flex_col()
        .gap(theme::SP_4)
        .child(exec_section)
        .child(server_section)
        .child(custom_section)
        .into_any_element()
}
