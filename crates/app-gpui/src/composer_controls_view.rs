//! 入力欄のフッター、選択用ポップオーバー、新規画面。

use gpui::{deferred, uniform_list, Corner, ListSizingBehavior, Pixels};
use hisyocode_core::model_catalog::ModelState;
use hisyocode_core::workspaces::Workspace;

use super::*;

use crate::composer::{permission_description, permission_label};
use crate::theme::{
    CONTROL_H, CONTROL_SM_H, MENU_W_MAX, MOTION_FAST, R_FULL, SP_1, SP_1_5, SP_2,
    SP_3, SP_4, SP_HALF, TEXT_SM, TEXT_TITLE, WIDE_W,
};
use crate::ui::trigger_popover;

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
        .gap(crate::theme::SP_HALF)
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

fn popup_surface(id: &'static str, theme: Theme) -> gpui::Stateful<gpui::Div> {
    crate::ui::popover_surface(theme)
        .id(id)
        .flex()
        .flex_col()
        .min_w_0()
        .overflow_hidden()
}

fn menu_row(id: impl Into<gpui::ElementId>, enabled: bool, theme: Theme) -> gpui::Stateful<gpui::Div> {
    crate::ui::menu_row_shell(id, enabled, theme).flex_shrink_0().min_w_0()
}

fn subdued(text: impl Into<SharedString>, theme: Theme) -> impl IntoElement {
    div()
        .text_color(rgb(theme.fg[2]))
        .text_size(crate::theme::TEXT_MICRO)
        .child(text.into())
}

