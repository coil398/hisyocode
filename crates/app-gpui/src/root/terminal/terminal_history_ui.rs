use gpui::{AnyElement, ScrollStrategy, Task, UniformListScrollHandle};
use hisyocode_core::{
    event_replay,
    terminal_history::{self, MessageRole, PreviewMessage, TerminalConversation},
};

use super::*;
use crate::{theme, ui};

pub(in crate::root) const COMMAND: &str = "thread.importTerminal";
pub(in crate::root) const LABEL: &str = "端末の会話を探して続ける";

#[derive(Default)]
enum Work {
    #[default]
    Idle,
    Discover,
    Import(TerminalConversation),
}

pub(in crate::root) struct TerminalHistoryUi {
    return_focus: Focus,
    pub(in crate::root) query: String,
    provider: Option<ProviderId>,
    items: Vec<TerminalConversation>,
    matches: Vec<usize>,
    selected: usize,
    scroll: UniformListScrollHandle,
    preview_scroll: gpui::ScrollHandle,
    preview: Option<Result<Vec<PreviewMessage>, String>>,
    preview_task: Option<Task<()>>,
    pending: Work,
    task: Option<Task<()>>,
    importing: bool,
    error: Option<String>,
}

impl TerminalHistoryUi {
    fn selected(&self) -> Option<&TerminalConversation> {
        self.selected_index().map(|index| &self.items[index])
    }

    fn selected_index(&self) -> Option<usize> {
        self.matches.get(self.selected).copied()
    }

    fn refilter(&mut self) {
        let previous = self.selected_index();
        self.matches = terminal_history::filter(&self.items, &self.query, self.provider.clone());
        self.selected = 0;
        self.selection_changed(previous);
    }

    fn select(&mut self, index: usize) {
        let previous = self.selected_index();
        self.selected = index.min(self.matches.len().saturating_sub(1));
        self.selection_changed(previous);
    }

    fn selection_changed(&mut self, previous: Option<usize>) {
        self.scroll
            .scroll_to_item(self.selected, ScrollStrategy::Top);
        if self.selected_index() != previous {
            self.preview = None;
            self.preview_task = None;
            if !self.importing {
                self.error = None;
            }
            self.preview_scroll.set_offset(gpui::point(px(0.), px(0.)));
        }
    }

    fn busy(&self) -> bool {
        self.task.is_some() || !matches!(self.pending, Work::Idle)
    }
}

impl RootView {
    pub(in crate::root) fn open_terminal_history(&mut self) {
        if self.terminal_history.is_some() {
            return;
        }
        let return_focus = if self.focus == Focus::Palette {
            Focus::Composer
        } else {
            self.focus
        };
        self.palette.close();
        self.focus_composer();
        self.leave_fullscreen_terminal();
        self.terminal_history = Some(TerminalHistoryUi {
            return_focus,
            query: String::new(),
            provider: None,
            items: Vec::new(),
            matches: Vec::new(),
            selected: 0,
            scroll: UniformListScrollHandle::new(),
            preview_scroll: gpui::ScrollHandle::new(),
            preview: None,
            preview_task: None,
            pending: Work::Discover,
            task: None,
            importing: false,
            error: None,
        });
    }

    fn close_terminal_history(&mut self) {
        if let Some(dialog) = self.terminal_history.take() {
            self.focus = if self.settings.open {
                Focus::Settings
            } else {
                dialog.return_focus
            };
        }
    }

    pub(in crate::root) fn edit_terminal_history_query(&mut self, query: String) {
        if let Some(dialog) = &mut self.terminal_history {
            dialog.query = query;
            dialog.refilter();
        }
    }

    pub(in crate::root) fn terminal_history_key(&mut self, key: &str) {
        if self.is_composing() && matches!(key, "enter" | "escape") {
            return;
        }
        if key == "escape" {
            self.close_terminal_history();
            return;
        }
        let Some(dialog) = &mut self.terminal_history else {
            return;
        };
        match key {
            "up" => dialog.select(dialog.selected.saturating_sub(1)),
            "down" => dialog.select(dialog.selected + 1),
            "enter" if !dialog.busy() => {
                if let Some(item) = dialog.selected().cloned() {
                    dialog.error = None;
                    dialog.importing = true;
                    dialog.pending = Work::Import(item);
                }
            }
            _ => {}
        }
    }

