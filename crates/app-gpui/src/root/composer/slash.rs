use super::*;

impl RootView {
    pub(in crate::root) fn composer_has_prompt(&self) -> bool {
        !self.composer.draft.trim().is_empty() || !self.composer.attachments.is_empty()
    }

    pub(in crate::root) fn app_slash_route(&self) -> Option<hisyocode_core::agent::prompt::AppSlashRoute<'_>> {
        use hisyocode_core::agent::prompt::{app_slash, AppSlashRoute};
        if self.displaying_hermes() || self.displaying_web_plugin() || self.composer_secret()
            || self.queue_editing.is_some() || !self.composer.draft.trim_start().starts_with('/')
        {
            return None;
        }
        let provider = self.composer_provider();
        let announced = self.composer_command_thread().and_then(|thread| thread.available_commands.as_deref());
        let route = app_slash(&self.composer.draft, provider.as_ref().map(ProviderId::as_str),
            announced.unwrap_or_default(), !self.new_composer());
        (route != AppSlashRoute::Provider).then_some(route)
    }

    pub(in crate::root) fn try_app_slash(&mut self) -> Option<Result<(), String>> {
        use hisyocode_core::agent::prompt::{AppSlash, AppSlashRoute};
        let action = self.app_slash_route()?;
        let (action, args) = match action {
            AppSlashRoute::Provider => return None,
            AppSlashRoute::NeedsThread => return Some(Err("スレッドを選んでください".into())),
            AppSlashRoute::App(action, args) => (action, args.to_owned()),
        };
        if action == AppSlash::Side {
            if args.trim().is_empty() {
                self.composer.set_draft("");
                self.open_side_session();
                return Some(Ok(()));
            }
            return Some(self.send_question_to_side_session(&args));
        }
        Some(self.composer.take_sent().and_then(|_| {
            if self.empty_composer() && !matches!(action, AppSlash::New | AppSlash::Fork | AppSlash::SwarmBoard) {
                self.open_new_thread()?;
            }
            match action {
                AppSlash::Mcp => { self.show_panel_tab(PanelTab::Mcp); Ok(()) }
                AppSlash::Hooks => { self.show_panel_tab(PanelTab::Hooks); Ok(()) }
                AppSlash::Diff => { self.show_panel_tab(PanelTab::Diff); Ok(()) }
                AppSlash::DiffReview => {
                    let deep = matches!(args.as_str(), "deep" | "念入り");
                    self.open_diff_review(deep, deep.then_some(hisyocode_core::git::diff_review::ReviewDepth::Deep))
                }
                AppSlash::Side => unreachable!(),
                AppSlash::Plan => self.send_plan_slash(&args),
                AppSlash::Model => self.dispatch_inner("composer.modelPicker"),
                AppSlash::Fast => self.toggle_or_set_fast_speed(&args),
                AppSlash::Status => self.dispatch_inner("detail.info"),
                AppSlash::Permissions => {
                    self.open_slash_permissions();
                    Ok(())
                }
                AppSlash::Resume => self.dispatch_inner("palette.searchThreads"),
                AppSlash::New => self.dispatch_inner("thread.new"),
                AppSlash::Fork if args.is_empty() => self.open_fork_dialog(),
                AppSlash::Fork if args == "here" || args == "local" => self.fork_thread(),
                AppSlash::Fork if args == "worktree" => self.fork_thread_with_options(Some(thread_actions::ForkWorktreeOptions::default())),
                AppSlash::Fork if args.starts_with("worktree ") => self.fork_thread_with_options(Some(thread_actions::ForkWorktreeOptions { branch: Some(args[9..].trim().to_owned()).filter(|s| !s.is_empty()), base: None })),
                AppSlash::Fork => Err("「/fork」または「/fork worktree [ブランチ名]」を入力してください".into()),
                AppSlash::Rename if args.is_empty() && self.remote_selected.is_some() => {
                    self.dispatch_inner("palette.open")?;
                    self.palette.argument = crate::palette::argument_prompt("thread.rename");
                    Ok(())
                }
                AppSlash::Rename if args.is_empty() => self.dispatch_inner("thread.renameInline"),
                AppSlash::Rename => self.rename_selected(args),
                AppSlash::Exit => self.dispatch_inner("thread.stop"),
                AppSlash::Help => { self.focus_composer(); self.composer.set_draft("/"); Ok(()) }
                AppSlash::Usage => self.dispatch_inner("usage.open"),
                AppSlash::SwarmBoard => {
                    if !self.is_agy_panel_session() {
                        return Err("Antigravity の会話で開けます".into());
                    }
                    self.show_panel_tab(PanelTab::Swarm);
                    Ok(())
                }
            }
        }))
    }

    fn reset_slash_highlight(&mut self) {
        self.slash_highlight = 0;
        self.slash_scroll.set_offset(gpui::point(px(0.), px(0.)));
    }

    fn update_slash_draft(&mut self) {
        if self.slash_draft != self.composer.draft {
            self.slash_draft.clone_from(&self.composer.draft);
            self.reset_slash_highlight();
        }
    }

    pub(in crate::root) fn composer_command_thread(&self) -> Option<&ThreadInfo> {
        if self.new_composer() {
            return None;
        }
        if let Some((remote, id)) = self.selected_remote() {
            return remote.panel.thread_info(id.as_str());
        }
        match self.list.selected_session() {
            Some(session) => self.live.thread_info(self.active_switch_thread_id(session)),
            None => self.live.selected_thread(),
        }
    }

    fn claude_command_source(&self, provider: &ProviderId) -> Option<ClaudeCommandSource> {
        if provider.as_str() != "claude" || self.composer_remote().is_some() {
            return None;
        }
        let cwd = if self.new_composer() {
            let cwd = self.new_thread.cwd.trim();
            (!cwd.is_empty()).then(|| cwd.into())
        } else {
            self.active_cwd()
        };
        let additional_folders = if self.new_composer() {
            self.composer_additional_folders(provider, &self.new_thread.cwd)
        } else {
            Vec::new()
        };
        Some(ClaudeCommandSource { location: self.composer_location(), cwd, additional_folders })
    }

    fn refresh_discovered_slash(&mut self, cx: &mut Context<Self>) {
        if self.displaying_hermes() {
            self.discovered_slash = None;
            return;
        }
        let source = self.composer.slash_query().and_then(|_| {
            if self.composer_command_thread().is_some_and(|thread| thread.available_commands.is_some()) {
                return None;
            }
            self.composer_provider().and_then(|provider| self.claude_command_source(&provider))
        });
        let Some(source) = source else {
            self.discovered_slash = None;
            return;
        };
        if self.discovered_slash.as_ref().is_some_and(|(current, _)| current == &source) {
            return;
        }
        self.discovered_slash = Some((source.clone(), Vec::new()));
        cx.spawn(async move |view, cx| {
            let discover = source.clone();
            let commands = cx.background_executor().spawn(async move {
                hisyocode_core::agent::claude::discover_commands(
                    &discover.location, discover.cwd.as_deref(), &discover.additional_folders,
                )
            }).await;
            let _ = view.update(cx, |root, cx| {
                if let Some((current, items)) = &mut root.discovered_slash {
                    if current == &source {
                        *items = commands;
                        cx.notify();
                    }
                }
            });
        }).detach();
    }

    pub(in crate::root) fn slash_commands(&self) -> Vec<SlashCommand> {
        if self.composer.slash_query().is_none() {
            return Vec::new();
        }
        if self.displaying_hermes() && self.composer_answers_question() {
            return Vec::new();
        }
        if self.displaying_hermes() {
            return self.hermes.slash_commands().to_vec();
        }
        use hisyocode_core::agent::prompt::{app_slash, AppSlashRoute, APP_SLASH_COMMANDS};
        let announced = self.composer_command_thread().and_then(|thread| thread.available_commands.as_deref());
        let provider_id = self.composer_provider();
        let provider = provider_id.as_ref().map(ProviderId::as_str);
        let base = announced.unwrap_or_else(|| match provider.unwrap_or_default() {
            "claude" => self.discovered_slash.as_ref()
                .filter(|(source, _)| provider_id.as_ref().and_then(|id| self.claude_command_source(id)).as_ref() == Some(source))
                .filter(|(_, commands)| !commands.is_empty())
                .map_or_else(|| hisyocode_core::agent::claude::builtin_commands(), |(_, commands)| commands.as_slice()),
            "codex" => {
                static COMMANDS: std::sync::LazyLock<[SlashCommand; 3]> = std::sync::LazyLock::new(|| {
                    [("goal", "目標を書く"), ("compact", "会話を圧縮する"), ("clear", "同じスレッドで新しいセッション")]
                        .map(|(name, description)| SlashCommand { name: name.into(), description: description.into() })
                });
                COMMANDS.as_slice()
            }
            _ => &[],
        });
        let mut commands = base.to_vec();
        if provider == Some("codex") || self.goal_thread().is_some() {
            for (name, description) in [
                ("goal pause", "目標を一時停止"),
                ("goal resume", "目標を再開"),
                ("goal clear", "目標を解除"),
            ] {
                if !commands.iter().any(|command| command.name.trim_start_matches('/') == name) {
                    commands.push(SlashCommand { name: name.into(), description: description.into() });
                }
            }
        }
        for &(name, description, _) in APP_SLASH_COMMANDS {
            if matches!(app_slash(&format!("/{name}"), provider, announced.unwrap_or_default(), !self.new_composer()), AppSlashRoute::Provider) {
                continue;
            }
            if let Some(command) = commands.iter_mut().find(|command| command.name.trim_start_matches('/') == name) {
                command.description = description.into();
            } else {
                commands.push(SlashCommand { name: name.into(), description: description.into() });
            }
        }
        commands
    }

    pub(in crate::root) fn slash_keys_active(&self) -> bool {
        self.focus == Focus::Composer && (!self.displaying_hermes() || self.hermes.can_compose())
            && !self.displaying_web_plugin()
            && !self.palette.open && !self.settings.open && !self.usage_page.open
            && self.pending_confirm.is_none() && self.composer_menu.is_none()
    }

    pub(in crate::root) fn move_slash_highlight(&mut self, delta: i32) -> bool {
        if !self.slash_keys_active() {
            return false;
        }
        let count = self.completion_items().len();
        if count == 0 {
            return false;
        }
        self.update_slash_draft();
        self.slash_highlight = self.slash_highlight.min(count - 1)
            .saturating_add_signed(delta as isize).min(count - 1);
        self.slash_scroll.scroll_to_item(self.slash_highlight);
        true
    }

    pub(in crate::root) fn apply_highlighted_completion(&mut self) -> bool {
        if !self.slash_keys_active() {
            return false;
        }
        let items = self.completion_items();
        if items.is_empty() {
            return false;
        }
        self.update_slash_draft();
        self.apply_completion(&items[self.slash_highlight.min(items.len() - 1)].0);
        true
    }

    /// キャレットにある参照の候補か、先頭のスラッシュコマンドの候補を返す。
    pub(in crate::root) fn completion_items(&self) -> Vec<(String, String)> {
        if self.mention_query().is_some() {
            return self.mention_items();
        }
        if self.hash_mention_query().is_some() {
            return self.hash_mention_items();
        }
        self.composer.slash_completions(&self.slash_commands()).collect()
    }

    fn apply_completion(&mut self, command: &str) {
        if command.starts_with(['@', '#']) {
            self.apply_mention(command);
        } else {
            self.composer.apply_slash(command);
        }
        self.slash_draft.clear();
        self.reset_slash_highlight();
    }
}

