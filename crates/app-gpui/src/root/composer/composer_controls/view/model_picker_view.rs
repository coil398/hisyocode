use super::*;

impl RootView {
    fn model_picker_catalog_status(&self, tabs: &[ProviderTab], empty: bool) -> (bool, Option<String>) {
        let tab = self.picker.tab.clone().or_else(|| self.composer_provider());
        let location = self.composer_location();
        let catalog = self.composer_catalog();
        let searching = !self.picker.query.trim().is_empty();
        let provider_tab = tab.as_ref().filter(|_| !searching && !self.picker.favorites && !self.picker.recent);
        let entries = tabs.iter()
            .filter(|candidate| provider_tab.map_or(candidate.in_scope, |id| &candidate.id == id))
            .map(|candidate| catalog.get(candidate.id.as_str(), &location));
        let missing_entry = entries.clone().any(|entry| entry.is_none());
        let catalog_loading = entries.clone().flatten().any(|entry| entry.state == ModelState::Loading)
            || missing_entry && catalog.refreshing;
        if empty && self.composer_remote().is_some_and(|remote| !remote.connected()) {
            return (false, Some("実行場所に接続できません".into()));
        }
        if catalog_loading {
            return (true, None);
        }
        if provider_tab.is_some() || empty {
            let failed = entries.flatten().find(|entry| entry.state == ModelState::Unavailable);
            if failed.is_some() || missing_entry {
                let reason = failed.and_then(|entry| entry.failure_label())
                    .unwrap_or_else(|| "モデル一覧を取得できませんでした".into());
                return (false, Some(reason));
            }
        }
        (false, None)
    }

