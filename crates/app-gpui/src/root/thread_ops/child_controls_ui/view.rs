use super::*;

impl RootView {
    pub(in crate::root) fn render_child_controls_bar(
        &self,
        max_height: gpui::Pixels,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let parent = self.child_parent_key()?;
        let children = self.children();
        if children.is_empty() {
            return None;
        }
        let expanded = self.children_expanded(&parent, &children);
        let running = children.iter().filter(|child| child.running()).count();
        let review = children.iter().filter(|child| child.needs_review()).count();
        let mut summary = format!("子スレッド {} 件", children.len());
        if running > 0 {
            summary.push_str(&format!(" · 実行中 {running} 件"));
        }
        if review > 0 {
            summary.push_str(&format!(" · 要確認 {review} 件"));
        }
        let theme = Theme::current();
        let count = children.iter().map(|child| child.approvals.len()).sum();
        let card = self
            .displayed_child_approval(&children)
            .map(|(child, request)| self.render_child_approval(child, request, count, theme, cx));
        Some(
            div()
                .id("child-controls")
                .max_h(max_height)
                .overflow_y_scroll()
                .flex()
                .flex_col()
                .gap_1()
                .px(theme::SP_4)
                .pb(theme::SP_1)
                .min_w_0()
                .flex_shrink_0()
                .child(
                    div()
                        .flex()
                        .items_center()
                        .flex_wrap()
                        .gap_2()
                        .child(
                            div()
                                .flex_1()
                                .text_size(theme::TEXT_XS)
                                .text_color(rgb(theme.fg[1]))
                                .child(summary),
                        )
                        .when(
                            running > 0 || review > 0 || children.iter().any(|child| child.live() || self.child_stop_deferred(child)),
                            |row| {
                                row.child(
                                    child_button(
                                        "child-stop-all",
                                        "すべて止める",
                                        ButtonVariant::Ghost,
                                        theme,
                                    )
                                    .on_click(cx.listener(
                                        |root, _: &ClickEvent, _, cx| {
                                            let _ = root.dispatch("thread.stopChildren");
                                            cx.notify();
                                        },
                                    )),
                                )
                            },
                        )
                        .child(
                            child_button(
                                "child-toggle",
                                if expanded {
                                    "閉じる"
                                } else {
                                    "一覧を開く"
                                },
                                ButtonVariant::Ghost,
                                theme,
                            )
                            .on_click(cx.listener(
                                |root, _: &ClickEvent, _, cx| {
                                    let _ = root.dispatch("thread.toggleChildControls");
                                    cx.notify();
                                },
                            )),
                        ),
                )
                .children(card)
                .when(expanded, |bar| {
                    bar.child(
                        div().id("child-list").flex().flex_col().gap_1().children(
                            children
                                .iter()
                                .map(|child| self.render_child_row(&parent, child, theme, cx)),
                        ),
                    )
                })
                .into_any_element(),
        )
    }

