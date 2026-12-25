use super::*;

pub(crate) fn element(root: &mut RootView, viewport_width: f32, window: &gpui::Window, cx: &mut Context<RootView>) -> impl IntoElement {
    let jump_to = root.settings.jump_to.take()
        .map(|id| match parent_row(id) {
            Some(parent) if !parent_enabled(root, id) => parent,
            _ => id,
        });
    let settings = &root.settings;
    let page = settings.page;
    let lang = root.fill.prefs.language;
    let label = |ja| ui_label(lang, ja);
    let theme = Theme::current();
    let cwd = root.settings_cwd();
    let subtitle = cwd
        .filter(|_| page == Page::Project)
        .and_then(Path::file_name)
        .map(|name| name.to_string_lossy().into_owned());

    let mut nav = div()
        .id("settings-nav-items")
        .flex()
        .flex_col()
        .min_h_0()
        .overflow_y_scroll()
        .track_scroll(&settings.search_scroll)
        .gap(SP_HALF)
        .pb(SP_3);
    if settings.query.trim().is_empty() {
        let mut previous_group = None;
        for entry in Page::ALL {
            let group = label(entry.nav_group());
            if previous_group != Some(group) {
                nav = nav.child(
                    div()
                        .px(SP_2)
                        .pt(if previous_group.is_none() { SP_1 } else { SP_3 })
                        .pb(SP_1)
                        .text_size(theme::TEXT_MICRO)
                        .font_weight(gpui::FontWeight::MEDIUM)
                        .text_color(rgb(theme.fg[2]))
                        .child(group),
                );
                previous_group = Some(group);
            }
            nav = nav.child(
                nav_item(format!("settings-nav-{}", entry.id()), entry.title_for(lang), entry == page, theme)
                    .on_click(cx.listener(move |root, _: &gpui::ClickEvent, window, cx| {
                        root.hermes.editing = None;
                        root.plugins.settings_editing = None;
                        root.settings.select_page(entry);
                        root.remember_settings_page();
                        root.focus = Focus::Settings;
                        root.ensure_focus(cx).focus(window);
                        cx.notify();
                    })),
            );
        }
        if root.app_control.controller.is_some() {
            nav = nav.child(nav_item("settings-nav-app-control".into(), label(crate::root::app_control_ui::OPEN_LABEL), false, theme)
                .debug_selector(|| "settings-nav-app-control".into())
                .on_click(cx.listener(|root, _: &gpui::ClickEvent, _, cx| {
                    root.last_error = root.app_control_command(crate::root::app_control_ui::MANAGE).err();
                    cx.notify();
                })));
        }
    } else {
        let results: Vec<_> = matches(root).collect();
        nav = nav.children(results.into_iter().enumerate().map(|(index, (page, row))| {
                let place = search_place(page, row, lang);
                nav_item(format!("settings-result-{}", row.search_id()), row.label(lang), index == settings.search_index, theme)
                    .child(hint(place, theme))
                    .on_click(cx.listener(move |root, _: &gpui::ClickEvent, window, cx| {
                        root.hermes.editing = None;
                        root.plugins.settings_editing = None;
                        root.settings.jump(page, row.id());
                        root.remember_settings_page();
                        root.ensure_focus(cx).focus(window);
                        cx.notify();
                    }))
            }));
    }

    let available = px(viewport_width) - theme::SETTINGS_NAV_W - SP_8 - SP_8;
    let content_width = available.max(Pixels::ZERO).min(WIDE_W);
    let mut content = div()
        .id("settings-scroll")
        .debug_selector(|| "settings-scroll".into())
        .flex()
        .flex_col()
        .items_center()
        .flex_1()
        .min_h_0()
        .overflow_y_scroll()
        .track_scroll(settings.scroll())
        .px(SP_8)
        .pb(SP_6);
    let project_empty = page == Page::Project && root.settings_project_path().is_none();
    if project_empty {
        content = content.child(
            div()
                .w(content_width)
                .min_w_0()
                .child(ui::empty_message(
                    Some(label("スレッドやフォルダを選ぶと、作業フォルダの設定が表示されます").into()),
                    theme,
                ))
                .debug_selector(|| "settings-project-empty".into()),
        );
    }
    let mut row_index = usize::from(project_empty);
    for group in page.groups() {
        let title = group.title_for(lang);
        let mut rows = group_rows(group)
            .filter(|row| row_available(root, *row, false))
            .peekable();
        let mut first = true;
        while let Some(row) = rows.next() {
            if jump_to == Some(row.id()) {
                settings.scroll().scroll_to_top_of_item(row_index);
            }
            row_index += 1;
            let divider = rows.peek().is_some();
            content = content.child(
                div()
                    .w(content_width)
                    .min_w_0()
                    .flex_shrink_0()
                    .when(first && !title.is_empty(), |section| {
                        if group.title() == "会話の圧縮" && compaction_customized(root) {
                            section.child(div().pt(SP_8).pb(SP_2).flex().items_center().justify_between()
                                .child(ui::section_heading(title, theme))
                                .child(control_button("settings-compaction-reset", label("推奨値に戻す"), false, theme)
                                    .on_click(cx.listener(|root, _: &gpui::ClickEvent, _, cx| {
                                        root.last_error = reset_compaction(root).err();
                                        root.refresh_frame(cx);
                                        cx.notify();
                                    }))))
                        } else {
                            section.child(section_label(title, theme))
                        }
                    })
                    .child(
                        div()
                            .when(divider, |row| {
                                row.border_b_1().border_color(rgb(theme.line))
                            })
                            .when(is_child_row(row.id()), |row| row.pl(SP_6))
                            .child(match row {
                                SettingsRow::Setting(row) => render_row(root, row, theme, cx),
                                SettingsRow::Plugin(desc) => {
                                    match plugin_host::native_plugin(&desc.id) {
                                        Some(plugin) => plugin.render_settings(root, theme, cx),
                                        None => {
                                            root.render_web_plugin_settings(&desc.id, theme, cx)
                                        }
                                    }
                                }
                            }),
                    ),
            );
            first = false;
        }
    }

    if page == Page::General {
        content = content.child(
            div().w(content_width).min_w_0().flex_shrink_0()
                .child(section_label(label("ブラウザ"), theme))
                .child(root.render_browser_settings(theme, cx)),
        );
    }

    let panel = div()
        .id("settings-panel")
        .debug_selector(|| "settings-panel".into())
        .size_full()
        .flex()
        .overflow_hidden()
        .child(
            div()
                .w(crate::theme::SETTINGS_NAV_W)
                .flex_shrink_0()
                .min_h_0()
                .flex()
                .flex_col()
                .bg(rgb(theme.bg[0]))
                .border_r_1()
                .border_color(rgb(theme.line))
                .px(SP_3)
                .gap(SP_2)
                .child(
                    div()
                        .h(TOPBAR_H)
                        .flex_shrink_0()
                        .px(SP_2)
                        .flex()
                        .items_center()
                        .justify_between()
                        .child(
                            div()
                                .text_size(crate::theme::TEXT_LG)
                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                .child(label("設定")),
                        )
                        .child(
                            crate::ui::icon_close_button("settings-close", label("閉じる · Esc"), theme)
                                .debug_selector(|| "settings-close".into())
                                .on_click(cx.listener(|root, _: &gpui::ClickEvent, _, cx| {
                                    let _ = root.dispatch("settings.close");
                                    cx.notify();
                                })),
                        ),
                )
                .child(
                    ui::input_shell("settings-search", settings.search_focused, true, theme)
                        .debug_selector(|| "settings-search".into())
                        .min_w_0()
                        .h(CONTROL_H)
                        .flex()
                        .items_center()
                        .gap(SP_2)
                        .px(SP_2)
                        .child(ui::icon(Icon::Search, SP_3 + SP_HALF, theme.fg[1]))
                        .on_mouse_down(
                            gpui::MouseButton::Left,
                            cx.listener(|root, _, window, cx| {
                                root.hermes.editing = None;
                                root.plugins.settings_editing = None;
                                root.settings.focused_filter = None;
                                root.settings.search_focused = true;
                                root.focus = Focus::Settings;
                                root.ensure_focus(cx).focus(window);
                                cx.notify();
                            }),
                        )
                        .child(div().flex_1().min_w_0().child(input_field(
                            &root.text_input,
                            InputField::SettingsSearch,
                            &settings.query,
                            label("設定を検索"),
                            cx,
                        )))
                        .when(!settings.query.is_empty(), |search| {
                            search.child(
                                ui::button_shell(
                                    "settings-search-clear",
                                    ButtonVariant::Ghost,
                                    false,
                                    true,
                                    theme,
                                )
                                .size(CONTROL_SM_H)
                                .px(Pixels::ZERO)
                                .child(ui::icon(Icon::X, SP_3 + SP_HALF, theme.fg[1]))
                                .tooltip(theme::tooltip(label("検索をクリア")))
                                .debug_selector(|| "settings-search-clear".into())
                                .on_click(cx.listener(
                                    |root, _: &gpui::ClickEvent, window, cx| {
                                        let had_query = !root.settings.query.is_empty();
                                        root.settings.set_query(String::new());
                                        root.settings.search_focused = had_query;
                                        root.ensure_focus(cx).focus(window);
                                        cx.notify();
                                    },
                                )),
                            )
                        }),
                )
                .child(nav),
        )
        .child(
            div()
                .flex()
                .flex_col()
                .flex_1()
                .min_w_0()
                .min_h_0()
                .child(
                    div()
                        .flex()
                        .justify_center()
                        .px(SP_8)
                        .h(TOPBAR_H)
                        .flex_shrink_0()
                        .border_b_1()
                        .border_color(rgb(theme.line))
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(SP_3)
                                .w(content_width)
                                .min_w_0()
                                .child(
                                    div()
                                        .min_w_0()
                                        .text_size(TEXT_XL)
                                        .font_weight(gpui::FontWeight::SEMIBOLD)
                                        .child(page.title_for(lang))
                                        .debug_selector(|| "settings-page-title".into()),
                                )
                                .when_some(subtitle, |header, subtitle| {
                                    header.child(hint(subtitle, theme).truncate())
                                }),
                        ),
                )
                .when_some(root.last_error.as_ref(), |panel, error| {
                    panel.child(
                        div()
                            .flex_shrink_0()
                            .flex()
                            .justify_center()
                            .px(SP_8)
                            .pt(SP_2)
                            .child(
                                div()
                                    .w(content_width)
                                    .min_w_0()
                                    .debug_selector(|| "settings-error-banner".into())
                                    .child(
                                        ui::error_banner_shell(theme)
                                            .child(
                                                div()
                                                    .flex_1()
                                                    .min_w_0()
                                                    .whitespace_normal()
                                                    .debug_selector(|| "settings-error-text".into())
                                                    .child(label("設定を変更できません")),
                                            )
                                            .child(settings_menu(
                                                "settings-error-details",
                                                label("エラーの詳細"),
                                                div().child(label("詳細")),
                                                vec![ui::error_banner_details(format_error(lang, error), theme)
                                                    .into_any_element()],
                                                settings,
                                                theme,
                                                cx,
                                            ))
                                            .child(
                                                ui::icon_close_button("settings-error-close", label("閉じる"), theme)
                                                    .debug_selector(|| "settings-error-close".into())
                                                    .on_click(cx.listener(|root, _: &gpui::ClickEvent, _, cx| {
                                                        root.last_error = None;
                                                        root.settings.menu = None;
                                                        cx.notify();
                                                    })),
                                            ),
                                    ),
                            ),
                    )
                })
                .when_some(root.fill.status.as_deref(), |panel, status| {
                    panel.child(
                        div()
                            .id("settings-command-result")
                            .pl(SP_8)
                            .pr(SP_6)
                            .py(SP_1)
                            .max_h(SP_12 + SP_12)
                            .overflow_y_scroll()
                            .child(crate::session_list::stacked_text(status, theme, None)),
                    )
                })
                .child(ui::surface_motion(
                    page.id(),
                    content,
                    theme::MOTION_FAST,
                    Pixels::ZERO,
                ))
                .when(
                    page == Page::Providers && root.active_login_terminal_ref().is_some(),
                    |page| {
                        page.child(
                            div()
                                .id("settings-login-terminal")
                                .pl(SP_8)
                                .pr(SP_6)
                                .pb(SP_3)
                                .child(root.render_login_terminal(window, cx)),
                        )
                    },
                ),
        );
    ui::surface_motion(
        "settings-surface",
        panel,
        theme::MOTION_BASE,
        theme::MOTION_SHIFT,
    )
}

