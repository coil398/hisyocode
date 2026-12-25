//! 入力欄のフッター、選択用ポップオーバー、新規画面。

use gpui::{deferred, uniform_list, Corner, ListSizingBehavior, Pixels};
use hisyocode_core::providers::model_catalog::ModelState;
use hisyocode_core::project::workspaces::Workspace;

use super::*;

use crate::composer::{permission_description, permission_label};
use crate::theme::{
    CONTROL_H, CONTROL_SM_H, MENU_W_MAX, MOTION_FAST, R_FULL, SP_1, SP_1_5, SP_2,
    SP_3, SP_4, SP_HALF, TEXT_SM, TEXT_TITLE, WIDE_W,
};
use crate::ui::trigger_popover;

mod fresh_view;
mod model_picker_view;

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

}
