use super::*;

impl RootView {
    fn work_split_button(
        &self,
        id: impl Into<ElementId>,
        label: &'static str,
        selected: bool,
        enabled: bool,
        cx: &mut Context<Self>,
        action: impl Fn(&mut Self) -> Result<(), String> + 'static,
    ) -> gpui::Stateful<gpui::Div> {
        ui::compact_button(
            id,
            self.label(label),
            ButtonVariant::Secondary,
            selected,
            enabled,
            Theme::current(),
        )
        .on_click(cx.listener(move |root, _, window, cx| {
            if enabled {
                if let Err(error) = action(root) {
                    if let Some(editor) = &mut root.work_splits.editor {
                        editor.error = Some(error);
                    } else {
                        let _ = root.thread_failed(root.displayed_key(), error);
                    }
                }
                root.ensure_focus(cx).focus(window);
                cx.notify();
            }
        }))
    }

    pub(in crate::root) fn render_work_splits(
        &self,
        max_height: Pixels,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let parent = self.displayed_key().filter(|_| !self.displaying_hermes())?;
        let mut plans = self
            .work_splits
            .plans
            .values()
            .filter(|plan| plan.parent == parent)
            .peekable();
        plans.peek()?;
        Some(
            div()
                .id("work-splits")
                .px(theme::SP_4)
                .py(theme::SP_1)
                .max_h(max_height)
                .overflow_y_scroll()
                .flex()
                .flex_col()
                .gap_1()
                .children(plans.map(|plan| self.render_work_split_card(plan, cx)))
                .into_any_element(),
        )
    }

