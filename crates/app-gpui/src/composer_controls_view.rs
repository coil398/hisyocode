//! 入力欄のフッター、選択用ポップオーバー、新規画面。

use gpui::{anchored, deferred, uniform_list, Corner, ListSizingBehavior, Pixels};
use hisyocode_core::model_catalog::ModelState;
use hisyocode_core::workspaces::Workspace;

use super::*;

use crate::composer::{permission_description, permission_label};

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

fn popup_above(corner: Corner, child: impl IntoElement) -> impl IntoElement {
    let anchor = match corner {
        Corner::BottomRight | Corner::TopRight => div().absolute().top_0().right_0(),
        Corner::BottomLeft | Corner::TopLeft => div().absolute().top_0().left_0(),
    };
    anchor.child(
        deferred(
            anchored()
                .anchor(corner)
                .offset(gpui::point(px(0.), px(-6.)))
                .snap_to_window_with_margin(px(8.))
                .child(child),
        )
        .with_priority(2),
    )
}

fn popup_surface(id: &'static str, theme: Theme) -> gpui::Stateful<gpui::Div> {
    crate::ui::popover_surface(theme)
        .id(id)
        .flex()
        .flex_col()
        .min_w_0()
        .overflow_hidden()
        .rounded(crate::theme::R_LG)
}

fn menu_row(id: impl Into<gpui::ElementId>, theme: Theme) -> gpui::Stateful<gpui::Div> {
    div()
        .id(id)
        .h(crate::theme::CONTROL_H)
        .flex_shrink_0()
        .min_w_0()
        .w_full()
        .px_2()
        .gap_2()
        .flex()
        .items_center()
        .rounded(crate::theme::R_SM)
        .border_1()
        .border_color(gpui::rgba(0x0000_0000))
        .hover(|style| style.bg(rgb(theme.bg[2])))
}

fn subdued(text: impl Into<SharedString>, theme: Theme) -> impl IntoElement {
    div()
        .text_color(rgb(theme.fg[2]))
        .text_size(crate::theme::TEXT_MICRO)
        .child(text.into())
}