impl RootView {
    pub(in crate::root) fn render_slash(
        &mut self,
        max_height: gpui::Pixels,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Option<gpui::AnyElement> {
        self.refresh_discovered_slash(cx);
        self.refresh_mention_index(cx);
        if self.hash_mention_dismissed.as_ref().is_some_and(|(draft, caret)| {
            draft != &self.composer.draft || *caret != self.composer_caret()
        }) {
            self.hash_mention_dismissed = None;
        }
        let items = self.completion_items();
        if items.is_empty() {
            if !self.slash_draft.is_empty() {
                self.slash_draft.clear();
                self.reset_slash_highlight();
            }
            return None;
        }
        self.update_slash_draft();
        let theme = Theme::current();
        let highlight = self.slash_highlight.min(items.len() - 1);
        let row_height = crate::theme::CONTROL_H.to_pixels(window.rem_size());
        let list = div()
            .id("slash-completion-rows")
            .max_h((row_height * 10.).min(max_height))
            .overflow_y_scroll()
            .track_scroll(&self.slash_scroll)
            .debug_selector(|| "slash-completion-list".into())
            .children(
                items.into_iter()
                    .enumerate()
                    .map(|(index, (command, description))| {
                        let apply_command = command.clone();
                        let command_label = SharedString::from(command);
                        div()
                            .id(("slash-item", index))
                            .debug_selector(move || format!("slash-item-{index}"))
                            .flex()
                            .justify_between()
                            .items_center()
                            .gap_2()
                            .h(crate::theme::CONTROL_H)
                            .px(crate::theme::SP_2_5)
                            .rounded(crate::theme::R_SM)
                            .bg(rgb(if index == highlight {
                                theme.bg[2]
                            } else {
                                theme.card
                            }))
                            .hover(|style| style.bg(rgb(theme.bg[2])))
                            .cursor_pointer()
                            .on_click(cx.listener(move |root, _: &ClickEvent, window, cx| {
                                root.apply_completion(&apply_command);
                                root.focus = Focus::Composer;
                                root.ensure_focus(cx).focus(window);
                                cx.notify();
                            }))
                            .child(
                                div()
                                    .font_family(crate::theme::font_mono())
                                    .text_size(crate::theme::TEXT_XS)
                                    .text_color(rgb(theme.fg[0]))
                                    .id(("slash-command", index))
                                    .debug_selector(|| format!("slash-command-{command_label}"))
                                    .child(command_label),
                            )
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap_2()
                                    .min_w_0()
                                    .child(
                                        div()
                                            .truncate()
                                            .text_size(crate::theme::TEXT_XS)
                                            .text_color(rgb(theme.fg[1]))
                                            .child(SharedString::from(description)),
                                    )
                                    .when(index == highlight, |row| {
                                        row.child(crate::ui::kbd_badge("Tab", theme))
                                    }),
                            )
                    }),
            );
        Some(crate::ui::popover_surface(theme)
            .id("slash-completions")
            .debug_selector(|| "slash-completions-popup".into())
            .on_scroll_wheel(cx.listener(|_, _, _, cx| cx.stop_propagation()))
            .flex()
            .flex_col()
            .flex_shrink_0()
            .w_full()
            .max_w(px(self.window_widths(window).content))
            .p_1()
            .gap_0p5()
            .child(list)
            .into_any())
    }
}
