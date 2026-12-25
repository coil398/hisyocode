use super::*;

pub(super) fn localize_duration(value: String, lang: UiLanguage) -> String {
    if lang == UiLanguage::Ja { return value; }
    value.replace(" 日", " days").replace(" 時間", " hours").replace(" 分", " minutes")
}

pub(super) fn commands(lang: UiLanguage, cx: &mut Context<RootView>, entries: &[(&'static str, &'static str)], theme: Theme) -> gpui::Div {
    div().flex().flex_wrap().justify_end().gap_1()
        .children(entries.iter().map(|&(id, label)| crate::root::command_button(cx, id, ui_label(lang, label), theme)))
}

pub(super) fn value_button(lang: UiLanguage, cx: &mut Context<RootView>, command: &'static str, label: &'static str, value: String, theme: Theme) -> impl IntoElement {
    control_button(format!("{command}-{value}"), ui_label(lang, label), false, theme)
        .on_click(cx.listener(move |root, _: &gpui::ClickEvent, _, cx| {
            root.last_error = root.command_with_value(command, &value).err();
            root.refresh_frame(cx);
            cx.notify();
        }))
}

pub(crate) fn settings_menu(
    id: &str,
    tooltip: &str,
    label: impl IntoElement,
    rows: Vec<gpui::AnyElement>,
    settings: &Settings,
    theme: Theme,
    cx: &mut Context<RootView>,
) -> impl IntoElement {
    let id = id.to_owned();
    let open = settings.menu.as_deref() == Some(id.as_str());
    let selector = id.clone();
    let error_details = id == "settings-error-details";
    let labelled = matches!(id.as_str(), "settings-peer-menu" | "mcp-app-menu") || id.starts_with("remote-route-add-");
    ui::button_shell(
        SharedString::from(id.clone()),
        if labelled { ButtonVariant::Secondary } else { ButtonVariant::Ghost },
        open,
        true,
        theme,
    )
    .when(!labelled, |button| button.h(CONTROL_SM_H).px(if error_details { SP_2 } else { SP_1 }))
    .debug_selector(move || selector.clone())
    .relative()
    .child(label)
    .tooltip(theme::tooltip(tooltip.to_owned()))
    .on_click(cx.listener(move |root, _: &gpui::ClickEvent, _, cx| {
        root.settings.menu = if root.settings.menu.as_ref() == Some(&id) {
            None
        } else {
            Some(id.clone())
        };
        cx.notify();
    }))
    .when(open, |trigger| {
        trigger.child(ui::trigger_popover(
            gpui::Corner::TopRight,
            ui::popover_surface(theme)
                .id("settings-menu")
                .w(if error_details {
                    theme::MENU_W_MAX
                } else {
                    theme::MENU_W_MIN
                })
                .p(SP_1)
                .flex()
                .flex_col()
                .overflow_y_scroll()
                .on_mouse_down_out(cx.listener(|root, _: &gpui::MouseDownEvent, _, cx| {
                    root.settings.menu = None;
                    cx.notify();
                }))
                .children(rows),
            None,
        ))
    })
}

pub(super) fn collapsible_group(
    id: &str,
    title: String,
    settings: &Settings,
    theme: Theme,
    cx: &mut Context<RootView>,
) -> gpui::Div {
    let expanded = settings.expanded_groups.contains(id);
    let id = id.to_owned();
    let selector = id.clone();
    div().flex().flex_col().min_w_0().child(
        crate::ui::button_shell(
            gpui::SharedString::from(id.clone()),
            crate::ui::ButtonVariant::Ghost,
            false,
            true,
            theme,
        )
        .child(crate::ui::animated_disclosure_icon(
            expanded,
            px(14.),
            theme.fg[1],
        ))
        .child(title.to_owned())
        .debug_selector(move || selector.clone())
        .w_full()
        .justify_start()
        .my_1()
        .on_click(cx.listener(move |root, _: &gpui::ClickEvent, _, cx| {
            root.hermes.editing = None;
            root.plugins.settings_editing = None;
            if !root.settings.expanded_groups.remove(&id) {
                root.settings.expanded_groups.insert(id.clone());
            }
            root.settings.focused_filter = None;
            cx.notify();
        })),
    )
}