    pub(super) fn render_model_picker(&self, max_width: Pixels, cx: &mut Context<Self>) -> gpui::Stateful<gpui::Div> {
        let theme = Theme::current();
        let tabs = self.composer_provider_tabs();
        let missing = tabs.iter().any(|entry| entry.missing);
        let shown = self.displayed_model_rows();
        let unread = shown.is_none();
        let rows = shown.unwrap_or_default();
        let empty = rows.is_empty();
        let effort_model = self.picker_effort_model(&rows);
        let effort_column = effort_model
            .filter(|(_, row)| !row.model.efforts.is_empty() || !row.model.service_tiers.is_empty() || !row.model.options.is_empty())
            .map(|(index, row)| self.render_effort_column(index, row, rows.clone(), theme, cx));
        let picker_max_h = effort_model
            .filter(|(_, row)| row.provider.as_str() == "codex" && !row.model.service_tiers.is_empty())
            .map_or(px(346.), |(_, row)| {
                px(430. + row.model.efforts.len().saturating_sub(6) as f32 * 32.)
            });
        let searching = !self.picker.query.trim().is_empty();
        let tab = self.picker.tab.clone().or_else(|| self.composer_provider());
        let location = self.composer_location();
        let (catalog_loading, catalog_error) = self.model_picker_catalog_status(&tabs, empty);
        let loading = catalog_loading || unread;
        let empty_message = if loading {
            "読み込み中…"
        } else if searching {
            "見つかりません"
        } else {
            "選べるモデルがありません"
        };
        let active = self.composer_provider();
        let active_model = self.current_model_id();
        let show_switch = self.new_composer() || self.live_model_options_supported() || self.can_switch_provider();
        let highlight = self.picker.highlight;
        let jump_labels: BTreeMap<_, _> = (1..=9)
            .filter_map(|index| {
                jump_row(&rows, index).map(|row| (row, keys::plus(&index.to_string())))
            })
            .collect();
        let has_recent = self.frame_data().model_prefs.as_ref().is_some_and(|(_, prefs)| {
            let remote = self.composer_remote().map(|remote| remote.remote.id.clone());
            let location = self.composer_location();
            prefs.recent.iter().any(|item| item.remote == remote && item.location == location)
        });
        let show_provider = searching || self.picker.favorites || self.picker.recent;
        let current_rows = rows.clone();
        let list = uniform_list(
            "picker-models",
            rows.len(),
            cx.processor(move |_, range: std::ops::Range<usize>, _, cx| {
                range
                    .filter_map(|index| {
                        rows.get(index).cloned().map(|row| {
                            Self::render_model_row(
                                index,
                                row,
                                current_rows.clone(),
                                active.as_ref(),
                                active_model.as_deref(),
                                highlight,
                                jump_labels.get(&index),
                                show_provider,
                                show_switch,
                                theme,
                                cx,
                            )
                        })
                    })
                    .collect()
            }),
        )
        .with_sizing_behavior(ListSizingBehavior::Infer)
        .track_scroll(self.picker.scroll.clone())
        .flex_grow()
        .w_full()
        .min_h_0();

        let popup_w = WIDE_W.min(max_width);
        let rail_w = (crate::theme::MENU_W_MIN - SP_2 - SP_3).min(popup_w / 3.);
        popup_surface("model-picker-popup", theme)
            .debug_selector(|| "model-picker-popup".into())
            .w(popup_w)
            .child(
                div()
                    .flex()
                    .max_h(picker_max_h)
                    .min_h_0()
                    .min_w_0()
                    .when(!searching, |pane| {
                        pane.child(
                            div()
                                .id("picker-providers")
                                .flex()
                                .flex_col()
                                .w(rail_w)
                                .min_w(rail_w)
                                .flex_shrink_0()
                                .border_r_1()
                                .border_color(rgb(theme.line))
                                .p_1()
                                .gap_1()
                                .child({
                                    let label = self.composer_location_label();
                                    let hint = self.label(if self.new_composer() { "場所を選ぶ" } else { "新規スレッドの場所を選ぶ" });
                                    toolbar_button("model-picker-place", &label, hint, theme)
                                        .child(crate::ui::icon(Icon::ChevronDown, px(14.), theme.fg[1]))
                                        .debug_selector(|| "model-picker-place".into())
                                        .w_full().min_w_0().flex_shrink_0()
                                        .on_click(cx.listener(|root, _: &ClickEvent, _, cx| {
                                            root.picker.location_open = true;
                                            cx.notify();
                                        }))
                                })
                                .child(div().id("picker-provider-scroll").flex().flex_col()
                                .flex_grow().min_h_0().gap_1().overflow_y_scroll()
                                .when(self.picker.account_target.as_ref().is_some_and(|target| target.location == location)
                                    && (self.new_composer() || self.picker.thread_account.as_ref().is_some_and(|account| Some(&account.provider) == tab.as_ref()))
                                    && tab.as_ref().is_some_and(|id| hisyocode_core::providers::account_profiles::supported(id.as_str())), |pane| {
                                    let Some(provider) = tab.as_ref() else { return pane; };
                                    let Some(names) = self.picker.account_profiles.get(provider.as_str()) else { return pane; };
                                    let fresh = self.new_composer();
                                    let selected = if fresh {
                                        self.new_thread.account_profile.as_deref().filter(|_| self.new_thread.provider.as_ref() == Some(provider))
                                    } else {
                                        self.picker.thread_account.as_ref().and_then(|account| account.current.as_deref())
                                    };
                                    let switching = self.switching_account().filter(|_| !fresh);
                                    let selected = switching.unwrap_or(selected);
                                    if names.is_empty() && selected.is_none() { return pane; }
                                    pane.child(div().px_2().pt_1().text_size(crate::theme::TEXT_XS).text_color(rgb(theme.fg[2])).child("アカウント"))
                                    .children(std::iter::once(None).chain(names.iter().cloned().map(Some)).enumerate().map(|(index, name)| {
                                        let is_selected = name.as_deref() == selected;
                                        let label = if is_selected && switching.is_some() {
                                            self.label("切り替え中").to_owned()
                                        } else {
                                            self.account_label(provider.as_str(), name.as_deref())
                                        };
                                        let usage = self.account_usage_tooltip(provider.as_str(), name.as_deref());
                                        let provider = provider.clone();
                                        let selector = format!("{}-profile-{index}", provider.as_str());
                                        crate::ui::menu_row(("account-profile", index), None, label, is_selected, true, theme)
                                            .debug_selector(move || selector)
                                            .tooltip(crate::theme::tooltip(usage))
                                            .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                                                if !fresh {
                                                    if let Err(error) = root.switch_thread_account(name.clone()) {
                                                        root.fill.announce_error(&error);
                                                        root.last_error = Some(error);
                                                    }
                                                    cx.notify();
                                                    return;
                                                }
                                                if provider.as_str() == "claude" {
                                                    if let Err(error) = hisyocode_core::providers::account_profiles::remember_claude(
                                                        &hisyocode_core::sys::home_dir(), &root.composer_location(), name.as_deref(),
                                                    ) {
                                                        root.last_error = Some(error);
                                                        cx.notify();
                                                        return;
                                                    }
                                                }
                                                let provider_changed = root.composer_provider().as_ref() != Some(&provider);
                                                if provider_changed {
                                                    root.new_thread.permission_overridden = false;
                                                    root.new_thread.provider = Some(provider.clone());
                                                    root.sync_fresh_provider_permission();
                                                    root.composer.set_model(None);
                                                    root.composer.effort = None;
                                                }
                                                root.new_thread.provider = Some(provider.clone());
                                                root.new_thread.account_profile = name.clone();
                                                root.new_thread.link_provider = false;
                                                root.new_thread.link_model = false;
                                                root.remember_fresh_choice();
                                                cx.notify();
                                            }))
                                    }))
                                })
                                .child(
                                    crate::ui::menu_row("picker-favorites", Some(Icon::Star), "お気に入り", self.picker.favorites, true, theme)
                                        .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                                            this.browse_provider(None);
                                            this.picker.focus = PickerFocus::Search;
                                            cx.notify();
                                        })),
                                )
                                .when(has_recent, |rail| rail.child(
                                    crate::ui::menu_row("picker-recent", None, "最近", self.picker.recent, true, theme)
                                        .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                                            this.picker.input_generation += 1;
                                            this.picker.auto_favorites = false;
                                            this.picker.favorites = false;
                                            this.picker.recent = true;
                                            this.picker.tab = None;
                                            this.picker.query.clear();
                                            this.picker.highlight = None;
                                            this.picker.focus = PickerFocus::Search;
                                            this.picker.scroll.scroll_to_item(0, gpui::ScrollStrategy::Top);
                                            cx.notify();
                                        }))
                                ))
                                .child(div().h(px(1.)).flex_shrink_0().bg(rgb(theme.line)))
                                .children(tabs.iter().filter(|entry| !entry.missing).cloned().map(|entry| {
                                    let id = entry.id;
                                    let selected = entry.disabled.is_none()
                                        && !self.picker.favorites && !self.picker.recent && tab.as_ref() == Some(&id);
                                    let label = crate::live::provider_label(id.as_str());
                                    crate::ui::menu_row_shell(SharedString::from(format!("picker-{}", id.0)),
                                        entry.disabled.is_none(), theme).flex_shrink_0().min_w_0()
                                        .debug_selector({
                                            let name = format!("picker-provider-{}", id.0);
                                            move || name.clone()
                                        })
                                        .justify_between()
                                        .text_size(TEXT_SM)
                                        .tooltip(crate::theme::tooltip(
                                            entry.disabled.as_deref().unwrap_or(label).to_string(),
                                        ))
                                        .children(crate::ui::provider_logo(id.as_str(), SP_4))
                                        .child(crate::theme::single_line(label.to_owned()).flex_1().min_w_0())
                                        .when(selected, |row| row.child(icon(Icon::Check, SP_4, theme.fg[0])))
                                        .when(
                                            selected && self.picker.focus == PickerFocus::Providers,
                                            |row| row.bg(rgb(theme.bg[2])),
                                        )
                                        .when(entry.disabled.is_none(), |row| {
                                            row.cursor_pointer().on_click(cx.listener(
                                                move |this, _: &ClickEvent, _, cx| {
                                                    if !this.select_provider_without_model(&id) {
                                                        this.browse_provider(Some(id.clone()));
                                                        this.picker.focus = PickerFocus::Search;
                                                    }
                                                    cx.notify();
                                                },
                                            ))
                                        })
                                }))
                                .when(missing, |pane| pane.child(crate::ui::section_heading("未インストール", theme))
                                    .children(tabs.iter().filter(|entry| entry.missing).map(|entry| {
                                        let id = &entry.id;
                                        let label = crate::live::provider_label(id.as_str());
                                        crate::ui::menu_row_shell(SharedString::from(format!("picker-{}", id.0)), false, theme)
                                            .debug_selector({
                                                let name = format!("picker-provider-{}", id.0);
                                                move || name.clone()
                                            })
                                            .flex_shrink_0().min_w_0()
                                            .children(crate::ui::provider_logo(id.as_str(), SP_4))
                                            .child(crate::theme::single_line(label.to_owned()).flex_1().min_w_0())
                                    })))
                                .when(!self.picker.presets.is_empty(), |pane| pane
                                    .child(crate::ui::section_heading("プリセット", theme))
                                    .children(self.picker.presets.iter().cloned().enumerate().map(|(index, preset)| {
                                        let label = preset.name.clone();
                                        crate::ui::menu_row(("model-preset", index), None, label, false, true, theme)
                                            .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                                                root.apply_preset_choice(&preset);
                                                root.focus_composer();
                                                cx.notify();
                                            }))
                                    })))),
                        )
                    })
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .flex_1()
                            .min_w_0()
                            .min_h_0()
                            .gap_1()
                            .p_2()
                            .when_some(tab.as_ref().filter(|_| !show_provider), |pane, id| {
                                pane.child(div().flex().items_center().gap_1().min_w_0().flex_shrink_0()
                                    .text_size(crate::theme::TEXT_XS)
                                    .children(crate::ui::provider_logo(id.as_str(), px(14.)))
                                    .child(crate::theme::single_line(crate::live::provider_label(id.as_str()).to_owned())))
                            })
                            .child(self.render_picker_field(
                                "model-picker-search",
                                "モデルを検索",
                                theme,
                                cx,
                            ))
                            .when_some(catalog_error.as_ref(), |pane, reason| pane.child(
                                crate::ui::error_banner_shell(theme)
                                    .child(div().flex_1().min_w_0().child(reason.clone())),
                            ))
                            .when(!empty, |pane| pane.child(list))
                            .when(empty && catalog_error.is_none(), |pane| pane.child(crate::ui::empty_message(
                                Some(empty_message.into()),
                                theme,
                            ))),
                    )
                    .children(effort_column),
            )
            .when(self.can_change_permission(), |pane| {
                pane.child(
                    div()
                        .flex_shrink_0()
                        .border_t_1()
                        .border_color(rgb(theme.line))
                        .child(self.render_permission_section(false, cx)),
                )
            })
    }

    #[allow(clippy::too_many_arguments)]
    fn render_model_row(
        index: usize,
        row: PickerRow,
        current_rows: Arc<Vec<PickerRow>>,
        active: Option<&ProviderId>,
        active_model: Option<&str>,
        highlight: Option<usize>,
        shortcut: Option<&String>,
        show_provider: bool,
        show_switch: bool,
        theme: Theme,
        cx: &mut Context<Self>,
    ) -> gpui::Stateful<gpui::Div> {
        let build = |enabled: bool| menu_row(("picker-row", index), enabled, theme)
            .debug_selector(move || format!("picker-row-{index}"))
            .when(show_provider, |row| row.h(crate::theme::text_units(42.)))
            .when(highlight == Some(index), |row| row.bg(rgb(theme.bg[2])));
        match &row {
            PickerRow::Group(name, expanded, len) => build(true)
                .cursor_pointer()
                .text_color(rgb(theme.fg[1]))
                .child(crate::ui::animated_disclosure_icon(*expanded, px(14.), theme.fg[1]))
                .child(crate::theme::single_line(name.clone()).flex_1())
                .child(subdued(len.to_string(), theme))
                .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                    if root.model_rows_displayed(&current_rows) {
                        root.activate_model_row(index, row.clone());
                        cx.notify();
                    }
                })),
            PickerRow::Model(item) => {
                let current = active == Some(&item.provider)
                    && active_model
                        .map_or(item.model.is_default, |id| model_matches(&item.model, id));
                let enabled = show_switch || current;
                let button = build(enabled);
                let favorite = item.favorite;
                let provider = item.provider.clone();
                let model = item.model.id.clone();
                let favorite_rows = current_rows.clone();
                button
                    .tooltip(crate::theme::tooltip(if enabled {
                        item.model.display_name().to_owned()
                    } else {
                        "変更は新規スレッドで".into()
                    }))
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .flex_1()
                            .min_w_0()
                            .child(crate::theme::single_line(item.model.display_name().to_owned()))
                            .when(show_provider, |row| {
                                row.child(
                                    div().flex().items_center().gap_1().min_w_0()
                                        .text_color(rgb(theme.fg[2])).text_size(crate::theme::TEXT_MICRO)
                                        .children(crate::ui::provider_logo(item.provider.as_str(), px(12.)))
                                        .child(crate::theme::single_line(crate::live::provider_label(item.provider.as_str()).to_owned())),
                                )
                            }),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .flex_shrink_0()
                            .gap_1()
                            .when(item.model.is_default, |row| {
                                row.child(subdued("既定", theme))
                            })
                            .when(item.recent_rank.is_some(), |row| row.child(subdued("最近", theme)))
                            .when(current, |row| {
                                row.child(div().text_color(rgb(theme.fg[0])).child(crate::ui::icon(Icon::Check, px(14.), theme.fg[0])))
                            })
                            .when(enabled, |row| {
                                row.child(
                                    div()
                                        .id(("model-favorite", index))
                                        .px_1()
                                        .cursor_pointer()
                                        .text_color(rgb(if favorite {
                                            theme.warn
                                        } else {
                                            theme.fg[2]
                                        }))
                                        .tooltip(crate::theme::tooltip(if favorite {
                                            "お気に入りから外す"
                                        } else {
                                            "お気に入りに入れる"
                                        }))
                                        .child(crate::ui::favorite_icon(favorite, px(14.), if favorite { theme.warn } else { theme.fg[2] }))
                                        .on_click(cx.listener(
                                            move |root, _: &ClickEvent, _, cx| {
                                                cx.stop_propagation();
                                                if !root.model_rows_displayed(&favorite_rows) {
                                                    return;
                                                }
                                                let home = hisyocode_core::sys::home_dir();
                                                let favorite = root.scoped_model(&provider, &model);
                                                root.last_error = root.manual_command("preferences.models.favorite", move || {
                                                    model_prefs::toggle_favorite(&home, favorite)
                                                }, |root, _| {
                                                    root.settings.data_generation += 1;
                                                    Ok(())
                                                }).err();
                                                cx.notify();
                                            },
                                        )),
                                )
                            })
                            .children(shortcut.map(|key| crate::ui::kbd_badge(key.clone(), theme))),
                    )
                    .when(enabled, |button| {
                        button.cursor_pointer().on_click(cx.listener(
                            move |root, _: &ClickEvent, _, cx| {
                                if root.model_rows_displayed(&current_rows) {
                                    root.activate_model_row(index, row.clone());
                                    cx.notify();
                                }
                            },
                        ))
                    })
            }
        }
    }

    fn render_effort_column(
        &self,
        row_index: usize,
        row: &ModelRow,
        current_rows: Arc<Vec<PickerRow>>,
        theme: Theme,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let chosen = self.chosen_effort();
        let selected = row.model.effort_or_default(chosen.as_deref());
        let selected_ultracode = self.chosen_ultracode();
        let can_edit = self.new_composer() || self.live_model_options_supported()
            || (self.can_switch_provider() && self.composer_provider().as_ref() != Some(&row.provider));
        let levels = &row.model.efforts;
        let active_model = self.current_model_id().filter(|_| self.composer_provider().as_ref() == Some(&row.provider));
        let mut setting = levels.len();
        let mut option_rows = Vec::new();
        for option in &row.model.options {
            option_rows.push(subdued(option_label(option), theme).into_any_element());
            let chosen = row.model.option_value(option, active_model.as_deref());
            for choice in &option.choices {
                let index = setting;
                setting += 1;
                let current = chosen == Some(choice.value.as_str());
                let default = option.default.as_ref() == Some(&choice.value);
                option_rows.push(menu_row(("model-option", index), can_edit, theme)
                    .debug_selector(move || format!("model-option-{index}"))
                    .child(div().flex_1().child(choice_label(choice)))
                    .when(default, |row| row.child(subdued("既定", theme)))
                    .when(current, |row| row.text_color(rgb(theme.fg[0])).child(crate::ui::icon(Icon::Check, px(14.), theme.fg[0])))
                    .when(self.picker.focus == PickerFocus::Effort && self.picker.effort_highlight == index,
                        |row| row.bg(rgb(theme.bg[1])))
                    .when(can_edit, |button| {
                        let row = row.clone();
                        let rows = current_rows.clone();
                        button.cursor_pointer().on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                            if root.model_rows_displayed(&rows) {
                                root.pick_model_setting(row_index, &row, index);
                                cx.notify();
                            }
                        }))
                    })
                    .into_any_element());
            }
        }
        div()
            .id("model-picker-effort")
            .w(px(146.))
            .flex_shrink_0()
            .min_h_0()
            .overflow_y_scroll()
            .track_scroll(&self.picker.effort_scroll)
            .flex()
            .flex_col()
            .gap_1()
            .p_2()
            .bg(rgb(theme.bg[2]))
            .child(
                crate::theme::single_line(row.model.display_name().to_owned())
                    .flex_shrink_0()
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .text_size(crate::theme::TEXT_XS),
            )
            .when(!levels.is_empty(), |column| column.child(subdued("思考量", theme)))
            .when(!can_edit, |column| {
                column.child(subdued("新規スレッドで選ぶ", theme))
            })
            .children(levels.iter().enumerate().map(|(index, level)| {
                let current = selected == Some(level.as_str());
                let default = row.model.default_effort.as_ref() == Some(level);
                menu_row(("effort-level", index), can_edit, theme)
                    .child(effort_glyph(level, levels, theme))
                    .child(div().flex_1().child(row.model.effort_label(level).to_owned()))
                    .when(default, |row| row.child(subdued("既定", theme)))
                    .when(current, |row| row.text_color(rgb(theme.fg[0])).child(crate::ui::icon(Icon::Check, px(14.), theme.fg[0])))
                    .when(
                        self.picker.focus == PickerFocus::Effort
                            && self.picker.effort_highlight == index,
                        |row| row.bg(rgb(theme.bg[1])),
                    )
                    .when(can_edit, |button| {
                        let row = row.clone();
                        let current_rows = current_rows.clone();
                        button.cursor_pointer().on_click(cx.listener(
                            move |root, _: &ClickEvent, _, cx| {
                                if root.model_rows_displayed(&current_rows) {
                                    root.pick_model_effort(row_index, &row, index);
                                    cx.notify();
                                }
                            },
                        ))
                    })
            }))
            .children(option_rows)
            .when(row.provider.as_str() == "codex" && !row.model.service_tiers.is_empty(), |column| {
                let selected = self.chosen_speed().filter(|tier| row.model.service_tiers.contains(tier)).unwrap_or(CodexSpeed::Normal);
                let supports_ultrafast = row.model.service_tiers.contains(&CodexSpeed::Ultrafast);
                column.child(subdued("速度", theme)).children(
                    std::iter::once(CodexSpeed::Normal).chain(row.model.service_tiers.iter().copied())
                        .chain((!supports_ultrafast).then_some(CodexSpeed::Ultrafast))
                        .enumerate().map(|(index, speed)| {
                            let row = row.clone();
                            let rows = current_rows.clone();
                            let supported = speed == CodexSpeed::Normal || row.model.service_tiers.contains(&speed);
                            menu_row(("codex-speed", index), can_edit && supported, theme)
                                .debug_selector(move || format!("codex-speed-{index}"))
                                .child(div().flex_1().child(speed.label()))
                                .when(!supported, |item| item.child(subdued("非対応", theme)))
                                .when(selected == speed, |button| button.child(crate::ui::icon(Icon::Check, px(14.), theme.fg[0])))
                                .when(can_edit && supported, |button| button.cursor_pointer().on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                                    if root.model_rows_displayed(&rows) {
                                        root.pick_speed(row_index, &row, speed);
                                        cx.notify();
                                    }
                                })))
                        })
                )
            })
            .when(supports_ultracode(row.provider.as_str(), &row.model), |column| {
                let on = selected_ultracode;
                let row = row.clone();
                column
                    .child(div().h(px(1.)).my_1().flex_shrink_0().bg(rgb(theme.line)))
                    .child(
                        menu_row("effort-ultracode", can_edit, theme)
                            .debug_selector(|| "effort-ultracode".into())
                            .tooltip(crate::theme::tooltip("xhigh 以上の思考量で、ワークフローを積極的に使う"))
                            .child(div().flex_1().child("ultracode"))
                            .child(crate::ui::toggle_switch("effort-ultracode-switch", "ultracode", on, theme))
                            .when(on, |row| row.text_color(rgb(theme.fg[0])))
                            .when(can_edit, |button| {
                                button.cursor_pointer().on_click(cx.listener(
                                    move |root, _: &ClickEvent, _, cx| {
                                        if root.model_rows_displayed(&current_rows) {
                                            root.toggle_model_ultracode(row_index, &row);
                                            cx.notify();
                                        }
                                    },
                                ))
                            }),
                    )
            })
    }

    pub(super) fn render_picker_field(
        &self,
        id: &'static str,
        placeholder: &str,
        theme: Theme,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let query = &self.picker.query;
        let focused = self.picker.focus == PickerFocus::Search;
        crate::ui::input_shell(id, focused, true, theme)
            .flex()
            .items_center()
            .flex_shrink_0()
            .h(crate::theme::CONTROL_H)
            .px_2()
            .gap_2()
            .child(
                crate::ui::icon(Icon::Search, px(14.), theme.fg[2]),
            )
            .child(
                input_field(&self.text_input, if id == "model-picker-search" {
                    InputField::Model
                } else {
                    InputField::Folder
                }, query, placeholder, cx),
            )
            .when(!query.is_empty(), |field| field.child(
                crate::ui::icon_close_button("picker-search-clear", "検索をクリア", theme)
                    .on_click(cx.listener(|root, _: &ClickEvent, window, cx| {
                        root.set_picker_query(String::new());
                        root.picker.focus = PickerFocus::Search;
                        root.ensure_focus(cx).focus(window);
                        cx.notify();
                    })),
            ))
            .on_click(cx.listener(|root, _: &ClickEvent, _, cx| {
                root.picker.focus = PickerFocus::Search;
                cx.notify();
            }))
    }
}

fn option_label(option: &model_catalog::ModelOption) -> String {
    match option.id.as_str() {
        "context" => "コンテキスト".into(),
        "thinking" => "思考".into(),
        _ => option.name.clone(),
    }
}

fn choice_label(choice: &model_catalog::ModelChoice) -> String {
    match choice.value.as_str() {
        "true" => "オン".into(),
        "false" => "オフ".into(),
        _ => choice.name.clone(),
    }
}
