use super::*;

impl RootView {
    fn render_hermes_input_box(
        &self,
        spec: HermesInputSpec<'_>,
        theme: Theme,
        cx: &mut Context<Self>,
    ) -> gpui::Div {
        let editing = self.input_target() == Some(spec.field);
        let HermesInputSpec {
            field,
            id,
            label,
            value,
            placeholder,
            box_bg,
            focus_target,
        } = spec;
        div()
            .flex()
            .flex_col()
            .gap_1()
            .min_w_0()
            .child(
                div()
                    .text_color(rgb(theme.fg[1]))
                    .text_size(crate::theme::TEXT_XS)
                    .child(label),
            )
            .child(
                div()
                    .id(id)
                    .debug_selector(move || id.into())
                    .w_full()
                    .min_w_0()
                    .h(crate::theme::CONTROL_H)
                    .flex()
                    .items_center()
                    .px_2()
                    .bg(rgb(box_bg))
                    .rounded(crate::theme::R_SM)
                    .border_1()
                    .cursor_text()
                    .border_color(rgb(if editing {
                        theme.ring
                    } else {
                        theme.line_strong
                    }))
                    .child(div().flex_1().min_w_0().child(input_field(
                        &self.text_input,
                        field,
                        value,
                        placeholder,
                        cx,
                    )))
                    .on_mouse_down(
                        gpui::MouseButton::Left,
                        cx.listener(move |root, _, window, cx| {
                            if focus_target == Focus::Settings {
                                root.focus_plugin_settings_input(field, None);
                            } else {
                                root.settings.search_focused = false;
                                root.settings.focused_filter = None;
                                root.plugins.settings_editing = None;
                                root.hermes.editing = Some(field);
                                root.focus = focus_target;
                            }
                            root.ensure_focus(cx).focus(window);
                            cx.notify();
                        }),
                    ),
            )
    }