fn group_filter(id: &str, root: &RootView, theme: Theme, cx: &mut Context<RootView>) -> impl IntoElement {
    let query = root.settings.group_filters.get(id).map_or("", String::as_str);
    let active = root.settings.focused_filter.as_deref() == Some(id);
    let id = id.to_owned();
    let selector = format!("{id}-filter");
    ui::input_shell(SharedString::from(selector.clone()), active, true, theme)
        .debug_selector(move || selector.clone())
        .h(CONTROL_H)
        .px(SP_2)
        .flex()
        .items_center()
        .child(settings_filter_field(&root.text_input, &id, query, cx))
        .when(!query.is_empty(), |filter| filter.child(
            crate::ui::icon_close_button(SharedString::from(format!("{id}-filter-clear")), "検索をクリア", theme)
                .on_click(cx.listener(move |root, _: &gpui::ClickEvent, window, cx| {
                    let had_query = root.settings.group_filters.get(&id).is_some_and(|query| !query.is_empty());
                    root.settings.group_filters.insert(id.clone(), String::new());
                    root.settings.focused_filter = had_query.then(|| id.clone());
                    root.settings.search_focused = false;
                    root.focus = Focus::Settings;
                    root.ensure_focus(cx).focus(window);
                    cx.notify();
                })),
        ))
}

pub(super) fn model_visibility_groups(
    root: &RootView, prefs: &ModelPrefs, theme: Theme, cx: &mut Context<RootView>,
) -> Vec<gpui::Div> {
    use hisyocode_core::{agent::ProviderId, providers::model_prefs::FavoriteModel};
    let mut groups = Vec::new();
    for entry in &root.models.entries {
        if entry.models.is_empty() { continue; }
        let place = crate::live::location_label(&entry.location);
        let provider = match entry.provider.to_ascii_lowercase().as_str() {
            "antigravity" => "agy".to_owned(),
            name => name.to_owned(),
        };
        let id = format!("model-group-{provider}-{place}");
        let models: BTreeMap<_, _> = entry.models.iter().map(|model| (model.id.as_str(), model)).collect();
        let title = format!("{} · {place} · {} 件", crate::live::provider_label(&provider), models.len());
        let mut group = collapsible_group(&id, title, &root.settings, theme, cx);
        if root.settings.expanded_groups.contains(&id) {
            let target = |model: &str| FavoriteModel {
                remote: None,
                location: entry.location.clone(),
                provider: ProviderId(provider.clone()),
                model: model.to_owned(),
            };
            let targets: Vec<_> = models.keys().map(|id| target(id)).collect();
            let actions = div().flex().gap_2().my_1()
                .children([(true, "すべて表示"), (false, "すべて隠す")].into_iter().map(|(visible, label)| {
                    let targets = targets.clone();
                    control_button(format!("{id}-{visible}"), label, false, theme)
                        .on_click(cx.listener(move |root, _: &gpui::ClickEvent, _, cx| {
                            root.last_error = root.set_group_model_visibility(&targets, visible).err();
                            cx.notify();
                        }))
                }));
            group = group.child(actions);
            let query = if models.len() > 20 {
                group = group.child(group_filter(&id, root, theme, cx));
                root.settings.group_filters.get(&id).map_or(String::new(), |query| query.trim().to_lowercase())
            } else {
                String::new()
            };
            group = group.children(models.into_iter().filter(|(_, model)| {
                model.name.to_lowercase().contains(&query)
                    || model.id.to_lowercase().contains(&query)
            }).map(|(key, model)| {
                let targets = [target(key)];
                let hidden = prefs.is_catalog_model_hidden(model, target);
                let name = model.display_name();
                setting_row(name.to_owned(), "",
                    toggle_switch(format!("{id}-{key}"), name, !hidden, theme)
                        .on_click(cx.listener(move |root, _: &gpui::ClickEvent, _, cx| {
                            root.last_error = root.set_group_model_visibility(&targets, hidden).err();
                            cx.notify();
                        })), theme)
            }));
        }
        groups.push(group);
    }
    let unavailable: Vec<_> = prefs.hidden.iter().filter(|id| !root.models.entries.iter()
        .any(|entry| entry.models.iter().any(|model| model.matches_id(id))))
        .cloned().collect();
    if !unavailable.is_empty() {
        let id = "model-group-unavailable";
        let group = collapsible_group(id, format!("未取得のモデル · {} 件", unavailable.len()), &root.settings, theme, cx);
        groups.push(group.when(root.settings.expanded_groups.contains(id), |group| {
            group.children(unavailable.into_iter().map(|model| setting_row(model.clone(), "",
                toggle_switch(format!("{id}-{model}"), &model, false, theme)
                    .on_click(cx.listener(move |root, _: &gpui::ClickEvent, _, cx| {
                        root.last_error = root.set_model_visibility(&model, true).err();
                        cx.notify();
                    })), theme)))
        }));
    }
    if groups.is_empty() {
        groups.push(hint("「再確認」でモデルを取得", theme));
    }
    groups
}

