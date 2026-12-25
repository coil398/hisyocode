use super::*;

impl RootView {
    pub(in crate::root) fn render_schedule_dialog(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let dialog = self.schedule_ui.dialog.as_ref()?;
        if self
            .pending_confirm
            .as_ref()
            .is_some_and(|pending| pending.command == "action.trust")
        {
            return None;
        }
        let theme = Theme::current();
        let button = |id,
                      label,
                      selected,
                      action: fn(&mut RootView) -> Result<(), String>,
                      cx: &mut Context<Self>| {
            self.schedule_button(id, label, selected, action, cx)
        };
        self.schedule_ui.controls.borrow_mut().clear();
        let content = if let Some(editor) = &dialog.editor {
            self.render_schedule_editor(dialog, editor, cx)
        } else {
            div()
                .flex()
                .flex_col()
                .gap_3()
                .child(
                    button(
                        "schedule-add",
                        self.label("追加"),
                        false,
                        |root| {
                            root.edit_schedule(None);
                            Ok(())
                        },
                        cx,
                    )
                    .debug_selector(|| "schedule-add".into()),
                )
                .when(dialog.jobs.is_empty(), |view| {
                    view.child(self.label("予定はありません"))
                })
                .children(
                    dialog
                        .jobs
                        .iter()
                        .map(|job| self.render_schedule_job(dialog, job, cx)),
                )
                .child(
                    div()
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .child(self.label("実行履歴")),
                )
                .when(dialog.history.is_empty(), |view| {
                    view.child(self.label("実行履歴はありません"))
                })
                .children(
                    dialog
                        .history
                        .iter()
                        .rev()
                        .map(|run| self.render_schedule_history(run, cx)),
                )
        };
        Some(
            div()
                .id("schedule-dialog")
                .debug_selector(|| "schedule-dialog".into())
                .absolute()
                .inset_0()
                .flex()
                .items_center()
                .justify_center()
                .child(
                    crate::ui::scrim("schedule-scrim", theme)
                        .absolute()
                        .inset_0()
                        .occlude()
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(|root, _, _, cx| {
                                root.close_schedule_dialog();
                                cx.notify();
                            }),
                        ),
                )
                .child(
                    crate::ui::modal_surface(theme)
                        .id("schedule-body")
                        .occlude()
                        .w(crate::theme::SHEET_W + crate::theme::SHEET_W / 3.)
                        .max_w(gpui::relative(0.94))
                        .max_h(gpui::relative(0.9))
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .justify_between()
                                .gap_2()
                                .child(
                                    div()
                                        .font_weight(gpui::FontWeight::SEMIBOLD)
                                        .child(self.label("定期実行")),
                                )
                    .child(if dialog.editor.is_some() {
                        self.schedule_editor_button("schedule-close", self.label("閉じる"), false,
                            |root| { root.close_schedule_dialog(); Ok(()) }, cx)
                    } else {
                        button("schedule-close", self.label("閉じる"), false, |root| {
                            root.close_schedule_dialog(); Ok(())
                        }, cx)
                    }),
                        )
                        .child(dialog.project.cwd.display().to_string())
                        .when_some(self.schedule_ui.error.as_ref(), |view, error| {
                            view.child(
                                crate::ui::error_banner_shell(theme)
                                    .child(i18n::format_error(self.fill.prefs.language, error)),
                            )
                        })
                        .child(
                            div()
                                .id("schedule-content")
                                .min_h_0()
                                .overflow_y_scroll()
                                .child(content),
                        ),
                )
                .into_any_element(),
        )
    }

    fn schedule_button(
        &self,
        id: impl Into<gpui::ElementId>,
        label: impl Into<SharedString>,
        selected: bool,
        action: impl Fn(&mut RootView) -> Result<(), String> + 'static,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        crate::ui::compact_button(
            id,
            label,
            ButtonVariant::Secondary,
            selected,
            true,
            Theme::current(),
        )
        .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
            root.schedule_ui.error = action(root).err();
            cx.notify();
        }))
    }

    fn render_schedule_job(
        &self,
        dialog: &ScheduleDialog,
        job: &Job,
        cx: &mut Context<Self>,
    ) -> Div {
        let schedule = match job.spec() {
            ScheduleSpec::EveryMinutes { every_mins } => {
                format!("{every_mins} {}", self.label("分ごと"))
            }
            ScheduleSpec::Daily { hour, minute } => {
                format!("{} {hour:02}:{minute:02}", self.label("毎日"))
            }
            ScheduleSpec::Weekly {
                weekdays,
                hour,
                minute,
            } => {
                let days = weekdays
                    .into_iter()
                    .map(|day| i18n::schedule_weekday(self.fill.prefs.language, day))
                    .collect::<Vec<_>>()
                    .join(" / ");
                format!("{days} {hour:02}:{minute:02}")
            }
            ScheduleSpec::Once { at_ms } => date_time(at_ms),
        };
        let completed = job.next_ms == 0 && job.spec.is_some();
        let (kind, detail) = match job.task() {
            TaskKind::Action { action_id } => {
                let label = dialog
                    .actions
                    .iter()
                    .find(|action| action.id == action_id)
                    .map_or(action_id.as_str(), |action| action.label.as_str());
                (self.label("アクション"), label.to_owned())
            }
            TaskKind::Ai {
                provider,
                model,
                permission,
                target_thread,
                worktree,
                ..
            } => {
                let target = target_thread
                    .as_ref()
                    .map(|key| self.schedule_thread_title(key))
                    .unwrap_or_else(|| self.label("新しい会話").to_owned());
                let model = model.as_deref().unwrap_or_else(|| self.label("既定"));
                let permission = self.label(crate::composer::permission_label(
                    Some(provider.as_str()),
                    &permission,
                ));
                let worktree = if worktree { " · worktree" } else { "" };
                (
                    self.label("AI に頼む"),
                    format!(
                        "{} · {model} · {permission} · {target}{worktree}",
                        crate::live::provider_label(provider.as_str())
                    ),
                )
            }
        };
        let now_id = job.id.clone();
        let pause_id = job.id.clone();
        let edit_id = job.id.clone();
        let delete_id = job.id.clone();
        let paused = job.paused;
        let project = dialog.project.clone();
        let folder = dialog.root.clone();
        let delete_folder = folder.clone();
        let status = if completed {
            "完了"
        } else if paused {
            "一時停止中"
        } else {
            "有効"
        };
        let next = if completed {
            "—".into()
        } else {
            date_time(job.next_ms)
        };
        div()
            .flex()
            .flex_col()
            .gap_1()
            .child(
                div()
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .child(job.label().chars().take(120).collect::<String>()),
            )
            .child(format!("{kind} · {schedule} · {}", self.label(status)))
            .child(detail)
            .child(format!("{} {next}", self.label("次回実行")))
            .child(
                schedule_row()
                    .child(
                        self.schedule_button(
                            SharedString::from(format!("schedule-run-{}", job.id)),
                            self.label("今すぐ実行"),
                            false,
                            move |root| {
                                root.run_schedule_now(
                                    project.clone(),
                                    &now_id,
                                    hisyocode_core::sys::now_ms(),
                                )
                            },
                            cx,
                        )
                        .debug_selector({
                            let id = job.id.clone();
                            move || format!("schedule-run-{id}")
                        }),
                    )
                    .child(
                        self.schedule_button(
                            SharedString::from(format!("schedule-pause-{}", job.id)),
                            self.label(if paused { "再開" } else { "一時停止" }),
                            false,
                            move |root| {
                                schedule::set_paused(
                                    &root.schedule_home(),
                                    &folder,
                                    &pause_id,
                                    !paused,
                                    hisyocode_core::sys::now_ms(),
                                )?;
                                root.reload_schedule_dialog()
                            },
                            cx,
                        )
                        .debug_selector({
                            let id = job.id.clone();
                            move || format!("schedule-pause-{id}")
                        }),
                    )
                    .child(self.schedule_button(
                        SharedString::from(format!("schedule-edit-{}", job.id)),
                        self.label("編集"),
                        false,
                        move |root| {
                            root.edit_schedule(Some(&edit_id));
                            Ok(())
                        },
                        cx,
                    ))
                    .child(self.schedule_button(
                        SharedString::from(format!("schedule-delete-{}", job.id)),
                        self.label("削除"),
                        false,
                        move |root| {
                            schedule::remove(&root.schedule_home(), &delete_folder, &delete_id)?;
                            root.reload_schedule_dialog()
                        },
                        cx,
                    )),
            )
    }

    fn render_schedule_history(&self, record: &RunRecord, cx: &mut Context<Self>) -> Div {
        let status = self.label(match record.outcome {
            RunOutcome::Running => "実行中",
            RunOutcome::Unknown => "結果不明",
            RunOutcome::Queued => "キューに追加しました",
            RunOutcome::Ran => "実行しました",
            RunOutcome::Skipped => "スキップしました",
            RunOutcome::Failed => "実行できませんでした",
        });
        let reason = record
            .exit_code
            .map(|code| i18n::schedule_action_exit(self.fill.prefs.language, code))
            .or_else(|| {
                record
                    .reason
                    .as_deref()
                    .map(|reason| i18n::format_error(self.fill.prefs.language, reason))
            });
        let history_key = record.thread_key.clone();
        let reason = reason
            .map(|reason| format!(" · {reason}"))
            .unwrap_or_default();
        schedule_row()
            .child(format!(
                "{} · {} · {status}{reason}",
                date_time(record.at_ms),
                record.job_name
            ))
            .when_some(record.thread_id.clone(), |view, id| {
                view.child(
                    self.schedule_button(
                        SharedString::from(format!("schedule-history-thread-{}", record.id)),
                        self.label("会話を開く"),
                        false,
                        move |root| root.open_schedule_history_thread(&id, history_key.as_ref()),
                        cx,
                    )
                    .debug_selector({
                        let id = record.id.clone();
                        move || format!("schedule-history-thread-{id}")
                    }),
                )
            })
    }

    fn schedule_thread_title(&self, key: &ThreadKey) -> String {
        self.list.index_of(key).map_or_else(
            || key.0.clone(),
            |index| session_list::display_title(&self.list.sessions[index]).to_owned(),
        )
    }

    fn schedule_editor_button(
        &self,
        id: impl Into<gpui::ElementId>,
        label: impl Into<SharedString>,
        selected: bool,
        action: impl Fn(&mut RootView) -> Result<(), String> + 'static,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let id = id.into();
        let action: ScheduleAction = Rc::new(action);
        self.schedule_ui.controls.borrow_mut().push(ScheduleControl::Button(id.clone(), action.clone()));
        let theme = Theme::current();
        crate::ui::compact_button(
            id.clone(), label, ButtonVariant::Secondary, selected, true, theme,
        )
        .when(self.schedule_ui.focused_button.as_ref() == Some(&id), |button| {
            button.border_color(rgb(theme.ring))
        })
        .on_click(cx.listener(move |root, _: &ClickEvent, window, cx| {
            root.schedule_ui.field = None;
            root.schedule_ui.focused_button = Some(id.clone());
            root.schedule_ui.error = action(root).err();
            root.ensure_focus(cx).focus(window);
            cx.notify();
        }))
    }

    fn schedule_field(
        &self,
        editor: &Editor,
        field: ScheduleField,
        label: &'static str,
        hint: &'static str,
        cx: &mut Context<Self>,
    ) -> Div {
        self.schedule_ui.controls.borrow_mut().push(ScheduleControl::Field(field));
        div()
            .flex()
            .flex_col()
            .gap_1()
            .child(self.label(label))
            .child(
                crate::ui::input_shell(
                    ("schedule-input", field as usize),
                    self.schedule_ui.field == Some(field),
                    false,
                    Theme::current(),
                )
                .child(input_field(
                    &self.text_input,
                    InputField::Schedule(field),
                    editor.field(field),
                    self.label(hint),
                    cx,
                )),
            )
    }

    fn schedule_option(
        &self,
        id: impl Into<gpui::ElementId>,
        label: impl Into<SharedString>,
        selected: bool,
        edit: impl Fn(&mut Editor) + 'static,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        self.schedule_editor_button(
            id,
            label,
            selected,
            move |root| {
                if let Some(editor) = root.schedule_editor_mut() {
                    edit(editor);
                }
                Ok(())
            },
            cx,
        )
    }

    fn render_schedule_editor(
        &self,
        dialog: &ScheduleDialog,
        editor: &Editor,
        cx: &mut Context<Self>,
    ) -> Div {
        let timing = editor.timing;
        let changed_timing = |editor: &mut Editor, next| {
            if (editor.timing == Timing::Interval) != (next == Timing::Interval) {
                editor.time = if next == Timing::Interval {
                    "30".into()
                } else {
                    "09:00".into()
                };
            }
            editor.timing = next;
        };
        div()
            .flex()
            .flex_col()
            .gap_3()
            .child(self.schedule_field(editor, ScheduleField::Name, "予定の名前", "任意", cx))
            .child(
                schedule_row()
                    .child(self.schedule_option(
                        "schedule-task-ai",
                        self.label("AI に頼む"),
                        editor.ai,
                        |editor| editor.ai = true,
                        cx,
                    ))
                    .child(self.schedule_option(
                        "schedule-task-action",
                        self.label("アクション"),
                        !editor.ai,
                        |editor| editor.ai = false,
                        cx,
                    )),
            )
            .child(
                schedule_row().children(Timing::ALL.into_iter().enumerate().map(
                    |(index, (mode, label))| {
                        self.schedule_option(
                            ("schedule-timing", index),
                            self.label(label),
                            timing == mode,
                            move |editor| changed_timing(editor, mode),
                            cx,
                        )
                    },
                )),
            )
            .when(timing == Timing::Weekly, |view| {
                view.child(schedule_row().children(Weekday::ALL.into_iter().map(|day| {
                    self.schedule_option(
                        ("schedule-day", day as usize),
                        i18n::schedule_weekday(self.fill.prefs.language, day),
                        editor.weekdays.contains(&day),
                        move |editor| {
                            if editor.weekdays.contains(&day) {
                                editor.weekdays.retain(|value| *value != day);
                            } else {
                                editor.weekdays.push(day);
                            }
                        },
                        cx,
                    )
                })))
            })
            .when(timing == Timing::Once, |view| {
                view.child(self.schedule_field(
                    editor,
                    ScheduleField::Date,
                    "実行日",
                    "YYYY-MM-DD",
                    cx,
                ))
            })
            .child(if timing == Timing::Interval {
                self.schedule_field(editor, ScheduleField::Time, "間隔（分）", "30", cx)
            } else {
                self.schedule_field(editor, ScheduleField::Time, "時刻（ローカル）", "HH:MM", cx)
            })
            .child(div().child(self.label("予定時刻を過ぎたとき")))
            .child(
                schedule_row()
                    .child(self.schedule_option(
                        "schedule-catch-up",
                        self.label("埋め合わせ実行"),
                        editor.catch_up,
                        |editor| editor.catch_up = true,
                        cx,
                    ))
                    .child(self.schedule_option(
                        "schedule-skip",
                        self.label("スキップして記録"),
                        !editor.catch_up,
                        |editor| editor.catch_up = false,
                        cx,
                    )),
            )
            .child(if editor.ai {
                self.render_schedule_ai(dialog, editor, cx)
            } else {
                schedule_row()
                    .when(dialog.actions.is_empty(), |view| {
                        view.child(self.label("アクションはありません"))
                    })
                    .children(dialog.actions.iter().map(|action| {
                        let id = action.id.clone();
                        self.schedule_option(
                            SharedString::from(format!("schedule-action-{}", id)),
                            action.label.clone(),
                            editor.action_id == id,
                            move |editor| editor.action_id = id.clone(),
                            cx,
                        )
                    }))
            })
            .child(
                schedule_row()
                    .child(
                        self.schedule_editor_button(
                            "schedule-save",
                            self.label("保存"),
                            false,
                            |root| root.save_schedule(hisyocode_core::sys::now_ms()),
                            cx,
                        )
                        .debug_selector(|| "schedule-save".into()),
                    )
                    .child(self.schedule_editor_button(
                        "schedule-cancel",
                        self.label("キャンセル"),
                        false,
                        |root| {
                            root.cancel_schedule_editor();
                            Ok(())
                        },
                        cx,
                    )),
            )
    }

    fn render_schedule_ai(
        &self,
        dialog: &ScheduleDialog,
        editor: &Editor,
        cx: &mut Context<Self>,
    ) -> Div {
        let at = fanout_ui::Destination {
            location: dialog.project.location.clone(),
            remote: None,
        };
        let provider = editor.provider.as_str();
        let mut providers = self.fanout_providers(&at);
        if !providers.iter().any(|id| id == provider) {
            providers.push(provider.to_owned());
        }
        let location = editor
            .target_thread
            .as_ref()
            .and_then(|key| self.list.index_of(self.active_switch_key(key)))
            .and_then(|index| self.list.sessions[index].location.as_ref())
            .unwrap_or(&at.location);
        let model_choices = self.models.get(provider, location);
        let permissions = hisyocode_core::providers::mode_filter::allowed(
            hisyocode_core::providers::mode_filter::declared_for(provider).as_deref(),
        );
        let available = |session: &Session| {
            let key = ThreadKey::of(session);
            self.schedule_thread_sendable(&key)
                && self.schedule_thread_sendable(self.active_switch_key(&key))
                && self.list.index_of(self.active_switch_key(&key)).is_some()
        };
        let current = self
            .list
            .selected_session()
            .filter(|session| self.remote_selected.is_none() && available(session));
        let target = editor
            .target_thread
            .as_ref()
            .map(|key| self.schedule_thread_title(key));
        let choosing = editor.choosing_thread;
        let query = editor.conversation.to_lowercase();
        let mut view = div()
            .flex()
            .flex_col()
            .gap_2()
            .child(self.label("送り先の会話"))
            .child(
                schedule_row()
                    .child(self.schedule_option(
                        "schedule-new-thread",
                        self.label("新しい会話"),
                        target.is_none() && !choosing,
                        |editor| {
                            editor.target_thread = None;
                            editor.choosing_thread = false;
                        },
                        cx,
                    ))
                    .when_some(current, |view, session| {
                        let key = ThreadKey::of(session);
                        let selected = editor.target_thread.as_ref() == Some(&key) && !choosing;
                        view.child(self.schedule_editor_button(
                            "schedule-current-thread",
                            self.label("現在の会話"),
                            selected,
                            move |root| root.choose_schedule_thread(key.clone()),
                            cx,
                        ))
                    })
                    .child(self.schedule_editor_button(
                        "schedule-existing-thread",
                        self.label("既存の会話を選ぶ"),
                        choosing,
                        |root| {
                            if let Some(editor) = root.schedule_editor_mut() {
                                editor.choosing_thread = !editor.choosing_thread;
                            }
                            if root.schedule_editor_mut().is_some_and(|editor| editor.choosing_thread) {
                                root.focus_schedule_field(ScheduleField::Conversation);
                            }
                            Ok(())
                        },
                        cx,
                    )),
            )
            .when_some(target.clone(), |view, title| view.child(title));
        if choosing {
            view = view
                .child(self.schedule_field(
                    editor,
                    ScheduleField::Conversation,
                    "会話を検索",
                    "検索…",
                    cx,
                ))
                .child(
                    div()
                        .id("schedule-thread-options")
                        .max_h(px(160.))
                        .overflow_y_scroll()
                        .child(
                            div().flex().flex_col().gap_1().children(
                                self.list
                                    .sessions
                                    .iter()
                                    .filter(|session| session.cwd.is_some())
                                    .filter(|session| {
                                        query.is_empty()
                                            || session_list::display_title(session)
                                                .to_lowercase()
                                                .contains(&query)
                                    })
                                    .filter(|session| available(session))
                                    .filter(|session| {
                                        self.provider_switch
                                            .store
                                            .resolve_anchor(&ThreadKey::of(session))
                                            == ThreadKey::of(session)
                                    })
                                    .take(50)
                                    .map(|session| {
                                        let key = ThreadKey::of(session);
                                        self.schedule_editor_button(
                                            SharedString::from(format!(
                                                "schedule-thread-{}",
                                                key.0
                                            )),
                                            session_list::display_title(session).to_owned(),
                                            false,
                                            move |root| root.choose_schedule_thread(key.clone()),
                                            cx,
                                        )
                                    }),
                            ),
                        ),
                );
        }
        view = view.child(self.label("プロバイダー"));
        if target.is_none() && !choosing {
            view = view
                .child(schedule_row().children(providers.into_iter().map(|id| {
                    let selected = provider == id;
                    let label = crate::live::provider_label(&id).to_owned();
                    self.schedule_option(
                        SharedString::from(format!("schedule-provider-{}", id)),
                        label,
                        selected,
                        move |editor| {
                            if editor.provider.0 != id {
                                let previous = editor.provider.clone();
                                let (model, permission) = schedule_options(Some(&previous), &ProviderId(id.clone()), None, editor.permission.clone());
                                editor.provider.0 = id.clone();
                                editor.model = model.unwrap_or_default();
                                editor.permission = permission;
                            }
                        },
                        cx,
                    )
                })))
                .child(self.schedule_option(
                    "schedule-worktree",
                    self.label("worktree を作る"),
                    editor.worktree,
                    |editor| editor.worktree = !editor.worktree,
                    cx,
                ));
        } else {
            view = view.child(crate::live::provider_label(provider).to_owned());
        }
        view.child(self.schedule_field(editor, ScheduleField::Model, "モデル", "既定", cx))
            .when_some(model_choices, |view, choices| {
                view.child(
                    div()
                        .id("schedule-model-options")
                        .max_h(px(100.))
                        .overflow_y_scroll()
                        .child(schedule_row().children(choices.models.iter().map(|model| {
                            let id = model.id.clone();
                            self.schedule_option(
                                SharedString::from(format!("schedule-model-{}", id)),
                                model.display_name().to_owned(),
                                editor.model == id,
                                move |editor| editor.model = id.clone(),
                                cx,
                            )
                        }))),
                )
            })
            .child(self.label("承認方法"))
            .child(
                schedule_row().children(permissions.into_iter().enumerate().map(
                    |(index, permission)| {
                        self.schedule_option(
                            ("schedule-permission", index),
                            self.label(crate::composer::permission_label(
                                Some(provider),
                                &permission,
                            )),
                            editor.permission == permission,
                            move |editor| editor.permission = permission.clone(),
                            cx,
                        )
                    },
                )),
            )
            .child(self.schedule_field(
                editor,
                ScheduleField::Prompt,
                "依頼文",
                "依頼文を入力してください",
                cx,
            ))
    }
}