fn nav_item(id: String, label: impl Into<SharedString>, active: bool, theme: Theme) -> gpui::Stateful<gpui::Div> {
    let selector = id.clone();
    let label = label.into();
    let caption = div().flex().items_center().gap_2().child(label.clone());
    #[cfg(test)]
    let caption = crate::theme::hover_test::measure_label(caption, label);
    ui::button_shell(
        SharedString::from(id),
        ButtonVariant::Ghost,
        active,
        true,
        theme,
    )
    .debug_selector(move || selector.clone())
    .flex_col()
    .items_start()
    .justify_center()
    .min_h(CONTROL_H)
    .h_auto()
    .flex_shrink_0()
    .px(SP_2)
    .gap(Pixels::ZERO)
    .when(active, |item| item.font_weight(gpui::FontWeight::MEDIUM))
    .child(caption)
}

fn storage_size(bytes: u64) -> String {
    let mut value = bytes as f64;
    let mut unit = 0usize;
    let units = ["B", "KiB", "MiB", "GiB"];
    while value >= 1024. && unit < units.len() - 1 { value /= 1024.; unit += 1; }
    if unit == 0 { format!("{bytes} B") } else { format!("{value:.1} {}", units[unit]) }
}

pub(super) fn storage_row(root: &RootView, row: Row, theme: Theme, cx: &mut Context<RootView>) -> gpui::AnyElement {
    let lang = root.fill.prefs.language;
    let data = root.frame_data();
    let storage = data.settings.measured.as_ref().map_or(&[][..], |data| &data.storage);
    let mut lines = div().flex().flex_col().gap_2().mt_2()
        .when(storage.is_empty(), |lines| {
            let loaded = data.settings.request.as_ref().is_some_and(|request| request.page == Page::Data);
            lines.child(hint(if loaded { "使用量を取得できませんでした" } else { "使用量を読み込み中…" }, theme))
        });
    for (index, (inventory, plan)) in storage.iter().enumerate() {
        let selector = if index == 0 { "storage-organize".into() } else { format!("storage-organize-{index}") };
        let button = crate::ui::compact_button(
            SharedString::from(selector.clone()), ui_label(lang, "整理"), crate::ui::ButtonVariant::Secondary,
            false, !plan.items.is_empty(), theme,
        )
        .debug_selector(move || selector.clone())
        .when(plan.items.is_empty(), |button| button.tooltip(crate::theme::tooltip("整理できる不要データはありません")))
        .when(!plan.items.is_empty(), |button| {
            let plan = plan.clone();
            button.on_click(cx.listener(move |root, _: &gpui::ClickEvent, _, cx| {
                root.request_storage_cleanup(plan.clone());
                cx.notify();
            }))
        });
        let mut section = div().flex().flex_col().gap_1().pt_2()
            .child(div().flex().items_center().justify_between()
                .child(div().font_weight(gpui::FontWeight::MEDIUM).child(plan.location_label().to_owned()))
                .child(button));
        for category in [
            hisyocode_core::storage::Category::Events,
            hisyocode_core::storage::Category::Attachments,
            hisyocode_core::storage::Category::Images,
            hisyocode_core::storage::Category::Caches,
            hisyocode_core::storage::Category::Logs,
            hisyocode_core::storage::Category::Terminals,
            hisyocode_core::storage::Category::Archived,
            hisyocode_core::storage::Category::Other,
        ] {
            let usage = inventory.categories.get(&category).cloned().unwrap_or_default();
            section = section.child(div().flex().justify_between().text_size(crate::theme::TEXT_SM)
                .text_color(rgb(theme.fg[1])).child(ui_label(lang, category.label()))
                .child(format!("{} · {} {}", storage_size(usage.bytes), usage.files, ui_label(lang, "件"))));
        }
        lines = lines.child(section.child(div().flex().justify_between().mt_1()
            .font_weight(gpui::FontWeight::MEDIUM).child(ui_label(lang, "合計")).child(storage_size(inventory.total.bytes))));
    }
    if let Some(bytes) = root.storage_freed {
        lines = lines.child(div().text_color(rgb(theme.accent)).child(format!("{} {}", ui_label(lang, "前回の整理で"), storage_size(bytes))));
    }
    let auto = root.fill.prefs.storage_auto_cleanup;
    let auto_switch = crate::ui::toggle_switch("storage-auto-cleanup", ui_label(lang, "この PC を自動で整理"), auto, theme)
        .on_click(cx.listener(|root, _: &gpui::ClickEvent, _, cx| {
            root.fill.prefs.storage_auto_cleanup = !root.fill.prefs.storage_auto_cleanup;
            root.last_error = root.save_ui_preferences().err();
            cx.notify();
        }));
    div().id("settings-row-storage-organize").debug_selector(|| "settings-row-storage-organize".into())
        .flex().flex_col().py_2().gap_2()
        .child(div().flex().flex_col().child(row.1).child(hint(row.2, theme)))
        .child(lines)
        .child(div().flex().items_center().justify_between().gap_2()
            .child(ui_label(lang, "この PC を自動で整理"))
            .child(auto_switch))
        .into_any_element()
}