pub(crate) fn divided_rows(
    rows: impl IntoIterator<Item = gpui::Div>,
    theme: Theme,
) -> impl Iterator<Item = gpui::Div> {
    let mut rows = rows.into_iter().peekable();
    std::iter::from_fn(move || {
        let row = rows.next()?;
        Some(row.when(rows.peek().is_some(), |row| {
            row.border_b_1().border_color(rgb(theme.line))
        }))
    })
}

pub(crate) fn section_label(text: impl Into<SharedString>, theme: Theme) -> gpui::Div {
    ui::section_heading(text, theme).pt(SP_8).pb(SP_2)
}

fn format_deepseek_price(price: Option<deepseek_config::ApiPrice>) -> String {
    match price {
        None => "単価未設定".into(),
        Some(price) => match price.cached_input {
            Some(cached) => format!("入力 ${} / キャッシュ ${} / 出力 ${}", price.input, cached, price.output),
            None => format!("入力 ${} / 出力 ${}", price.input, price.output),
        },
    }
}

pub(super) fn deepseek_settings(root: &RootView, cx: &mut Context<RootView>, theme: Theme) -> gpui::Div {
    let cfg = &root.settings.deepseek_config;
    let edit = root.settings.deepseek_edit_id();
    let has_key = |id: &str| !matches!(root.settings.deepseek_key_status.get(id), None | Some(ApiKeyStatus::Missing));
    let order = cfg.ordered_backends_with_keys(None, &has_key);
    let mode = if cfg.routing_enabled {
        "ルーティングモード".to_owned()
    } else {
        format!("単一モード · {}", cfg.backend_name(&cfg.active_backend))
    };
    let mut list = div().w_full().flex().flex_col().gap_1()
        .child(setting_row("API ルーティング", &mode,
            toggle(cx, "deepseek.toggleRouting", "API ルーティング", cfg.routing_enabled, theme, "deepseek.toggleRouting"),
            theme))
        .child(setting_row(
            if cfg.routing_enabled { "API の優先順位" } else { "API 接続先" },
            if !cfg.routing_enabled { "" } else if cfg.priority.is_empty() { "料金順（入力＋出力）" } else { "手動順" },
            div().flex().flex_wrap().justify_end().gap_1()
                .when(cfg.routing_enabled && !cfg.priority.is_empty(), |row| row.child(
                    crate::root::command_button(cx, "deepseek.autoOrder", "料金順に戻す", theme)))
                .child(crate::root::command_button(cx, "deepseek.add", "API を追加", theme)),
            theme,
        ));
    let candidates: Vec<_> = order.iter().copied().filter(|id| cfg.routes_through_with_key(id, has_key(id))).collect();
    // 候補の下に、まだ料金を設定していないプリセットを表示する。
    for id in candidates.iter().copied().chain(order.into_iter().filter(|id| !cfg.routes_through_with_key(id, has_key(id)))) {
        let selected = id == edit;
        let rank = cfg.routing_enabled.then(|| candidates.iter().position(|&candidate| candidate == id)).flatten();
        let key_status = match root.settings.deepseek_key_status.get(id) {
            Some(ApiKeyStatus::Configured) => "キー設定済み".to_owned(),
            Some(ApiKeyStatus::Environment(name)) => format!("環境変数（{name}）"),
            Some(ApiKeyStatus::OpenCodeAuth) => "OpenCode 認証".to_owned(),
            _ => "キー未設定".to_owned(),
        };
        let price = format_deepseek_price(cfg.price_for(id, None));
        let description = match rank {
            Some(rank) => format!("優先 {} · {price} · {key_status}", rank + 1),
            None if cfg.routing_enabled => format!("候補外 · {key_status}"),
            None if id == cfg.active_backend => format!("使用中 · {key_status}"),
            None => key_status,
        };
        let mut controls = div().flex().flex_wrap().justify_end().gap_1();
        if let Some(rank) = rank {
            for (direction, label, enabled) in [
                ("up", "上へ", rank > 0),
                ("down", "下へ", rank + 1 < candidates.len()),
            ] {
                if enabled {
                    let command = format!("deepseek.move:{direction}:{id}");
                    controls = controls.child(control_button(command.clone(), label, false, theme)
                        .on_click(cx.listener(move |root, _: &gpui::ClickEvent, _, cx| {
                            root.last_error = root.dispatch(&command).err();
                            cx.notify();
                        })));
                }
            }
        }
        let selector = format!("deepseek-backend-{id}");
        let command = format!("deepseek.backend:{id}");
        controls = controls.child(control_button(selector.clone(), if selected { "編集中" } else { "編集" }, selected, theme)
            .debug_selector(move || selector.clone())
            .on_click(cx.listener(move |root, _: &gpui::ClickEvent, _, cx| {
                root.last_error = root.dispatch(&command).err();
                cx.notify();
            })));
        list = list.child(setting_row(cfg.backend_name(id).to_owned(), &description, controls, theme));
    }
    let Some(backend) = cfg.backends.get(edit) else { return list };
    let model_choices = div().flex().flex_wrap().items_center().justify_end().gap_1()
        .children(backend.models.iter().cloned().map(|model| {
            let selected = backend.default_model == model;
            let command = format!("deepseek.default:{model}");
            control_button(format!("deepseek-model-{model}"), model, selected, theme)
                .on_click(cx.listener(move |root, _: &gpui::ClickEvent, _, cx| {
                    root.last_error = root.dispatch(&command).err();
                    cx.notify();
                }))
        }))
        .child(crate::root::command_button(cx, "deepseek.setModels", "編集", theme));
    let key_controls = div().flex().items_center().gap_1()
        .child(crate::root::command_button(cx, "deepseek.setApiKey", "設定", theme))
        .when(!backend.api_key.trim().is_empty(), |row| row.child(
            crate::root::command_button(cx, "deepseek.clearApiKey", "削除", theme)));
    list.child(setting_row(cfg.backend_name(edit).to_owned(),
            if edit == cfg.active_backend && !cfg.routing_enabled { "単一モードの接続先" }
            else if edit == cfg.active_backend { "既定のモデルの接続先" } else { "" },
            div().flex().flex_wrap().justify_end().gap_1()
                .when(edit != cfg.active_backend, |row| row.child(
                    crate::root::command_button(cx, "deepseek.useDefault",
                        if cfg.routing_enabled { "既定に設定" } else { "この API を使う" }, theme)))
                .when(!deepseek_config::BACKENDS.iter().any(|(id, _)| *id == edit), |row| row.child(
                    crate::root::command_button(cx, "deepseek.remove", "接続先を削除", theme))),
            theme))
        .child(setting_row("接続先 URL", if backend.base_url.is_empty() { "未設定" } else { &backend.base_url },
            crate::root::command_button(cx, "deepseek.setBaseUrl", "編集", theme), theme))
        .child(setting_row("単価", &cfg.price_for(edit, None).map_or_else(|| "入力と出力（USD / 100 万トークン）".to_owned(), |price| format!("{}（USD / 100 万トークン）", format_deepseek_price(Some(price)))),
            crate::root::command_button(cx, "deepseek.setPrice", "設定", theme), theme))
        .child(setting_row("API キー", "", key_controls, theme))
        .child(setting_row("モデル", "", model_choices, theme))
}