    fn render_child_row(
        &self,
        parent: &ThreadKey,
        child: &Child<'_>,
        theme: Theme,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let target = &child.target;
        let open = target.clone();
        let stop = target.clone();
        let editing = self
            .child_controls
            .followup_target
            .as_ref()
            .is_some_and(|draft| &draft.parent == parent && draft.child.key == target.key);
        let followup = ChildFollowUpTarget {
            parent: parent.clone(),
            child: target.clone(),
            title: child.title.to_owned(),
        };
        let activity = child.session.and_then(latest_activity);
        div()
            .id(gpui::SharedString::from(format!(
                "child-row-{}",
                target.key.0
            )))
            .flex()
            .flex_col()
            .min_w_0()
            .gap_1()
            .child(
                div()
                    .flex()
                    .items_center()
                    .flex_wrap()
                    .gap_2()
                    .child(
                        ui::compact_button(
                            "child-title",
                            child.title.to_owned(),
                            ButtonVariant::Ghost,
                            false,
                            true,
                            theme,
                        )
                        .on_click(cx.listener(
                            move |root, _: &ClickEvent, _, cx| {
                                root.open_child(&open);
                                cx.notify();
                            },
                        )),
                    )
                    .child(
                        div()
                            .text_size(theme::TEXT_XS)
                            .text_color(rgb(theme.fg[1]))
                            .child(child.location_label.as_deref().map_or_else(|| provider_label(child.provider).to_owned(),
                                |pc| format!("{pc} · {}", provider_label(child.provider)))),
                    )
                    .child(
                        div()
                            .px(theme::SP_1)
                            .rounded(theme::R_SM)
                            .bg(rgb(theme.bg[2]))
                            .text_size(theme::TEXT_XS)
                            .text_color(rgb(theme.status_bar(child.status.tone())))
                            .child(child.status.text()),
                    )
                    .child(
                        child_button("child-followup", "追記", ButtonVariant::Ghost, theme)
                            .on_click(cx.listener(move |root, _: &ClickEvent, window, cx| {
                                if !editing {
                                    root.close_child_followup();
                                    root.child_controls
                                        .expanded_parents
                                        .insert(followup.parent.clone(), true);
                                    root.child_controls.followup_target = Some(followup.clone());
                                    if let Some(draft) = root
                                        .child_controls
                                        .failed_followup_drafts
                                        .remove(&followup.child.key)
                                    {
                                        root.child_controls.followup_draft = draft;
                                    }
                                }
                                root.clear_readonly_selection();
                                root.focus = Focus::ChildFollowUp;
                                root.ensure_focus(cx).focus(window);
                                cx.notify();
                            })),
                    )
                    .when(
                        child.running() || child.needs_review() || child.live(),
                        |row| {
                            row.child(
                                child_button("child-stop", "止める", ButtonVariant::Ghost, theme)
                                    .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                                        root.last_error = root.stop_child(&stop).err();
                                        cx.notify();
                                    })),
                            )
                        },
                    ),
            )
            .when_some(activity, |row, activity| {
                row.child(
                    div()
                        .truncate()
                        .text_size(theme::TEXT_XS)
                        .text_color(rgb(theme.fg[1]))
                        .child(activity),
                )
            })
            .children(self.render_child_queue(child, theme, cx))
            .when(editing, |row| {
                row.child(
                    div()
                        .flex()
                        .flex_col()
                        .gap_1()
                        .child(
                            ui::input_shell(
                                "child-followup-shell",
                                self.focus == Focus::ChildFollowUp,
                                true,
                                theme,
                            )
                            .child(text_input::input_field(
                                &self.text_input,
                                InputField::ChildFollowUp,
                                &self.child_controls.followup_draft,
                                "子スレッドへの追記",
                                cx,
                            )),
                        )
                        .child(
                            div()
                                .flex()
                                .justify_end()
                                .gap_1()
                                .child(
                                    child_button(
                                        "child-followup-send",
                                        "送る",
                                        ButtonVariant::Primary,
                                        theme,
                                    )
                                    .on_click(cx.listener(
                                        |root, _: &ClickEvent, _, cx| {
                                            root.last_error = root.send_child_followup().err();
                                            cx.notify();
                                        },
                                    )),
                                )
                                .child(
                                    child_button(
                                        "child-followup-close",
                                        "閉じる",
                                        ButtonVariant::Ghost,
                                        theme,
                                    )
                                    .on_click(cx.listener(
                                        |root, _: &ClickEvent, _, cx| {
                                            root.close_child_followup();
                                            cx.notify();
                                        },
                                    )),
                                ),
                        ),
                )
            })
    }

    fn render_child_queue(
        &self,
        child: &Child<'_>,
        theme: Theme,
        cx: &mut Context<Self>,
    ) -> Option<Div> {
        let key = &child.target.key;
        let queue = self.queue.threads.get(key)?;
        let first = queue.items.first()?;
        let resume_key = key.clone();
        let delete_id = first.id.clone();
        let sending = self.child_queue_sending(first);
        Some(div()
            .flex()
            .items_center()
            .gap_2()
            .child(div()
                .flex_1()
                .min_w_0()
                .truncate()
                .text_size(theme::TEXT_XS)
                .text_color(rgb(theme.fg[1]))
                .child(format!("キュー {} 件 · {}", queue.items.len(), first.text.lines().next().unwrap_or(""))))
            .when(!sending && (queue.held || !child.live()), |row| {
                row.child(child_button("child-queue-resume", "再開", ButtonVariant::Ghost, theme)
                    .on_click(cx.listener(move |root, _, _, cx| {
                        root.last_error = root.resume_child_queue(&resume_key).err();
                        cx.notify();
                    })))
            })
            .when(!sending, |row| {
                row.child(child_button("child-queue-delete", "削除", ButtonVariant::Ghost, theme)
                    .on_click(cx.listener(move |root, _, _, cx| {
                        root.last_error = root.remove_queue_item(&delete_id).err();
                        cx.notify();
                    })))
            }))
    }

    fn render_child_approval(
        &self,
        child: &Child<'_>,
        request: &ApprovalRequest,
        count: usize,
        theme: Theme,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let target = &child.target;
        let open = target.clone();
        let key = (Self::child_approval_key(target), request.id.clone());
        let index = self.input_answers.get(&key).map_or(0, BTreeMap::len);
        let is_input = matches!(request.kind, ApprovalKind::UserInput { .. });
        let mut question = None;
        let body = match &request.kind {
            ApprovalKind::Command { command, .. } => {
                format!("コマンド  {}", super::super::approval_command_label(command))
            }
            ApprovalKind::FileChange { summary, .. } => format!("ファイル  {summary}"),
            ApprovalKind::Permissions { summary } => format!("権限  {summary}"),
            ApprovalKind::Other { summary } => summary.clone(),
            ApprovalKind::UserInput { prompt, questions } => {
                question = questions.get(index);
                question.map_or_else(
                    || prompt.clone(),
                    |question| {
                        let step = if questions.len() > 1 {
                            format!("{}/{}  ", index + 1, questions.len())
                        } else {
                            String::new()
                        };
                        format!("{step}{}  {}", question.header, question.question)
                    },
                )
            }
        };
        let heading = format!(
            "子「{}」の{}",
            child.title,
            if is_input { "質問" } else { "確認" }
        );
        let mut card = div()
            .id("child-approval")
            .flex()
            .px(theme::SP_3)
            .py(theme::SP_3)
            .rounded(theme::R_LG)
            .bg(rgb(theme.card))
            .border_1()
            .border_color(rgb(theme.warn))
            .debug_selector(|| "child-approval".into())
            .flex_col()
            .items_start()
            .gap_2()
            .w_full()
            .min_w_0()
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .w_full()
                    .min_w_0()
                    .child(ui::icon(ui::Icon::ShieldAlert, theme::SP_4, theme.warn))
                    .child(
                        div()
                            .flex_1()
                            .truncate()
                            .text_color(rgb(theme.fg[0]))
                            .child(heading),
                    )
                    .when(count > 1, |row| row.child(format!("ほか {} 件", count - 1)))
                    .child(
                        child_button("child-approval-open", "開く", ButtonVariant::Ghost, theme)
                            .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                                root.open_child(&open);
                                cx.notify();
                            })),
                    ),
            )
            .child(
                div()
                    .id("child-approval-body")
                    .max_h(px(88.))
                    .overflow_y_scroll()
                    .w_full()
                    .min_w_0()
                    .px(theme::SP_2)
                    .py(theme::SP_1)
                    .rounded(theme::R_SM)
                    .bg(rgb(theme.log))
                    .text_color(rgb(theme.fg[0]))
                    .text_size(theme::TEXT_XS)
                    .font_family(theme::font_mono())
                    .when_some(
                        match &request.kind {
                            ApprovalKind::Command { command, .. } => Some(command.clone()),
                            _ => None,
                        },
                        |body, command| body.tooltip(theme::tooltip(command)),
                    )
                    .child(crate::session_list::stacked_text(&body, theme, None)),
            )
            .when_some(request.reason.clone(), |card, reason| {
                card.child(
                    div()
                        .text_size(theme::TEXT_XS)
                        .text_color(rgb(theme.fg[1]))
                        .child(reason),
                )
            })
            .when_some(request.diff.as_deref(), |card, diff| {
                card.child(
                    div()
                        .id("child-approval-diff")
                        .max_h(px(220.))
                        .overflow_y_scroll()
                        .w_full()
                        .min_w_0()
                        .rounded(theme::R_SM)
                        .bg(rgb(theme.log))
                        .text_color(rgb(theme.fg[0]))
                        .font_family(theme::font_mono())
                        .text_size(theme::TEXT_XS)
                        .child(ui::HorizontalScroll::new("child-approval-diff-lines", theme).content(
                            div().flex().flex_col().children(diff.lines().map(|line| {
                            div()
                                .px(theme::SP_2)
                                .whitespace_nowrap()
                                .when(line.starts_with('+'), |row| {
                                    row.bg(Theme::mix(theme.success, theme.card, 13))
                                })
                                .when(line.starts_with('-'), |row| {
                                    row.bg(Theme::mix(theme.danger, theme.card, 13))
                                })
                                .when(line.starts_with("@@"), |row| {
                                    row.text_color(rgb(theme.fg[1]))
                                })
                                .child(line.to_owned())
                            })),
                        )),
                )
            });
        let mut actions = div().flex().w_full().flex_wrap().justify_end().gap_1();
        if is_input {
            if let Some(question) = question {
                let selected = self.input_choices.get(&key).filter(|(at, _)| *at == index);
                card = card.children(question.options.iter().enumerate().map(|(option, value)| {
                    let id = request.id.clone();
                    let target = target.clone();
                    ui::choice_row(
                        ("child-question-option", option),
                        value.label.clone(),
                        value.description.clone(),
                        selected.is_some_and(|(_, chosen)| chosen.contains(&option)),
                        theme,
                    )
                    .on_click(cx.listener(
                        move |root, _: &ClickEvent, _, cx| {
                            root.last_error =
                                root.choose_child_answer(&target, &id, index, option).err();
                            cx.notify();
                        },
                    ))
                }));
            }
            let target_matches = self.child_controls.answer_target.as_ref() == Some(&key);
            let draft = if target_matches {
                self.child_controls.answer_draft.as_str()
            } else {
                ""
            };
            card = card.child(
                ui::input_shell(
                    "child-answer-shell",
                    target_matches && self.focus == Focus::ChildApprovalAnswer,
                    true,
                    theme,
                )
                .w_full()
                .child(text_input::child_answer_field(
                    &self.text_input,
                    draft,
                    question.is_some_and(|question| question.is_secret),
                    cx,
                )),
            );
            let target = target.clone();
            let id = request.id.clone();
            actions = actions.child(
                child_button(
                    "child-answer-send",
                    "回答を送る",
                    ButtonVariant::Primary,
                    theme,
                )
                .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                    root.last_error = root.answer_child(&target, &id, None).err();
                    cx.notify();
                })),
            );
        }
        let decisions = if is_input {
            &[(
                ApprovalDecision::Decline,
                "child-answer-skip",
                "スキップ",
                ButtonVariant::Ghost,
            )][..]
        } else {
            &[
                (
                    ApprovalDecision::Decline,
                    "child-approval-deny",
                    "拒否",
                    ButtonVariant::Danger,
                ),
                (
                    ApprovalDecision::AcceptForSession,
                    "child-approval-always",
                    "常に許可",
                    ButtonVariant::Ghost,
                ),
                (
                    ApprovalDecision::Accept,
                    "child-approval-allow",
                    "今回だけ許可",
                    ButtonVariant::Primary,
                ),
            ]
        };
        card.child(
            actions.children(
                decisions
                    .iter()
                    .map(|&(decision, button_id, label, variant)| {
                        let target = child.target.clone();
                        let id = request.id.clone();
                        child_button(button_id, label, variant, theme).on_click(cx.listener(
                            move |root, _: &ClickEvent, _, cx| {
                                root.last_error =
                                    root.decide_child_approval(&target, &id, decision).err();
                                cx.notify();
                            },
                        ))
                    }),
            ),
        )
    }
}

fn child_button(
    id: &'static str,
    label: &'static str,
    variant: ButtonVariant,
    theme: Theme,
) -> Stateful<Div> {
    ui::compact_button(id, label, variant, false, true, theme).debug_selector(move || id.into())
}
