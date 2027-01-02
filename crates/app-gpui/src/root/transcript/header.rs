use super::*;

impl RootView {
    pub(in crate::root) fn render_transcript_detail_button(&self, theme: Theme, cx: &mut Context<Self>) -> impl IntoElement {
        crate::ui::compact_button("transcript-detail", self.label(self.fill.prefs.transcript_detail.label()),
            ButtonVariant::Secondary, false, true, theme)
            .flex_shrink_0()
            .tooltip(crate::theme::tooltip(self.label("会話の表示段階を切り替える")))
            .debug_selector(|| "transcript-detail".into())
            .on_click(cx.listener(|root, _: &ClickEvent, _, cx| {
                root.last_error = root.dispatch("detail.cycleTools").err();
                cx.notify();
            }))
    }

    pub(in crate::root) fn render_thread_header(
        &self,
        statuses: &SidebarStatuses,
        content_width: gpui::Pixels,
        data: &ThreadHeaderData<'_>,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        if self.displaying_web_plugin() { return self.render_web_plugin_header(cx); }
        if self.displaying_hermes() { return self.render_hermes_header(cx); }
        let theme = Theme::current();
        let ThreadHeaderData { session, remote, live, limits, usage, .. } = data;
        let Some(title) = session.map(|session| self.presented_title(session)).or_else(|| remote.map(|(_, thread)| thread.0.as_str())) else {
            return div().into_any_element();
        };
        let status = remote.map_or_else(
            || statuses.get(&ThreadKey::of(session.expect("selected thread"))),
            |(remote, thread)| remote.thread_status(thread),
        );
        let can_interrupt = (self.file_view().is_some() || self.progress_turn().is_none())
            && live.is_some_and(|info| info.status == hisyocode_core::agent::SessionStatus::Running);
        let can_stop = live.is_some_and(|info| !info.status.is_exited());
        let worktree = if remote.is_none() { session.and_then(|session| self.child_worktree_project(session)) } else { None };
        div()
            .id("detail-header")
            .debug_selector(|| "detail-header".into())
            .flex().items_center().justify_center().flex_shrink_0()
            .w_full().min_w_0().px(crate::theme::SP_4)
            .h(crate::theme::TOPBAR_H)
            .border_b_1().border_color(rgb(theme.line))
            .child(
                div().flex().items_center().gap_2().w(content_width).min_w_0().max_w_full()
                    .child(crate::theme::single_line(title.to_owned()).flex_1().min_w(crate::theme::SP_6)
                        .font_weight(gpui::FontWeight::MEDIUM))
                    .child(session_list::status_badge_label(status, self.label(status.label()), theme))
                    .when_some(*remote, |header, (remote, thread)| {
                        let connection = remote.connection_summary(self.fill.prefs.language);
                        let mut label = format!("{} · {connection}", remote.remote.name);
                        if let Some(route) = self.remote_launch_route(&remote.key(thread)) {
                            label.push_str(&format!(" · {} · {}", self.label("起動時の経路"), route.display(self.fill.prefs.language)));
                        }
                        header.child(div().id("thread-header-remote-route").max_w(gpui::relative(0.35))
                            .tooltip(crate::theme::tooltip(label.clone()))
                            .child(crate::theme::single_line(label)))
                    })
                    .when(content_width >= px(480.), |header| {
                        header.children(usage.as_ref().and_then(|usage| {
                            Self::render_context_usage_bar(usage.context?, theme).map(|bar| {
                                div().id("thread-header-context-usage").relative().flex().items_center().h(px(20.)).flex_shrink_0()
                                    .debug_selector(|| "thread-header-context-usage".into())
                                    .cursor_pointer()
                                    .on_click(cx.listener(|root, _: &ClickEvent, window, cx| {
                                        root.toggle_thread_info(window, cx);
                                    }))
                                    .on_hover(cx.listener(|root, hovered: &bool, _, cx| {
                                        root.context_gauge_hovered = *hovered;
                                        if *hovered {
                                            root.sync_session_prompts(cx);
                                        }
                                        cx.notify();
                                    }))
                                    .child(bar)
                                    .when(self.context_gauge_hovered && !self.thread_info_open
                                        && crate::theme::hover_tooltips_visible(cx), |gauge| {
                                        gauge.child(context_gauge_hover(usage.lines.clone()))
                                    })
                            })
                        }))
                    })
                    .when(limits.as_ref().is_some_and(|limits| limits.snapshot.windows.iter().any(thread_rate_limit_warning)), |header| {
                        header.child(div().id("thread-rate-limit").debug_selector(|| "thread-rate-limit".into())
                            .flex_shrink_0().text_size(crate::theme::TEXT_MICRO).text_color(rgb(theme.warn))
                            .tooltip(crate::theme::tooltip(self.label("利用枠が 80% 以上")))
                            .child(self.label("上限")))
                    })
                    .child(div().id("thread-header-controls").flex().items_center().gap_1().min_w_0()
                        .overflow_x_scroll()
                        .when(session.is_some(), |controls| controls.child(self.render_find_button(cx)))
                        .when_some(worktree, |controls, project| controls.child(
                            icon_button("child-worktree", Icon::Folder, "worktree", ButtonVariant::Ghost, false, true, theme)
                                .debug_selector(|| "child-worktree".into())
                                .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                                    root.last_error = root.inspect_child_worktree(project.clone()).err();
                                    cx.notify();
                                }))))
                        .when_some(session.and_then(|session| self.coordinated_project(&ThreadKey::of(session))).cloned(), |controls, project| {
                                controls.child(self.project_board_button(
                                    crate::ui::compact_button("thread-project-board", self.label("状況"),
                                        crate::ui::ButtonVariant::Ghost, false, true, theme)
                                        .debug_selector(|| "thread-project-board".into()),
                                    project, cx,
                                ))
                            })
                        .child(self.render_terminal_toggle(cx))
                        .child(self.render_right_panel_toggle(cx))
                        .when(can_interrupt || can_stop, |controls| controls.child(
                            div().w(px(1.)).h(px(16.)).flex_shrink_0().bg(rgb(theme.line))))
                        .when(can_interrupt, |controls| controls.child(
                            dispatch_icon_button(cx, "thread-interrupt", Icon::Square, self.label("中断"), "thread.interrupt", theme)))
                        .when(can_stop, |controls| controls.child(
                            dispatch_icon_button(cx, "thread-stop", Icon::CircleStop, self.label("停止"), "thread.stop", theme))))
                    .child(dispatch_icon_button(cx, "thread-voice-conversation", Icon::MessageCircle,
                        self.label("音声会話"), "voice.conversation", theme))
                    .when(session.is_some(), |header| header.child(self.render_transcript_detail_button(theme, cx)))
                    .children(self.conversation_buttons(self.displayed_key().as_ref(), self.conversation_split_shown(), theme, cx))
                    .child(div().w(px(1.)).h(px(16.)).flex_shrink_0().bg(rgb(theme.line)))
                    .child(div().relative().flex_shrink_0()
                        .child(icon_button("thread-actions", Icon::Ellipsis, self.label("スレッドの操作"),
                            ButtonVariant::Ghost, self.thread_actions_open, true, theme)
                            .debug_selector(|| "thread-actions".into())
                            .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                                let _ = this.dispatch("detail.actions");
                                this.ensure_focus(cx).focus(window);
                                cx.notify();
                            })))
                        .when(self.thread_actions_open, |actions| {
                            actions.child(gpui::deferred(crate::ui::surface_motion("thread-actions-motion",
                                self.render_thread_actions(theme, cx), crate::theme::MOTION_POP, -crate::theme::MOTION_SHIFT))
                                .with_priority(crate::theme::Z_FLOAT))
                        }))
                    .child(div().relative().flex_shrink_0()
                        .child(crate::ui::trigger_icon_button("thread-info", Icon::Info, self.label("スレッド情報"),
                            self.thread_info_open, theme)
                            .debug_selector(|| "thread-info".into())
                            .on_click(cx.listener(|root, _: &ClickEvent, window, cx| {
                                root.toggle_thread_info(window, cx);
                            })))
                        .when(self.thread_info_open, |info| {
                            info.child(gpui::deferred(
                                div().absolute().right(px(0.)).top(crate::theme::CONTROL_H)
                                    .child(gpui::anchored().anchor(gpui::Corner::TopRight)
                                        .snap_to_window_with_margin(crate::theme::SP_2)
                                        .child(crate::ui::surface_motion("thread-info-motion", self.render_thread_info_popover(data, window, theme, cx),
                                            crate::theme::MOTION_POP, -crate::theme::MOTION_SHIFT))),
                            ).with_priority(crate::theme::Z_FLOAT))
                        })),
            )
            .into_any_element()
    }

    pub(in crate::root) fn render_find_button(&self, cx: &mut Context<Self>) -> impl IntoElement {
        crate::ui::command_icon_button("find.open", Icon::Search, self.label("検索"), "find.open", ButtonVariant::Ghost,
            self.find.open, true, Theme::current())
            .debug_selector(|| "find.open".into())
            .on_click(cx.listener(|root, _: &ClickEvent, window, cx| {
                root.activate_from_button("find.open", window, cx);
            }))
    }

    pub(in crate::root) fn render_find_bar(&self, width: gpui::Pixels, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = Theme::current();
        let mut body = div().w(width).min_w_0().flex_shrink_0();
        if self.find.open {
            body = body.child(
                div()
                    .id("find-bar")
                    .flex()
                    .items_center()
                    .gap_2()
                    .mb_2()
                    .w_full()
                    .min_w(px(0.))
                    .mt(crate::theme::SP_3)
                    .h(crate::theme::CONTROL_H)
                    .px(crate::theme::SP_2_5)
                    .rounded(crate::theme::R_MD)
                    .border_1()
                    .border_color(rgb(theme.line))
                    .bg(rgb(theme.bg[2]))
                    .text_size(crate::theme::TEXT_XS)
                    .child(
                        div()
                            .id("find-query")
                            .flex_1()
                            .min_w(px(0.))
                            .px_2()
                            .py(px(2.))
                            .rounded(px(6.))
                            .border_1()
                            .border_color(rgb(if self.focus == Focus::Find {
                                theme.ring
                            } else {
                                theme.line_strong
                            }))
                            .bg(rgb(theme.card))
                            .cursor_text()
                            .child(input_field(&self.text_input, InputField::Find, &self.find.query, self.label("検索…"), cx))
                            .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                                this.ensure_focus(cx).focus(window);
                                this.focus = Focus::Find;
                                cx.notify();
                            })),
                    )
                    .child(SharedString::from(self.find.status()))
                    .child(
                        div()
                            .id("find-prev")
                            .debug_selector(|| "find-prev".into())
                            .px_2()
                            .py_1()
                            .rounded(px(6.))
                            .cursor_pointer()
                            .hover(|style| style.bg(rgb(theme.card)))
                            .child(SharedString::from("前へ"))
                            .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                                let _ = this.dispatch("find.prev");
                                cx.notify();
                            })),
                    )
                    .child(
                        div()
                            .id("find-next")
                            .debug_selector(|| "find-next".into())
                            .px_2()
                            .py_1()
                            .rounded(px(6.))
                            .cursor_pointer()
                            .hover(|style| style.bg(rgb(theme.card)))
                            .child(SharedString::from("次へ"))
                            .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                                let _ = this.dispatch("find.next");
                                cx.notify();
                            })),
                    )
                    .child(
                        crate::ui::icon_close_button("find-close", "検索を閉じる", theme)
                            .debug_selector(|| "find-close".into())
                            .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                                this.find.close();
                                if this.focus == Focus::Find {
                                    if let Some(companion) = &this.companion {
                                        this.focus = Focus::Composer;
                                        if !companion.show_composer {
                                            let owner = companion.owner.clone();
                                            cx.defer(move |cx| {
                                                let _ = owner.update(cx, |root, cx| {
                                                    root.focus = Focus::Composer;
                                                    cx.notify();
                                                });
                                            });
                                        }
                                    } else {
                                        this.focus = Focus::List;
                                    }
                                }
                                cx.notify();
                            })),
                    ),
            );
            if let Some(hit) = self.find.current() {
                let snippet = hit.snippet.replace('\n', " ");
                body = body.child(
                    div()
                        .id("find-snippet")
                        .mb_2()
                        .w_full()
                        .min_w(px(0.))
                        .overflow_hidden()
                        .text_color(rgb(theme.fg[1]))
                        .child(crate::session_list::prose_line(
                            &snippet,
                            theme,
                            Some(self.find.query.as_str()),
                        )),
                );
            }
        }
        body
    }

    pub(in crate::root) fn render_transcript_header(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let _span = ui_diagnostics::span("render.transcript.header");
        let theme = Theme::current();
        let mut body = div().flex().flex_col().flex_1().min_w_0().w_full();
        if self.displaying_web_plugin() { return body.child(self.render_web_plugin_body(None, cx)); }
        if self.displaying_hermes() { return body.child(self.render_hermes_transcript(cx)); }
        if let Some((remote, thread)) = self.selected_remote() {
            return body.when_some(remote.session(thread), |body, session| {
                body.child(session_list::session_detail_header(session, &[], cx))
            });
        }
        if let Some(session) = self.list.selected_session() {
            if let Some(git) = self.git_status.as_ref().filter(|_| session.cwd == self.git_status_cwd) {
                let mut lines = Vec::new();
                if let Some((behind, ahead)) = git.ahead_behind {
                    if behind > 0 || ahead > 0 {
                        lines.push(format!("遅れ {behind} / 進み {ahead}"));
                    }
                }
                if !git.changes.is_empty() {
                    lines.push(format!("未コミット {} 件", git.changes.len()));
                    for change in git.changes.iter().take(6) {
                        lines.push(format!("{} {}", change.status, display_path_with_style(std::path::Path::new(&change.path), session.cwd.as_deref().is_some_and(is_linux_path))));
                    }
                    if git.changes.len() > 6 {
                        lines.push(format!("ほか {} 件", git.changes.len() - 6));
                    }
                }
                if !lines.is_empty() {
                    body = body.child(
                        div()
                            .id("git-status")
                            .mb(crate::theme::SP_3)
                            .flex()
                            .flex_col()
                            .gap_1()
                            .w_full()
                            .min_w(px(0.))
                            .text_size(crate::theme::TEXT_MICRO)
                            .text_color(rgb(theme.fg[1]))
                            .children(lines.into_iter().map(|line| {
                                div()
                                    .w_full()
                                    .min_w(px(0.))
                                    .whitespace_normal()
                                    .child(SharedString::from(line))
                            })),
                    );
                }
            }
            let comments = self.diff_comment_lines();
            if !comments.is_empty() {
                body = body.child(
                    div()
                        .id("diff-comments")
                        .mb_2()
                        .flex()
                        .flex_col()
                        .gap_1()
                        .w_full()
                        .min_w(px(0.))
                        .text_color(rgb(theme.fg[1]))
                        .children(comments.into_iter().map(|line| {
                            div()
                                .w_full()
                                .min_w(px(0.))
                                .whitespace_normal()
                                .child(SharedString::from(line))
                        })),
                );
            }
            body = body.child(session_list::session_detail_header(session, &self.list.sessions, cx));
        } else if !self.initial_list_pending() {
            body = body.child(self.empty_conversation(theme, cx));
        }
        body
    }

    pub(in crate::root) fn empty_conversation(&self, theme: Theme, cx: &mut Context<Self>) -> impl IntoElement {
        let no_workspaces = self.workspaces.workspaces.is_empty();
        let no_threads = self.list.sessions.is_empty() && self.remotes.is_empty();
        let (glyph, title, action) = if no_workspaces {
            (Icon::Folder, "ワークスペースがありません", "フォルダを追加")
        } else if !no_threads {
            (Icon::MessageSquare, self.label("スレッドを開いていません"), self.label("新規スレッド"))
        } else {
            (Icon::MessageSquare, self.label("スレッドがありません"), self.label("新規スレッド"))
        };
        crate::ui::empty_page(glyph, title, theme)
            .child(crate::ui::compact_button("empty-conversation-action", action, ButtonVariant::Primary,
                false, true, theme)
                .on_click(cx.listener(move |root, _: &ClickEvent, window, cx| {
                    if no_workspaces {
                        root.edit_workspace(None);
                        root.ensure_focus(cx).focus(window);
                        cx.notify();
                    } else {
                        root.activate_from_button("thread.new", window, cx);
                    }
                })))
    }
}