pub(crate) fn setting_row(
    label: impl IntoElement,
    description: &str,
    control: impl IntoElement,
    theme: Theme,
) -> gpui::Div {
    div()
        .flex()
        .flex_shrink_0()
        .w_full()
        .min_w_0()
        .items_center()
        .justify_between()
        .gap(SP_4)
        .min_h(ROW_MIN_H)
        .py(SP_3)
        .text_size(TEXT_SM)
        .font_weight(gpui::FontWeight::NORMAL)
        .text_color(rgb(theme.fg[0]))
        .child(
            div()
                .min_w_0()
                .flex_1()
                .flex()
                .flex_col()
                .whitespace_normal()
                .child(label)
                .when(!description.is_empty(), |label| {
                    label.child(hint(description.to_owned(), theme))
                }),
        )
        .child(
            div()
                .min_w_0()
                .max_w(gpui::relative(0.72))
                .flex_shrink_0()
                .flex()
                .items_center()
                .justify_end()
                .child(control),
        )
}

pub(super) fn setting_value(label: impl Into<SharedString>, theme: Theme) -> gpui::Div {
    div().max_w_full().text_right().truncate().text_color(rgb(theme.fg[1])).child(label.into())
}

pub(super) fn connection_error(settings: &Settings, row: &str) -> Option<String> {
    if let Some(error) = settings.listen_error.as_ref() {
        if row == "listen-scope" {
            return Some(error.clone());
        }
    }
    if row == "phone-pair" {
        if let Some(error) = settings.phone_error.as_ref() {
            return Some(error.clone());
        }
    }
    let error = settings.error.as_ref()?;
    let row_for_error = if error.contains("切り替え")
        || error.contains("ネットワーク")
        || error.contains("アドレス")
    {
        "listen-scope"
    } else {
        "phone-pair"
    };
    (row == row_for_error).then(|| error.clone())
}