    pub(in crate::root) fn drive_terminal_history(&mut self, cx: &mut Context<Self>) {
        let Some(dialog) = &mut self.terminal_history else {
            return;
        };
        if matches!(dialog.pending, Work::Idle) {
            if dialog.busy() || dialog.preview.is_some() || dialog.preview_task.is_some() {
                return;
            }
            let Some(item) = dialog.selected().cloned() else {
                return;
            };
            dialog.preview_task = Some(cx.spawn(async move |this, cx| {
                let result = cx
                    .background_executor()
                    .spawn(async move { terminal_history::load_preview(&item) })
                    .await;
                let _ = this.update(cx, |root, cx| {
                    if let Some(dialog) = &mut root.terminal_history {
                        dialog.preview_task = None;
                        dialog.preview = Some(result);
                        cx.notify();
                    }
                });
            }));
            return;
        }
        let home = self
            .term_base
            .clone()
            .unwrap_or_else(|| self.refresh_home());
        let supervisor = self.live.supervisor_handle();
        let Some(dialog) = &mut self.terminal_history else {
            return;
        };
        dialog.task = match std::mem::take(&mut dialog.pending) {
            Work::Idle => return,
            Work::Discover => Some(cx.spawn(async move |this, cx| {
                let items = cx
                    .background_executor()
                    .spawn(async move { terminal_history::discover_at(&home) })
                    .await;
                let _ = this.update(cx, |root, cx| {
                    if let Some(dialog) = &mut root.terminal_history {
                        dialog.task = None;
                        dialog.items = items;
                        dialog.matches.clear();
                        dialog.preview = None;
                        dialog.preview_task = None;
                        dialog.refilter();
                        cx.notify();
                    }
                });
            })),
            Work::Import(item) => Some(cx.spawn(async move |this, cx| {
                let result = cx
                    .background_executor()
                    .spawn(async move {
                        let thread = supervisor.ok_or("会話を取り込めませんでした")?
                            .import_terminal_history(&home, &item)?;
                        let events = hisyocode_core::events::load(&home, &thread)
                            .map_err(|error| format!("会話を開けませんでした（{error}）"))?;
                        let meta = event_replay::load_meta(&home, &thread);
                        let mut session =
                            event_replay::session_from_events(&thread, meta.as_ref(), &events);
                        session.id.0 = thread;
                        Ok::<_, String>(session)
                    })
                    .await;
                let _ = this.update(cx, |root, cx| {
                    if root.terminal_history.is_none() {
                        return;
                    }
                    match result {
                        Ok(session) => {
                            root.terminal_history = None;
                            root.close_settings();
                            let key = ThreadKey::of(&session);
                            if root.list.index_of(&key).is_none() {
                                let mut summary = session_list::session_metadata(&session);
                                summary.title.clone_from(&session.title);
                                summary.started_at = session.started_at;
                                summary.updated_at = session.updated_at;
                                root.list.push(summary);
                            }
                            root.select_key(&key);
                            root.refresh.last_connection_selection = root.selected_key();
                            if root.selected_key().as_ref() == Some(&key) {
                                root.list.set_detail(session);
                            }
                            root.show_conversation();
                            root.focus_composer();
                        }
                        Err(error) => {
                            if let Some(dialog) = &mut root.terminal_history {
                                dialog.task = None;
                                dialog.importing = false;
                                dialog.error = Some(error);
                            }
                        }
                    }
                    cx.notify();
                });
            })),
        };
    }

