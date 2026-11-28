//! 入力欄のフッター、選択用ポップオーバー、新規画面。

use gpui::{anchored, deferred, uniform_list, Corner, Pixels};
use hisyocode_core::model_catalog::ModelState;

use super::*;

use crate::composer::permission_description;

fn effort_glyph(effort: &str, levels: &[String], theme: Theme) -> impl IntoElement {
    let special = |level: &str| matches!(level, "max" | "ultra" | "ultracode" | "default");
    let off = |level: &str| matches!(level, "off" | "none");
    let mut ordinary: Vec<&str> = levels
        .iter()
        .map(String::as_str)
        .filter(|level| !special(level))
        .collect();
    if ordinary.last().is_some_and(|level| off(level)) {
        ordinary.reverse();
    }
    let filled = if special(effort) {
        ordinary.len()
    } else {
        ordinary
            .iter()
            .position(|level| *level == effort)
            .map_or(0, |index| index + 1)
    };
    let starts_off = usize::from(ordinary.first().is_some_and(|level| off(level)));
    let count = ordinary.len().saturating_sub(starts_off);
    let filled = filled.saturating_sub(starts_off);
    let step = (6. / count.saturating_sub(1).max(1) as f32).round().max(1.);
    div()
        .flex()
        .items_end()
        .gap(px(2.))
        .when((2..=7).contains(&count), |glyph| {
            glyph.children((0..count).map(|bar| {
                div()
                    .w(px(2.))
                    .h(px(12. - (count - 1 - bar) as f32 * step))
                    .bg(rgb(if bar < filled {
                        theme.fg[0]
                    } else {
                        theme.line_strong
                    }))
            }))
        })
}

fn popup(child: impl IntoElement) -> impl IntoElement {
    deferred(
        anchored()
            .anchor(Corner::BottomLeft)
            .offset(gpui::point(px(0.), px(-5.)))
            .snap_to_window_with_margin(px(8.))
            .child(child),
    )
    .with_priority(2)
}

fn popup_surface(id: &'static str, theme: Theme) -> gpui::Stateful<gpui::Div> {
    div()
        .id(id)
        .occlude()
        .flex()
        .flex_col()
        .min_w_0()
        .overflow_hidden()
        .border_1()
        .border_color(rgb(theme.line_strong))
        .rounded(crate::theme::R_LG)
        .bg(rgb(theme.card))
        .shadow_lg()
}

fn menu_row(id: impl Into<gpui::ElementId>, theme: Theme) -> gpui::Stateful<gpui::Div> {
    div()
        .id(id)
        .h(px(32.))
        .flex_shrink_0()
        .min_w_0()
        .w_full()
        .px_2()
        .gap_2()
        .flex()
        .items_center()
        .rounded(crate::theme::R_SM)
        .hover(|style| style.bg(rgb(theme.bg[2])))
}