pub(crate) fn hint(label: impl Into<SharedString>, theme: Theme) -> gpui::Div {
    div().text_size(crate::theme::TEXT_XS).text_color(rgb(theme.fg[1]))
        .whitespace_normal().child(label.into())
}

pub(super) fn lan_ip_row(settings: &Settings, theme: Theme, cx: &mut Context<crate::root::RootView>) -> impl IntoElement {
    div().id("settings-lan-ips").flex().flex_wrap().justify_end().gap_1()
        .children(settings.lan_ips.iter().enumerate().map(|(index, ip)| {
            let id = SharedString::from(format!("settings-lan-ip-{index}"));
            let address = ip.clone();
            crate::ui::compact_button(id.clone(), ip.clone(), crate::ui::ButtonVariant::Secondary,
                index == settings.selected_lan, settings.lan, theme)
                .debug_selector(move || id.to_string())
                .when(settings.lan, |button| button.tab_index(1).on_click(cx.listener(move |this, _: &gpui::ClickEvent, _, cx| {
                    if let Some(supervisor) = this.live.supervisor_handle() {
                        this.settings.select_lan_address(&address, supervisor);
                    }
                    cx.notify();
                })))
        }))
}

pub(crate) fn control_button(
    id: impl Into<SharedString>,
    label: impl Into<SharedString>,
    active: bool,
    theme: Theme,
) -> gpui::Stateful<gpui::Div> {
    let id = id.into();
    ui::compact_button(
        id.clone(),
        label,
        ButtonVariant::Secondary,
        active,
        true,
        theme,
    )
    .debug_selector(move || id.to_string())
    .tab_index(1)
}

pub(crate) fn toggle(
    cx: &mut Context<crate::root::RootView>,
    id: &'static str,
    label: &'static str,
    on: bool,
    theme: Theme,
    command: &'static str,
) -> impl IntoElement {
    toggle_switch(id, label, on, theme).on_click(cx.listener(move |this, _: &gpui::ClickEvent, _, cx| {
        let _ = this.dispatch(command);
        this.refresh_frame(cx);
        cx.notify();
    }))
}

pub(super) fn chip(
    lang: UiLanguage,
    cx: &mut Context<crate::root::RootView>,
    id: &'static str,
    label: &'static str,
    theme: Theme,
    command: &'static str,
) -> impl IntoElement {
    control_button(id, ui_label(lang, label), false, theme).on_click(cx.listener(move |this, _: &gpui::ClickEvent, _, cx| {
        let _ = this.dispatch(command);
        this.refresh_frame(cx);
        cx.notify();
    }))
}