    pub(super) fn render_hermes_settings(&self, theme: Theme, cx: &mut Context<Self>) -> AnyElement {
        let input = |key: &'static str,
                     id: &'static str,
                     label: &'static str,
                     value: &str,
                     placeholder: &'static str,
                     cx: &mut Context<Self>| {
            let field = InputField::NativePlugin(ID, key);
            crate::ui::input_shell(id, self.input_target() == Some(field), true, theme)
                .debug_selector(move || id.into())
                .w(crate::theme::MENU_W_MAX)
                .max_w_full()
                .min_w_0()
                .h(crate::theme::CONTROL_H)
                .flex()
                .items_center()
                .px(crate::theme::SP_2)
                .tooltip(crate::theme::tooltip(label))
                .child(div().flex_1().min_w_0().child(input_field(
                    &self.text_input,
                    field,
                    value,
                    placeholder,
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
        };
        let enabled = self.hermes.enabled();
        let dirty = self.hermes.host != self.hermes.config.host
            || self.hermes.profile != self.hermes.config.profile;
        let status = self.hermes.status.as_ref();
        let caption = match status {
            Some(Status::Connecting) => "接続中…",
            Some(Status::Connected(_)) => "連携中",
            Some(Status::Failed(_)) => "接続できません",
            None => "",
        };
        let title = div()
            .flex()
            .items_center()
            .gap(crate::theme::SP_1_5)
            .children(logo(self))
            .child("Hermes");
        let details = match status {
            Some(Status::Connected(version) | Status::Failed(version)) => Some(version.clone()),
            _ => None,
        };
        div()
            .id("settings-row-hermes")
            .debug_selector(|| "settings-row-hermes".into())
            .flex()
            .flex_col()
            .child(crate::settings::setting_row(
                title,
                "",
                div()
                    .flex()
                    .items_center()
                    .gap(crate::theme::SP_2)
                    .when(!caption.is_empty(), |row| {
                        row.child(
                            crate::settings::hint(caption, theme)
                                .id("hermes-status")
                                .debug_selector(|| "hermes-status".into())
                                .when_some(details, |status, details| {
                                    status.tooltip(crate::theme::tooltip(details))
                                }),
                        )
                    })
                    .child(
                        crate::settings::control_button(
                            "plugin-mcp-hermes",
                            "外部アプリ連携を開く",
                            false,
                            theme,
                        )
                        .on_click(cx.listener(
                            |root, _: &ClickEvent, _, cx| {
                                root.last_error = root.open_plugin_mcp(ID).err();
                                cx.notify();
                            },
                        )),
                    )
                    .child(crate::settings::toggle(
                        cx,
                        "hermes-toggle",
                        "Hermes",
                        enabled,
                        theme,
                        "hermes.toggle",
                    )),
                theme,
            ))
            .when(enabled, |panel| {
                panel
                .child(
                    crate::settings::setting_row(
                        "SSH ホスト",
                        "",
                        input(
                            "host",
                            "hermes-host",
                            "SSH ホスト",
                            &self.hermes.host,
                            "SSH ホスト",
                            cx,
                        ),
                        theme,
                    )
                    .pl(crate::theme::SP_6),
                )
                .child(
                    crate::settings::setting_row(
                        "プロファイル",
                        "",
                        input(
                            "profile",
                            "hermes-profile",
                            "プロファイル",
                            &self.hermes.profile,
                            "接続先の既定",
                            cx,
                        ),
                        theme,
                    )
                    .pl(crate::theme::SP_6),
                )
                .when(dirty, |panel| {
                    panel.child(
                        div().pl(crate::theme::SP_6).flex().justify_end().child(
                            crate::ui::compact_button(
                                "hermes-save",
                                "保存",
                                crate::ui::ButtonVariant::Primary,
                                false,
                                true,
                                theme,
                            )
                            .debug_selector(|| "hermes-save".into())
                            .on_click(cx.listener(
                                |root, _: &ClickEvent, window, cx| {
                                    root.activate_from_button("hermes.save", window, cx);
                                },
                            )),
                        ),
                    )
                })
            })
            .when(enabled, |panel| {
                panel.child(
                    crate::settings::setting_row(
                        "サイドバーに表示",
                        "",
                        crate::settings::toggle_switch(
                            "plugin-hide-hermes",
                            "サイドバーに表示",
                            !self.is_plugin_hidden(ID),
                            theme,
                        )
                        .on_click(cx.listener(|root, _: &ClickEvent, _, cx| {
                            root.last_error = root.toggle_plugin_hidden(ID).err();
                            cx.notify();
                        })),
                        theme,
                    )
                    .pl(crate::theme::SP_6),
                )
            })
            .into_any_element()
    }

    fn toggle_hermes_collapsed(&mut self) -> Result<(), String> {
        let state = self.plugins.config.state_mut(ID);
        state.collapsed = !state.collapsed;
        self.save_plugins_config()
    }

    pub(super) fn render_hermes_group(&self, theme: Theme, cx: &mut Context<Self>) -> AnyElement {
        let filtered = hermes::filter_rows(&self.hermes.rows, &self.hermes.config.source_filter);
        let (visible, collapsed) = hermes::sidebar_rows_slice(&filtered);
        let (outside_unread, more_unread) = match self.hermes.unread_badges.get() {
            Some((revision, counts)) if revision == self.unread.revision => counts,
            _ => {
                let count = |rows: &[&SessionRow]| {
                    rows.iter().filter(|row| self.unread.thread(&hermes_key(&row.id))).count() as u64
                };
                let counts = (
                    self.unread.hermes_total.saturating_sub(count(&filtered)),
                    count(&collapsed),
                );
                self.hermes.unread_badges.set(Some((self.unread.revision, counts)));
                counts
            }
        };
        let other_count = self.hermes.rows.len().saturating_sub(filtered.len());
        let open = !self.plugins.config.state(ID).is_some_and(|state| state.collapsed);
        let expanded = self.plugins.native_state.get::<HermesSidebar>().is_some_and(|state| state.expanded);
        let panel_open = self.panel_tab() == Some(super::super::PanelTab::Hermes);
        let item = SidebarItem::Block(SidebarBlock::Hermes);
        div()
            .id("hermes-group")
            .debug_selector(|| "hermes-group".into())
            .flex().flex_col().w_full().flex_shrink_0()
            .child(reorder_target(div().id("hermes-group-header").group("hermes-header")
                .debug_selector(|| "hermes-group-header".into())
                .flex().items_center().gap_1().min_w_0().px_1()
                .child(drag_handle(div().id("hermes-group-name")
                    .debug_selector(|| "hermes-group-name".into())
                    .flex().flex_1().min_w_0()
                    .items_center().gap_1().px_1().py_1().cursor_pointer()
                    .rounded(crate::theme::R_SM).hover(|style| style.bg(rgb(theme.bg[2])))
                    .child(disclosure_icon(open, theme))
                    .child("Hermes")
                    .children(crate::ui::unread_badge(if open { outside_unread } else { self.unread.hermes_total }, theme))
                    .on_mouse_down(gpui::MouseButton::Right, cx.listener(|root, event: &gpui::MouseDownEvent, _, cx| {
                        cx.stop_propagation();
                        root.open_mark_all_menu(root.hermes.keys().collect(), Vec::new(), event.position);
                        cx.notify();
                    }))
                    .on_click(cx.listener(|root, _: &ClickEvent, _, cx| {
                        root.last_error = root.toggle_hermes_collapsed().err();
                        cx.notify();
                    })), item.clone(), "Hermes", theme))
                .when(self.hermes.caps.create && self.hermes.create_selection.is_none(), |row| {
                    row.child(icon_button("hermes-new", Icon::Plus, "Hermes で新規スレッド",
                            ButtonVariant::Ghost, false, true, theme)
                        .debug_selector(|| "hermes-new".into()).size(px(22.))
                        .on_click(cx.listener(|root, _: &ClickEvent, window, cx| {
                            root.last_error = root.dispatch("hermes.create").err();
                            root.ensure_focus(cx).focus(window);
                            cx.notify();
                        })))
                })
                .child(
                    icon_button(
                        "hermes-open-panel",
                        Icon::PanelRight,
                        "Hermes メニューを開く",
                        ButtonVariant::Ghost,
                        panel_open,
                        true,
                        theme,
                    )
                    .debug_selector(|| "hermes-open-panel".into())
                    .size(px(22.))
                    .on_click(cx.listener(|root, _: &ClickEvent, _, cx| {
                        root.last_error = root.dispatch("hermes.panel").err();
                        cx.notify();
                    })),
                )
                .when(!filtered.is_empty(), |header| header.child(
                    super::super::workspaces::sidebar_count(filtered.len(), theme)
                        .debug_selector(|| "hermes-count".into()))),
                item, theme, cx,
            ))
            .when(open, |group| group
            .when(
                !matches!(self.hermes.status, Some(Status::Connected(_))),
                |group| {
                    group.child(
                        div()
                            .px_2()
                            .pb_1()
                            .text_size(crate::theme::TEXT_XS)
                            .text_color(rgb(theme.fg[1]))
                            .child(crate::theme::single_line(self.hermes.label())),
                    )
                },
            )
            .when(
                visible.is_empty() && matches!(self.hermes.status, Some(Status::Connected(_))),
                |group| {
                    if other_count > 0 && self.hermes.config.source_filter == "desktop" {
                        group.child(
                            div()
                                .flex()
                                .flex_col()
                                .gap_1()
                                .px_2()
                                .py_1()
                                .text_size(crate::theme::TEXT_XS)
                                .text_color(rgb(theme.fg[1]))
                                .child(
                                    div()
                                        .id("hermes-show-all-sources")
                                        .debug_selector(|| "hermes-show-all-sources".into())
                                        .cursor_pointer()
                                        .text_color(rgb(theme.accent))
                                        .child(format!("他経路の会話（{other_count} 件）を見る"))
                                        .on_click(cx.listener(|root, _: &ClickEvent, _, cx| {
                                            root.last_error = root.set_hermes_source_filter("all").err();
                                            root.open_hermes_panel();
                                            cx.notify();
                                        })),
                                ),
                        )
                    } else {
                        group
                    }
                },
            )
            .children(
                visible
                    .into_iter()
                    .map(|row| self.render_hermes_row(row, "hermes-row", false, theme, cx)),
            )
            .when(!collapsed.is_empty(), |group| {
                group
                    .child(
                        div()
                            .id("hermes-more")
                            .debug_selector(|| "hermes-more".into())
                            .cursor_pointer()
                            .px_2()
                            .py_1()
                            .text_size(crate::theme::TEXT_XS)
                            .text_color(rgb(theme.fg[1]))
                            .hover(|style| {
                                style.text_color(rgb(theme.fg[0])).text_size(crate::theme::TEXT_XS)
                            })
                            .flex().items_center().gap_1()
                            .children(crate::ui::unread_badge(if expanded { 0 } else { more_unread }, theme))
                            .child(crate::ui::animated_disclosure_icon(expanded, px(14.), theme.fg[1]))
                            .child(format!("ほか {} 件", collapsed.len()))
                            .on_click(cx.listener(|root, _: &ClickEvent, _, cx| {
                                let state = root.plugins.native_state.get_mut::<HermesSidebar>();
                                state.expanded = !state.expanded;
                                cx.notify();
                            })),
                    )
                    .when(expanded, |group| {
                        group.children(
                            collapsed
                                .into_iter()
                                .map(|row| self.render_hermes_row(row, "hermes-row", false, theme, cx)),
                        )
                    })
            })
            )
            .into_any_element()
    }

    fn render_hermes_row(
        &self,
        row: &SessionRow,
        id_prefix: &'static str,
        show_model: bool,
        theme: Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let id = row.id.clone();
        let selected = self.hermes.selected.as_ref() == Some(&id);
        let key = hermes_key(&id);
        let unread = self.unread.thread(&key);
        let tone = if row.waiting {
            crate::session_list::RowStatus::pending(1, 0)
                .unwrap_or(crate::session_list::RowStatus::Completed)
        } else if row.running {
            crate::session_list::RowStatus::Running
        } else {
            crate::session_list::RowStatus::Completed
        };
        let transcript = self.hermes.transcript().filter(|session| session.id.0 == id);
        let activity = transcript
            .and_then(active_turn)
            .and_then(|turn| hisyocode_core::session::tool_view::current_activity(turn, 0..turn.items.len()))
            .map(|activity| activity.text)
            .or_else(|| row.tool_activity.clone());
        let active_started_at = transcript.and_then(active_turn).and_then(|turn| turn.started_at);
        let subtitle = activity.unwrap_or_else(|| {
            if show_model {
                if let Some(model) = row.model.as_deref().filter(|m| !m.is_empty()) {
                    return format!(
                        "{} · {} · {} · {}",
                        row.source_label(),
                        row.status_label(),
                        model,
                        activity_label(row.activity)
                    );
                }
            }
            format!(
                "{} · {} · {}",
                row.source_label(),
                row.status_label(),
                activity_label(row.activity)
            )
        });
        let row_id = format!("{id_prefix}-{id}");
        let selector = row_id.clone();
        div()
            .id(SharedString::from(row_id))
            .debug_selector(move || selector.clone())
            .flex()
            .flex_col()
            .gap_1()
            .min_w_0()
            .when(!show_model, |row| row.ml(crate::theme::SP_3))
            .px(crate::theme::SP_2)
            .py_1()
            .rounded(crate::theme::R_SM)
            .cursor_pointer()
            .when(selected, |row| row.bg(rgb(theme.bg[2])))
            .hover(|style| style.bg(rgb(theme.bg[2])))
            .child(div().flex().items_center().gap_1().min_w_0()
                .child(div().size(crate::theme::SP_1_5).flex_shrink_0()
                    .when(unread, |slot| slot.child(crate::theme::dot(theme.accent))))
                .child(crate::theme::single_line(RootView::one_line(&row.title, 120))
                    .when(unread, |title| title.font_weight(gpui::FontWeight::SEMIBOLD))))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_1()
                    .w_full()
                    .min_w_0()
                    .text_size(crate::theme::TEXT_XS)
                    .text_color(rgb(theme.fg[1]))
                    .child(crate::theme::dot(theme.status_bar(tone.tone())))
                    .children(logo(self))
                    .child(crate::theme::single_line(subtitle))
                    .children(active_started_at.filter(|_| row.running)
                        .map(|at| self.elapsed_label(at, super::super::live_duration::Format::Clock))),
            )
            .on_mouse_down(gpui::MouseButton::Right, cx.listener(move |root, event: &gpui::MouseDownEvent, _, cx| {
                cx.stop_propagation();
                root.show_thread_context(key.clone(), event.position);
                cx.notify();
            }))
            .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                root.last_error = root.select_hermes(id.clone(), None).err();
                cx.notify();
            }))
            .into_any_element()
    }

    pub(in crate::root) fn render_hermes_header(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = Theme::current();
        let Some(id) = &self.hermes.selected else {
            return div().into_any_element();
        };
        let row = self.hermes.row(id);
        div()
            .id("hermes-thread-header")
            .h(crate::theme::TOPBAR_H)
            .flex()
            .items_center()
            .w_full()
            .min_w_0()
            .gap_2()
            .px(crate::theme::SP_4)
            .flex_shrink_0()
            .border_b_1()
            .border_color(rgb(theme.line))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .child(crate::theme::single_line(self.hermes.title(id).to_owned())),
            )
            .child(
                div()
                    .flex_shrink()
                    .min_w_0()
                    .max_w(px(280.))
                    .text_color(rgb(theme.fg[1]))
                    .text_size(crate::theme::TEXT_XS)
                    .child(crate::theme::single_line(match (&self.hermes.status, row) {
                        (Some(Status::Connected(_)), Some(row)) => {
                            format!("Hermes · {} · {}", row.source_label(), row.status_label())
                        }
                        _ => self.hermes.label(),
                    })),
            )
            .when(self.hermes.caps.create && self.hermes.create_selection.is_none(), |bar| {
                bar.child(dispatch_icon_button(
                    cx,
                    "hermes-header-new",
                    Icon::Plus,
                    "新しい会話",
                    "hermes.create",
                    theme,
                ))
            })
            .child(dispatch_icon_button(
                cx,
                "hermes-header-refresh",
                Icon::RefreshCw,
                "更新",
                "hermes.refresh",
                theme,
            ))
            .child(dispatch_icon_button(cx, "hermes-voice-conversation", Icon::MessageCircle,
                self.label("音声会話"), "voice.conversation", theme))
            .when(self.hermes.transcript().is_some(), |bar| {
                bar.child(self.render_find_button(cx)).child(self.render_transcript_detail_button(theme, cx))
            })
            .when(
                self.hermes.can_interrupt()
                    && (self.progress_turn().is_some() || row.is_some_and(|row| row.running || row.waiting)),
                |bar| {
                    bar.child(dispatch_icon_button(
                        cx,
                        "hermes-interrupt",
                        Icon::Square,
                        "中断",
                        "thread.interrupt",
                        theme,
                    ))
                },
            )
            .child(self.render_right_panel_toggle(cx))
            .into_any_element()
    }

    pub(in crate::root) fn render_hermes_right_panel(
        &self,
        theme: Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let enabled = self.hermes.enabled();
        let status_dot_color = match &self.hermes.status {
            Some(Status::Connected(_)) => theme.success,
            Some(Status::Connecting) => theme.warn,
            Some(Status::Failed(_)) => theme.danger,
            None => theme.fg[2],
        };
        let dirty = self.hermes.host.trim() != self.hermes.config.host
            || self.hermes.profile.trim() != self.hermes.config.profile;

        let card = |theme: Theme| {
            div()
                .flex()
                .flex_col()
                .gap_2()
                .p_3()
                .rounded(crate::theme::R_MD)
                .border_1()
                .border_color(rgb(theme.line))
                .bg(rgb(theme.card))
        };

        let connection_card = card(theme)
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .child(
                        div()
                            .flex()
                            .flex_1()
                            .items_center()
                            .gap_1()
                            .min_w_0()
                            .children(logo(self))
                            .child(
                                div()
                                    .flex_shrink_0()
                                    .whitespace_nowrap()
                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                    .child("接続"),
                            )
                            .child(crate::theme::dot(status_dot_color))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .text_size(crate::theme::TEXT_XS)
                                    .text_color(rgb(theme.fg[1]))
                                    .child(crate::theme::single_line(self.hermes.label())),
                            ),
                    )
                    .child(
                        crate::settings::control_button(
                            "hermes-panel-toggle",
                            if enabled { "切断" } else { "接続" },
                            false,
                            theme,
                        )
                        .flex_shrink_0()
                        .on_click(cx.listener(|root, _: &ClickEvent, _, cx| {
                            root.last_error = root.dispatch("hermes.toggle").err();
                            cx.notify();
                        })),
                    ),
            )
            .child(
                div()
                    .flex()
                    .gap_2()
                    .w_full()
                    .child(div().flex_1().min_w_0().child(self.render_hermes_input_box(
                        HermesInputSpec {
                            field: InputField::HermesHost,
                            id: "hermes-panel-host",
                            label: "SSH ホスト",
                            value: &self.hermes.host,
                            placeholder: "hermes",
                            box_bg: theme.bg[1],
                            focus_target: Focus::HermesPanel,
                        },
                        theme,
                        cx,
                    )))
                    .child(div().flex_1().min_w_0().child(self.render_hermes_input_box(
                        HermesInputSpec {
                            field: InputField::HermesProfile,
                            id: "hermes-panel-profile",
                            label: "プロファイル",
                            value: &self.hermes.profile,
                            placeholder: "既定",
                            box_bg: theme.bg[1],
                            focus_target: Focus::HermesPanel,
                        },
                        theme,
                        cx,
                    ))),
            )
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .gap_1()
                    .when(dirty, |row| {
                        row.child(
                            crate::settings::control_button(
                                "hermes-panel-save",
                                "保存して再接続",
                                true,
                                theme,
                            )
                            .debug_selector(|| "hermes-panel-save".into())
                            .on_click(cx.listener(|root, _: &ClickEvent, _, cx| {
                                root.last_error = root.reconnect_hermes().err();
                                cx.notify();
                            })),
                        )
                    })
                    .when(self.hermes.caps.create && self.hermes.create_selection.is_none(), |row| {
                        row.child(
                            crate::settings::control_button(
                                "hermes-panel-create",
                                "新しい会話",
                                !dirty,
                                theme,
                            )
                            .debug_selector(|| "hermes-panel-create".into())
                            .on_click(cx.listener(|root, _: &ClickEvent, _, cx| {
                                root.last_error = root.dispatch("hermes.create").err();
                                cx.notify();
                            })),
                        )
                    })
                    .child(
                        crate::settings::control_button(
                            "hermes-panel-reconnect",
                            "再接続",
                            false,
                            theme,
                        )
                        .debug_selector(|| "hermes-panel-reconnect".into())
                        .on_click(cx.listener(|root, _: &ClickEvent, _, cx| {
                            root.last_error = root.dispatch("hermes.reconnect").err();
                            cx.notify();
                        })),
                    )
                    .child(
                        crate::settings::control_button(
                            "hermes-panel-refresh",
                            "更新",
                            false,
                            theme,
                        )
                        .debug_selector(|| "hermes-panel-refresh".into())
                        .on_click(cx.listener(|root, _: &ClickEvent, _, cx| {
                            root.last_error = root.dispatch("hermes.refresh").err();
                            cx.notify();
                        })),
                    ),
            );

        let counts = hermes::source_counts(&self.hermes.rows);
        let desktop_count = counts
            .iter()
            .find(|(key, _, _)| key == "desktop")
            .map_or(0, |(_, _, count)| *count);
        let total_count = self.hermes.rows.len();
        let active_filter = if self.hermes.config.source_filter.is_empty() {
            "all"
        } else {
            self.hermes.config.source_filter.as_str()
        };
        let mut filter_chips: Vec<(String, String)> = vec![
            ("desktop".into(), format!("Desktop ({desktop_count})")),
            ("all".into(), format!("すべて ({total_count})")),
        ];
        for (key, label, count) in &counts {
            if key != "desktop" {
                filter_chips.push((key.clone(), format!("{label} ({count})")));
            }
        }

        let source_card = card(theme)
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .child("経路フィルタ"),
                    )
                    .child(
                        div()
                            .text_size(crate::theme::TEXT_MICRO)
                            .text_color(rgb(theme.fg[1]))
                            .child(format!("全 {total_count} 件")),
                    ),
            )
            .child(div().flex().flex_wrap().gap_1().children(
                filter_chips.into_iter().map(|(key, label)| {
                    let selected = active_filter == key;
                    let btn_id = format!("hermes-source-{key}");
                    let selector = btn_id.clone();
                    crate::settings::control_button(btn_id, label, selected, theme)
                        .debug_selector(move || selector.clone())
                        .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                            root.last_error = root.set_hermes_source_filter(&key).err();
                            cx.notify();
                        }))
                }),
            ));

        let filtered = hermes::filter_rows(&self.hermes.rows, &self.hermes.config.source_filter);
        let sessions_body = if filtered.is_empty() {
            div()
                .flex()
                .flex_col()
                .gap_2()
                .child(
                    div()
                        .flex()
                        .flex_wrap()
                        .gap_1()
                        .when(!self.hermes.rows.is_empty() && active_filter != "all", |row| {
                            row.child(
                                crate::settings::control_button(
                                    "hermes-panel-show-all",
                                    "すべて表示",
                                    false,
                                    theme,
                                )
                                .on_click(cx.listener(|root, _: &ClickEvent, _, cx| {
                                    root.last_error = root.set_hermes_source_filter("all").err();
                                    cx.notify();
                                })),
                            )
                        })
                        .when(self.hermes.caps.create && self.hermes.create_selection.is_none(), |row| {
                            row.child(
                                crate::settings::control_button(
                                    "hermes-panel-empty-create",
                                    "新しい会話",
                                    true,
                                    theme,
                                )
                                .on_click(cx.listener(|root, _: &ClickEvent, _, cx| {
                                    root.last_error = root.dispatch("hermes.create").err();
                                    cx.notify();
                                })),
                            )
                        }),
                )
                .into_any_element()
        } else {
            div()
                .flex()
                .flex_col()
                .gap_1()
                .children(
                    filtered
                        .iter()
                        .map(|row| self.render_hermes_row(row, "hermes-panel-row", true, theme, cx)),
                )
                .into_any_element()
        };

        let sessions_card = card(theme)
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .child("セッション"),
                    )
                    .child(
                        div()
                            .text_size(crate::theme::TEXT_MICRO)
                            .text_color(rgb(theme.fg[1]))
                            .child(format!("{} 件", filtered.len())),
                    ),
            )
            .child(sessions_body);

        let selected_card = self.hermes.selected.as_ref().map(|id| {
            let row = self.hermes.row(id);
            let copy_id = id.clone();
            let older_id = id.clone();
            let has_older = self
                .hermes
                .detail
                .as_ref()
                .is_some_and(|detail| detail.has_older)
                && self.hermes.caps.transcript;
            let can_stop = self.progress_turn().is_none()
                && self.hermes.can_interrupt()
                && row.is_some_and(|row| row.running || row.waiting);
            let meta = match row {
                Some(r) => format!(
                    "{} · {} · {}",
                    r.source_label(),
                    r.status_label(),
                    r.model.as_deref().filter(|m| !m.is_empty()).unwrap_or("既定モデル")
                ),
                None => "選択中".into(),
            };
            card(theme)
                .child(
                    div()
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .child("開いている会話"),
                )
                .child(crate::theme::single_line(self.hermes.title(id).to_owned()))
                .child(
                    div()
                        .text_size(crate::theme::TEXT_XS)
                        .text_color(rgb(theme.fg[1]))
                        .child(crate::theme::single_line(meta)),
                )
                .child(
                    div()
                        .flex()
                        .flex_wrap()
                        .gap_1()
                        .child(
                            crate::settings::control_button(
                                "hermes-panel-copy-id",
                                "ID をコピー",
                                false,
                                theme,
                            )
                            .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                                cx.write_to_clipboard(ClipboardItem::new_string(copy_id.clone()));
                                root.fill.note("ID をコピーしました");
                                cx.notify();
                            })),
                        )
                        .when(has_older, |row| {
                            row.child(
                                crate::settings::control_button(
                                    "hermes-panel-older",
                                    "前の発言",
                                    false,
                                    theme,
                                )
                                .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                                    root.last_error =
                                        root.hermes.action(Action::Older(older_id.clone())).err();
                                    cx.notify();
                                })),
                            )
                        })
                        .when(can_stop, |row| {
                            row.child(
                                crate::settings::control_button(
                                    "hermes-panel-interrupt",
                                    "中断",
                                    false,
                                    theme,
                                )
                                .on_click(cx.listener(|root, _: &ClickEvent, _, cx| {
                                    root.last_error = root.dispatch("thread.interrupt").err();
                                    cx.notify();
                                })),
                            )
                        }),
                )
        });

        let caps = &self.hermes.caps;
        let cap_text = format!(
            "作成: {} · 送信: {} · 履歴: {} · 中断: {}",
            if caps.create { "可" } else { "不可" },
            if caps.submit { "可" } else { "不可" },
            if caps.transcript { "可" } else { "不可" },
            if caps.interrupt { "可" } else { "不可" },
        );
        let footer_card = card(theme)
            .child(
                div()
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .child("ゲートウェイ機能・設定"),
            )
            .child(
                div()
                    .text_size(crate::theme::TEXT_XS)
                    .text_color(rgb(theme.fg[1]))
                    .child(cap_text),
            )
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .gap_1()
                    .child(
                        crate::settings::control_button(
                            "hermes-panel-settings",
                            "プラグイン設定",
                            false,
                            theme,
                        )
                        .on_click(cx.listener(|root, _: &ClickEvent, _, cx| {
                            root.last_error = root.dispatch("plugins.openSettings").err();
                            cx.notify();
                        })),
                    )
                    .child(
                        crate::settings::control_button(
                            "hermes-panel-mcp",
                            "MCP 共有",
                            false,
                            theme,
                        )
                        .on_click(cx.listener(|root, _: &ClickEvent, _, cx| {
                            root.last_error = root.open_plugin_mcp(ID).err();
                            cx.notify();
                        })),
                    ),
            );

        div()
            .id("hermes-right-panel")
            .debug_selector(|| "hermes-right-panel".into())
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .min_w_0()
            .overflow_y_scroll()
            .track_scroll(&self.hermes.panel_scroll)
            .p_3()
            .gap_3()
            .child(connection_card)
            .child(source_card)
            .child(sessions_card)
            .children(selected_card)
            .child(footer_card)
            .into_any_element()
    }

    pub(in crate::root) fn render_hermes_transcript(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = Theme::current();
        let Some(id) = &self.hermes.selected else {
            return div().into_any_element();
        };
        let Some(session) = self.hermes.transcript() else {
            let label = match &self.hermes.status {
                Some(Status::Connected(_)) if !self.hermes.caps.transcript => "この Hermes では履歴を表示できません".into(),
                Some(Status::Connected(_)) if self.hermes.loading_transcript => "読み込み中…".into(),
                Some(Status::Connected(_)) => return div().into_any_element(),
                _ => self.hermes.label(),
            };
            return div()
                .text_color(rgb(theme.fg[1]))
                .child(label)
                .into_any_element();
        };
        let id = id.clone();
        div()
            .flex()
            .flex_col()
            .w_full()
            .min_w_0()
            .gap_3()
            .when(
                self.hermes
                    .detail
                    .as_ref()
                    .is_some_and(|detail| detail.has_older)
                    && self.hermes.caps.transcript,
                |body| {
                    body.child(
                        div()
                            .id("hermes-older")
                            .cursor_pointer()
                            .text_color(rgb(theme.accent))
                            .child("前の発言を読む")
                            .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                                root.detail_follow.keep_offset();
                                root.last_error =
                                    root.hermes.action(Action::Older(id.clone())).err();
                                cx.notify();
                            })),
                    )
                },
            )
            .when(session.turns.is_empty() && !self.hermes.caps.transcript, |body| {
                body.child(div().text_color(rgb(theme.fg[1])).child(
                    "この Hermes では履歴を表示できません",
                ))
            })
            .child(crate::session_list::session_detail_header(session, &[], cx))
            .into_any_element()
    }

    pub(in crate::root) fn render_hermes_composer_bar(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = Theme::current();
        let answering = matches!(
            self.hermes.approval().map(|request| &request.kind),
            Some(ApprovalKind::UserInput { .. })
        );
        let has_text = !self.composer.prompt_text().trim().is_empty();
        let running = self.progress_turn().is_some() || self.hermes.selected.as_deref()
            .and_then(|id| self.hermes.row(id)).is_some_and(|row| row.running || row.waiting);
        let pending = self.hermes.sending;
        let ready = if answering { has_text && !self.hermes.approval_answer_pending }
            else { self.hermes.caps.submit && has_text };
        let interrupt = !answering && !ready && self.hermes.can_interrupt() && running;
        let showing_pending = pending && !ready && !interrupt;
        let (glyph, tooltip, command) = if interrupt {
            (Icon::Square, "止める", "thread.interrupt")
        } else if showing_pending {
            (Icon::LoaderCircle, "送信中", "composer.send")
        } else {
            (Icon::ArrowUp, "送信", "composer.send")
        };
        let enabled = ready || interrupt;
        let variant = if ready { ButtonVariant::Primary } else { ButtonVariant::Ghost };
        let color = if ready { theme.on_accent } else if interrupt { theme.fg[0] } else { theme.fg[2] };
        let send = crate::ui::button_shell("hermes-send", variant, false, enabled, theme)
            .size(crate::theme::CONTROL_SM_H + crate::theme::text_units(f32::from(crate::theme::SP_HALF)))
            .flex_shrink_0().px_0().rounded(crate::theme::R_FULL)
            .when(!enabled, |button| button.bg(rgb(theme.bg[2])).opacity(1.))
            .tooltip(crate::theme::command_tooltip(tooltip.into(), command))
            .child(div().flex()
                .debug_selector(|| if interrupt { "hermes-send-stop" } else if ready { "hermes-send-ready" }
                    else { "hermes-send-idle" }.into())
                .child(crate::ui::surface_motion((if interrupt { "hermes-stop" } else if showing_pending { "hermes-sending" }
                    else { "hermes-send" }, usize::from(ready)), crate::ui::icon(glyph, crate::theme::SP_4, color),
                    crate::theme::MOTION_FAST, px(0.))))
            .debug_selector(|| "hermes-send".into())
            .when(showing_pending, |button| button.debug_selector(|| "hermes-send-pending".into()))
            .when(enabled, |button| button.on_click(cx.listener(move |root, _: &ClickEvent, window, cx| {
                root.focus_composer();
                let _ = root.dispatch(command);
                root.ensure_focus(cx).focus(window);
                cx.notify();
            })));
        div().id("hermes-composer-bar").flex().items_center().justify_end().gap(crate::theme::SP_1)
            .h(crate::theme::CONTROL_H).px(crate::theme::SP_2).w_full().min_w_0()
            .when(!self.composer_secret(), |bar| bar.child(self.window_capture_button(cx)))
            .child(send)
            .into_any_element()
    }
}
