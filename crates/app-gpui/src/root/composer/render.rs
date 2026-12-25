use super::*;

impl RootView {
    pub(in crate::root) fn render_composer_notices(&self, width: gpui::Pixels, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = Theme::current();
        crate::ui::animated_height("composer-notice-height", width, div().flex().flex_col().min_w_0()
            .children(self.provider_switch_banner(theme, cx))
            .children(self.delegation_mention_notice().map(|notice| {
                crate::ui::toast("delegate-mention", theme).child(notice)
            }))
            .when_some(self.sidebar.visible_toast(), |parent, toast| {
                let revision = toast.revision;
                let finished_reply = toast.open_thread.is_some();
                let body = crate::ui::toast("undo-toast", theme)
                    .on_hover(cx.listener(move |root, hovered: &bool, _, _| {
                        if !finished_reply || !root.finish_toast_hidden() {
                            root.sidebar.set_toast_hovered(revision, *hovered);
                        }
                    }))
                    .debug_selector(|| "undo-toast".into())
                    .child(SharedString::from(toast.message.clone()))
                    .when_some(toast.open_thread.as_ref().filter(|key| self.finish_toast_has_open(key)), |body, key| {
                        let key = key.clone();
                        body.child(crate::ui::compact_button("finish-archive-open", self.label("開く"),
                            crate::ui::ButtonVariant::Secondary, false, true, theme)
                            .debug_selector(|| "finish-archive-open".into())
                            .on_click(cx.listener(move |root, _: &ClickEvent, window, cx| {
                                root.open_finish_archive_toast(&key, window, cx);
                            })))
                    })
                    .when(toast.undoable && !self.sidebar.last_undos.is_empty(), |body| {
                        body.child(command_button(cx, "thread.undo", "取り消す", theme))
                    });
                parent.child(div().w_full().flex().justify_center().py_1().child(
                    gpui::deferred(crate::ui::surface_motion(("undo-toast-motion", revision), body,
                        crate::theme::MOTION_POP, crate::theme::MOTION_SHIFT)).with_priority(crate::theme::Z_TOAST),
                ))
            })
            .children(self.resources.strained.iter().map(|(kind, text)| {
                let (command, label, id) = match kind {
                    hisyocode_core::desktop::resources::Strain::Memory => ("settings.resources", "リソース", "strain-memory"),
                    hisyocode_core::desktop::resources::Strain::Disk => ("settings.data", "データ", "strain-disk"),
                };
                let kind = *kind;
                div().py(crate::theme::SP_2).min_w_0().child(
                    crate::ui::error_banner_shell(theme)
                        .id(id)
                        .child(div().flex_1().min_w_0().child(text.clone()))
                        .child(command_button(cx, command, label, theme))
                        .child(crate::ui::icon_close_button((id, 1usize), "閉じる", theme)
                            .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                                root.dismiss_strain(kind);
                                cx.notify();
                            }))))
            }))
            .when_some(self.shown_error(), |parent, error| {
                let translated = i18n::format_error(self.fill.prefs.language, error);
                let (message, detail) = translated.split_once('\n').unwrap_or((&translated, &translated));
                let has_detail = message != detail;
                let expanded = self.expanded_error.as_ref() == Some(error);
                let error_key = error.clone();
                let caption = div().flex_1().min_w_0().child(message.to_owned());
                #[cfg(test)]
                let caption = crate::theme::hover_test::measure_label(caption, message.to_owned().into());
                let summary = crate::ui::error_banner_shell(theme)
                    .id("conversation-error")
                    .child(caption.id("conversation-error-text"))
                    .when(has_detail, |banner| banner.child(
                        crate::ui::compact_button("conversation-error-details", self.label("詳細"), crate::ui::ButtonVariant::Ghost, expanded, true, theme)
                            .debug_selector(|| "conversation-error-details".into())
                            .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                                root.expanded_error = (!expanded).then(|| error_key.clone());
                                cx.notify();
                            })),
                    ))
                    .child(crate::ui::icon_close_button("conversation-error-close", self.label("エラーを閉じる"), theme)
                        .debug_selector(|| "conversation-error-close".into())
                        .on_click(cx.listener(|root, _: &ClickEvent, _, cx| {
                            root.dismiss_shown_error();
                            root.expanded_error = None;
                            cx.notify();
                        })));
                let detail = detail.to_owned();
                let notice_top = self.composer.notice_top.clone();
                parent.child(crate::ui::surface_motion("conversation-error-motion",
                    div().py(crate::theme::SP_2).min_w_0()
                        .on_children_prepainted(move |bounds, _, _| notice_top.set(bounds.first().map(|b| b.top())))
                        .child(summary)
                        .when(has_detail && expanded, |banner| banner.child(crate::ui::error_banner_details(detail, theme))),
                    crate::theme::MOTION_BASE, crate::theme::MOTION_SHIFT))
            }), crate::theme::MOTION_BASE)
    }

    pub(in crate::root) fn render_context_chips(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = Theme::current();
        let Some(session) = self.list.selected_session() else {
            return div().id("context-chips-empty").into_any();
        };
        let mut chips: Vec<(String, String, String)> = Vec::new();
        let key = ThreadKey::of(session);
        for (index, link) in self.sidebar.store.threads.get(&key).map(|meta| meta.links.as_slice()).unwrap_or_default().iter().enumerate() {
            let kind = if link.kind == hisyocode_core::git::prlink::LinkKind::Issue { "Issue" } else { "PR" };
            let label = format!("{kind} #{}", link.number);
            let value = if link.url.is_empty() { label.clone() } else { link.url.clone() };
            chips.push((format!("chip-pr-{index}"), label, value));
        }
        if let Some(file) = self.file_view() {
            let name = file
                .path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| file.path.display().to_string());
            chips.push(("chip-file".into(), format!("ファイル {name}"), file.path.display().to_string()));
        }
        if session.cwd == self.refresh.frame.comment_cwd {
            for (index, comment) in self.refresh.frame.comments.iter()
                .take(3)
                .enumerate()
            {
                chips.push((
                    format!("chip-comment-{index}"),
                    format!("コメント {}", hisyocode_core::git::diff_comments::location_label(comment)),
                    comment.body.clone(),
                ));
            }
        }
        div()
            .id("context-chips")
            .flex()
            .flex_wrap()
            .gap_2()
            .px(crate::theme::SP_4)
            .pb(crate::theme::SP_1)
            .w_full()
            .min_w(px(0.))
            .children(chips.into_iter().map(|(id, label, value)| {
                div()
                    .id(SharedString::from(id))
                    .px_2()
                    .rounded(crate::theme::R_SM)
                    .bg(rgb(theme.bg[2]))
                    .text_color(rgb(theme.fg[1]))
                    .child(SharedString::from(label))
                    .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                        this.insert_chip(&value);
                        cx.notify();
                    }))
            }))
            .into_any()
    }

    /// 直前の操作の結果と、選択中スレッドのカードを、出す順に返す（id と本文）。
    pub fn fill_panel_items(&self) -> Vec<(&'static str, String)> {
        let selected = self.displayed_key().map(|key| key.0);
        let cards_here = self.fill.cards_for.is_some() && self.fill.cards_for == selected;
        let status = self.fill.status.clone();
        let mut items = Vec::new();
        if let Some(text) = status {
            items.push(("fill-status", text));
        }
        // 計画は本文に出さないので、選択中スレッドにあればカードに出す。
        if let Some(session) = self.list.selected_session() {
            let steps = crate::fill::selected_plan_steps(session);
            if !steps.is_empty() {
                items.push(("plan-card", hisyocode_core::session::plan_card::format(&steps)));
            }
        }
        if let Some(text) = self.fill.detail_cards.clone().filter(|_| cards_here) {
            items.push(("detail-cards", text));
        }
        items
    }

    /// 直前の操作の結果と、選択中スレッドのカード。送信欄の行とは分けて縦に積む。
    pub(in crate::root) fn render_fill_panel(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = Theme::current();
        let items = self.fill_panel_cache.get_or_init(|| self.fill_panel_items());
        if items.is_empty() {
            return div().id("fill-panel-empty").into_any();
        }
        div()
            .id("fill-panel")
            .flex()
            .flex_col()
            .gap_1()
            .px(crate::theme::SP_4)
            .pb(crate::theme::SP_1)
            .w_full()
            .min_w(px(0.))
            .max_h(px(220.))
            .overflow_y_scroll()
            .text_sm()
            .children(items.iter().map(|(id, text)| {
                let id = *id;
                let card = id == "plan-card" || id == "detail-cards";
                let row = div().id(id).min_w_0().child(session_list::stacked_text(text, theme, None));
                let row = row.when(id == "plan-card", |row| {
                    row.child(crate::ui::compact_button("plan-card-edit", "計画を編集", crate::ui::ButtonVariant::Secondary, false, true, theme)
                        .debug_selector(|| "plan-card-edit".into())
                        .on_click(cx.listener(|root, _: &gpui::ClickEvent, window, cx| {
                            root.activate_from_button("panel.plan", window, cx);
                        })))
                });
                if card {
                    row.p_2()
                        .rounded(crate::theme::R_SM)
                        .bg(rgb(theme.bg[2]))
                        .text_color(rgb(theme.fg[1]))
                } else {
                    row.text_color(rgb(theme.fg[1]))
                }
            }))
            .into_any()
    }

    fn render_suggestions(&self, cx: &mut Context<Self>) -> Option<gpui::AnyElement> {
        if self.suggestions.is_empty() {
            return None;
        }
        let theme = Theme::current();
        Some(div()
            .id("prompt-suggestions")
            .debug_selector(|| "prompt-suggestions".into())
            .flex()
            .flex_wrap()
            .flex_shrink_0()
            .gap_2()
            .px(crate::theme::SP_4)
            .pb(crate::theme::SP_1)
            .children(self.suggestions.clone().into_iter().enumerate().map(|(index, text)| {
                let command_index = index + 1;
                let mut chip = div()
                    .id(SharedString::from(format!("suggest-{index}")))
                    .occlude()
                    .px_2()
                    .rounded(crate::theme::R_SM)
                    .bg(rgb(theme.bg[2]))
                    .text_color(rgb(theme.fg[1]));
                chip = if index == 0 && self.suggestion_keys_active() {
                    chip.child(div().flex().items_center().gap(crate::theme::SP_1)
                        .child(SharedString::from(text)).child(crate::ui::kbd_badge("Tab", theme)))
                } else {
                    chip.child(SharedString::from(text))
                };
                chip
                    .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                        this.palette.query = command_index.to_string();
                        let _ = this.dispatch("prompt.use");
                        cx.notify();
                    }))
            }))
            .into_any())
    }

    pub(in crate::root) fn render_composer_popups(
        &mut self,
        width: gpui::Pixels,
        viewport_height: gpui::Pixels,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Option<gpui::AnyElement> {
        let slash = self.render_slash(viewport_height * 0.5, window, cx);
        let suggestions = (!self.new_thread.open && !self.displaying_hermes())
            .then(|| self.render_suggestions(cx)).flatten();
        if slash.is_none() && suggestions.is_none() {
            return None;
        }
        Some(div().absolute().top_0().left(crate::theme::SP_4).child(
            gpui::deferred(gpui::anchored()
                .anchor(gpui::Corner::BottomLeft)
                .snap_to_window_with_margin(crate::theme::SP_2)
                .child(
                    div()
                        .id("composer-popups")
                        .flex()
                        .flex_col()
                        .w(width)
                        .children(slash)
                        .when_some(suggestions, |popup, suggestions| {
                            popup.child(div().id("composer-suggestions").max_h(viewport_height * 0.18)
                                .overflow_y_scroll().child(suggestions))
                        }),
                ))
                .with_priority(crate::theme::Z_FLOAT),
        ).into_any())
    }
}

pub fn usage_limited(session: &Session) -> bool {
    session.turns.iter().rev().any(|turn| {
        matches!(turn.status, TurnStatus::Failed(ErrorClass::UsageLimit))
            || turn.items.iter().any(|item| {
                matches!(item, TurnItem::Error { class: ErrorClass::UsageLimit, .. })
            })
    })
}