pub(super) fn cache_compact_stepper(
    id: &'static str,
    prefs: hisyocode_core::ui_prefs::CacheCompactPrefs,
    lang: UiLanguage,
    theme: Theme,
    cx: &mut Context<crate::root::RootView>,
) -> impl IntoElement {
    let value = match id {
        "cache-compact-codex-ttl" => prefs.codex_minutes,
        "cache-compact-opencode-ttl" => prefs.opencode_minutes,
        _ => prefs.antigravity_minutes,
    };
    let step = |label, direction: i64| {
        control_button(format!("{id}-{label}"), label, false, theme)
            .on_click(cx.listener(move |root, _: &gpui::ClickEvent, _, cx| {
                let prefs = &mut root.fill.prefs.cache_compact;
                let minutes = match id {
                    "cache-compact-codex-ttl" => &mut prefs.codex_minutes,
                    "cache-compact-opencode-ttl" => &mut prefs.opencode_minutes,
                    _ => &mut prefs.antigravity_minutes,
                };
                *minutes = minutes.saturating_add_signed(direction as i32).max(1);
                if let Err(error) = root.save_ui_preferences() {
                    root.last_error = Some(error);
                }
                cx.notify();
            }))
    };
    div().flex().items_center().gap_2()
        .child(step("−", -1))
        .child(div().min_w(px(36.)).text_center().child(format!("{value} {}", ui_label(lang, "分"))))
        .child(step("＋", 1))
}

pub(super) fn phone_pairing_row(root: &RootView, row: Row, theme: Theme, cx: &mut Context<RootView>) -> impl IntoElement {
    let settings = &root.settings;
    let data = &root.frame_data().settings;
    let url = settings.phone_url();
    let qr = data.request.as_ref().filter(|request| request.share_url == url).and(data.qr.as_deref());
    let ready = url.zip(qr);
    let can_pair = settings.lan;
    let lang = root.fill.prefs.language;
    let label = if settings.phone_requested {
        ui_label(lang, "閉じる")
    } else {
        ui_label(root.fill.prefs.language, "つなぐ")
    };
    div()
        .id("phone-pair")
        .debug_selector(|| "settings-row-phone-pair".into())
        .flex()
        .flex_col()
        .child(setting_row(
            row.1,
            row.2,
            ui::button_shell(
                "settings-phone-connect",
                ButtonVariant::Secondary,
                false,
                can_pair,
                theme,
            )
            .debug_selector(|| "settings-phone-connect".into())
            .child(label)
            .when(!settings.lan, |button| {
                button.tooltip(crate::theme::tooltip("「ほかの端末からの接続を受け付ける」をオンにする"))
            })
            .when(can_pair, |button| {
                button
                    .tab_index(1)
                    .focus(move |style| style.border_color(rgb(theme.ring)))
                    .on_click(cx.listener(|root, _: &gpui::ClickEvent, _, cx| {
                        if root.settings.phone_requested {
                            root.settings.phone_requested = false;
                            root.settings.phone_invite = None;
                            cx.notify();
                            return;
                        }
                        let _ = root.dispatch("settings.phone");
                        cx.notify();
                    }))
            }),
            theme,
        ))
        .when(settings.phone_requested, |row| {
            row.child(
                div()
                    .id("settings-phone-invite")
                    .w_full()
                    .h(px(crate::ui::PAIRING_QR_SIDE + 34.))
                    .flex()
                    .flex_col()
                    .items_start()
                    .gap_2()
                    .when(ready.is_none(), |panel| panel.child(hint("準備中…", theme)))
                    .when_some(ready, |panel, (url, qr)| {
                        panel.child(crate::ui::pairing_qr(qr)).child(
                            div()
                                .w_full()
                                .flex()
                                .items_center()
                                .gap_2()
                                .child(
                                    div()
                                        .min_w_0()
                                        .flex_1()
                                        .truncate()
                                        .text_size(crate::theme::TEXT_XS)
                                        .text_color(rgb(theme.fg[1]))
                                        .child(url.clone()),
                                )
                                .child(
                                    crate::ui::compact_button(
                                        "settings-share-copy",
                                        ui_label(lang, "コピー"),
                                        crate::ui::ButtonVariant::Secondary,
                                        false,
                                        true,
                                        theme,
                                    )
                                    .debug_selector(|| "settings-share-copy".into())
                                    .tab_index(1)
                                    .on_click(
                                        move |_, _, cx| {
                                            cx.write_to_clipboard(gpui::ClipboardItem::new_string(
                                                url.clone(),
                                            ));
                                        },
                                    ),
                                ),
                        )
                    }),
            )
        })
        .when_some(connection_error(settings, "phone-pair"), |row, error| {
            row.child(
                hint(format_error(lang, &error), theme)
                    .id("settings-phone-error")
                    .debug_selector(|| "settings-phone-error".into()),
            )
        })
}