fn subdued(text: impl Into<SharedString>, theme: Theme) -> impl IntoElement {
    div()
        .text_color(rgb(theme.fg[2]))
        .text_size(crate::theme::TEXT_MICRO)
        .child(text.into())
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PermissionDisplay {
    Hidden,
    Label,
    Icon,
    Overflow,
}

fn footer_permission_display(remaining: f32, label_width: f32, hide: bool) -> PermissionDisplay {
    if hide {
        PermissionDisplay::Hidden
    } else if remaining >= label_width {
        PermissionDisplay::Label
    } else if remaining >= 28. {
        PermissionDisplay::Icon
    } else {
        PermissionDisplay::Overflow
    }
}

fn text_width(label: &str, window: &Window) -> f32 {
    let mut style = window.text_style();
    if let Some(font) = crate::theme::font_sans() {
        style.font_family = font.into();
    }
    let run = style.to_run(label.len());
    window
        .text_system()
        .shape_line(
            SharedString::from(label.to_string()),
            crate::theme::TEXT_XS,
            &[run],
            None,
        )
        .width
        .into()
}

impl RootView {
    pub(crate) fn render_composer_bar(
        &self,
        width: f32,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let theme = Theme::current();
        let ready = (!self.composer.draft.trim().is_empty()
            || !self.composer.attachments.is_empty())
            && (!self.new_thread.open
                || (!self.fresh_starting
                    && !self.new_thread.cwd.trim().is_empty()
                    && self.composer_provider().is_some()));
        let stashed = self.composer.has_prompt_stash();
        let provider = self.composer_provider();
        let attach_hint = if provider.is_some() && !self.composer_supports_images() {
            hisyocode_core::agent::IMAGE_UNSUPPORTED
        } else {
            "ファイルを添付"
        };
        let provider_label = provider
            .as_ref()
            .map(|id| crate::live::provider_label(id.as_str()));
        let model_label = self.current_model_label()
            .unwrap_or_else(|| "既定".into());
        let compact = width < 620.;
        let model_trigger = match provider_label {
            Some(_) if compact => model_label.clone(),
            Some(provider) => format!("{provider} · {model_label}"),
            None => "モデルを選ぶ".into(),
        };
        let permission = self.current_permission();
        let base_width = if self.composer_remote().is_none() {
            188.
        } else {
            156.
        };
        let effort = self.current_effort();
        let model_anchor = self.model_anchor.clone();
        let model_width =
            (text_width(&model_trigger, window) + 16. + if effort.is_some() { 34. } else { 0. })
                .min(if compact { 174. } else { 252. });
        let label_width = text_width(crate::composer::permission_label(&permission), window) + 16.;
        let permission_display = footer_permission_display(
            width - base_width - model_width,
            label_width,
            self.new_thread.open || !self.can_change_permission(),
        );
        div()
            .id("composer-bar")
            .flex()
            .items_center()
            .gap_1()
            .w_full()
            .min_w_0()
            .child(
                toolbar_button("composer-attach", "+", attach_hint, theme).on_click(
                    cx.listener(|this, _: &ClickEvent, _, cx| {
                        this.focus_composer();
                        let paths = cx.prompt_for_paths(gpui::PathPromptOptions {
                            files: true,
                            directories: false,
                            multiple: true,
                            prompt: Some("ファイルを添付".into()),
                        });
                        cx.spawn(async move |this, cx| {
                            let Ok(result) = paths.await else { return };
                            let _ = this.update(cx, |root, cx| {
                                match result {
                                    Ok(Some(paths)) => {
                                        let images_supported = root.composer_supports_images();
                                        for path in paths {
                                            if let Err(error) = root.composer.attach_file(&path, images_supported) {
                                                root.last_error = Some(error);
                                            }
                                        }
                                    }
                                    Ok(None) => {}
                                    Err(error) => root.last_error = Some(error.to_string()),
                                }
                                cx.notify();
                            });
                        })
                        .detach();
                        cx.notify();
                    }),
                ),
            )
            .child(div().relative().flex_shrink_0()
                .child(toolbar_button("composer-actions", "…", "入力欄の操作", theme)
                    .on_click(cx.listener(|root, _: &ClickEvent, _, cx| {
                        root.toggle_composer_menu(ComposerMenu::Actions);
                        cx.notify();
                    })))
                .when(self.composer_menu == Some(ComposerMenu::Actions), |trigger| {
                    use super::command_button;
                    trigger.child(popup(popup_surface("composer-actions-menu", theme).w(px(260.)).p_1().gap_1()
                        .when(ready, |menu| menu.child(command_button(cx, "composer.sendAndNew", "送って新規スレッド", theme)))
                        .when(ready || self.list.selected_session().is_some(), |menu| menu.child(command_button(
                            cx, "composer.commitMessage", "コミットメッセージ候補", theme)))
                        .child(command_button(cx, "thread.addToChat", "入力欄に参照を追加", theme))
                        .when(self.steer_allowed(), |menu| menu.child(command_button(cx, "composer.toggleSteer",
                            if self.fill.prefs.prefer_steer { "キューに戻す" } else { "割り込み送信に切り替える" }, theme)))
                        .when(hisyocode_core::voice_input::command().is_some(), |menu| menu.child(
                            command_button(cx, "voice.start", "音声入力を開始", theme)))))
                }))
            .child(div().flex_1().min_w_0())
            .child(
                div()
                    .relative()
                    .min_w_0()
                    .flex_shrink()
                    .on_children_prepainted(move |bounds, _, _| {
                        model_anchor.set(bounds.first().copied());
                    })
                    .child(
                        toolbar_button(
                            "composer-model",
                            &model_trigger,
                            &format!(
                                "{} · {model_label}",
                                provider_label.unwrap_or("モデルを選ぶ")
                            ),
                            theme,
                        )
                        .min_w_0()
                        .max_w(px(if compact { 174. } else { 252. }))
                        .when_some(effort, |button, effort| {
                            button
                                .gap_2()
                                .child(effort_glyph(&effort, self.effort_levels(), theme))
                                .when(
                                    matches!(effort.as_str(), "max" | "ultra" | "ultracode"),
                                    |button| {
                                        button.child(subdued(
                                            effort,
                                            theme,
                                        ))
                                    },
                                )
                        })
                        .on_click(cx.listener(
                            |this, _: &ClickEvent, _, cx| {
                                this.toggle_composer_menu(ComposerMenu::Model);
                                cx.notify();
                            },
                        )),
                    )
                    .when(self.composer_menu == Some(ComposerMenu::Model), |trigger| {
                        let max_height = self.model_anchor.get().map_or(
                            window.viewport_size().height * 0.45,
                            |bounds| (bounds.top() - px(16.)).max(px(0.)),
                        );
                        trigger.child(
                            div().absolute().top_0().left_0()
                                .child(popup(self.render_model_picker(max_height, cx))),
                        )
                    }),
            )
            .when(
                matches!(
                    permission_display,
                    PermissionDisplay::Label | PermissionDisplay::Icon
                ),
                |bar| {
                    bar.child(self.render_permission_trigger(
                        if permission_display == PermissionDisplay::Icon {
                            "◈"
                        } else {
                            crate::composer::permission_label(&permission)
                        },
                        ComposerMenu::Approval,
                        cx,
                    ))
                },
            )
            .when(permission_display == PermissionDisplay::Overflow, |bar| {
                bar.child(self.render_permission_trigger("…", ComposerMenu::Overflow, cx))
            })
            .when(self.composer_remote().is_none(), |bar| {
                bar.child(
                    toolbar_button(
                        "send-mode",
                        "≡",
                        &format!("送信方法 · {}", self.composer.send_mode_label()),
                        theme,
                    )
                    .text_size(crate::theme::TEXT_BASE)
                    .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                        let _ = this.dispatch("composer.cycleSendMode");
                        cx.notify();
                    })),
                )
            })
            .child(
                toolbar_button(
                    "stash-btn",
                    "↓",
                    if stashed {
                        "退避した入力を戻す"
                    } else {
                        "入力を退避"
                    },
                    theme,
                )
                .text_size(crate::theme::TEXT_BASE)
                .when(stashed, |button| button.text_color(rgb(theme.accent)))
                .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                    let _ = this.dispatch("composer.stash");
                    cx.notify();
                })),
            )
            .child(
                toolbar_button(
                    "composer-send",
                    "↑",
                    &format!("送信 · {}", keys::plus("Enter")),
                    theme,
                )
                .text_size(crate::theme::TEXT_BASE)
                .w(crate::theme::SP_8)
                .when(ready, |button| {
                    button
                        .bg(rgb(theme.accent))
                        .text_color(rgb(theme.on_accent))
                        .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                            this.focus_composer();
                            let _ = this.dispatch("composer.send");
                            cx.notify();
                        }))
                })
                .when(!ready, |button| {
                    button.cursor_default().text_color(rgb(theme.fg[2]))
                }),
            )
    }

    fn render_permission_trigger(
        &self,
        label: &str,
        menu: ComposerMenu,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let theme = Theme::current();
        div()
            .relative()
            .flex_shrink_0()
            .child(
                toolbar_button(
                    "composer-approval",
                    label,
                    &format!(
                        "承認方法 · {}",
                        crate::composer::permission_label(&self.current_permission())
                    ),
                    theme,
                )
                .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                    this.toggle_composer_menu(menu);
                    cx.notify();
                })),
            )
            .when(self.composer_menu == Some(menu), |trigger| {
                trigger.child(popup(
                    popup_surface("composer-permissions-popup", theme)
                        .w(px(360.))
                        .child(self.render_permission_section(true, cx)),
                ))
            })
    }

    fn render_permission_section(&self, details: bool, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = Theme::current();
        let current = self.current_permission();
        let can_change = self.can_change_permission();
        div()
            .flex()
            .flex_col()
            .gap_1()
            .p_2()
            .child(subdued("承認方法", theme))
            .child(
                div().flex().w_full().min_w_0().gap_1().children(
                    self.composer_permissions()
                        .into_iter()
                        .enumerate()
                        .map(|(index, mode)| {
                            let label = crate::composer::permission_label(&mode);
                            toolbar_button(
                                ("permission", index),
                                label,
                                permission_description(&mode),
                                theme,
                            )
                            .flex_1()
                            .min_w_0()
                            .flex_shrink()
                            .when(mode == current, |row| {
                                row.bg(rgb(theme.accent)).text_color(rgb(theme.on_accent))
                            })
                            .when(
                                self.picker.focus == PickerFocus::Permissions
                                    && self.picker.permission_highlight == index,
                                |row| row.border_1().border_color(rgb(theme.ring)),
                            )
                            .when(can_change, |row| {
                                row.on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                                    this.set_composer_permission(mode.clone());
                                    if this.composer_menu != Some(ComposerMenu::Model) {
                                        this.focus_composer();
                                    }
                                    cx.notify();
                                }))
                            })
                            .when(!can_change, |row| row.cursor_default())
                        }),
                ),
            )
            .when(details, |pane| {
                pane.child(subdued(permission_description(&current), theme))
            })
    }

    fn render_model_picker(&self, max_height: Pixels, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = Theme::current();
        let tabs = self.composer_provider_tabs();
        let prefs = model_prefs::load();
        let rows = self.picker_rows(&tabs, &prefs);
        let effort_column = self.picker_effort_model(&rows)
            .filter(|(_, row)| !row.model.efforts.is_empty() || row.model.variants.iter().any(|variant| variant.fast))
            .map(|(index, row)| self.render_effort_column(index, row, theme, cx));
        let query = &self.picker.query;
        let searching = !query.trim().is_empty();
        let tab = self.picker.tab.clone().or_else(|| self.composer_provider());
        let location = self.composer_location();
        let catalog = self.composer_catalog();
        let entry = tab
            .as_ref()
            .and_then(|id| catalog.get(id.as_str(), &location));
        let remote_loading = self
            .composer_remote()
            .is_some_and(|remote| remote.models.revision == 0);
        let status = match entry.map(|entry| entry.state) {
            Some(ModelState::Loading) => Some("読み込み中…"),
            Some(ModelState::Unavailable) => Some("モデルを取得できない"),
            None if catalog.refreshing || remote_loading => Some("読み込み中…"),
            None => Some("モデルを取得できない"),
            _ => None,
        };
        let active = self.composer_provider();
        let active_model = self.current_model_id();
        let show_switch = self.new_thread.open || self.live_model_options_supported();
        let highlight = self.picker.highlight;
        let jump_labels: BTreeMap<_, _> = (1..=9)
            .filter_map(|index| {
                jump_row(&rows, index).map(|row| (row, keys::plus(&index.to_string())))
            })
            .collect();
        let empty_label = rows.is_empty().then_some(if searching {
            "モデルが見つかりません"
        } else if self.picker.favorites {
            "お気に入りはありません"
        } else {
            "表示できるモデルがありません"
        });
        let show_provider = searching || self.picker.favorites;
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
        .track_scroll(self.picker.scroll.clone())
        .flex_1()
        .w_full()
        .min_h_0();

        popup_surface("model-picker-popup", theme)
            .w(px(548.))
            .max_h(max_height)
            .child(
                div()
                    .flex()
                    .h(px(346.))
                    .min_h_0()
                    .min_w_0()
                    .when(!searching, |pane| {
                        pane.child(
                            div()
                                .id("picker-providers")
                                .flex()
                                .flex_col()
                                .w(px(116.))
                                .flex_shrink_0()
                                .border_r_1()
                                .border_color(rgb(theme.line))
                                .p_1()
                                .gap_1()
                                .overflow_y_scroll()
                                .child(
                                    div().px_2().py_1().child(
                                        crate::theme::single_line(self.composer_location_label())
                                            .text_color(rgb(theme.fg[2]))
                                            .text_size(crate::theme::TEXT_MICRO),
                                    ),
                                )
                                .child(
                                    menu_row("picker-favorites", theme)
                                        .text_size(crate::theme::TEXT_XS)
                                        .cursor_pointer()
                                        .child("★ お気に入り")
                                        .when(self.picker.favorites, |row| {
                                            row.bg(rgb(theme.bg[2])).text_color(rgb(theme.accent))
                                        })
                                        .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                                            this.browse_provider(None);
                                            this.picker.focus = PickerFocus::Search;
                                            cx.notify();
                                        })),
                                )
                                .child(div().h(px(1.)).flex_shrink_0().bg(rgb(theme.line)))
                                .children(tabs.into_iter().map(|entry| {
                                    let id = entry.id;
                                    let selected =
                                        !self.picker.favorites && tab.as_ref() == Some(&id);
                                    let label = crate::live::provider_label(id.as_str());
                                    menu_row(SharedString::from(format!("picker-{}", id.0)), theme)
                                        .justify_between()
                                        .text_size(crate::theme::TEXT_XS)
                                        .tooltip(crate::theme::tooltip(
                                            entry.disabled.unwrap_or(label).to_string(),
                                        ))
                                        .child(crate::theme::single_line(label.to_owned()))
                                        .when(selected, |row| {
                                            row.bg(rgb(theme.bg[2])).child(
                                                div()
                                                    .w(px(3.))
                                                    .h(px(16.))
                                                    .flex_shrink_0()
                                                    .rounded(px(2.))
                                                    .bg(rgb(theme.accent)),
                                            )
                                        })
                                        .when(
                                            selected && self.picker.focus == PickerFocus::Providers,
                                            |row| row.border_1().border_color(rgb(theme.ring)),
                                        )
                                        .when(entry.disabled.is_some(), |row| row.opacity(0.48))
                                        .when(entry.disabled.is_none(), |row| {
                                            row.cursor_pointer().on_click(cx.listener(
                                                move |this, _: &ClickEvent, _, cx| {
                                                    this.browse_provider(Some(id.clone()));
                                                    this.picker.focus = PickerFocus::Search;
                                                    cx.notify();
                                                },
                                            ))
                                        })
                                })),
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
                            .child(self.render_picker_field(
                                "model-picker-search",
                                "モデルを検索",
                                theme,
                                cx,
                            ))
                            .when_some(
                                empty_label.filter(|_| status.is_none() || show_provider),
                                |pane, label| pane.child(subdued(label, theme)),
                            )
                            .child(list)
                            .when_some(status, |pane, status| pane.child(subdued(status, theme))),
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
        active: Option<&ProviderId>,
        active_model: Option<&str>,
        highlight: Option<usize>,
        shortcut: Option<&String>,
        show_provider: bool,
        show_switch: bool,
        theme: Theme,
        cx: &mut Context<Self>,
    ) -> gpui::Stateful<gpui::Div> {
        let button = menu_row(("picker-row", index), theme)
            .when(highlight == Some(index), |row| row.bg(rgb(theme.bg[2])));
        match &row {
            PickerRow::Group(name, expanded, len) => button
                .cursor_pointer()
                .text_color(rgb(theme.fg[1]))
                .child(if *expanded { "▾" } else { "▸" })
                .child(crate::theme::single_line(name.clone()).flex_1())
                .child(subdued(len.to_string(), theme))
                .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                    root.activate_model_row(index, row.clone());
                    cx.notify();
                })),
            PickerRow::Model(item) => {
                let current = active == Some(&item.provider)
                    && active_model
                        .map_or(item.model.is_default, |id| model_matches(&item.model, id));
                let enabled = show_switch || current;
                let favorite = item.favorite;
                let provider = item.provider.clone();
                let model = item.model.id.clone();
                button
                    .tooltip(crate::theme::tooltip(if enabled {
                        item.model.display_name().to_owned()
                    } else {
                        "モデルを変えるには新規スレッドを開く".into()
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
                                    crate::theme::single_line(crate::live::provider_label(item.provider.as_str()).to_owned())
                                    .text_color(rgb(theme.fg[2]))
                                    .text_size(crate::theme::TEXT_MICRO),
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
                            .when(current, |row| {
                                row.child(div().text_color(rgb(theme.accent)).child("✓"))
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
                                        .child(if favorite { "★" } else { "☆" })
                                        .on_click(cx.listener(
                                            move |root, _: &ClickEvent, _, cx| {
                                                cx.stop_propagation();
                                                let home = hisyocode_core::sys::home_dir();
                                                root.last_error = model_prefs::toggle_favorite(
                                                    &home,
                                                    root.scoped_model(&provider, &model),
                                                )
                                                .err();
                                                cx.notify();
                                            },
                                        )),
                                )
                            })
                            .children(shortcut.map(|key| subdued(key.clone(), theme))),
                    )
                    .when(!enabled, |row| row.opacity(0.48))
                    .when(enabled, |button| {
                        button.cursor_pointer().on_click(cx.listener(
                            move |root, _: &ClickEvent, _, cx| {
                                root.activate_model_row(index, row.clone());
                                cx.notify();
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
        theme: Theme,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let chosen = self.chosen_effort();
        let variant = self.model_variant(row);
        let selected = variant.map_or_else(|| row.model.effort_or_default(chosen.as_deref()),
            |variant| variant.effort.as_deref());
        let fast = variant.or_else(|| row.model.variant_for(selected, false))
            .is_some_and(|variant| variant.fast);
        let alternate = row.model.variant_for(selected, !fast)
            .filter(|variant| variant.fast != fast);
        let show_fast = row.model.variants.iter().any(|variant| variant.fast);
        let levels = &row.model.efforts;
        let can_edit = self.new_thread.open || self.live_model_options_supported();
        div()
            .id("model-picker-effort")
            .w(px(146.))
            .flex_shrink_0()
            .min_h_0()
            .overflow_y_scroll()
            .flex()
            .flex_col()
            .gap_1()
            .p_2()
            .border_l_1()
            .border_color(rgb(theme.line))
            .bg(Theme::mix(theme.bg[2], theme.card, 42))
            .child(
                crate::theme::single_line(row.model.display_name().to_owned())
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
                menu_row(("effort-level", index), theme)
                    .child(effort_glyph(level, levels, theme))
                    .child(div().flex_1().child(level.clone()))
                    .when(default, |row| row.child(subdued("既定", theme)))
                    .when(current, |row| row.text_color(rgb(theme.accent)).child("✓"))
                    .when(
                        self.picker.focus == PickerFocus::Effort
                            && self.picker.effort_highlight == index,
                        |row| {
                            row.bg(rgb(theme.bg[2]))
                                .border_1()
                                .border_color(rgb(theme.ring))
                        },
                    )
                    .when(!can_edit, |row| row.opacity(0.48))
                    .when(can_edit, |button| {
                        let row = row.clone();
                        button.cursor_pointer().on_click(cx.listener(
                            move |root, _: &ClickEvent, _, cx| {
                                root.pick_model_effort(row_index, &row, index);
                                cx.notify();
                            },
                        ))
                    })
            }))
            .when(show_fast, |column| {
                let switch = crate::settings::toggle_switch("model-picker-fast", "Fast", fast, theme);
                column.child(div().flex().justify_between().items_center().gap_1()
                    .child(subdued("Fast", theme))
                    .child(if let Some(variant) = alternate.filter(|_| can_edit) {
                        let row = row.clone();
                        let id = variant.id.clone();
                        switch.on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                            root.pick_model_fast(row_index, &row, id.clone());
                            cx.notify();
                        }))
                    } else {
                        switch.tab_stop(false).opacity(0.48)
                    }))
            })
    }

    fn render_picker_field(
        &self,
        id: &'static str,
        placeholder: &str,
        theme: Theme,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let query = &self.picker.query;
        let focused = self.picker.focus == PickerFocus::Search;
        div()
            .id(id)
            .flex()
            .items_center()
            .flex_shrink_0()
            .h(px(32.))
            .px_2()
            .gap_2()
            .rounded(crate::theme::R_SM)
            .border_1()
            .border_color(rgb(if focused { theme.ring } else { theme.line }))
            .bg(rgb(theme.bg[1]))
            .child(
                div()
                    .text_color(rgb(theme.fg[2]))
                    .child(if id == "model-picker-search" {
                        "⌕"
                    } else {
                        "›"
                    }),
            )
            .child(
                input_field(&self.text_input, if id == "model-picker-search" {
                    InputField::Model
                } else {
                    InputField::Folder
                }, query, placeholder, cx)
                .when(!query.is_empty() && self.picker.selected_all && !self.is_composing(), |text| {
                    text.bg(rgb(theme.bg[2]))
                }),
            )
            .on_click(cx.listener(|root, _: &ClickEvent, _, cx| {
                root.picker.focus = PickerFocus::Search;
                cx.notify();
            }))
    }

    fn recent_folders(&self) -> Vec<String> {
        let location = self.folder_browser_location();
        let remote_id = self.folder_browser_remote();
        let remote = remote_id.and_then(|id| self.remotes.iter().find(|remote| remote.remote.id == id));
        let mut sessions: Vec<_> = if let Some(remote) = remote {
            remote
                .panel
                .threads
                .iter()
                .filter(|thread| thread.location == location)
                .filter_map(|thread| remote.session(&thread.thread_id))
                .collect()
        } else if remote_id.is_some() {
            Vec::new()
        } else {
            self.list
                .sessions
                .iter()
                .filter(|session| {
                    !threads::is_deleted(self.sidebar.store.threads.get(&ThreadKey::of(session)))
                        && self.live.session_location(session) == location
                })
                .collect()
        };
        sessions
            .sort_by_key(|session| std::cmp::Reverse(session.updated_at.or(session.started_at)));
        let mut recent = self.recent_folders.folders(&location, remote_id).to_vec();
        for folder in sessions.iter().filter_map(|session| session.cwd.as_ref()) {
            if recent.len() == 10 {
                break;
            }
            let folder = folder.display().to_string();
            if !recent.iter().any(|item| hisyocode_core::workspaces::same_folder(item, &folder, &location)) {
                recent.push(folder);
            }
        }
        recent
    }

    fn render_folder_picker(&self, window: &Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = Theme::current();
        let height = window.viewport_size().height;
        let (above, below) = self.folder_anchor.get().map_or((height * 0.48, px(0.)), |bounds| {
            ((bounds.top() - px(8.)).max(px(0.)), (height - bounds.bottom() - px(8.)).max(px(0.)))
        });
        let desired = px(360.).min(height * 0.60);
        let opens_below = below >= desired || below >= above;
        let max_height = (if opens_below { below } else { above }).min(desired);
        let pane = popup_surface("folder-picker-popup", theme)
            .debug_selector(|| "folder-picker-popup".into())
            .absolute().left_0().w_full()
            .when(opens_below, |pane| pane.top(gpui::relative(1.)).mt(px(4.)))
            .when(!opens_below, |pane| pane.bottom(gpui::relative(1.)).mb(px(4.)))
            .max_h(max_height)
            .overflow_y_scroll()
            .child(self.render_folder_browser("fresh-folder-browser", Some(max_height), theme, cx));
        deferred(pane).with_priority(2)
    }

    pub(in crate::root) fn render_folder_browser(
        &self, id: &'static str, max_height: Option<gpui::Pixels>, theme: Theme, cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let recent = self.recent_folders();
        let folder = &self.picker.folder;
        let location = self.folder_browser_location();
        let current = folder.directory();
        let rows: Vec<_> = folder.rows(&self.picker.query).into_iter().cloned().collect();
        let recent_height = if recent.is_empty() { 0. } else { 24. + 32. * recent.len().min(3) as f32 };
        let list_limit = max_height.map_or(px(192.), |height| {
            (height - px(160. + recent_height)).clamp(px(32.), px(192.))
        });
        let list_height = list_limit.min(px(32. * rows.len() as f32));
        let message = if self.folder_browser_remote().is_some() {
            Some("つないだ PC のフォルダはパスを入力")
        } else if folder.loading() {
            Some("読み込み中")
        } else {
            folder.error.as_deref()
        };
        div().id(id).debug_selector(move || id.into())
            .w_full().min_w_0().flex_shrink_0().flex().flex_col().p_2().gap_1()
            .child(self.render_picker_field(
                "folder-picker-path",
                "パスを入力して Enter",
                theme,
                cx,
            ))
            .when(!recent.is_empty(), |menu| menu
                .child(subdued("最近のフォルダ", theme))
                .child(div().id("recent-folders").flex().flex_col()
                    .max_h(px(96.)).overflow_y_scroll()
                    .children(recent.into_iter().enumerate().map(|(index, folder)| {
                        menu_row(("recent-folder", index), theme)
                            .cursor_pointer()
                            .child(crate::theme::single_line(folder.clone()))
                            .tooltip(crate::theme::tooltip(folder.clone()))
                            .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                                root.select_browser_folder(folder.clone());
                                cx.notify();
                            }))
                    }))))
            .when_some(current, |menu, current| {
                menu.child(
                    div().id("folder-breadcrumb")
                        .flex().flex_wrap().items_center().gap_1().flex_shrink_0()
                        .max_h(px(64.)).overflow_y_scroll()
                        .track_scroll(&folder.breadcrumb_scroll)
                        .children(folder_browser::folder_breadcrumb(current, &location)
                            .into_iter().enumerate().map(|(index, (name, path))| {
                                toolbar_button(("folder-crumb", index), &name, &path, theme)
                                    .max_w_full()
                                    .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                                        root.navigate_folder_browser(path.clone());
                                        cx.notify();
                                    }))
                            })),
                )
            })
            .when_some(message, |menu, message| menu.child(subdued(message.to_owned(), theme)))
            .when(!folder.loading() && !rows.is_empty(), |menu| {
                menu.child(uniform_list(
                    "folder-browser-rows",
                    rows.len(),
                    cx.processor(move |root, range: std::ops::Range<usize>, _, cx| {
                        range.filter_map(|index| rows.get(index).cloned().map(|row| {
                            menu_row(("folder-browser-row", index), theme)
                                .cursor_pointer()
                                .when(root.picker.folder.highlight == Some(index), |row| row.bg(rgb(theme.bg[2])))
                                .child(crate::theme::single_line(row.name.clone()).flex_1())
                                .when(row.git, |row| row.child(subdued("Git", theme)))
                                .on_click(cx.listener(move |root, event: &ClickEvent, _, cx| {
                                    root.click_folder_row(index, &row, event.click_count(), cx);
                                    cx.notify();
                                }))
                        })).collect()
                    }),
                ).track_scroll(folder.scroll.clone()).h(list_height).min_h(px(32.)))
            })
            .when_some(current.filter(|_| !folder.loading()), |menu, current| {
                let path = current.to_owned();
                menu.child(div().flex().justify_end().child(
                    toolbar_button("folder-browser-use", "このフォルダを使う", &path, theme)
                        .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                            root.select_browser_folder(path.clone());
                            cx.notify();
                        })),
                ))
            })
    }

    pub(in crate::root) fn render_location_picker(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = Theme::current();
        let mut locations: Vec<_> = self.live.locations.iter().cloned().enumerate()
            .map(|(index, location)| {
                (None, index, crate::live::location_label(&location), true, location)
            }).collect();
        if locations.is_empty() {
            locations.push((None, 0, "この PC".into(), true, Location::Native));
        }
        for remote in &self.remotes {
            if remote.panel.locations.is_empty() {
                locations.push((
                    Some(remote.remote.id.clone()),
                    0,
                    remote.remote.name.clone(),
                    false,
                    Location::Native,
                ));
            } else {
                locations.extend(remote.panel.locations.iter().enumerate().map(
                    |(index, location)| {
                        (
                            Some(remote.remote.id.clone()),
                            index,
                            remote.location_label(location),
                            remote.connected(),
                            location.clone(),
                        )
                    },
                ));
            }
        }
        popup_surface("location-picker-popup", theme)
            .w(px(280.))
            .max_h(px(256.))
            .overflow_y_scroll()
            .p_2()
            .children(locations.into_iter().enumerate().map(
                |(row, (remote, index, label, connected, location))| {
                    let selected = self.workspace_editor.as_ref().map_or_else(
                        || self.new_thread.remote == remote && self.new_thread.location == index,
                        |editor| editor.draft.remote == remote && editor.draft.location == location,
                    );
                    menu_row(("fresh-location", row), theme)
                        .child(crate::theme::single_line(label).flex_1())
                        .when(selected, |row| row.text_color(rgb(theme.accent)).child("✓"))
                        .when(!connected, |row| {
                            row.opacity(0.48).child(subdued("切断中", theme))
                        })
                        .when(connected, |row| {
                            row.cursor_pointer().on_click(cx.listener(
                                move |root, _: &ClickEvent, _, cx| {
                                    if let Some(editor) = &mut root.workspace_editor {
                                        let draft = &mut editor.draft;
                                        if draft.remote != remote || draft.location != location {
                                            draft.remote = remote.clone();
                                            draft.location = location.clone();
                                            draft.folder.clear();
                                            draft.additional_folders.clear();
                                        }
                                        root.focus_composer();
                                    } else {
                                        root.set_fresh_location(remote.clone(), index);
                                    }
                                    cx.notify();
                                },
                            ))
                        })
                },
            ))
    }

    pub(crate) fn render_fresh_chat(
        &self,
        width: f32,
        focused: bool,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let theme = Theme::current();
        let folder = self.new_thread.cwd.trim();
        let folder_display = if folder.is_empty() {
            "フォルダを選ぶ".into()
        } else {
            project_label_path(folder)
        };
        let location = self.composer_location_label();
        let terminal_open = self.project_terminal_open();
        let file_open = self.file_view.is_some();
        let folder_anchor = self.folder_anchor.clone();
        let folder_open = self.workspace_editor.is_none() && self.composer_menu == Some(ComposerMenu::Folder);
        let heading = || div().id("fresh-heading").debug_selector(|| "fresh-heading".into())
            .font_weight(gpui::FontWeight::SEMIBOLD).mb_4()
            .text_size(px(26.)).child(self.current_workspace()
                .map_or_else(|| "新しいスレッド".into(), |workspace| format!("新しいスレッド · {}", workspace.name)));
        div()
            .id("fresh-chat").debug_selector(|| "fresh-chat".into())
            .flex()
            .flex_col()
            .items_center()
            .relative()
            .when(!terminal_open && !file_open, |chat| chat.justify_center())
            .flex_1()
            .min_w_0()
            .min_h_0()
            .w_full()
            .child(div().flex().items_center().justify_end().gap_2()
                .when(file_open, |header| header.w_full().px_4().py_2().flex_shrink_0())
                .when(!file_open, |header| header.absolute().top(px(14.)).right(crate::theme::SP_4))
                .child(self.render_terminal_toggle(cx))
                .child(self.render_files_toggle(cx))
                .child(self.render_diff_toggle(cx)))
            .when(file_open, |chat| chat.child(self.render_file_view(cx)))
            .when(!file_open && terminal_open, |chat| chat.child(
                div().flex().flex_col().min_h_0().justify_center().items_center().flex_1().child(heading()),
            ))
            .when(terminal_open, |chat| chat.child(self.render_project_terminal(window, cx)))
            .when_some(self.repo_message.as_ref(), |hero, message| {
                hero.child(
                    div()
                        .mb_2()
                        .text_color(rgb(theme.fg[1]))
                        .child(message.clone()),
                )
            })
            .child(
                div()
                    .flex()
                    .flex_col()
                    .w_full()
                    .min_w_0()
                    .px(crate::theme::SP_4)
                    .when(terminal_open || file_open, |composer| composer.flex_shrink_0().pb_2())
                    .max_w(crate::theme::CHAT_W)
                    .when(!file_open && !terminal_open, |group| group.flex_shrink_0()
                        .child(heading().text_center())
                        .when(self.composer_remote().is_none(), |group| group.child(div().flex().justify_center().gap_2().pb_2()
                            .child(super::command_button(cx, "repo.clone", "リポジトリを複製", theme))
                            .child(super::command_button(cx, "repo.init", "リポジトリを新規作成", theme)))))
                    .child(self.composer.element(
                        &self.text_input,
                        self.render_composer_bar(width, window, cx),
                        focused && self.composer_menu.is_none(),
                        self.composer_supports_images(),
                        cx,
                    ))
                    .child(self.render_branch_bar(cx))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_1()
                            .w_full()
                            .min_w_0()
                            .child(
                                div()
                                    .relative()
                                    .min_w_0()
                                    .flex_shrink()
                                    .on_children_prepainted(move |bounds, window, _| {
                                        let bounds = bounds.first().copied();
                                        if folder_anchor.replace(bounds) != bounds && folder_open {
                                            window.refresh();
                                        }
                                    })
                                    .child(
                                        toolbar_button(
                                            "fresh-folder",
                                            &format!("▱  {folder_display}  ▾"),
                                            if folder.is_empty() {
                                                "フォルダを選ぶ"
                                            } else {
                                                folder
                                            },
                                            theme,
                                        )
                                        .debug_selector(|| "fresh-folder".into())
                                        .min_w_0().w(px(320.)).max_w_full()
                                        .on_click(
                                            cx.listener(|root, _: &ClickEvent, _, cx| {
                                                root.open_folder_picker();
                                                cx.notify();
                                            }),
                                        ),
                                    )
                                    .when(folder_open, |trigger| {
                                        trigger.child(self.render_folder_picker(window, cx))
                                    }),
                            )
                            .child(
                                div()
                                    .relative()
                                    .min_w_0()
                                    .flex_shrink()
                                    .child(
                                        toolbar_button(
                                            "fresh-place",
                                            &format!("{location}  ▾"),
                                            "場所を選ぶ",
                                            theme,
                                        )
                                        .min_w_0()
                                        .max_w(px(144.))
                                        .on_click(
                                            cx.listener(|root, _: &ClickEvent, _, cx| {
                                                root.toggle_composer_menu(ComposerMenu::Location);
                                                cx.notify();
                                            }),
                                        ),
                                    )
                                    .when(
                                        self.workspace_editor.is_none() && self.composer_menu == Some(ComposerMenu::Location),
                                        |trigger| {
                                            trigger.child(popup(self.render_location_picker(cx)))
                                        },
                                    ),
                            )
                            .child(div().flex_1())
                            .child(self.render_permission_trigger(
                                crate::composer::permission_label(&self.current_permission()),
                                ComposerMenu::Approval,
                                cx,
                            )),
                    ),
            )
    }
}