    pub(in crate::root) fn render_terminal_history(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let dialog = self.terminal_history.as_ref()?;
        let theme = Theme::current();
        let busy = dialog.busy();
        let now = hisyocode_core::storage::now_ms();
        let selected = dialog.selected();
        let label = if selected.is_some_and(|item| item.imported_thread_id.is_some()) {
            "この会話を開く"
        } else {
            "この会話を取り込んで続ける"
        };

        let reload = ui::compact_button(
            "terminal-history-reload",
            "再読み込み",
            ButtonVariant::Secondary,
            false,
            !busy,
            theme,
        )
        .on_click(cx.listener(move |root, _, _, cx| {
            if let Some(dialog) = root
                .terminal_history
                .as_mut()
                .filter(|dialog| !dialog.busy())
            {
                dialog.error = None;
                dialog.pending = Work::Discover;
                cx.notify();
            }
        }));
        let chips = div().flex().flex_wrap().gap(theme::SP_1).children(
            std::iter::once(None)
                .chain(terminal_history::PROVIDERS.iter().copied().map(Some))
                .enumerate()
                .map(|(index, provider)| {
                    let label = provider.map_or("すべて", crate::live::provider_label);
                    ui::compact_button(
                        ("terminal-history-provider", index),
                        label,
                        ButtonVariant::Secondary,
                        provider == dialog.provider.as_ref().map(ProviderId::as_str),
                        true,
                        theme,
                    )
                    .on_click(cx.listener(move |root, _, _, cx| {
                        if let Some(dialog) = &mut root.terminal_history {
                            dialog.provider = provider.map(|id| ProviderId(id.into()));
                            dialog.refilter();
                            cx.notify();
                        }
                    }))
                }),
        );
        let rows = gpui::uniform_list(
            "terminal-history-rows",
            dialog.matches.len(),
            cx.processor(move |root, range: std::ops::Range<usize>, _, cx| {
                let Some(dialog) = &root.terminal_history else {
                    return Vec::new();
                };
                range
                    .filter_map(|index| {
                        let item = dialog.matches.get(index).map(|&i| &dialog.items[i])?;
                        let folder = item
                            .cwd
                            .file_name()
                            .unwrap_or(item.cwd.as_os_str())
                            .to_string_lossy()
                            .into_owned();
                        let when = hisyocode_core::session::relative_time(item.updated_at, now);
                        let details = [
                            Some(crate::live::provider_label(item.provider.as_str())),
                            Some(folder.as_str()),
                            item.branch.as_deref(),
                            Some(when.as_str()),
                            item.imported_thread_id.as_ref().map(|_| "一覧にあり"),
                        ]
                        .into_iter()
                        .flatten()
                        .collect::<Vec<_>>()
                        .join(" · ");
                        Some(
                            ui::button_shell(
                                ("terminal-history-row", index),
                                ButtonVariant::Ghost,
                                index == dialog.selected,
                                true,
                                theme,
                            )
                            .debug_selector(move || format!("terminal-history-row-{index}").into())
                            .w_full()
                            .h(theme::SP_12)
                            .px(theme::SP_2)
                            .flex_col()
                            .items_start()
                            .justify_center()
                            .overflow_hidden()
                            .child(div().w_full().truncate().child(item.title.clone()))
                            .child(
                                div()
                                    .w_full()
                                    .truncate()
                                    .text_size(theme::TEXT_XS)
                                    .child(details),
                            )
                            .on_click(cx.listener(
                                move |root, _, window, cx| {
                                    if let Some(dialog) = &mut root.terminal_history {
                                        dialog.select(index);
                                    }
                                    root.ensure_focus(cx).focus(window);
                                    cx.notify();
                                },
                            )),
                        )
                    })
                    .collect()
            }),
        )
        .track_scroll(dialog.scroll.clone())
        .w_full()
        .h_full();

        let preview = selected.map(|item| {
            let metadata = [
                Some(crate::live::provider_label(item.provider.as_str()).to_owned()),
                Some(crate::live::location_label(&item.location)),
                item.branch.clone(),
                item.model.clone(),
                Some(format!(
                    "{} {}",
                    hisyocode_core::sys::local_date(item.updated_at),
                    hisyocode_core::sys::local_clock(item.updated_at)
                )),
            ]
            .into_iter()
            .flatten()
            .collect::<Vec<_>>()
            .join(" · ");
            let messages = match &dialog.preview {
                Some(Ok(messages)) => messages.as_slice(),
                _ => &[],
            };
            div()
                .flex()
                .flex_col()
                .gap(theme::SP_3)
                .child(
                    div()
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .child(item.title.clone()),
                )
                .child(div().text_size(theme::TEXT_SM).child(metadata))
                .child(
                    div()
                        .text_size(theme::TEXT_SM)
                        .child(item.cwd.display().to_string()),
                )
                .when(dialog.preview.is_none() && !dialog.importing, |preview| {
                    preview.child("やり取りを読み込んでいます…")
                })
                .children(
                    dialog
                        .preview
                        .as_ref()
                        .and_then(|result| result.as_ref().err())
                        .map(|error| ui::error_banner_shell(theme).child(error.clone())),
                )
                .children(messages.iter().enumerate().map(|(index, message)| {
                    let role = match message.role {
                        MessageRole::User => "自分",
                        MessageRole::Assistant => {
                            crate::live::provider_label(item.provider.as_str())
                        }
                    };
                    div()
                        .id(("terminal-history-message", index))
                        .debug_selector(move || format!("terminal-history-message-{index}").into())
                        .flex()
                        .flex_col()
                        .gap(theme::SP_1)
                        .child(
                            div()
                                .text_size(theme::TEXT_XS)
                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                .child(role.to_owned()),
                        )
                        .child(
                            div()
                                .text_size(theme::TEXT_SM)
                                .whitespace_normal()
                                .child(message.text.clone()),
                        )
                }))
        });

        let surface = ui::modal_surface(theme)
            .id("terminal-history-modal")
            .debug_selector(|| "terminal-history-modal".into())
            .occlude()
            .w(theme::DIALOG_W + theme::SHEET_W)
            .max_w_full()
            .h(theme::DIALOG_W)
            .max_h_full()
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(theme::SP_2)
                    .child(
                        div()
                            .text_size(theme::TEXT_LG)
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .child(LABEL),
                    )
                    .child(reload),
            )
            .child(
                ui::input_shell("terminal-history-search", true, false, theme)
                    .flex()
                    .items_center()
                    .h(theme::CONTROL_H)
                    .px(theme::SP_2)
                    .child(input_field(
                        &self.text_input,
                        InputField::TerminalHistory,
                        &dialog.query,
                        "タイトル・フォルダ・ブランチで絞り込み",
                        cx,
                    )),
            )
            .child(chips)
            .when(busy && !dialog.importing, |surface| {
                surface.child("端末の履歴を読み込んでいます…")
            })
            .when(dialog.importing, |surface| {
                surface.child("会話を開いています…")
            })
            .when(!busy && dialog.matches.is_empty(), |surface| {
                surface.child("見つかった会話はありません")
            })
            .children(dialog.error.as_ref().map(|error| {
                ui::error_banner_shell(theme)
                    .id("terminal-history-error")
                    .debug_selector(|| "terminal-history-error".into())
                    .child(error.clone())
            }))
            .child(
                div()
                    .flex()
                    .flex_1()
                    .min_h_0()
                    .gap(theme::SP_3)
                    .child(div().flex_1().min_w_0().child(rows))
                    .child(
                        div()
                            .id("terminal-history-preview")
                            .debug_selector(|| "terminal-history-preview".into())
                            .flex_1()
                            .min_w_0()
                            .overflow_y_scroll()
                            .track_scroll(&dialog.preview_scroll)
                            .children(preview),
                    ),
            )
            .child(
                div()
                    .flex()
                    .justify_end()
                    .gap(theme::SP_2)
                    .child(
                        ui::compact_button(
                            "terminal-history-close",
                            "閉じる",
                            ButtonVariant::Secondary,
                            false,
                            true,
                            theme,
                        )
                        .on_click(cx.listener(|root, _, window, cx| {
                            root.close_terminal_history();
                            root.ensure_focus(cx).focus(window);
                            cx.notify();
                        })),
                    )
                    .child(
                        ui::compact_button(
                            "terminal-history-confirm",
                            label,
                            ButtonVariant::Primary,
                            false,
                            selected.is_some() && !busy,
                            theme,
                        )
                        .debug_selector(|| "terminal-history-confirm".into())
                        .on_click(cx.listener(|root, _, window, cx| {
                            root.terminal_history_key("enter");
                            root.ensure_focus(cx).focus(window);
                            cx.notify();
                        })),
                    ),
            );
        Some(
            div()
                .id("terminal-history-layer")
                .absolute()
                .inset_0()
                .flex()
                .items_center()
                .justify_center()
                .p(theme::SP_3)
                .child(
                    ui::scrim("terminal-history-scrim", theme)
                        .absolute()
                        .inset_0()
                        .occlude(),
                )
                .child(surface)
                .into_any_element(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::InputHandler;
    use hisyocode_core::agent::{AgentEvent, FakeRule, FakeScript, ItemKind, ItemPhase};
    use serde_json::json;

    fn draw(cx: &mut gpui::VisualTestContext) {
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        cx.run_until_parked();
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        cx.run_until_parked();
        cx.update(crate::ui_diagnostics::draw_for_bounds);
    }

    #[gpui::test]
    fn terminal_history_palette_search_preview_import_and_resume(cx: &mut gpui::TestAppContext) {
        let clock = cx.executor();
        let home = tempfile::tempdir().unwrap();
        let cwd = home.path().join("invoice-tools");
        std::fs::create_dir(&cwd).unwrap();
        let sessions = home.path().join(".codex/sessions");
        std::fs::create_dir_all(&sessions).unwrap();
        for (id, title, branch, prompt, reply, start) in [
            (
                "native-invoice",
                "Review invoices",
                "feature/invoice",
                "Review the schema",
                "The schema is valid.",
                "2025-01-01T10:01:00Z",
            ),
            (
                "native-report",
                "Review reports",
                "feature/report",
                "Review the report",
                "The report is ready.",
                "2025-01-01T10:00:00Z",
            ),
        ] {
            let rows = [
                json!({"type":"session_meta","timestamp":start,"payload":{"id":id,"cwd":cwd,"title":title,"git":{"branch":branch}}}),
                json!({"type":"event_msg","timestamp":if id == "native-invoice" { "2025-01-01T10:01:01Z" } else { "2025-01-01T10:00:01Z" },"payload":{"type":"user_message","message":prompt}}),
                json!({"type":"event_msg","timestamp":if id == "native-invoice" { "2025-01-01T10:01:02Z" } else { "2025-01-01T10:00:02Z" },"payload":{"type":"agent_message","message":reply}}),
            ];
            std::fs::write(
                sessions.join(format!("{id}.jsonl")),
                rows.iter()
                    .map(|row| format!("{row}\n"))
                    .collect::<String>(),
            )
            .unwrap();
        }
        let mut script = FakeScript::new("native-invoice");
        script.provider_id = Some("codex".into());
        script.rules.push(FakeRule {
            text: "Continue the review".into(),
            events: vec![AgentEvent::Item {
                turn_id: "next".into(),
                item_id: "response".into(),
                phase: ItemPhase::Completed,
                kind: ItemKind::AgentMessage,
                text: "Continued the review.".into(),
                exit_code: None,
                outcome: None,
            }],
        });
        let (view, cx) = cx.add_window_view(|window, cx| {
            let mut root = RootView::with_sessions(Vec::new());
            root.term_base = Some(home.path().to_owned());
            root.live = LivePanel::fake(script);
            root.ensure_focus(cx).focus(window);
            root
        });
        cx.simulate_resize(size(px(1100.), px(740.)));
        view.update(cx, |root, cx| {
            root.open_settings();
            root.dispatch("palette.open").unwrap();
            root.type_text(LABEL);
            root.refresh_palette_history(cx);
            cx.notify();
        });
        cx.run_until_parked();
        clock.advance_clock(std::time::Duration::from_millis(40));
        cx.run_until_parked();
        view.read_with(cx, |root, _| {
            assert_eq!(root.palette.selected_item().unwrap().id, COMMAND)
        });
        cx.simulate_keystrokes("enter");
        draw(cx);
        assert!(cx.debug_bounds("terminal-history-modal").is_some());
        view.read_with(cx, |root, _| {
            assert_eq!(root.terminal_history.as_ref().unwrap().matches.len(), 2)
        });
        cx.simulate_keystrokes("down");
        view.read_with(cx, |root, _| {
            assert_eq!(root.terminal_history.as_ref().unwrap().selected, 1)
        });
        cx.simulate_keystrokes("up");
        view.read_with(cx, |root, _| {
            assert_eq!(root.terminal_history.as_ref().unwrap().selected, 0)
        });
        let mut input = gpui::ElementInputHandler::new(gpui::Bounds::default(), view.clone());
        cx.update(|window, cx| {
            input.replace_text_in_range(None, "invoices FEATURE/invoice schema", window, cx);
        });
        draw(cx);
        while view.read_with(cx, |root, _| root.terminal_history.as_ref().is_some_and(TerminalHistoryUi::busy)) {
            cx.run_until_parked();
            draw(cx);
        }
        view.read_with(cx, |root, _| {
            let dialog = root.terminal_history.as_ref().unwrap();
            assert_eq!(dialog.query, "invoices FEATURE/invoice schema");
            assert_eq!(dialog.matches.len(), 1);
            let item = dialog.selected().unwrap();
            assert_eq!(item.title, "Review invoices");
            assert_eq!(
                dialog.preview.as_ref().unwrap().as_ref().unwrap()[1].text,
                "The schema is valid."
            );
        });
        assert!(cx.debug_bounds("terminal-history-row-0").is_some());
        assert!(cx.debug_bounds("terminal-history-message-1").is_some());
        cx.simulate_keystrokes("enter");
        draw(cx);

        let (thread, supervisor) = view.read_with(cx, |root, _| {
            assert!(root.terminal_history.is_none());
            assert!(!root.settings.open);
            assert_eq!(root.focus, Focus::Composer);
            assert_eq!(root.input_target(), Some(InputField::Composer));
            let session = root.list.selected_session().unwrap();
            assert!(session.id.0.starts_with("h-"));
            assert_eq!(session.title.as_deref(), Some("Review invoices"));
            assert!(session.turns.iter().flat_map(|turn| &turn.items).any(|item| matches!(
                item, hisyocode_core::session::TurnItem::AssistantMessage { text } if text == "The schema is valid."
            )));
            let supervisor = root.live.supervisor_handle().unwrap();
            assert!(supervisor.list().is_empty());
            (ThreadId(session.id.0.clone()), supervisor)
        });

        view.update(cx, |root, cx| {
            root.open_terminal_history();
            cx.notify();
        });
        draw(cx);
        while view.read_with(cx, |root, _| root.terminal_history.as_ref().is_some_and(TerminalHistoryUi::busy)) {
            cx.run_until_parked();
            draw(cx);
        }
        let mut input = gpui::ElementInputHandler::new(gpui::Bounds::default(), view.clone());
        cx.update(|window, cx| {
            input.replace_text_in_range(None, "invoices", window, cx);
        });
        draw(cx);
        view.read_with(cx, |root, _| {
            let dialog = root.terminal_history.as_ref().unwrap();
            assert_eq!(dialog.matches.len(), 1);
            let item = dialog.selected().unwrap();
            assert_eq!(item.native_session_id, "native-invoice");
            assert_eq!(item.title, "Review invoices");
            assert_eq!(item.imported_thread_id.as_deref(), Some(thread.as_str()));
        });
        cx.simulate_keystrokes("enter");
        draw(cx);
        view.read_with(cx, |root, _| {
            assert!(root.terminal_history.is_none());
            assert_eq!(root.list.selected_session().unwrap().id.0, thread.0);
            assert_eq!(
                event_replay::list_thread_ids(home.path()),
                [thread.0.clone()]
            );
        });

        let (tx, rx) = std::sync::mpsc::channel();
        let subscription = supervisor.subscribe(std::sync::Arc::new(move |event| {
            if matches!(&event.event, AgentEvent::Item { text, .. } if text == "Continued the review.") {
                let _ = tx.send(event.thread_id.clone());
            }
        }));
        cx.update(|window, cx| {
            assert!(input.selected_text_range(false, window, cx).is_some());
            input.replace_text_in_range(None, "Continue the review", window, cx);
        });
        view.update(cx, |root, _| root.dispatch("composer.send").unwrap());
        assert_eq!(
            rx.recv_timeout(std::time::Duration::from_secs(3)).unwrap(),
            thread
        );
        supervisor.unsubscribe(subscription);
        let (provider, params, _) = supervisor.start_meta(&thread).unwrap();
        assert_eq!(provider.as_str(), "codex");
        assert_eq!(params.cwd, cwd);
        assert_eq!(params.location, Location::Native);
        assert_eq!(params.resume_native_id.as_deref(), Some("native-invoice"));
        assert_eq!(params.initial_prompt, None);
    }
    #[gpui::test]
    fn terminal_history_ime_escape_and_failed_import(cx: &mut gpui::TestAppContext) {
        let home = tempfile::tempdir().unwrap();
        let sessions = home.path().join(".codex/sessions");
        std::fs::create_dir_all(&sessions).unwrap();
        let source = sessions.join("conversation.jsonl");
        std::fs::write(&source, format!("{}\n{}\n",
            json!({"type":"session_meta","payload":{"id":"test","cwd":home.path(),"title":"請求書"}}),
            json!({"type":"event_msg","payload":{"type":"user_message","message":"請求書を確認"}}),
        )).unwrap();

        let (view, cx) = cx.add_window_view(|window, cx| {
            let mut root = RootView::with_sessions(Vec::new());
            root.live = crate::live::LivePanel::fake(hisyocode_core::agent::FakeScript::new("terminal-history"));
            root.term_base = Some(home.path().to_owned());
            root.open_settings();
            root.open_terminal_history();
            root.ensure_focus(cx).focus(window);
            root
        });
        cx.update(|window, _| window.activate_window());
        cx.simulate_resize(size(px(1100.), px(740.)));
        draw(cx);
        let mut input = gpui::ElementInputHandler::new(gpui::Bounds::default(), view.clone());
        cx.update(|window, cx| {
            input.replace_and_mark_text_in_range(None, "請求", None, window, cx);
            assert!(input.marked_text_range(window, cx).is_some());
        });
        for key in ["enter", "escape"] {
            cx.simulate_keystrokes(key);
            draw(cx);
            view.read_with(cx, |root, _| {
                let dialog = root.terminal_history.as_ref().unwrap();
                assert!(!dialog.importing);
                assert_eq!(dialog.matches.len(), 1);
            });
        }
        cx.update(|window, cx| {
            input.replace_text_in_range(None, "請求書", window, cx);
        });
        cx.simulate_keystrokes("enter");
        draw(cx);
        view.read_with(cx, |root, _| assert!(root.terminal_history.is_some()));

        cx.simulate_keystrokes("escape");
        draw(cx);
        view.read_with(cx, |root, _| {
            assert!(root.terminal_history.is_none());
            assert!(root.settings.open);
            assert_eq!(root.focus, Focus::Settings);
        });

        view.update(cx, |root, cx| {
            root.open_terminal_history();
            cx.notify();
        });
        draw(cx);
        std::fs::remove_file(source).unwrap();
        cx.simulate_keystrokes("enter");
        draw(cx);
        assert!(cx.debug_bounds("terminal-history-error").is_some());
        view.read_with(cx, |root, _| {
            let dialog = root.terminal_history.as_ref().unwrap();
            assert_eq!(
                dialog.error.as_deref(),
                Some("端末の会話を読み込めませんでした")
            );
            assert!(!dialog.importing);
            assert!(root.settings.open);
            assert_eq!(root.input_target(), Some(InputField::TerminalHistory));
        });
    }
}