pub(super) fn worktree_cleanup_row(root: &RootView, row: Row, theme: Theme, cx: &mut Context<RootView>) -> gpui::AnyElement {
    let lang = root.fill.prefs.language;
    let prefs = root.fill.prefs.worktree_cleanup;
    let count = root.archived_worktrees.len();
    let limit_label = |value, unit| if value == 0 { ui_label(lang, "無制限").to_owned() } else { format!("{value} {}", ui_label(lang, unit)) };
    let toggle_label = ui_label(lang, "アーカイブ時に worktree を保管して片づける");
    let toggle = ui::toggle_switch("worktree-cleanup-toggle", toggle_label, prefs.archive_on_thread_archive, theme)
        .on_click(cx.listener(|root, _: &gpui::ClickEvent, _, cx| {
            root.last_error = root.dispatch("worktree.cleanup.toggle").err();
            cx.notify();
        }));
    div().id("settings-row-worktree-cleanup").debug_selector(|| "settings-row-worktree-cleanup".into())
        .flex().flex_col().py_2().gap_1()
        .child(row.1)
        .child(setting_row(toggle_label, "", toggle, theme))
        .child(setting_row(ui_label(lang, "残す件数"), "", crate::root::command_button(cx, "worktree.cleanup.count", &limit_label(prefs.max_kept, "件"), theme), theme))
        .child(setting_row(ui_label(lang, "残す日数"), "", crate::root::command_button(cx, "worktree.cleanup.age", &limit_label(prefs.max_age_days, "日"), theme), theme))
        .child(div().flex().flex_wrap().items_center().justify_between().gap_2()
            .when(count > 0, |row| row.child(hint(if lang == UiLanguage::En {
                format!("{count} saved worktree{}", if count == 1 { "" } else { "s" })
            } else { format!("保管中の worktree {count} 件") }, theme)))
            .child(crate::root::command_button(cx, "worktree.cleanup", ui_label(lang, "古い worktree を整理"), theme)))
        .into_any_element()
}
