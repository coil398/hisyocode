use super::*;

impl RootView {
    pub(crate) fn render_plugins_visibility_settings(
        &self,
        hisyocode_core::settings_catalog::Row(id, label, description): hisyocode_core::settings_catalog::Row,
        theme: Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let visible = !self.plugins.config.hidden;
        div()
            .id(id)
            .debug_selector(|| "settings-row-plugins-visibility".into())
            .flex()
            .flex_col()
            .w_full()
            .min_w_0()
            .child(setting_row(
                label,
                description,
                toggle_switch("plugins-visibility-toggle", label, visible, theme)
                    .on_click(cx.listener(|root, _: &ClickEvent, _, cx| {
                        root.last_error = root.dispatch("plugins.toggleVisible").err();
                        cx.notify();
                    })),
                theme,
            ))
            .into_any_element()
    }

    pub(crate) fn render_plugins_position_settings(
        &self,
        hisyocode_core::settings_catalog::Row(id, label, description): hisyocode_core::settings_catalog::Row,
        theme: Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let pos = self.plugins.config.position;
        let choices = crate::ui::segment_control("plugin-position", theme);
        let control = choices.row(
            [
                (
                    SidebarPosition::Top,
                    "plugins-pos-top",
                    "plugins.position.top",
                ),
                (
                    SidebarPosition::Bottom,
                    "plugins-pos-bottom",
                    "plugins.position.bottom",
                ),
            ]
            .map(|(position, id, command)| {
                choices
                    .item(id, position.label(), pos == position, true)
                    .debug_selector(move || id.into())
                    .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                        root.last_error = root.dispatch(command).err();
                        cx.notify();
                    }))
            }),
        );
        div()
            .id(id)
            .debug_selector(|| "settings-row-plugins-position".into())
            .flex()
            .flex_col()
            .w_full()
            .min_w_0()
            .child(setting_row(
                label,
                description,
                control,
                theme,
            ))
            .into_any_element()
    }

    pub(crate) fn render_web_plugin_settings(
        &self,
        id: &str,
        theme: Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let Some(desc) = self.plugins.descriptor(id) else {
            return div().into_any_element();
        };
        let enabled = self.is_plugin_enabled(id);
        let hidden = self.is_plugin_hidden(id);
        let saved_url = self.plugin_url(id).unwrap_or_default();
        let dot = id == sidebar_plugins::DOT_ID;
        let draft_url = self.plugins.url_draft(id);
        let dirty = draft_url.trim() != saved_url.trim();
        let editing = self.plugins.settings_editing.as_ref()
            == Some(&(InputField::PluginSettingsUrl, Some(desc.id.clone())));

        let toggle_id = desc.id.clone();
        let edit_id = desc.id.clone();
        let save_id = desc.id.clone();
        let reset_id = desc.id.clone();
        let open_id = desc.id.clone();
        let hide_id = desc.id.clone();
        let mcp_id = desc.id.clone();
        let del_id = desc.id.clone();
        let custom_saved = desc
            .default_url
            .as_deref()
            .is_some_and(|default| default != saved_url);
        let row_id = format!("settings-row-plugin-{}", desc.id);
        let row_selector = row_id.clone();
        let url_box_id = format!("plugin-url-{}", desc.id);
        let url_box_selector = url_box_id.clone();
        let switch_id = format!("plugin-toggle-{}", desc.id);
        let logo = desc
            .icon
            .as_deref()
            .and_then(|name| provider_logo(name, px(14.)))
            .unwrap_or_else(|| {
                div()
                    .size(px(14.))
                    .flex_shrink_0()
                    .child(icon(Icon::Globe, px(14.), theme.fg[1]))
            });

        let status = if enabled { "有効" } else { "" };
        let title = div()
            .flex()
            .items_center()
            .gap(crate::theme::SP_1_5)
            .child(logo)
            .child(desc.name.clone());
        let controls = div()
            .flex()
            .items_center()
            .gap(crate::theme::SP_2)
            .when(desc.mcp_client.is_some(), |row| {
                row.child(
                    control_button(
                        format!("plugin-mcp-{}", desc.id),
                        "外部アプリ連携を開く",
                        false,
                        theme,
                    )
                    .on_click(cx.listener(
                        move |root, _: &ClickEvent, _, cx| {
                            root.last_error = root.open_plugin_mcp(&mcp_id).err();
                            cx.notify();
                        },
                    )),
                )
            })
            .when(!desc.builtin, |row| {
                row.child(
                    control_button(format!("plugin-remove-{}", desc.id), "削除", false, theme)
                        .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                            root.last_error = root.remove_custom_plugin(&del_id).err();
                            cx.notify();
                        })),
                )
            })
            .child(
                toggle_switch(switch_id, &desc.name, enabled, theme).on_click(cx.listener(
                    move |root, _: &ClickEvent, _, cx| {
                        root.last_error = root.toggle_plugin_enabled(&toggle_id).err();
                        cx.notify();
                    },
                )),
            );
        div()
            .id(SharedString::from(row_id))
            .debug_selector(move || row_selector.clone())
            .flex()
            .flex_col()
            .child(setting_row(title, status, controls, theme))
            .when(enabled, |plugin| {
                let url = div()
                    .flex()
                    .w_full()
                    .items_center()
                    .gap(crate::theme::SP_2)
                    .child(
                        crate::ui::input_shell(
                            SharedString::from(url_box_id),
                            editing,
                            true,
                            theme,
                        )
                        .debug_selector(move || url_box_selector.clone())
                        .flex_1()
                        .min_w_0()
                        .h(crate::theme::CONTROL_H)
                        .flex()
                        .items_center()
                        .px(crate::theme::SP_2)
                        .child(div().flex_1().min_w_0().child(plugin_url_field(
                            &self.text_input,
                            &desc.id,
                            draft_url,
                            "URL",
                            cx,
                        )))
                        .on_mouse_down(
                            gpui::MouseButton::Left,
                            cx.listener(move |root, _, window, cx| {
                                root.focus_plugin_settings_input(
                                    InputField::PluginSettingsUrl,
                                    Some(&edit_id),
                                );
                                root.ensure_focus(cx).focus(window);
                                cx.notify();
                            }),
                        ),
                    )
                    .when(dirty, |row| {
                        row.child(
                            control_button(format!("plugin-save-{}", desc.id), "保存", true, theme)
                                .h(crate::theme::CONTROL_H)
                                .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                                    let draft = root.plugins.url_draft(&save_id).to_owned();
                                    root.last_error = root.save_plugin_url(&save_id, &draft).err();
                                    cx.notify();
                                })),
                        )
                    })
                    .when(custom_saved, |row| {
                        row.child(
                            control_button(
                                format!("plugin-reset-{}", desc.id),
                                "既定に戻す",
                                false,
                                theme,
                            )
                            .h(crate::theme::CONTROL_H)
                            .on_click(cx.listener(
                                move |root, _: &ClickEvent, _, cx| {
                                    root.last_error = root.reset_plugin_url(&reset_id).err();
                                    cx.notify();
                                },
                            )),
                        )
                    })
                    .when(dot, |row| {
                        row.child(Self::dot_open_button("plugin-settings-open-dot-chatgpt", theme, cx))
                    })
                    .when(!dot || custom_saved, |row| {
                        row.child(
                            control_button(
                                format!("plugin-settings-open-{}", desc.id),
                                "開く",
                                false,
                                theme,
                            )
                            .h(crate::theme::CONTROL_H)
                            .on_click(cx.listener(
                                move |root, _: &ClickEvent, _, cx| {
                                    root.last_error = root.open_plugin_default_url(&open_id).err();
                                    cx.notify();
                                },
                            )),
                        )
                    });
                let details = div().pl(crate::theme::SP_6).flex().flex_col().child(url).child(setting_row(
                    "サイドバーに表示",
                    "",
                    toggle_switch(
                        format!("plugin-hide-{}", desc.id),
                        "サイドバーに表示",
                        !hidden,
                        theme,
                    )
                    .on_click(cx.listener(
                        move |root, _: &ClickEvent, _, cx| {
                            root.last_error = root.toggle_plugin_hidden(&hide_id).err();
                            cx.notify();
                        },
                    )),
                    theme,
                ));
                plugin.child(crate::ui::surface_motion(
                    SharedString::from(format!("plugin-details-{}", desc.id)),
                    details,
                    crate::theme::MOTION_BASE,
                    gpui::Pixels::ZERO,
                ))
            })
            .into_any_element()
    }

    pub(crate) fn render_custom_plugins_settings(
        &self,
        theme: Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let customs: Vec<&PluginDescriptor> = self
            .plugins
            .descriptors
            .iter()
            .filter(|desc| !desc.builtin)
            .collect();
        let editing_name = matches!(
            self.plugins.settings_editing,
            Some((InputField::CustomPluginName, _))
        );
        let editing_url = matches!(
            self.plugins.settings_editing,
            Some((InputField::CustomPluginUrl, _))
        );

        let add_card = div()
            .id("settings-row-plugins-custom-add")
            .debug_selector(|| "settings-row-plugins-custom-add".into())
            .flex()
            .items_center()
            .gap(crate::theme::SP_2)
            .children(
                [
                    (
                        "custom-plugin-name",
                        InputField::CustomPluginName,
                        self.plugins.custom_name.as_str(),
                        "名前",
                        editing_name,
                    ),
                    (
                        "custom-plugin-url",
                        InputField::CustomPluginUrl,
                        self.plugins.custom_url.as_str(),
                        "URL",
                        editing_url,
                    ),
                ]
                .map(|(id, field, value, label, editing)| {
                    crate::ui::input_shell(id, editing, true, theme)
                        .debug_selector(move || id.into())
                        .flex_1()
                        .min_w_0()
                        .h(crate::theme::CONTROL_H)
                        .flex()
                        .items_center()
                        .px(crate::theme::SP_2)
                        .child(div().flex_1().min_w_0().child(input_field(
                            &self.text_input,
                            field,
                            value,
                            label,
                            cx,
                        )))
                        .on_mouse_down(
                            gpui::MouseButton::Left,
                            cx.listener(move |root, _, window, cx| {
                                root.focus_plugin_settings_input(field, None);
                                root.ensure_focus(cx).focus(window);
                                cx.notify();
                            }),
                        )
                }),
            )
            .child(
                crate::ui::button_shell(
                    "custom-plugin-add",
                    crate::ui::ButtonVariant::Primary,
                    false,
                    true,
                    theme,
                )
                .debug_selector(|| "custom-plugin-add".into())
                .child("追加")
                .on_click(cx.listener(|root, _: &ClickEvent, window, cx| {
                    root.activate_from_button("plugin.addCustom", window, cx);
                })),
            );

        div()
            .id("plugins-custom")
            .debug_selector(|| "settings-row-plugins-custom".into())
            .flex()
            .flex_col()
            .w_full()
            .min_w_0()
            .children(
                customs
                    .into_iter()
                    .map(|desc| self.render_web_plugin_settings(&desc.id, theme, cx)),
            )
            .child(add_card)
            .into_any_element()
    }
}