fn workspace_folder_details(path: &str, main: bool, location: Option<&str>, theme: Theme) -> impl IntoElement {
    div()
        .flex()
        .items_start()
        .gap_2()
        .flex_1()
        .min_w_0()
        .child(icon(Icon::Folder, px(14.), theme.fg[1]).mt(crate::theme::SP_HALF))
        .child(
            div().flex().flex_col().flex_1().min_w_0()
                .child(
                    div().flex().items_center().gap_2().min_w_0()
                        .child(crate::theme::single_line(workspaces::folder_name(path))
                            .text_size(crate::theme::TEXT_SM).text_color(rgb(theme.fg[0])))
                        .when(main, |row| row.child(div().flex_shrink_0().child(subdued("メイン", theme))))
                        .when_some(location, |row, location| {
                            row.child(crate::theme::single_line(location.to_owned())
                                .text_size(crate::theme::TEXT_MICRO).text_color(rgb(theme.fg[2])))
                        }),
                )
                .child(crate::theme::single_line(path.to_owned())
                    .text_size(crate::theme::TEXT_MICRO).text_color(rgb(theme.fg[2]))),
        )
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PermissionDisplay {
    Hidden,
    Label,
    Icon,
    Overflow,
}

fn permission_icon(mode: &PermissionMode) -> Icon {
    match mode {
        PermissionMode::Supervised => Icon::Shield,
        PermissionMode::AutoEdits | PermissionMode::Auto => Icon::ShieldCheck,
        PermissionMode::FullAccess => Icon::ShieldAlert,
    }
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
            crate::theme::TEXT_XS.to_pixels(window.rem_size()),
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
        let has_prompt = !self.composer.draft.trim().is_empty() || !self.composer.attachments.is_empty();
        let pending = self.queue_key().is_some_and(|key| self.thread_send_pending(&key));
        let ready = has_prompt && !pending
            && (!self.new_composer()
                || (!self.fresh_starting
                    && !self.new_thread.cwd.trim().is_empty()
                    && self.composer_provider().is_some()));
        let restore_stash = !has_prompt && self.composer.has_prompt_stash();
        let provider = self.composer_provider();
        let attach_hint = if provider.is_some() && !self.composer_supports_images() {
            hisyocode_core::agent::IMAGE_UNSUPPORTED
        } else {
            "添付"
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
        let control_scale = window.rem_size() / crate::theme::text_rem_size(Default::default());
        let label = permission_label(provider.as_ref().map(ProviderId::as_str), &permission);
        let label_width = text_width(label, window) / control_scale + 38.;
        let permission_display = footer_permission_display(
            (width - model_width) / control_scale - base_width,
            label_width,
            self.new_composer() || !self.can_change_permission(),
        );
        div()
            .id("composer-bar")
            .flex()
            .items_center()
            .gap_1()
            .w_full()
            .min_w_0()
            .child(
                icon_button("composer-attach", Icon::Plus, attach_hint, ButtonVariant::Ghost, false, true, theme).on_click(
                    cx.listener(|this, _: &ClickEvent, window, cx| {
                        this.focus_composer();
                        this.ensure_focus(cx).focus(window);
                        let paths = cx.prompt_for_paths(gpui::PathPromptOptions {
                            files: true,
                            directories: false,
                            multiple: true,
                            prompt: Some("ファイルを添付".into()),
                        });
                        let target = this.attachment_target();
                        let id = this.attachment_jobs.begin(target);
                        let images_supported = this.composer_supports_images();
                        cx.spawn(async move |this, cx| {
                            let result = match paths.await {
                                Ok(Ok(Some(paths))) => cx.background_executor().spawn(async move {
                                    Self::check_attachment_paths(paths, images_supported, false)
                                }).await,
                                Ok(Err(error)) => AttachmentResult { error: Some(error.to_string()), ..Default::default() },
                                _ => AttachmentResult::default(),
                            };
                            let _ = this.update(cx, |root, cx| {
                                root.apply_attachment_job(id, result);
                                cx.notify();
                            });
                        }).detach();
                        cx.notify();
                    }),
                ),
            )
            .child(div().relative().flex_shrink_0()
                .child(icon_button("composer-actions", Icon::Ellipsis, "入力欄の操作",
                    ButtonVariant::Ghost, self.composer_menu == Some(ComposerMenu::Actions), true, theme)
                    .debug_selector(|| "composer-actions".into())
                    .on_click(cx.listener(|root, _: &ClickEvent, window, cx| {
                        root.toggle_composer_menu(ComposerMenu::Actions);
                        root.ensure_focus(cx).focus(window);
                        cx.notify();
                    })))
                .when(self.composer_menu == Some(ComposerMenu::Actions), |trigger| {
                    use super::command_button;
                    trigger.child(popup_above(
                        Corner::BottomLeft,
                        popup_surface("composer-actions-menu", theme)
                            .debug_selector(|| "composer-actions-menu".into())
                            .w(px(260.))
                            .p_1()
                            .gap_1()
                        .when(ready, |menu| menu.child(command_button(cx, "composer.sendAndNew", "送って新規スレッド", theme)))
                        .when(ready || self.list.selected_session().is_some(), |menu| menu.child(command_button(
                            cx, "composer.commitMessage", "コミットメッセージ候補", theme)))
                        .child(command_button(cx, "thread.addToChat", "入力欄に参照を追加", theme))
                        .when(self.steer_allowed(), |menu| menu.child(command_button(cx, "composer.toggleSteer",
                            if self.fill.prefs.prefer_steer { "キューに戻す" } else { "割り込み送信にする" }, theme)))
                        .when(hisyocode_core::voice_input::command().is_some(), |menu| menu.child(
                            command_button(cx, "voice.start", "音声入力を開始", theme))),
                    ))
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
                        toolbar_button_shell(
                            "composer-model",
                            &model_trigger,
                            &format!(
                                "{} · {model_label}",
                                provider_label.unwrap_or("モデルを選ぶ")
                            ),
                            theme,
                        )
                        .debug_selector(|| "composer-model".into())
                        .min_w_0()
                        .max_w(px(if compact { 174. } else { 252. }))
                        .gap_1()
                        .children(provider.as_ref()
                            .and_then(|id| crate::ui::provider_logo(id.as_str(), px(14.)))
                            .map(|logo| logo.debug_selector(|| "composer-provider-logo".into())))
                        .child(toolbar_button_label(model_trigger))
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
                        // チップの左端はモデル名の長さで動くので、位置の変わらない右端に合わせて開く。
                        trigger.child(popup_above(
                            Corner::BottomRight,
                            self.render_model_picker(
                                max_height,
                                window.viewport_size().width - px(16.),
                                cx,
                            ),
                        ))
                    }),
            )
            .when(
                matches!(
                    permission_display,
                    PermissionDisplay::Label | PermissionDisplay::Icon
                ),
                |bar| {
                    bar.child(self.render_permission_trigger(
                        permission_display == PermissionDisplay::Label,
                        ComposerMenu::Approval,
                        cx,
                    ))
                },
            )
            .when(permission_display == PermissionDisplay::Overflow, |bar| {
                bar.child(self.render_permission_trigger(false, ComposerMenu::Overflow, cx))
            })
            .when(self.composer_remote().is_none(), |bar| {
                let mode = self.composer.send_mode_label();
                let queue = self.composer.send_mode == "queue";
                bar.child(
                    icon_button(
                        "send-mode",
                        if queue { Icon::ListOrdered } else { Icon::Send },
                        format!("送信方法 · {mode}"),
                        ButtonVariant::Ghost,
                        !queue,
                        true,
                        theme,
                    )
                    .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                        let _ = this.dispatch("composer.cycleSendMode");
                        this.ensure_focus(cx).focus(window);
                        cx.notify();
                    })),
                )
            })
            .child(
                icon_button(
                    "stash-btn",
                    if restore_stash { Icon::ArrowUp } else { Icon::ArrowDown },
                    if restore_stash {
                        "退避した入力を戻す"
                    } else {
                        "入力を退避"
                    },
                    ButtonVariant::Ghost, restore_stash, true, theme,
                )
                .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                    let _ = this.dispatch("composer.stash");
                    this.ensure_focus(cx).focus(window);
                    cx.notify();
                })),
            )
            .child(self.render_composer_send(ready, pending, theme, cx))
    }

    fn render_composer_send(
        &self,
        ready: bool,
        pending: bool,
        theme: Theme,
        cx: &mut Context<Self>,
    ) -> gpui::Stateful<gpui::Div> {
        let interrupt = !ready && !pending && !self.new_composer() && self.progress_turn().is_some();
        let (glyph, tooltip, command) = if pending {
            (Icon::LoaderCircle, "送信中".to_owned(), "composer.send")
        } else if interrupt {
            (Icon::Square, "中断".to_owned(), "thread.interrupt")
        } else {
            (Icon::ArrowUp, format!("送信 · {}", keys::plus("Enter")), "composer.send")
        };
        icon_button("composer-send", glyph, tooltip, ButtonVariant::Primary, false, ready || interrupt, theme)
            .debug_selector(|| "composer-send".into())
            .when(pending, |button| button.debug_selector(|| "composer-send-pending".into()))
            .when(ready || interrupt, |button| {
                button.on_click(cx.listener(move |root, _: &ClickEvent, window, cx| {
                    root.focus_composer();
                    let _ = root.dispatch(command);
                    root.ensure_focus(cx).focus(window);
                    cx.notify();
                }))
            })
    }

    fn render_permission_trigger(
        &self,
        show_label: bool,
        menu: ComposerMenu,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let theme = Theme::current();
        let permission = self.current_permission();
        let provider = self.composer_provider();
        let provider = provider.as_ref().map(ProviderId::as_str);
        let label = permission_label(provider, &permission);
        let glyph = if menu == ComposerMenu::Overflow { Icon::Ellipsis } else { permission_icon(&permission) };
        div()
            .relative()
            .flex_shrink_0()
            .child(
                icon_button(
                    "composer-approval",
                    glyph,
                    format!("承認方法 · {label}\n{}", permission_description(provider, &permission)),
                    ButtonVariant::Ghost, self.composer_menu == Some(menu), true, theme,
                )
                .debug_selector(|| "composer-approval".into())
                .when(show_label, |button| button.w_auto().px_2().child(label))
                .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
                    this.toggle_composer_menu(menu);
                    this.ensure_focus(cx).focus(window);
                    cx.notify();
                })),
            )
            .when(self.composer_menu == Some(menu), |trigger| {
                trigger.child(popup_above(
                    Corner::BottomRight,
                    popup_surface("composer-permissions-popup", theme)
                        .debug_selector(|| "composer-permissions-popup".into())
                        .w(px(300.))
                        .child(self.render_permission_section(true, cx)),
                ))
            })
    }

    fn render_permission_section(&self, details: bool, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = Theme::current();
        let current = self.current_permission();
        let provider = self.composer_provider();
        let provider = provider.as_ref().map(ProviderId::as_str);
        let can_change = self.can_change_permission();
        let modes = self.composer_permissions();
        let focused_mode = (self.picker.focus == PickerFocus::Permissions)
            .then(|| modes.get(self.picker.permission_highlight))
            .flatten()
            .unwrap_or(&current);
        let active_description = permission_description(provider, focused_mode);
        if details {
            return div()
                .flex()
                .flex_col()
                .gap_1()
                .p_2()
                .child(div().px_2().pb_1().child(subdued("承認方法", theme)))
                .children(modes.into_iter().enumerate().map(|(index, mode)| {
                    let selected = mode == current;
                    let focused = self.picker.focus == PickerFocus::Permissions
                        && self.picker.permission_highlight == index;
                    let label = permission_label(provider, &mode);
                    let description = permission_description(provider, &mode);
                    let glyph = permission_icon(&mode);
                    div()
                        .id(("permission", index))
                        .debug_selector(move || format!("permission-option-{index}"))
                        .w_full()
                        .min_w_0()
                        .px_2()
                        .py(px(6.))
                        .rounded(crate::theme::R_SM)
                        .border_1()
                        .border_color(if focused {
                            rgb(theme.ring)
                        } else {
                            gpui::rgba(0x0000_0000)
                        })
                        .flex()
                        .items_start()
                        .gap_2()
                        .when(selected, |row| row.bg(rgb(theme.bg[2])))
                        .when(can_change, |row| {
                            row.cursor_pointer()
                                .hover(|style| style.bg(rgb(theme.bg[2])))
                                .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                                    this.set_composer_permission(mode.clone());
                                    this.focus_composer();
                                    cx.notify();
                                }))
                        })
                        .when(!can_change, |row| row.cursor_default())
                        .child(
                            div()
                                .pt(px(2.))
                                .flex_shrink_0()
                                .child(crate::ui::icon(
                                    glyph,
                                    px(14.),
                                    if selected { theme.accent } else { theme.fg[1] },
                                )),
                        )
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .flex_1()
                                .min_w_0()
                                .gap(px(2.))
                                .child(
                                    div()
                                        .text_size(crate::theme::TEXT_XS)
                                        .text_color(rgb(theme.fg[0]))
                                        .when(selected, |row| {
                                            row.font_weight(gpui::FontWeight::SEMIBOLD)
                                        })
                                        .child(label),
                                )
                                .child(
                                    div()
                                        .text_size(crate::theme::TEXT_MICRO)
                                        .text_color(rgb(theme.fg[2]))
                                        .child(description),
                                ),
                        )
                        .child(
                            div()
                                .w(px(14.))
                                .pt(px(1.))
                                .flex_shrink_0()
                                .flex()
                                .justify_end()
                                .text_size(crate::theme::TEXT_XS)
                                .text_color(rgb(theme.accent))
                                .children(selected.then_some("✓")),
                        )
                }))
                .into_any_element();
        }
        div()
            .flex()
            .flex_col()
            .gap_1()
            .p_2()
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .min_w_0()
                    .child(subdued("承認方法", theme))
                    .child(
                        crate::theme::single_line(active_description)
                            .text_size(crate::theme::TEXT_MICRO)
                            .text_color(rgb(theme.fg[2])),
                    ),
            )
            .child(
                div().flex().flex_wrap().w_full().min_w_0().gap_1().children(
                    modes.into_iter().enumerate().map(|(index, mode)| {
                        let selected = mode == current;
                        let focused = self.picker.focus == PickerFocus::Permissions
                            && self.picker.permission_highlight == index;
                        let label = permission_label(provider, &mode);
                        div()
                            .id(("permission", index))
                            .debug_selector(move || format!("permission-option-{index}"))
                            .h(px(28.))
                            .flex_grow()
                            .min_w_0()
                            .px_2()
                            .rounded(crate::theme::R_SM)
                            .border_1()
                            .border_color(if focused {
                                rgb(theme.ring)
                            } else if selected {
                                rgb(theme.line_strong)
                            } else {
                                gpui::rgba(0x0000_0000)
                            })
                            .flex()
                            .items_center()
                            .justify_center()
                            .gap_1()
                            .when(selected, |row| {
                                row.bg(rgb(theme.bg[2]))
                                    .text_color(rgb(theme.fg[0]))
                                    .child(crate::theme::dot(theme.accent))
                            })
                            .when(!selected, |row| {
                                row.bg(gpui::rgba(0x0000_0000))
                                    .text_color(rgb(theme.fg[1]))
                            })
                            .child(crate::theme::single_line(label.to_owned())
                                .text_size(crate::theme::TEXT_XS)
                                .when(selected, |label| label.font_weight(gpui::FontWeight::SEMIBOLD)))
                            .tooltip(crate::theme::tooltip(permission_description(provider, &mode)))
                            .when(can_change, |row| {
                                row.cursor_pointer()
                                    .hover(|style| {
                                        style.bg(rgb(theme.bg[2])).text_color(rgb(theme.fg[0]))
                                    })
                                    .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                                        this.set_composer_permission(mode.clone());
                                        cx.notify();
                                    }))
                            })
                            .when(!can_change, |row| row.cursor_default())
                    }),
                ),
            )
            .into_any_element()
    }

    fn render_model_picker(&self, max_height: Pixels, max_width: Pixels, cx: &mut Context<Self>) -> gpui::AnyElement {
        if self.picker.location_open {
            return self.render_location_picker(cx).into_any_element();
        }
        let theme = Theme::current();
        let tabs = self.composer_provider_tabs();
        let rows = self.current_model_rows();
        let effort_column = self.picker_effort_model(&rows)
            .filter(|(_, row)| !row.model.efforts.is_empty())
            .map(|(index, row)| self.render_effort_column(index, row, rows.clone(), theme, cx));
        let query = &self.picker.query;
        let searching = !query.trim().is_empty();
        let tab = self.picker.tab.clone().or_else(|| self.composer_provider());
        let location = self.composer_location();
        let catalog = self.composer_catalog();
        let entry = tab
            .as_ref()
            .and_then(|id| catalog.get(id.as_str(), &location));
        let status = match entry.map(|entry| entry.state) {
            Some(ModelState::Loading) => Some("読み込み中…".to_owned()),
            Some(ModelState::Unavailable) => Some(entry.and_then(|entry| entry.failure_label())
                .unwrap_or_else(|| "モデル一覧の取得に失敗".into())),
            None if catalog.refreshing => Some("読み込み中…".into()),
            _ => None,
        };
        let active = self.composer_provider();
        let active_model = self.current_model_id();
        let show_switch = self.new_composer() || self.live_model_options_supported();
        let highlight = self.picker.highlight;
        let jump_labels: BTreeMap<_, _> = (1..=9)
            .filter_map(|index| {
                jump_row(&rows, index).map(|row| (row, keys::plus(&index.to_string())))
            })
            .collect();
        let show_provider = searching || self.picker.favorites;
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
        .track_scroll(self.picker.scroll.clone())
        .flex_1()
        .w_full()
        .min_h_0();

        let popup_w = px(548.).min(max_width);
        let rail_w = if f32::from(popup_w) < 420. { px(124.) } else { px(156.) };
        popup_surface("model-picker-popup", theme)
            .debug_selector(|| "model-picker-popup".into())
            .w(popup_w)
            .max_w(max_width)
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
                                .w(rail_w)
                                .min_w(rail_w)
                                .flex_shrink_0()
                                .border_r_1()
                                .border_color(rgb(theme.line))
                                .p_1()
                                .gap_1()
                                .child({
                                    let label = format!("{} ▾", self.composer_location_label());
                                    let hint = if self.new_composer() { "場所を選ぶ" } else { "新規スレッドの場所を選ぶ" };
                                    toolbar_button("model-picker-place", &label, hint, theme)
                                        .debug_selector(|| "model-picker-place".into())
                                        .w_full().min_w_0().flex_shrink_0()
                                        .on_click(cx.listener(|root, _: &ClickEvent, _, cx| {
                                            root.picker.location_open = true;
                                            cx.notify();
                                        }))
                                })
                                .child(div().id("picker-provider-scroll").flex().flex_col()
                                .flex_1().min_h_0().gap_1().overflow_y_scroll()
                                .when(self.new_composer() && self.new_thread.remote.is_none()
                                    && location == Location::Native && tab.as_ref().is_some_and(|id| hisyocode_core::account_profiles::supported(id.as_str())), |pane| {
                                    let Some(provider) = tab.as_ref() else { return pane; };
                                    let Some(names) = self.picker.account_profiles.get(provider.as_str()) else { return pane; };
                                    if names.is_empty() && self.new_thread.account_profile.is_none() { return pane; }
                                    let selected = self.new_thread.account_profile.as_deref().filter(|_| self.new_thread.provider.as_ref() == Some(provider));
                                    pane.children(std::iter::once(None).chain(names.iter().cloned().map(Some)).enumerate().map(|(index, name)| {
                                        let label = format!("{} {}", if name.as_deref() == selected { "✓" } else { "" }, name.as_deref().unwrap_or("既定のアカウント"));
                                        let provider = provider.clone();
                                        let selector = format!("{}-profile-{index}", provider.as_str());
                                        menu_row(("account-profile", index), theme)
                                            .debug_selector(move || selector)
                                            .child(label)
                                            .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                                                if root.composer_provider().as_ref() != Some(&provider) {
                                                    root.new_thread.provider = Some(provider.clone());
                                                    root.composer.set_model(None);
                                                    root.composer.effort = None;
                                                }
                                                root.new_thread.provider = Some(provider.clone());
                                                root.new_thread.account_profile = name.clone();
                                                root.remember_fresh_choice();
                                                cx.notify();
                                            }))
                                    }))
                                })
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
                                    let selected = entry.disabled.is_none()
                                        && !self.picker.favorites && tab.as_ref() == Some(&id);
                                    let label = crate::live::provider_label(id.as_str());
                                    menu_row(SharedString::from(format!("picker-{}", id.0)), theme)
                                        .debug_selector({
                                            let name = format!("picker-provider-{}", id.0);
                                            move || name.clone()
                                        })
                                        .h(px(42.))
                                        .justify_between()
                                        .text_size(crate::theme::TEXT_XS)
                                        .tooltip(crate::theme::tooltip(
                                            entry.disabled.as_deref().unwrap_or(label).to_string(),
                                        ))
                                        .children(crate::ui::provider_logo(id.as_str(), px(14.)))
                                        .child(div().flex().flex_col().flex_1().min_w_0()
                                            .child(crate::theme::single_line(label.to_owned()))
                                            .when_some(entry.disabled.clone().filter(|_| entry.missing), |col, note| {
                                                col.child(div().text_color(rgb(theme.fg[2]))
                                                    .text_size(crate::theme::TEXT_MICRO)
                                                    .child(crate::theme::single_line(note)))
                                            }))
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
                                            |row| row.border_color(rgb(theme.ring)),
                                        )
                                        .when(entry.disabled.is_some(), |row| row.text_color(rgb(theme.fg[1])))
                                        .when(entry.disabled.is_none(), |row| {
                                            row.cursor_pointer().on_click(cx.listener(
                                                move |this, _: &ClickEvent, _, cx| {
                                                    this.browse_provider(Some(id.clone()));
                                                    this.picker.focus = PickerFocus::Search;
                                                    cx.notify();
                                                },
                                            ))
                                        })
                                }))),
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
            .into_any_element()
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
        let button = menu_row(("picker-row", index), theme)
            .when(show_provider, |row| row.h(crate::theme::text_units(42.)))
            .when(highlight == Some(index), |row| row.bg(rgb(theme.bg[2])));
        match &row {
            PickerRow::Group(name, expanded, len) => button
                .cursor_pointer()
                .text_color(rgb(theme.fg[1]))
                .child(if *expanded { "▾" } else { "▸" })
                .child(crate::theme::single_line(name.clone()).flex_1())
                .child(subdued(len.to_string(), theme))
                .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                    if root.model_rows_current(&current_rows) {
                        root.activate_model_row(index, row.clone());
                        cx.notify();
                    }
                })),
            PickerRow::Model(item) => {
                let current = active == Some(&item.provider)
                    && active_model
                        .map_or(item.model.is_default, |id| model_matches(&item.model, id));
                let enabled = show_switch || current;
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
                                                if !root.model_rows_current(&favorite_rows) {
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
                            .children(shortcut.map(|key| subdued(key.clone(), theme))),
                    )
                    .when(!enabled, |row| row.opacity(0.48))
                    .when(enabled, |button| {
                        button.cursor_pointer().on_click(cx.listener(
                            move |root, _: &ClickEvent, _, cx| {
                                if root.model_rows_current(&current_rows) {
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
        let levels = &row.model.efforts;
        let can_edit = self.new_composer() || self.live_model_options_supported();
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
                    .child(div().flex_1().child(row.model.effort_label(level).to_owned()))
                    .when(default, |row| row.child(subdued("既定", theme)))
                    .when(current, |row| row.text_color(rgb(theme.accent)).child("✓"))
                    .when(
                        self.picker.focus == PickerFocus::Effort
                            && self.picker.effort_highlight == index,
                        |row| {
                            row.bg(rgb(theme.bg[2]))
                                .border_color(rgb(theme.ring))
                        },
                    )
                    .when(!can_edit, |row| row.opacity(0.48))
                    .when(can_edit, |button| {
                        let row = row.clone();
                        let current_rows = current_rows.clone();
                        button.cursor_pointer().on_click(cx.listener(
                            move |root, _: &ClickEvent, _, cx| {
                                if root.model_rows_current(&current_rows) {
                                    root.pick_model_effort(row_index, &row, index);
                                    cx.notify();
                                }
                            },
                        ))
                    })
            }))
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
        crate::ui::input_shell(id, focused, true, theme)
            .flex()
            .items_center()
            .flex_shrink_0()
            .h(crate::theme::CONTROL_H)
            .px_2()
            .gap_2()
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
                }, query, placeholder, cx),
            )
            .when(!query.is_empty(), |field| field.child(
                crate::ui::icon_close_button("picker-search-clear", theme)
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
        let workspace = (self.composer_menu == Some(ComposerMenu::WorkspaceFolders))
            .then(|| self.current_workspace()).flatten();
        let height = window.viewport_size().height;
        let (above, below) = self.folder_anchor.get().map_or((height * 0.48, px(0.)), |bounds| {
            ((bounds.top() - px(8.)).max(px(0.)), (height - bounds.bottom() - px(8.)).max(px(0.)))
        });
        let desired = workspace.map_or(px(640.), |workspace| {
            px(104. + workspace.additional_folders.len() as f32 * 44.)
        }).min(height * 0.75);
        let opens_below = below >= desired || below >= above;
        let max_height = (if opens_below { below } else { above }).min(desired);
        let pane = popup_surface("folder-picker-popup", theme)
            .debug_selector(|| "folder-picker-popup".into())
            .absolute().left_0()
            .w(if workspace.is_some() { px(360.) } else { FOLDER_PICKER_W }).min_w_full()
            .when(opens_below, |pane| pane.top(gpui::relative(1.)).mt(px(4.)))
            .when(!opens_below, |pane| pane.bottom(gpui::relative(1.)).mb(px(4.)))
            .max_h(max_height)
            .when_some(workspace, |pane, workspace| {
                pane.child(self.render_workspace_folder_picker(workspace, theme, cx))
            })
            .when(workspace.is_none(), |pane| {
                pane.overflow_y_scroll()
                    .child(self.render_folder_browser("fresh-folder-browser", Some(max_height), theme, cx))
            });
        deferred(pane).with_priority(2)
    }

    fn render_workspace_folder_picker(
        &self, workspace: &Workspace, theme: Theme, cx: &mut Context<Self>,
    ) -> impl IntoElement {
        div().id("workspace-folder-picker")
            .flex().flex_col().p_2().gap_1().min_h_0().overflow_y_scroll()
            .track_scroll(&self.picker.workspace_folder_scroll)
            .children(workspace.folders().enumerate().map(|(index, path)| {
                let selected = same_folder(path, &self.new_thread.cwd, &workspace.location);
                let choice = path.to_owned();
                menu_row(("workspace-folder-option", index), theme)
                    .debug_selector(move || format!("workspace-folder-option-{index}"))
                    .h_auto().py_1().cursor_pointer()
                    .when(selected, |row| row.bg(rgb(theme.bg[2])))
                    .when(self.picker.highlight == Some(index), |row| row.border_color(rgb(theme.ring)))
                    .child(workspace_folder_details(path, index == 0, None, theme))
                    .when(selected, |row| row.child(div().flex_shrink_0()
                        .text_size(crate::theme::TEXT_XS).text_color(rgb(theme.accent)).child("✓")))
                    .tooltip(crate::theme::tooltip(choice.clone()))
                    .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                        root.select_browser_folder(choice.clone());
                        cx.notify();
                    }))
            }))
            .child(
                menu_row("workspace-folder-other", theme)
                    .debug_selector(|| "workspace-folder-other".into())
                    .cursor_pointer()
                    .when(self.picker.highlight == Some(workspace.additional_folders.len() + 1), |row| {
                        row.border_color(rgb(theme.ring))
                    })
                    .child(crate::theme::single_line("ほかのフォルダを選ぶ…").text_size(crate::theme::TEXT_SM))
                    .on_click(cx.listener(|root, _: &ClickEvent, _, cx| {
                        root.open_generic_folder_picker();
                        cx.notify();
                    })),
            )
    }

    pub(in crate::root) fn render_folder_browser(
        &self, id: &'static str, max_height: Option<gpui::Pixels>, theme: Theme, cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let recent = self.recent_folders();
        let folder = &self.picker.folder;
        let location = self.folder_browser_location();
        let current = folder.directory();
        let rows: Vec<_> = folder.rows(&self.picker.query).into_iter().cloned().collect();
        let has_rows = !folder.loading() && !rows.is_empty();
        let list_height = max_height.map(|height| {
            let recent_height = if recent.is_empty() { 0. } else { 24. + 32. * recent.len().min(4) as f32 };
            (height - px(160. + recent_height)).clamp(px(32.), px(360.))
        });
        let message = if folder.loading() {
            Some("読み込み中…")
        } else {
            folder.error.as_deref()
        };
        let list = div().id("folder-browser-list").debug_selector(|| "folder-browser-list".into())
            .flex().flex_col()
            .when_some(list_height, |list, height| list.h(height).flex_shrink_0())
            .when(list_height.is_none(), |list| list.flex_1().min_h(crate::theme::CONTROL_H))
            .when(!has_rows, |list| list.child(
                div().id("folder-browser-empty")
                    .when_some(message, |empty, message| empty.child(subdued(message.to_owned(), theme))),
            ))
            .when(has_rows, |list| {
                list.child(uniform_list(
                    "folder-browser-rows",
                    rows.len(),
                    cx.processor(move |root, range: std::ops::Range<usize>, _, cx| {
                        range.filter_map(|index| rows.get(index).cloned().map(|row| {
                            menu_row(("folder-browser-row", index), theme)
                                .debug_selector(move || format!("folder-browser-row-{index}"))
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
                ).with_sizing_behavior(ListSizingBehavior::Auto)
                    .track_scroll(folder.scroll.clone()).flex_1().min_h_0())
            });
        div().id(id).debug_selector(move || id.into())
            .w_full().min_w_0().flex().flex_col().p_2().gap_1()
            .when(list_height.is_some(), |menu| menu.flex_shrink_0())
            .when(list_height.is_none(), |menu| menu.flex_1().py_1())
            .child(self.render_picker_field(
                "folder-picker-path",
                "パスを入力して Enter",
                theme,
                cx,
            ))
            .when(!recent.is_empty(), |menu| menu
                .child(div().flex_shrink_0().child(subdued("最近のフォルダ", theme)))
                .child(div().id("recent-folders").flex().flex_col().flex_shrink_0()
                    .when(list_height.is_some(), |list| list.max_h(px(128.)))
                    .when(list_height.is_none(), |list| list.max_h(crate::theme::text_units(64.)))
                    .overflow_y_scroll()
                    .children(recent.into_iter().enumerate().map(|(index, folder)| {
                        menu_row(("recent-folder", index), theme)
                            .debug_selector(move || format!("recent-folder-{index}"))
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
            .when_some(message.filter(|_| has_rows), |menu, message| {
                menu.child(div().flex_shrink_0().child(subdued(message.to_owned(), theme)))
            })
            .child(list)
            .when_some(current.filter(|_| !folder.loading()), |menu, current| {
                let path = current.to_owned();
                menu.child(div().flex().justify_end().flex_shrink_0().child(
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
        let mut locations: Vec<_> = self.live.locations.iter().cloned().map(|location| {
            (None, crate::live::location_label(&location), true, location)
        }).collect();
        if locations.is_empty() { locations.push((None, "この PC".into(), true, Location::Native)); }
        for remote in &self.remotes {
            if remote.panel.locations.is_empty() {
                locations.push((Some(remote.remote.id.clone()), remote.remote.name.clone(), false, Location::Native));
            } else {
                locations.extend(remote.panel.locations.iter().map(|location| (
                    Some(remote.remote.id.clone()), remote.location_label(location), remote.connected(), location.clone(),
                )));
            }
        }
        popup_surface("location-picker-popup", theme)
            .w(px(280.))
            .max_h(px(256.))
            .overflow_y_scroll()
            .p_2()
            .children(locations.into_iter().enumerate().map(
                |(row, (remote, label, connected, location))| {
                    let selected = self.workspace_editor.as_ref().map_or_else(
                        || self.composer_remote().map(|pc| &pc.remote.id) == remote.as_ref()
                            && self.composer_location() == location,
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
                                        root.set_fresh_location(remote.clone(), location.clone());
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
        composer: impl IntoElement,
        composer_popups: Option<gpui::AnyElement>,
        readonly_focus: &gpui::FocusHandle,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let theme = Theme::current();
        let terminal_open = self.project_terminal_open();
        let file_open = self.file_view().is_some();
        let workspace = self.current_workspace();
        let heading = || div().id("fresh-heading").debug_selector(|| "fresh-heading".into())
            .font_weight(gpui::FontWeight::SEMIBOLD).mb_4()
            .text_size(crate::theme::text_units(26.)).child(workspace
                .map_or_else(|| "新規スレッド".into(), |workspace| format!("新規スレッド · {}", workspace.name)));
        div()
            .id("fresh-chat").debug_selector(|| "fresh-chat".into())
            .flex()
            .flex_col()
            .items_center()
            .relative()
            .flex_1()
            .min_w_0()
            .min_h_0()
            .w_full()
            .child(div().flex().items_center().justify_end().gap_2()
                .when(file_open, |header| header.w_full().px_4().py_2().flex_shrink_0())
                .when(!file_open, |header| header.absolute().top(px(14.)).right(crate::theme::SP_4))
                .child(self.render_terminal_toggle(cx))
                .child(self.render_right_panel_toggle(cx)))
            .when(file_open, |chat| chat.track_focus(readonly_focus).child(self.render_file_view(cx)))
            .when(!file_open, |chat| chat.child(
                div().id("fresh-hero").flex().flex_col().min_h_0().w_full().justify_center().items_center().flex_1()
                    .overflow_hidden().child(heading().text_center())
                    .when_some(workspace, |group, workspace| {
                        let location = self.composer_location_label();
                        group.child(div().id("fresh-workspace-folders")
                            .flex().flex_col().gap_2().w_full().max_w(px(480.))
                            .min_h_0().max_h(px(160.)).px_4().mb_4().overflow_y_scroll()
                            .children(workspace.folders().enumerate().map(|(index, path)| {
                                div().id(("fresh-workspace-folder", index))
                                    .debug_selector(move || format!("fresh-workspace-folder-{index}"))
                                    .flex().flex_shrink_0().min_w_0()
                                    .child(workspace_folder_details(path, index == 0, Some(&location), theme))
                                    .tooltip(crate::theme::tooltip(path.to_owned()))
                            })))
                    })
                    .when(!terminal_open && self.composer_remote().is_none(), |group| group.child(div().flex().justify_center().gap_2().pb_2()
                        .child(super::command_button(cx, "repo.clone", "リポジトリを複製", theme))
                        .child(super::command_button(cx, "repo.init", "リポジトリを新規作成", theme)))),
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
                    .pb(crate::theme::SP_6)
                    .flex_shrink_0()
                    .max_w(crate::theme::CHAT_W)
                    .child(self.render_fresh_git_controls(cx))
                    .child(self.render_fresh_context(window, cx))
                    .child(self.render_composer_notices(cx))
                    .child(div().relative().children(composer_popups).child(composer)),
            )
    }

    pub(in crate::root) fn render_fresh_context(&self, window: &Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = Theme::current();
        let folder = self.new_thread.cwd.trim();
        let folder_display = if folder.is_empty() { "フォルダを選ぶ".into() } else { workspaces::folder_name(folder) };
        let folder_label = format!("fresh-folder-label-{folder_display}");
        let location = self.composer_location_label();
        let folder_anchor = self.folder_anchor.clone();
        let folder_open = self.workspace_editor.is_none()
            && matches!(self.composer_menu, Some(ComposerMenu::Folder | ComposerMenu::WorkspaceFolders));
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
                    .id("fresh-folder-anchor")
                    .debug_selector(move || folder_label.clone())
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
                            trigger.child(popup_above(Corner::BottomLeft, self.render_location_picker(cx)))
                        },
                    ),
            )
            .child(div().flex_1())
            .child(self.render_permission_trigger(
                true,
                ComposerMenu::Approval,
                cx,
            ))
    }
}

/// フォルダ選択は長いパスを読めるよう、チップより広く開く。
const FOLDER_PICKER_W: gpui::Pixels = px(560.);