fn chip_label(label: impl Into<SharedString>) -> impl IntoElement {
    let label = label.into();
    crate::ui::surface_motion(label.clone(), crate::theme::single_line(label), MOTION_FAST, px(0.))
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

pub(crate) fn permission_icon(mode: &PermissionMode) -> Icon {
    match mode {
        PermissionMode::Supervised => Icon::Shield,
        PermissionMode::AutoEdits | PermissionMode::AutoReview | PermissionMode::Auto => Icon::ShieldCheck,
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
    fn composer_popover(
        &self, corner: Corner, panel: gpui::Stateful<gpui::Div>,
    ) -> impl IntoElement {
        let top = self.composer.top.clone();
        let notice = self.shown_error().map(|_| self.composer.notice_top.clone());
        gpui::canvas(move |anchor, window, cx| {
            let edge = [top.get(), notice.as_ref().and_then(|top| top.get())]
                .into_iter().flatten().fold(anchor.top(), Pixels::min);
            let above = edge - SP_1_5 - SP_2 - window.client_inset().unwrap_or_default();
            if above <= px(0.) {
                return;
            }
            let mut trigger = div().relative().w(anchor.size.width).h_0()
                .child(trigger_popover(corner, panel, Some(above))).into_any_element();
            trigger.prepaint_as_root(
                gpui::point(anchor.left(), edge), gpui::size(anchor.size.width, px(0.)).into(),
                window, cx,
            );
        }, |_, (), _, _| {}).absolute().inset_0()
    }

    pub(crate) fn render_composer_bar(
        &self,
        width: f32,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let theme = Theme::current();
        let has_prompt = self.composer_has_prompt();
        let app_slash = self.app_slash_route().is_some();
        let pending = !app_slash && self.queue_key().is_some_and(|key| self.thread_send_pending(&key));
        let ready = app_slash || has_prompt
            && (!self.new_composer()
                || (!self.fresh_starting
                    && (!self.new_thread.cwd.trim().is_empty() || self.can_start_scratch_thread())
                    && self.composer_provider().is_some()));
        let restore_stash = !has_prompt && self.composer.has_prompt_stash();
        let provider = self.composer_provider();
        let attach_hint = self.label(if provider.is_some() && !self.composer_supports_images() {
            "ファイル・フォルダを添付（画像は未対応）"
        } else {
            "ファイル・フォルダを添付"
        });
        let provider_label = provider
            .as_ref()
            .map(|id| crate::live::provider_label(id.as_str()));
        let model_label = self.current_model_label()
            .unwrap_or_else(|| self.label("既定").into());
        let compact = width < 620.;
        let model_trigger = if provider.is_some() { model_label.clone() } else { self.label("モデルを選ぶ").into() };
        let permission = self.current_permission();
        let base_width = if self.composer_remote().is_none() {
            188.
        } else {
            156.
        };
        let effort = self.displayed_effort();
        let ultracode = self.displayed_ultracode();
        let model_width =
            (text_width(&model_trigger, window) + 16. + if effort.is_some() { 34. } else { 0. } + if ultracode { 56. } else { 0. })
                .min(if compact { 174. } else { 252. });
        let control_scale = window.rem_size() / crate::theme::text_rem_size(Default::default());
        let label = permission_label(provider.as_ref().map(ProviderId::as_str), &permission);
        let label_width = text_width(label, window) / control_scale + 38.;
        let show_plan = !self.displaying_hermes();
        let plan_label = if self.plan_mode() { "計画中" } else { "計画" };
        let plan_width = if show_plan { text_width(plan_label, window) / control_scale + 38. } else { 0. };
        let capture_width = if self.composer_secret() { 0. } else {
            f32::from(CONTROL_SM_H.to_pixels(window.rem_size()) + SP_1) / control_scale
        };
        let permission_display = footer_permission_display(
            (width - model_width) / control_scale - base_width - plan_width - capture_width,
            label_width,
            !self.can_change_permission(),
        );
        div()
            .id("composer-bar")
            .flex()
            .items_center()
            .gap(SP_1)
            .h(CONTROL_H)
            .px(SP_2)
            .w_full()
            .min_w_0()
            .child(
                icon_button("composer-attach", Icon::Plus, attach_hint, ButtonVariant::Ghost, false, true, theme).on_click(
                    cx.listener(|this, _: &ClickEvent, window, cx| {
                        this.focus_composer();
                        this.ensure_focus(cx).focus(window);
                        let paths = cx.prompt_for_paths(gpui::PathPromptOptions {
                            files: true,
                            directories: true,
                            multiple: true,
                            prompt: Some(this.label("ファイルやフォルダを添付").into()),
                        });
                        let target = this.attachment_target();
                        let id = this.attachment_jobs.begin(target);
                        let images_supported = this.composer_supports_images();
                        cx.spawn(async move |this, cx| {
                            let result = match paths.await {
                                Ok(Ok(Some(paths))) => cx.background_executor().spawn(async move {
                                    Self::check_attachment_paths(paths, images_supported, false)
                                }).await,
                                Ok(Err(error)) => AttachmentResult::picker_error(error),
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
            .when(!self.composer_secret(), |bar| bar.child(self.window_capture_button(cx)))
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
                    let actions = [
                        (ready && self.can_interrupt_and_send_composer(), "composer.interruptAndSend", "中断して送る", Icon::Square, false),
                        (ready, "composer.sendAndNew", "送って新規スレッド", Icon::Send, false),
                        (ready || self.list.selected_session().is_some(),
                            "composer.commitMessage", "コミットメッセージ候補", Icon::GitBranch, false),
                        (true, "thread.addToChat", "入力欄に参照を追加", Icon::MessageSquare, false),
                        (true, "thread.fanoutDialog", "複数の AI にまとめて送る", Icon::Send, false),
                        (true, "side.sendDraft", "サイドセッションで送る", Icon::MessageCircle, false),
                        (self.steer_allowed(), "composer.toggleSteer",
                            if self.fill.prefs.prefer_steer { "キューに戻す" } else { "割り込み送信にする" },
                            Icon::ListOrdered, false),
                        (self.claude_auto_compact_available(), "composer.toggleAutoCompact",
                            "Claude の自動圧縮", Icon::Minimize2, self.fill.prefs.claude_auto_compact),
                        (!self.composer_secret() && !self.composer.prompt_stashes().is_empty(),
                            "composer.stashes", "退避した下書き", Icon::ArrowUp, false),
                        (true, "composer.toggleWysiwyg", "書式を表示", Icon::Eye, self.fill.prefs.composer_wysiwyg),
                        (true, "voice.conversation", "音声会話", Icon::MessageCircle, self.voice_conversation.open),
                        (true, "voice.toggle", if self.voice.recording() { "音声入力を止める" } else { "音声入力を開始" }, Icon::MessageSquare, self.voice.recording()),
                    ];
                    trigger.child(self.composer_popover(
                        Corner::BottomLeft,
                        popup_surface("composer-actions-menu", theme)
                            .debug_selector(|| "composer-actions-menu".into())
                            .w(MENU_W_MAX)
                            .p(SP_1)
                            .overflow_y_scroll()
                            .children(actions.into_iter().filter(|(show, ..)| *show)
                                .map(|(_, command, label, glyph, checked)| {
                                    crate::ui::menu_row(command, Some(glyph), self.label(label), checked, true, theme)
                                        .flex_shrink_0()
                                        .debug_selector(move || command.to_owned())
                                        .on_click(cx.listener(move |root, _: &ClickEvent, window, cx| {
                                            root.activate_from_button(command, window, cx);
                                        }))
                                })),
                    ))
                }))
            .child(div().flex_1().min_w_0())
            .child(
                div()
                    .relative()
                    .flex()
                    .items_center()
                    .min_w_0()
                    .flex_shrink()
                    .gap(SP_1)
                    .child(
                        crate::ui::button_shell("composer-model", ButtonVariant::Ghost, false, true, theme)
                        .h(CONTROL_SM_H).px(SP_2)
                        .tooltip(crate::theme::trigger_tooltip({
                            let label = provider_label
                                .map_or_else(|| model_trigger.clone(), |provider| format!("{provider} · {model_label}"));
                            if ultracode { format!("{label} · ultracode") } else { label }
                        }, "composer-model", Some("composer.modelPicker")))
                        .debug_selector(|| "composer-model".into())
                        .min_w_0()
                        .max_w(px(if compact { 174. } else { 252. }))
                        .gap_1()
                        .children(provider.as_ref()
                            .and_then(|id| crate::ui::provider_logo(id.as_str(), px(14.)))
                            .map(|logo| logo.debug_selector(|| "composer-provider-logo".into())))
                        .child(crate::theme::single_line(model_trigger))
                        .when_some(effort, |button, effort| {
                            button
                                .gap_2()
                                .when(!effort.is_empty(), |button| {
                                    button.child(effort_glyph(&effort, self.effort_levels(), theme))
                                })
                                .when(
                                    matches!(effort.as_str(), "max" | "ultra"),
                                    |button| {
                                        button.child(subdued(
                                            effort,
                                            theme,
                                        ))
                                    },
                                )
                        })
                        .when(ultracode, |button| button.child(subdued("ultracode", theme)))
                        .on_click(cx.listener(
                            |this, _: &ClickEvent, _, cx| {
                                this.toggle_composer_menu(ComposerMenu::Model);
                                cx.notify();
                            },
                        )),
                    )
                    .when(show_plan, |group| {
                        let on = self.plan_mode();
                        let (tooltip, icon_color, text_color) = if on {
                            ("計画モードを終了", theme.accent, theme.fg[0])
                        } else {
                            ("計画モードにする", theme.fg[1], theme.fg[1])
                        };
                        group.child(
                            crate::ui::button_shell("composer-plan-mode", crate::ui::ButtonVariant::Ghost, on, true, theme)
                                .h(crate::theme::CONTROL_SM_H)
                                .w_auto()
                                .px(SP_2)
                                .flex_shrink_0()
                                .gap_1()
                                .text_size(crate::theme::TEXT_XS)
                                .text_color(rgb(text_color))
                                .tooltip(crate::theme::trigger_tooltip(tooltip, "composer-plan-mode", None))
                                .child(crate::ui::icon(Icon::ListOrdered, px(16.), icon_color))
                                .child(chip_label(plan_label))
                                .debug_selector(|| "composer-plan-mode".into())
                                .on_click(cx.listener(|root, _: &ClickEvent, window, cx| {
                                    root.activate_from_button("plan.toggle", window, cx);
                                })),
                        )
                    })
                    .when(
                        matches!(
                            permission_display,
                            PermissionDisplay::Label | PermissionDisplay::Icon
                        ),
                        |group| {
                            group.child(self.render_permission_trigger(
                                permission_display == PermissionDisplay::Label,
                                ComposerMenu::Approval,
                                cx,
                            ))
                        },
                    )
                    .when(permission_display == PermissionDisplay::Overflow, |group| {
                        group.child(self.render_permission_trigger(false, ComposerMenu::Overflow, cx))
                    })
                    .when(self.composer_menu == Some(ComposerMenu::Model), |trigger| {
                        if self.picker.location_open {
                            return trigger.child(self.composer_popover(Corner::BottomRight, self.location_panel(cx)));
                        }
                        // モデル名や承認方法の幅で動かない右端に合わせて開く。
                        trigger.child(self.composer_popover(
                            Corner::BottomRight,
                            self.render_model_picker(window.viewport_size().width - SP_2 * 2., cx),
                        ))
                    }),
            )
            .when(self.composer_remote().is_none(), |bar| {
                let mode = self.label(self.composer.send_mode_label());
                let queue = self.composer.send_mode == "queue";
                bar.child(
                    icon_button(
                        "send-mode",
                        if queue { Icon::ListOrdered } else { Icon::Send },
                        format!("{} · {mode}", self.label("送信方法")),
                        ButtonVariant::Ghost,
                        !queue,
                        true,
                        theme,
                    )
                    .debug_selector(|| "send-mode".into())
                    .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                        let _ = this.dispatch("composer.cycleSendMode");
                        this.ensure_focus(cx).focus(window);
                        cx.notify();
                    })),
                )
            })
            .child(div().relative().flex_shrink_0()
                .child(crate::ui::command_icon_button(
                    "stash-btn",
                    if restore_stash { Icon::ArrowUp } else { Icon::ArrowDown },
                    if restore_stash {
                        if self.composer.prompt_stashes().len() > 1 {
                            format!("退避した下書き（{} 件）", self.composer.prompt_stashes().len())
                        } else {
                            "退避した入力を戻す".into()
                        }
                    } else {
                        "入力を退避".into()
                    },
                    "composer.stash",
                    ButtonVariant::Ghost, restore_stash, true, theme,
                )
                .debug_selector(|| "stash-btn".into())
                .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                    if !this.composer_secret() && !this.composer_has_prompt() && this.composer.prompt_stashes().len() > 1 {
                        this.toggle_composer_menu(ComposerMenu::Stashes);
                    } else {
                        let _ = this.dispatch("composer.stash");
                    }
                    this.ensure_focus(cx).focus(window);
                    cx.notify();
                })))
                .on_mouse_down(gpui::MouseButton::Right, cx.listener(|this, _: &gpui::MouseDownEvent, _, cx| {
                    if !this.composer_secret() && (!this.composer.prompt_stashes().is_empty() || this.composer_has_prompt()) {
                        this.toggle_composer_menu(ComposerMenu::Stashes);
                        cx.notify();
                    }
                }))
                .when(self.composer_menu == Some(ComposerMenu::Stashes), |trigger| {
                    trigger.child(self.composer_popover(Corner::BottomRight, self.render_stash_popover(has_prompt, theme, cx)))
                }))
            .when(self.conversation_split_shown() && has_prompt && !self.composer_answers_question(), |bar| {
                bar.child(crate::ui::icon_button("conversation-enqueue", Icon::ListOrdered, self.label("キューに追加"),
                    ButtonVariant::Ghost, false, true, theme)
                    .debug_selector(|| "conversation-enqueue".into())
                    .on_click(cx.listener(|root, _: &ClickEvent, _, cx| {
                        root.last_error = root.enqueue_conversation_draft().err();
                        cx.notify();
                    })))
            })
            .when(self.can_just_do(), |bar| {
                let (icon, label) = if self.just_do_interrupts_for_permission() {
                    (Icon::RefreshCw, "中断して確認なしで進めさせる")
                } else {
                    (Icon::Send, "確認なしで進めさせる")
                };
                bar.child(crate::ui::command_icon_button(
                    "composer-just-do",
                    icon,
                    self.label(label),
                    "composer.justDo",
                    ButtonVariant::Ghost,
                    false,
                    true,
                    theme,
                )
                .debug_selector(|| "composer-just-do".into())
                .on_click(cx.listener(|root, _: &ClickEvent, window, cx| {
                    let _ = root.dispatch("composer.justDo");
                    root.ensure_focus(cx).focus(window);
                    cx.notify();
                })))
            })
            .child(self.render_composer_send(ready, pending && !has_prompt, theme, cx))
    }

    fn render_stash_popover(&self, has_prompt: bool, theme: Theme, cx: &mut Context<RootView>) -> gpui::Stateful<gpui::Div> {
        let mut rows = Vec::new();
        if has_prompt {
            rows.push(crate::ui::menu_row("composer-stash-current", Some(Icon::ArrowDown), "今の下書きを退避", false, true, theme)
                .flex_shrink_0()
                .on_click(cx.listener(|root, _: &ClickEvent, window, cx| root.activate_from_button("composer.stash", window, cx))));
        }
        for (index, stash) in self.composer.prompt_stashes().iter().enumerate() {
            let preview = if stash.draft.trim().is_empty() {
                "添付のみ".to_owned()
            } else {
                let folded = stash.draft.lines().map(str::trim).filter(|line| !line.is_empty()).collect::<Vec<_>>().join(" ");
                let mut chars = folded.chars();
                let text: String = chars.by_ref().take(60).collect();
                if chars.next().is_some() { format!("{text}…") } else { text }
            };
            let attachment_summary = if stash.attachments.is_empty() {
                None
            } else {
                let names = stash.attachments.iter().take(2).map(|attachment| attachment.path.file_name().and_then(|name| name.to_str()).unwrap_or("添付").to_owned()).collect::<Vec<_>>();
                let more = stash.attachments.len().saturating_sub(names.len());
                Some(format!("添付 {} 件 · {}{}", stash.attachments.len(), names.join("、"), if more > 0 { format!("、ほか {more} 件") } else { String::new() }))
            };
            let item_id = format!("composer-stash-item-{index}");
            let delete_id = format!("composer-stash-delete-{index}");
            rows.push(crate::ui::menu_row_shell(("composer-stash-item", index), true, theme)
                .debug_selector(move || item_id.clone())
                .flex_shrink_0().min_w_0().gap(SP_1)
                .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                    let _ = root.restore_composer_stash(index);
                    cx.notify();
                }))
                .child(div().flex().flex_col().flex_1().min_w_0()
                    .child(crate::theme::single_line(preview).text_size(TEXT_SM).text_color(rgb(theme.fg[0])))
                    .when_some(attachment_summary, |row, summary| row.child(div().text_size(crate::theme::TEXT_MICRO).text_color(rgb(theme.fg[2])).child(summary))))
                .child(icon_button(("composer-stash-delete", index), Icon::X, "削除", ButtonVariant::Ghost, false, true, theme)
                    .debug_selector(move || delete_id.clone())
                    .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                        cx.stop_propagation();
                        root.remove_composer_stash(index);
                        cx.notify();
                    }))));
        }
        popup_surface("composer-stashes-menu", theme).debug_selector(|| "composer-stashes-menu".into())
            .w(px(320.)).max_h(px(320.)).p(SP_1).flex().flex_col().gap(SP_HALF).overflow_y_scroll().children(rows)
    }

    fn render_composer_send(
        &self,
        ready: bool,
        pending: bool,
        theme: Theme,
        cx: &mut Context<Self>,
    ) -> gpui::Stateful<gpui::Div> {
        let interrupt = !ready && !self.new_composer() && self.progress_turn().is_some();
        let (glyph, tooltip, command) = if interrupt {
            (Icon::Square, "止める", "thread.interrupt")
        } else if pending {
            (Icon::LoaderCircle, "送信中", "composer.send")
        } else {
            (Icon::ArrowUp, "送信", "composer.send")
        };
        let enabled = ready || interrupt;
        let variant = if ready { ButtonVariant::Primary } else { ButtonVariant::Ghost };
        let color = if ready { theme.on_accent } else if interrupt { theme.fg[0] } else { theme.fg[2] };
        crate::ui::button_shell("composer-send", variant, false, enabled, theme)
            .size(CONTROL_SM_H + crate::theme::text_units(f32::from(crate::theme::SP_HALF)))
            .flex_shrink_0().px_0().rounded(R_FULL)
            .when(!enabled, |button| button.bg(rgb(theme.bg[2])).opacity(1.))
            .tooltip(crate::theme::command_tooltip(self.label(tooltip).into(), command))
            .child(crate::ui::surface_motion(
                (if interrupt { "stop" } else if pending { "sending" } else { "send" }, usize::from(ready)),
                icon(glyph, SP_4, color), MOTION_FAST, px(0.),
            ))
            .debug_selector(|| "composer-send".into())
            .when(pending && !interrupt, |button| button.debug_selector(|| "composer-send-pending".into()))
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
                crate::ui::trigger_icon_button(
                    "composer-approval",
                    glyph,
                    format!("承認方法 · {label}\n{}", permission_description(provider, &permission)),
                    self.composer_menu == Some(menu), theme,
                )
                .debug_selector(|| "composer-approval".into())
                .when(show_label, |button| button.w_auto().min_w_0().px(SP_2)
                    .child(chip_label(label)))
                .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
                    this.toggle_composer_menu(menu);
                    this.ensure_focus(cx).focus(window);
                    cx.notify();
                })),
            )
            .when(self.composer_menu == Some(menu), |trigger| {
                trigger.child(self.composer_popover(
                    Corner::BottomRight,
                    popup_surface("composer-permissions-popup", theme)
                        .debug_selector(|| "composer-permissions-popup".into())
                        .w(MENU_W_MAX)
                        .p(SP_1)
                        .overflow_y_scroll()
                        .child(self.render_permission_section(true, cx)),
                ))
            })
    }

    fn render_permission_section(&self, details: bool, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = Theme::current();
        let current = self.permission_menu_current();
        let provider = self.permission_menu_provider();
        let provider = provider.as_ref().map(ProviderId::as_str);
        let can_change = self.permission_menu_enabled();
        let modes = self.permission_menu_modes();
        let focused_mode = (self.picker.focus == PickerFocus::Permissions)
            .then(|| modes.get(self.picker.permission_highlight))
            .flatten()
            .unwrap_or(&current);
        let active_description = permission_description(provider, focused_mode);
        if details {
            return div()
                .flex().flex_col().flex_shrink_0()
                .children(modes.into_iter().enumerate().map(|(index, mode)| {
                    let selected = mode == current;
                    let focused = self.picker.focus == PickerFocus::Permissions
                        && self.picker.permission_highlight == index && !selected;
                    crate::ui::menu_row(("permission", index), Some(permission_icon(&mode)),
                        permission_label(provider, &mode), selected, can_change, theme)
                        .debug_selector(move || format!("permission-option-{index}"))
                        .flex_shrink_0()
                        .when(focused, |row| row.bg(rgb(theme.bg[2])))
                        .tooltip(crate::theme::tooltip(permission_description(provider, &mode)))
                        .when(can_change, |row| row.on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                            this.pick_composer_permission(mode.clone());
                            this.focus_composer();
                            cx.notify();
                        })))
                }))
                .into_any_element();
        }
        let segments = crate::ui::segment_control("permission-segments", theme);
        div()
            .flex()
            .flex_col()
            .gap_1()
            .p_2()
            .child(
                segments.row(
                    modes.into_iter().enumerate().map(|(index, mode)| {
                        let selected = mode == current;
                        let focused = self.picker.focus == PickerFocus::Permissions
                            && self.picker.permission_highlight == index;
                        let label = permission_label(provider, &mode);
                        segments.item(("permission", index), label, selected, can_change)
                            .debug_selector(move || format!("permission-option-{index}"))
                            .flex_grow()
                            .when(focused, |row| row.border_color(rgb(theme.ring)))
                            .tooltip(crate::theme::tooltip(permission_description(provider, &mode)))
                            .when(can_change, |row| row.on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                                this.pick_composer_permission(mode.clone());
                                cx.notify();
                            })))
                    }),
                ).w_full().min_w_0(),
            )
            .child(crate::theme::single_line(active_description)
                .text_size(crate::theme::TEXT_XS).text_color(rgb(theme.fg[1])))
            .into_any_element()
    }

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

    fn render_model_picker(&self, max_width: Pixels, cx: &mut Context<Self>) -> gpui::Stateful<gpui::Div> {
        let theme = Theme::current();
        let tabs = self.composer_provider_tabs();
        let missing = tabs.iter().any(|entry| entry.missing);
        let shown = self.displayed_model_rows();
        let unread = shown.is_none();
        let rows = shown.unwrap_or_default();
        let empty = rows.is_empty();
        let effort_column = self.picker_effort_model(&rows)
            .filter(|(_, row)| !row.model.efforts.is_empty() || !row.model.service_tiers.is_empty())
            .map(|(index, row)| self.render_effort_column(index, row, rows.clone(), theme, cx));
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
                    .max_h(px(346.))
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
                                    && tab.as_ref().is_some_and(|id| hisyocode_core::account_profiles::supported(id.as_str())), |pane| {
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
                                            self.label("切り替え中…").to_owned()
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
                                                    if let Err(error) = hisyocode_core::account_profiles::remember_claude(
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
        let levels = &row.model.efforts;
        let can_edit = self.new_composer() || self.live_model_options_supported()
            || (self.can_switch_provider() && self.composer_provider().as_ref() != Some(&row.provider));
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
            .bg(rgb(theme.bg[2]))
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
            .when(row.provider.as_str() == "codex" && !row.model.service_tiers.is_empty(), |column| {
                let selected = self.chosen_speed().filter(|tier| row.model.service_tiers.contains(tier)).unwrap_or(CodexSpeed::Normal);
                column.child(subdued("速度", theme)).children(
                    std::iter::once(CodexSpeed::Normal).chain(row.model.service_tiers.iter().copied())
                        .enumerate().map(|(index, speed)| {
                            let row = row.clone();
                            let rows = current_rows.clone();
                            menu_row(("codex-speed", index), can_edit, theme)
                                .child(div().flex_1().child(speed.label()))
                                .when(selected == speed, |button| button.child(crate::ui::icon(Icon::Check, px(14.), theme.fg[0])))
                                .when(can_edit, |button| button.cursor_pointer().on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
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

    pub(super) fn recent_folders(&self) -> Vec<String> {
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
        let mut recent: Vec<_> = self.recent_folders.folders(&location, remote_id).iter()
            .filter(|folder| !hisyocode_core::worktrees::is_scratch_path_str(folder))
            .cloned()
            .collect();
        for folder in sessions.iter().filter_map(|session| session.cwd.as_ref()) {
            if hisyocode_core::worktrees::is_scratch_path_str(&folder.display().to_string()) {
                continue;
            }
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
            ((bounds.top() - SP_2 - SP_1_5).max(px(0.)),
                (height - bounds.bottom() - SP_2 - SP_1_5).max(px(0.)))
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
            .when(opens_below, |pane| pane.top(gpui::relative(1.)).mt(SP_1_5))
            .when(!opens_below, |pane| pane.bottom(gpui::relative(1.)).mb(SP_1_5))
            .max_h(max_height)
            .when_some(workspace, |pane, workspace| {
                pane.child(self.render_workspace_folder_picker(workspace, theme, cx))
            })
            .when(workspace.is_none(), |pane| {
                pane.overflow_y_scroll()
                    .child(self.render_folder_browser("fresh-folder-browser", Some(max_height), theme, cx))
            });
        deferred(crate::ui::surface_motion("folder-picker-motion", pane, crate::theme::MOTION_POP,
            if opens_below { -crate::theme::MOTION_SHIFT } else { crate::theme::MOTION_SHIFT }))
            .with_priority(crate::theme::Z_POPOVER)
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
                menu_row(("workspace-folder-option", index), true, theme)
                    .debug_selector(move || format!("workspace-folder-option-{index}"))
                    .h_auto().py_1().cursor_pointer()
                    .when(self.picker.highlight == Some(index), |row| row.bg(rgb(theme.bg[2])))
                    .child(workspace_folder_details(path, index == 0, None, theme))
                    .when(selected, |row| row.child(div().flex_shrink_0()
                        .text_size(crate::theme::TEXT_XS).text_color(rgb(theme.fg[0])).child(crate::ui::icon(Icon::Check, px(14.), theme.fg[0]))))
                    .tooltip(crate::theme::tooltip(choice.clone()))
                    .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                        root.select_browser_folder(choice.clone());
                        cx.notify();
                    }))
            }))
            .child(
                crate::ui::menu_row("workspace-folder-other", None, "ほかのフォルダを選ぶ…", false, true, theme)
                    .flex_shrink_0()
                    .debug_selector(|| "workspace-folder-other".into())
                    .cursor_pointer()
                    .when(self.picker.highlight == Some(workspace.additional_folders.len() + 1), |row| {
                        row.bg(rgb(theme.bg[2]))
                    })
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
        let current = folder.directory();
        let rows: Vec<_> = folder.rows(&self.picker.query).into_iter().cloned().collect();
        let has_rows = !folder.loading() && !rows.is_empty();
        let has_scratch_option = id == "fresh-folder-browser" && self.can_start_scratch_thread();
        let list_height = max_height.map(|height| {
            let recent_height = if recent.is_empty() { 0. } else { 24. + 32. * recent.len().min(4) as f32 };
            (height - px(160. + recent_height + if has_scratch_option { 32. } else { 0. })).clamp(px(32.), px(360.))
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
                            crate::ui::menu_row(("folder-browser-row", index), None, row.name.clone(), false, true, theme)
                                .flex_shrink_0()
                                .debug_selector(move || format!("folder-browser-row-{index}"))
                                .cursor_pointer()
                                .when(root.picker.folder.highlight == Some(index), |row| row.bg(rgb(theme.bg[2])))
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
            .when(has_scratch_option, |menu| menu.child(
                crate::ui::menu_row("fresh-folder-scratch", Some(Icon::MessageSquare), "フォルダなしで始める", self.new_thread.cwd.trim().is_empty(), true, theme)
                    .flex_shrink_0().debug_selector(|| "fresh-folder-scratch".into()).cursor_pointer()
                    .on_click(cx.listener(|root, _: &ClickEvent, _, cx| {
                        root.set_fresh_folder(String::new());
                        root.focus_composer();
                        cx.notify();
                    })),
            ))
            .when(!recent.is_empty(), |menu| menu
                .child(div().flex_shrink_0().child(subdued("最近のフォルダ", theme)))
                .child(div().id("recent-folders").flex().flex_col().flex_shrink_0()
                    .when(list_height.is_some(), |list| list.max_h(px(128.)))
                    .when(list_height.is_none(), |list| list.max_h(crate::theme::text_units(64.)))
                    .overflow_y_scroll()
                    .children(recent.into_iter().enumerate().map(|(index, folder)| {
                        crate::ui::menu_row(("recent-folder", index), None, folder.clone(), false, true, theme)
                            .flex_shrink_0()
                            .debug_selector(move || format!("recent-folder-{index}"))
                            .cursor_pointer()
                            .tooltip(crate::theme::tooltip(folder.clone()))
                            .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                                root.select_browser_folder(folder.clone());
                                cx.notify();
                            }))
                    }))))
            .when(current.is_some(), |menu| {
                menu.child(
                    div().id("folder-breadcrumb")
                        .flex().flex_wrap().items_center().gap_1().flex_shrink_0()
                        .max_h(px(64.)).overflow_y_scroll()
                        .track_scroll(&folder.breadcrumb_scroll)
                        .children(folder.breadcrumbs().iter().cloned()
                            .enumerate().map(|(index, (name, path))| {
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

    pub(in crate::root) fn render_location_picker(&self, corner: Corner, cx: &mut Context<Self>) -> impl IntoElement {
        trigger_popover(corner, self.location_panel(cx), None)
    }

    fn location_panel(&self, cx: &mut Context<Self>) -> gpui::Stateful<gpui::Div> {
        let theme = Theme::current();
        let mut locations: Vec<_> = self.live.locations.iter().cloned().map(|location| {
            (None, crate::live::location_label(&location), true, location)
        }).collect();
        if locations.is_empty() { locations.push((None, "この PC".into(), true, Location::Native)); }
        for remote in self.remotes.iter().filter(|_| self.project_editor.is_none()) {
            if remote.panel.locations.is_empty() {
                locations.push((Some(remote.remote.id.clone()), remote.destination_label(&Location::Native, self.fill.prefs.language), false, Location::Native));
            } else {
                locations.extend(remote.panel.locations.iter().map(|location| (
                    Some(remote.remote.id.clone()), remote.destination_label(location, self.fill.prefs.language), remote.connected(), location.clone(),
                )));
            }
        }
        popup_surface("location-picker-popup", theme)
            .debug_selector(|| "location-picker-popup".into())
            .w(MENU_W_MAX)
            .overflow_y_scroll()
            .p(SP_1)
            .children(locations.into_iter().enumerate().map(
                |(row, (remote, label, connected, location))| {
                    let selected = if self.folder_editor_open() {
                        self.folder_browser_remote() == remote.as_deref() && self.folder_browser_location() == location
                    } else {
                        self.composer_remote().map(|pc| &pc.remote.id) == remote.as_ref()
                            && self.composer_location() == location
                    };
                    let remote_detail = remote.as_ref().map(|_| label.clone());
                    crate::ui::menu_row(("fresh-location", row), None, label, selected, connected, theme)
                        .flex_shrink_0()
                        .when_some(remote_detail, |row, detail| row.tooltip(crate::theme::tooltip(detail)))
                        .when(connected, |row| {
                            row.cursor_pointer().on_click(cx.listener(
                                move |root, _: &ClickEvent, _, cx| {
                                    root.select_folder_editor_location(remote.clone(), location.clone());
                                    cx.notify();
                                },
                            ))
                        })
                },
            ))
            .children(self.remotes.iter().filter(|_| self.project_editor.is_none()).filter_map(|remote| {
                let routes = self.destination_route_buttons(&remote.remote.id, cx)?;
                Some(div().flex().flex_col().p(crate::theme::SP_1)
                    .child(remote.remote.name.clone()).child(routes))
            }))
    }

    pub(crate) fn render_fresh_chat(
        &self,
        composer: impl IntoElement,
        composer_popups: Option<gpui::AnyElement>,
        thread_info: Option<gpui::AnyElement>,
        readonly_focus: &gpui::FocusHandle,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let theme = Theme::current();
        let terminal_open = self.project_terminal_open();
        let file_open = self.file_view().is_some();
        let workspace = self.current_workspace();
        let title = self.label("新規スレッド");
        let heading = || div().id("fresh-heading").debug_selector(|| "fresh-heading".into())
            .font_weight(gpui::FontWeight::SEMIBOLD).mb_4()
            .text_size(TEXT_TITLE).child(workspace
                .map_or_else(|| title.into(), |workspace| format!("{title} · {}", workspace.name)));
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
                    .child(div().flex().flex_col().w_full().max_w(px(self.window_widths(window).content)).mx_auto()
                        .child(self.render_fresh_context(window, cx))
                        .children(self.render_workspace_folder_notice(theme))
                        .child(self.render_composer_notices(px(self.window_widths(window).content), cx))
                        // 折り返す下書きでも操作の行を入力欄の幅に合わせる。会話画面と同じく flex の列にする。
                        .child(div().relative().flex().flex_col().children(composer_popups).child(composer))),
            )
            // 会話画面と同じく、右上のボタンの下にスレッド情報のフロートを重ねる。
            .children(thread_info.filter(|_| !file_open).map(|card| {
                div().absolute().top(crate::theme::SP_12).right(crate::theme::SP_4)
                    .bottom(crate::theme::SP_3).left(crate::theme::SP_4)
                    .flex().justify_end().items_start().child(card)
            }))
    }

    pub(in crate::root) fn render_fresh_context(&self, window: &Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = Theme::current();
        let folder = self.new_thread.cwd.trim();
        let can_start_scratch = self.can_start_scratch_thread();
        let folder_display = if folder.is_empty() {
            if can_start_scratch { "フォルダなし".into() } else { "フォルダを選んでください".into() }
        } else {
            workspaces::folder_name(folder)
        };
        let folder_tooltip = if folder.is_empty() && can_start_scratch {
            "フォルダなし".to_owned()
        } else if folder.is_empty() {
            "フォルダを選んでください".to_owned()
        } else {
            folder.to_owned()
        };
        let folder_label = format!("fresh-folder-label-{folder_display}");
        let location = self.composer_location_label();
        let folder_anchor = self.folder_anchor.clone();
        let folder_open = !self.folder_editor_open()
            && matches!(self.composer_menu, Some(ComposerMenu::Folder | ComposerMenu::WorkspaceFolders));
        div()
            .flex()
            .items_center()
            .gap(SP_2)
            .pl(SP_2)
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
                        crate::ui::button_shell("fresh-folder", ButtonVariant::Ghost, false, true, theme)
                        .h(CONTROL_SM_H).px(SP_2).min_w_0()
                        .max_w(crate::theme::MENU_W_MIN)
                        .debug_selector(|| "fresh-folder".into())
                        .tooltip(crate::theme::tooltip(folder_tooltip))
                        .child(icon(Icon::Folder, SP_4, theme.fg[1]))
                        .child(chip_label(folder_display))
                        .child(icon(Icon::ChevronDown, SP_3, theme.fg[1]))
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
                        crate::ui::button_shell("fresh-place", ButtonVariant::Ghost, false, true, theme)
                        .h(CONTROL_SM_H).px(SP_2).min_w_0()
                        .max_w(crate::theme::MENU_W_MIN)
                        .tooltip(crate::theme::tooltip("場所を選ぶ"))
                        .child(icon(Icon::Globe, SP_4, theme.fg[1]))
                        .child(chip_label(location))
                        .child(icon(Icon::ChevronDown, SP_3, theme.fg[1]))
                        .on_click(
                            cx.listener(|root, _: &ClickEvent, _, cx| {
                                root.toggle_composer_menu(ComposerMenu::Location);
                                cx.notify();
                            }),
                        ),
                    )
                    .when(
                        !self.folder_editor_open() && self.composer_menu == Some(ComposerMenu::Location),
                        |trigger| {
                            trigger.child(self.composer_popover(Corner::BottomLeft, self.location_panel(cx)))
                        },
                    ),
            )
            .when(self.new_thread.remote.is_none() && !self.agent_projects.entries.is_empty(), |row| {
                let project = self.new_thread.project.as_ref().and_then(|id| self.agent_projects.get(id));
                let label = self.label("プロジェクト");
                let name = match project {
                    Some(project) if self.fresh_project_launch().is_some_and(|launch| launch.coordinator) =>
                        format!("{}・{}", project.name, self.label("調整役")),
                    Some(project) => project.name.clone(),
                    None => label.to_owned(),
                };
                row.child(div().relative().min_w_0().flex_shrink()
                    .child(crate::ui::button_shell("fresh-project", ButtonVariant::Ghost, false, true, theme)
                        .h(CONTROL_SM_H).px(SP_2).min_w_0().max_w(crate::theme::MENU_W_MIN)
                        .debug_selector(|| "fresh-project".into())
                        .tooltip(crate::theme::tooltip(label))
                        .child(chip_label(name))
                        .child(icon(Icon::ChevronDown, SP_3, theme.fg[1]))
                        .on_click(cx.listener(|root, _: &ClickEvent, _, cx| {
                            root.toggle_composer_menu(ComposerMenu::Project);
                            cx.notify();
                        })))
                    .when(self.composer_menu == Some(ComposerMenu::Project), |trigger| {
                        let panel = popup_surface("fresh-project-popup", theme).w(MENU_W_MAX)
                            .overflow_y_scroll().p(SP_1)
                            .children(self.fresh_project_options().into_iter()
                                .enumerate().map(|(index, option)| {
                                    crate::ui::menu_row(("fresh-project-option", index), None, option.label, option.selected, true, theme)
                                        .debug_selector(move || format!("fresh-project-option-{index}"))
                                        .flex_shrink_0()
                                        .when(self.picker.highlight == Some(index), |row| row.bg(rgb(theme.bg[2])))
                                        .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                                            root.select_fresh_project(option.project.clone(), option.coordinator);
                                            cx.notify();
                                        }))
                                }));
                        trigger.child(self.composer_popover(Corner::BottomLeft, panel))
                    }))
            })
            .child(self.render_fresh_git_controls(cx))
    }
}

/// フォルダ選択は長いパスを読めるよう、チップより広く開く。
const FOLDER_PICKER_W: gpui::Pixels = px(560.);