pub(super) fn phone_device_rows(root: &RootView, theme: Theme, cx: &mut Context<RootView>) -> impl IntoElement {
    let devices = &root.frame_data().settings.phone_devices;
    div().id("phone-devices").debug_selector(|| "settings-row-phone-devices".into())
        .flex().flex_col().pb_2()
        .child(section_label(ui_label(root.fill.prefs.language, "つないだスマホ"), theme))
        .when_some(devices.as_ref().err(), |list, error| list.child(hint(format_error(root.fill.prefs.language, error), theme)))
        .children(devices.iter().flatten().map(|device| {
            let id = device.id.clone();
            let description = phone_device_description(&device.name, device.kind, device.last_seen);
            let lang = root.fill.prefs.language;
            let status = phone_notification_registration_label(lang, device.notifications_registered());
            let description = if description.is_empty() { status.to_owned() } else { format!("{description} · {status}") };
            let row = setting_row(device.name.clone(), &description,
                crate::ui::compact_button(SharedString::from(format!("phone-revoke-{id}")), ui_label(root.fill.prefs.language, "外す"),
                    crate::ui::ButtonVariant::Secondary, false, true, theme)
                    .tab_index(1)
                    .on_click(cx.listener(move |root, _: &gpui::ClickEvent, _, cx| {
                        root.last_error = phone_auth::revoke(&hisyocode_core::sys::home_dir(), &id).err();
                        root.settings.poll_phone(Instant::now());
                        cx.notify();
                    })), theme);
            div().child(row).children(phone_auth::NoticeKind::ALL.map(|kind| {
                let id = device.id.clone();
                let enabled = device.notifications.enabled(kind);
                let (label, state) = phone_notification_labels(lang, kind, enabled);
                setting_row(label, "", control_button(
                    SharedString::from(format!("phone-notification-{id}-{kind_label}", kind_label = kind.label())),
                    state, enabled, theme,
                ).on_click(cx.listener(move |root, _: &gpui::ClickEvent, _, cx| {
                    root.last_error = phone_auth::set_notification(
                        &hisyocode_core::sys::home_dir(), &id, kind, !enabled,
                    ).err();
                    root.settings.poll_phone(Instant::now());
                    cx.notify();
                })), theme)
            }))
        }))
}

pub(super) fn phone_notification_labels(lang: UiLanguage, kind: phone_auth::NoticeKind, enabled: bool) -> (&'static str, &'static str) {
    (ui_label(lang, kind.label()), ui_label(lang, if enabled { "オン" } else { "オフ" }))
}

pub(super) fn phone_notification_registration_label(lang: UiLanguage, registered: bool) -> &'static str {
    ui_label(lang, if registered { "通知の登録あり" } else { "通知の登録なし" })
}

pub(super) fn phone_device_description(name: &str, kind: Option<DeviceKind>, last_seen: Option<u64>) -> String {
    let kind = match kind {
        Some(DeviceKind::Web) if !name.contains("ウェブアプリ") => Some("ウェブアプリ"),
        Some(DeviceKind::App) => Some("アプリ"),
        _ => None,
    };
    let last = last_seen.map(|time| format!("最終接続 {}", crate::settings::mcp_settings::relative_age(time)));
    kind.into_iter().chain(last.as_deref()).collect::<Vec<_>>().join(" · ")
}