    fn render_work_split_card(&self, plan: &Plan, cx: &mut Context<Self>) -> impl IntoElement {
        let id = plan.id.clone();
        let settled = plan.settled();
        let label = if !plan.started {
            "下書き"
        } else if settled {
            "作業分割の結果"
        } else {
            "作業分割の進行"
        };
        let mut card = div()
            .id(SharedString::from(format!("work-split-{}", plan.id)))
            .debug_selector(|| "work-split-card".into())
            .flex()
            .flex_col()
            .gap_1()
            .text_size(theme::TEXT_SM)
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap_2()
                    .child(theme::single_line(self.label(label)))
                    .child(div().child(plan.request.lines().next().unwrap_or_default().to_owned())),
            );
        if !plan.started {
            return card.child(self.work_split_button(
                SharedString::from(format!("work-split-edit-{id}")),
                "編集",
                false,
                true,
                cx,
                move |root| root.open_work_split(Some(id.clone())),
            ));
        }
        if plan.can_stop() {
            card = card.child(
                div().child(
                    self.work_split_button(
                        SharedString::from(format!("work-split-stop-{id}")),
                        "中断",
                        false,
                        true,
                        cx,
                        move |root| root.stop_work_split(&id),
                    )
                    .debug_selector(|| "work-split-stop".into()),
                ),
            );
        }
        let mut steps: Vec<_> = plan.steps.iter().enumerate().collect();
        steps.sort_by_key(|(_, step)| step.assignment.order);
        card.children(steps.into_iter().map(|(index, step)| {
            let ticket = Ticket::for_step(plan, index);
            let retry = matches!(step.state, State::Failed | State::Stopped)
                && !self.work_splits.launching.contains_key(&ticket)
                && !self.work_splits.watching.contains(&ticket);
            let mut row = div()
                .flex()
                .flex_wrap()
                .items_center()
                .gap_2()
                .child(format!(
                    "{}. {} · {} · {}",
                    step.assignment.order,
                    step.assignment.title,
                    step.assignment.assignee(),
                    self.label(step.state.label())
                ));
            if let Some(key) = &step.child {
                let key = key.clone();
                row = row.child(self.work_split_button(
                    (
                        SharedString::from(format!("work-split-child-{}", plan.id)),
                        index,
                    ),
                    "子スレッドを開く",
                    false,
                    true,
                    cx,
                    move |root| {
                        root.open_work_split_child(&key);
                        Ok(())
                    },
                ));
            }
            if retry {
                row = row.child(self.work_split_button(
                    (
                        SharedString::from(format!("work-split-retry-{}", plan.id)),
                        index,
                    ),
                    "担当を再実行",
                    false,
                    true,
                    cx,
                    move |root| root.retry_work_split_step(ticket.clone()),
                ));
            }
            div().flex().flex_col().gap_1().child(row).when_some(
                step.result.as_ref(),
                |row, result| {
                    let text = if step.state == State::Failed {
                        hisyocode_core::i18n::format_error(self.fill.prefs.language, result)
                    } else {
                        result.clone()
                    };
                    row.child(
                        div()
                            .id(("work-split-result", index))
                            .debug_selector(|| "work-split-result".into())
                            .text_size(theme::TEXT_XS)
                            .child(text),
                    )
                },
            )
        }))
    }

    pub(in crate::root) fn render_work_split_editor(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let editor = self.work_splits.editor.as_ref()?;
        let theme = Theme::current();
        let enabled = !editor.proposal;
        let field = |field, label, cx: &mut Context<Self>| {
            div()
                .flex()
                .flex_col()
                .gap_1()
                .child(theme::single_line(self.label(label)))
                .child(
                    ui::input_shell(
                        SharedString::from(format!("split-{field:?}")),
                        editor.field == field,
                        false,
                        theme,
                    )
                    .px(theme::SP_2)
                    .py(theme::SP_1)
                    .child(input_field(
                        &self.text_input,
                        InputField::WorkSplit(field),
                        editor.text(field),
                        self.label(label),
                        cx,
                    )),
                )
        };
        let mut body = div()
            .id("work-split-fields")
            .overflow_y_scroll()
            .flex()
            .flex_col()
            .gap_3()
            .min_h_0()
            .child(field(Field::Request, "元の依頼", cx))
            .child(div().child(self.work_split_button(
                "work-split-propose",
                if enabled {
                    "秘書に分割案を頼む"
                } else {
                    "分割案を作成中…"
                },
                false,
                enabled,
                cx,
                Self::propose_work_split,
            )))
            .child(field(Field::Instructions, "共通の指示", cx))
            .child(self.label("同じ順番の作業は並行して進みます。"));
        for (index, step) in editor.plan.steps.iter().enumerate() {
            let item = &step.assignment;
            let destination = Destination {
                remote: item.remote.clone(),
                location: if item.remote == editor.parent_destination.remote {
                    editor.parent_destination.location.clone()
                } else {
                    Location::Native
                },
            };
            let mut providers = self.fanout_providers(&destination);
            if !providers.contains(&item.provider.0) {
                providers.insert(0, item.provider.0.clone());
            }
            let mut provider_buttons = div()
                .flex()
                .flex_wrap()
                .items_center()
                .gap_1()
                .child(self.label("担当"));
            for (i, name) in providers.into_iter().enumerate() {
                let selected = item.provider.0 == name;
                let mut button = ui::compact_button(
                    (
                        SharedString::from(format!("work-split-provider-{index}")),
                        i,
                    ),
                    crate::live::provider_label(&name).to_owned(),
                    ButtonVariant::Secondary,
                    selected,
                    enabled,
                    theme,
                );
                if enabled {
                    button = button.on_click(cx.listener(move |root, _, _, cx| {
                        let Some(editor) = &mut root.work_splits.editor else {
                            return;
                        };
                        let item = &mut editor.plan.steps[index].assignment;
                        if item.provider.0 != name {
                            item.provider.0.clone_from(&name);
                            item.model = None;
                        }
                        cx.notify();
                    }));
                }
                provider_buttons = provider_buttons.child(button);
            }
            let mut pcs = div()
                .flex()
                .flex_wrap()
                .items_center()
                .gap_1()
                .child(self.label("実行先"));
            let connected = self
                .remotes
                .iter()
                .filter(|pc| pc.connected() || item.remote.as_ref() == Some(&pc.remote.id));
            for (i, (id, name)) in std::iter::once((None, self.label("この PC").to_owned()))
                .chain(connected.map(|pc| (Some(pc.remote.id.clone()), pc.remote.name.clone())))
                .enumerate()
            {
                let mut button = ui::compact_button(
                    (SharedString::from(format!("work-split-pc-{index}")), i),
                    name,
                    ButtonVariant::Secondary,
                    item.remote == id,
                    enabled,
                    theme,
                );
                if enabled {
                    button = button.on_click(cx.listener(move |root, _, _, cx| {
                        let Some(editor) = &mut root.work_splits.editor else {
                            return;
                        };
                        let item = &mut editor.plan.steps[index].assignment;
                        if item.remote != id {
                            item.remote.clone_from(&id);
                            item.model = None;
                            item.folder = None;
                        }
                        cx.notify();
                    }));
                }
                pcs = pcs.child(button);
            }
            body = body.child(
                div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .p(theme::SP_2)
                    .child(field(Field::Title(index), "タイトル", cx))
                    .child(field(Field::Task(index), "依頼内容", cx))
                    .child(field(Field::Order(index), "順番", cx))
                    .child(pcs)
                    .child(provider_buttons)
                    .child(field(Field::Model(index), "モデル（任意）", cx))
                    .child(field(Field::Folder(index), "フォルダ（任意）", cx))
                    .child(div().child(self.work_split_button(
                        ("work-split-remove", index),
                        "作業を削除",
                        false,
                        enabled,
                        cx,
                        move |root| {
                            if let Some(editor) = &mut root.work_splits.editor {
                                editor.orders.remove(index);
                                editor.plan.steps.remove(index);
                                editor.field = Field::Instructions;
                                root.reset_work_split_input();
                            }
                            Ok(())
                        },
                    ))),
            );
        }
        body = body.child(div().child(self.work_split_button(
            "work-split-add",
            "作業を追加",
            false,
            enabled,
            cx,
            |root| {
                if let Some(editor) = &mut root.work_splits.editor {
                    editor.add_step();
                }
                Ok(())
            },
        )));
        let footer = div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap_2()
            .child(self.work_split_button(
                "work-split-close",
                "閉じる",
                false,
                true,
                cx,
                |root| {
                    root.close_work_split();
                    Ok(())
                },
            ))
            .child(self.work_split_button(
                "work-split-save",
                "下書きを保存",
                false,
                enabled,
                cx,
                |root| root.confirm_work_split(false),
            ))
            .child(
                self.work_split_button(
                    "work-split-start",
                    "作業を開始",
                    false,
                    enabled,
                    cx,
                    |root| root.confirm_work_split(true),
                )
                .debug_selector(|| "work-split-start".into()),
            );
        Some(
            div()
                .id("work-split-editor")
                .debug_selector(|| "work-split-editor".into())
                .absolute()
                .inset_0()
                .p(theme::SP_4)
                .flex()
                .items_center()
                .justify_center()
                .child(
                    ui::scrim("work-split-scrim", theme)
                        .absolute()
                        .inset_0()
                        .occlude(),
                )
                .child(
                    ui::modal_surface(theme)
                        .w(px(640.))
                        .max_w_full()
                        .max_h_full()
                        .overflow_hidden()
                        .text_size(theme::TEXT_SM)
                        .child(
                            div()
                                .text_size(theme::TEXT_LG)
                                .child(self.label(work_split::TITLE)),
                        )
                        .child(body)
                        .when_some(editor.error.as_ref(), |surface, error| {
                            surface.child(ui::error_banner_shell(theme).child(
                                hisyocode_core::i18n::format_error(self.fill.prefs.language, error),
                            ))
                        })
                        .child(footer),
                )
                .into_any_element(),
        )
    }
}
