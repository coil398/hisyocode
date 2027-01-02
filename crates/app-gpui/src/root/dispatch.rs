use super::*;

impl RootView {
    pub fn dispatch(&mut self, command: &str) -> Result<(), String> {
        self.dispatch_with_queue_action(command, None)
    }

    pub(super) fn dispatch_with_queue_action(&mut self, command: &str, shown: Option<QueueSendAction>) -> Result<(), String> {
        if self.dispatch_companion(command, shown) { return Ok(()); }
        let resolves_confirmation = self.pending_confirm.is_some()
            && matches!(command, "confirm" | "palette.close");
        if self.fullscreen_terminal() && !resolves_confirmation
            && !matches!(command, "terminal.fullscreen" | "terminal.add" | "terminal.split" | "terminal.splitDown"
                | "terminal.focusNext" | "terminal.search" | "sidebar.toggle")
        {
            self.leave_fullscreen_terminal();
        }
        if self.block_parent_composer_command(command) {
            return Ok(());
        }
        let editing_queue = self.queue_editing.is_some();
        let sends_prompt = matches!(command, "composer.send" | "composer.sendAndNew" | "composer.interruptAndSend")
            || (command == "confirm" && self.pending_confirm.is_none() && !self.palette.open);
        let app_slash = sends_prompt && self.app_slash_route().is_some();
        let attachment_send = match command {
            "composer.sendAndNew" => Some("composer.sendAndNew"),
            "composer.interruptAndSend" => Some("composer.interruptAndSend"),
            "queue.applyEdit" => Some("queue.applyEdit"),
            _ if sends_prompt => Some("composer.send"),
            _ => None,
        };
        if attachment_send.is_some() {
            self.window_picker = None;
        }
        if !app_slash && attachment_send.is_some_and(|command| self.defer_send_for_attachments(command)) {
            return Ok(());
        }
        if sends_prompt && !editing_queue && !app_slash {
            if let Some(key) = self.queue_key().filter(|key| self.thread_send_pending(key)) {
                // A new input event can arrive before the next UI tick consumes the result.
                if self.poll_thread_send(&key) == Some(false) || self.queue_key().as_ref() != Some(&key) {
                    return Ok(());
                }
            }
        }
        let category = match command.split_once('.').map(|(group, _)| group) {
            Some("queue") => "command.queue",
            Some("approval") => "command.approval",
            Some("git" | "repo" | "pr" | "issue" | "github") => "command.git_gh",
            Some("settings" | "model") => "command.preferences",
            Some("plugins" | "plugin") => "command.plugins",
            Some("thread" | "composer") => "command.thread",
            _ => "command",
        };
        let _span = ui_diagnostics::span(category);
        self.sidebar_context = None;
        self.thread_submenu = None;
        self.context_menu = None;
        if command != "detail.actions" {
            self.thread_actions_open = false;
        }
        if command != "detail.info" {
            self.close_thread_info();
        }
        if !command.starts_with("palette.") {
            // 前の操作の結果やエラーを次の操作まで残さない。
            self.fill.status = None;
            self.fill.announcement = None;
            self.last_error = None;
            self.live.last_error = None;
            if let Some(key) = self.displayed_key() {
                self.thread_errors.remove(&key);
            }
        }
        // スレッドへの操作のエラーは、そのスレッドを開いている間だけ出す。
        let error_owner = (sends_prompt || thread_scoped_command(command)).then(|| self.displayed_key()).flatten();
        let result = match command {
            "queue.sendNow" => self.queue_send_now(shown),
            "queue.interruptAndSend" => self.queue_interrupt_and_send(),
            _ => self.dispatch_inner(command),
        };
        match &result {
            Ok(()) => {
                self.last_error = None;
                if !app_slash && !editing_queue && self.remote_selected.is_none() && !self.displaying_hermes() && !self.displaying_web_plugin()
                    && matches!(command, "composer.send" | "composer.sendAndNew" | "composer.interruptAndSend")
                    && self.composer.draft.is_empty() && self.composer.attachments.is_empty()
                    && !self.selected_key().is_some_and(|key| self.thread_send_pending(&key) || self.fresh_launch_waiting(&key))
                    && !self.fresh_starting
                {
                    self.fill.announce(hisyocode_core::desktop::announce::sent());
                }
            }
            Err(error) => {
                match error_owner.filter(|key| self.displayed_key().as_ref() == Some(key)) {
                    Some(key) => { self.thread_errors.insert(key, error.clone()); }
                    None => self.last_error = Some(error.clone()),
                }
                if !command.starts_with("palette.") {
                    self.fill.announce_error(error);
                }
            }
        }
        if !command.starts_with("palette.") && result.is_ok() {
            self.sync_announce();
        }
        if let Err(error) = self.show_next_archive_check() {
            self.last_error = Some(error);
        }
        result
    }

    pub(super) fn dispatch_inner(&mut self, command: &str) -> Result<(), String> {
        if let Some(id) = command.strip_prefix("deepseek.backend:") {
            if !self.settings.deepseek_config.backends.contains_key(id) {
                return Err("DeepSeek の接続先がありません".into());
            }
            self.settings.deepseek_edit_backend = Some(id.into());
            return Ok(());
        }
        if let Some(direction) = command.strip_prefix("deepseek.move:") {
            let (direction, id) = direction.split_once(':').ok_or("DeepSeek の優先順位を変更できませんでした")?;
            let home = self.deepseek_home();
            return self.update_deepseek_config(|config| {
                let has_key = |id: &str| config.backend_key_and_source(id, &home, &Location::Native).is_some();
                let mut order: Vec<_> = config.ordered_backends_with_keys(None, &has_key).into_iter()
                    .filter(|id| config.routes_through_with_key(id, has_key(id))).map(str::to_owned).collect();
                let index = order.iter().position(|entry| entry == id).ok_or("DeepSeek の接続先がありません")?;
                let offset = if direction == "up" { -1 } else { 1 };
                if let Some(next) = index.checked_add_signed(offset).filter(|&next| next < order.len()) {
                    order.swap(index, next);
                    config.priority = order;
                }
                Ok(())
            });
        }
        if let Some(model) = command.strip_prefix("deepseek.default:") {
            let id = self.settings.deepseek_edit_id().to_owned();
            return self.update_deepseek_config(|config| {
                let backend = config.backends.get_mut(&id).ok_or("DeepSeek の接続先がありません")?;
                backend.default_model = model.to_owned();
                Ok(())
            });
        }
        if let Some(code) = command.strip_prefix("language.set:") {
            return self.change_language(UiLanguage::from_code(code).ok_or("表示言語を選んでください")?);
        }
        match command {
            "conversation.split" | "conversation.full" | "conversation.window" | "conversation.swap" | "conversation.focus" => {
                self.request_conversation(command, None)
            }
            "group.create" => {
                let adopt_open_grid = matches!(
                    self.session_grid.source,
                    Some(session_grid::GridSource::AdHoc | session_grid::GridSource::Project(_))
                );
                let seed = (self.session_grid.open && adopt_open_grid)
                    .then(|| self.session_grid.threads.clone())
                    .filter(|threads| !threads.is_empty());
                match seed {
                    Some(threads) => {
                        self.open_session_group_creator_with_threads(threads, adopt_open_grid)
                    }
                    None => self.open_session_group_creator(None),
                }
                Ok(())
            }
            "grid.close" => {
                if self.session_grid.open {
                    self.request_conversation("conversation.full", self.session_grid.active_key.clone())?;
                }
                Ok(())
            }
            "grid.layout.auto" | "grid.layout.horizontal" | "grid.layout.vertical" | "grid.layout.free" => {
                if self.session_grid.open {
                    use hisyocode_core::project::session_groups::GridLayoutMode;
                    let mode = match command {
                        "grid.layout.horizontal" => GridLayoutMode::Horizontal,
                        "grid.layout.vertical" => GridLayoutMode::Vertical,
                        "grid.layout.free" => GridLayoutMode::FreeSplit,
                        _ => GridLayoutMode::AutoGrid,
                    };
                    self.session_grid
                        .requests
                        .push(session_grid::GridRequest::SetLayoutMode(mode));
                }
                Ok(())
            }
            "grid.input.toggle" => {
                if self.session_grid.open {
                    self.session_grid
                        .requests
                        .push(session_grid::GridRequest::ToggleInputMode);
                }
                Ok(())
            }
            "palette.open" | "palette.searchThreads" => {
                self.conversations.cancel_pick();
                self.session_grid.cancel_pick();
                self.clear_diff_comment_target();
                self.project_git.picker = false;
                let shortcut_focus = if self.palette.open { Focus::Composer } else { self.focus };
                if !self.settings.open {
                    if !self.palette.open {
                        self.settings.return_focus = self.focus;
                    }
                    self.composer_menu = None;
                    self.fill.cards_for = None;
                    self.close_diff_discard();
                    self.pending_confirm = None;
                    self.pending_child_worktree = None;
                }
                let conversation = self.active_conversation_key();
                self.palette.begin(command == "palette.searchThreads");
                self.palette.conversation = conversation;
                self.last_error = None;
                self.palette.shortcut_focus = Some(shortcut_focus.name());
                self.palette_shortcuts.clear();
                self.palette_scroll.set_offset(gpui::point(px(0.), px(0.)));
                self.focus = Focus::Palette;
                Ok(())
            }
            "palette.close" => {
                self.clear_diff_comment_target();
                if let Some(pending) = self.pending_confirm.take() {
                    self.pending_child_worktree = None;
                    if pending.command == project_git::DISCARD_CONFIRM { self.close_diff_discard(); }
                    if pending.command == "action.trust" { self.record_action_permission(false)?; }
                    if pending.command == "storage.cleanup" { self.pending_storage_plan = None; }
                    if pending.command == "resource.stop" { self.resources.pending_stop = None; }
                    self.settings.account_delete = None;
                    self.focus = if self.fullscreen_terminal() { Focus::Terminal }
                        else if self.settings.open { Focus::Settings } else { Focus::Composer };
                    self.settings.focus_nav = self.settings.open;
                    return Ok(());
                }
                if std::mem::take(&mut self.project_git.picker) {
                    return Ok(());
                }
                if self.palette.open {
                    if self.pending_login.as_ref().is_some_and(|pending| pending.palette_query.is_some()) {
                        self.pending_login = None;
                    }
                    self.palette.close();
                    self.conversations.cancel_pick();
                    self.session_grid.cancel_pick();
                    self.focus = if self.settings.open { Focus::Settings } else { Focus::Composer };
                    self.settings.focus_nav = self.settings.open;
                } else if self.settings.open {
                    self.close_settings();
                } else if self.usage_page.open {
                    return self.dispatch_inner("usage.close");
                } else if self.focus == Focus::PlanEditor {
                    self.focus_composer();
                } else if self.escape_file_document() {
                    return Ok(());
                } else if self.file_preview_visible() {
                    self.show_conversation();
                } else if self.new_thread.open {
                    return self.dispatch_inner("thread.newClose");
                } else if self.find.open {
                    self.find.close();
                    self.focus = Focus::Composer;
                } else if self.fill.cards_for.is_some() {
                    self.fill.cards_for = None;
                } else {
                    self.sidebar.dismiss_toast();
                }
                Ok(())
            }
            "usage.open" => {
                self.open_usage();
                Ok(())
            }
            "usage.close" => {
                self.close_usage();
                Ok(())
            }
            "settings.open" => {
                if self.settings.open {
                    self.palette.close();
                    self.close_settings();
                } else {
                    self.open_settings();
                }
                Ok(())
            }
            "settings.resources" => {
                self.open_settings();
                self.settings.select_page(crate::settings::Page::Resources);
                self.remember_settings_page();
                Ok(())
            }
            "settings.data" => {
                self.open_settings();
                self.settings.select_page(crate::settings::Page::Data);
                self.remember_settings_page();
                Ok(())
            }
            "settings.toggleResources" => {
                self.fill.prefs.show_resources = !self.fill.prefs.show_resources;
                self.resources.close_card();
                self.save_ui_preferences()
            }
            "settings.toggleKeepAwake" => {
                self.fill.prefs.keep_awake = !self.fill.prefs.keep_awake;
                self.sync_keep_awake();
                self.save_ui_preferences()
            }
            "settings.toggleKeepRunning" => {
                self.fill.prefs.keep_running = !self.fill.prefs.keep_running;
                self.save_ui_preferences()
            }
            "settings.toggleResumeWork" => {
                self.fill.prefs.resume_work = !self.fill.prefs.resume_work;
                self.save_ui_preferences()
            }
            "settings.toggleHibernate" => {
                self.fill.prefs.hibernate = !self.fill.prefs.hibernate;
                self.save_ui_preferences()
            }
            "notify.toggleApproval" => { self.fill.prefs.notify.approval = !self.fill.prefs.notify.approval; self.save_ui_preferences() }
            "notify.toggleQuestion" => { self.fill.prefs.notify.question = !self.fill.prefs.notify.question; self.save_ui_preferences() }
            "notify.toggleScreenReader" => {
                self.fill.prefs.screen_reader_announce ^= true;
                self.fill.sync_screen_reader_setting();
                self.save_ui_preferences()
            }
            "notify.toggleFailed" => { self.fill.prefs.notify.failed = !self.fill.prefs.notify.failed; self.save_ui_preferences() }
            "notify.completed.otherThread" | "notify.completed.always" | "notify.completed.off" => {
                self.fill.prefs.notify.completed = match command {
                    "notify.completed.always" => hisyocode_core::ui_prefs::CompletedNotify::Always,
                    "notify.completed.off" => hisyocode_core::ui_prefs::CompletedNotify::Off,
                    _ => hisyocode_core::ui_prefs::CompletedNotify::OtherThread,
                };
                self.save_ui_preferences()
            }
            "settings.decreaseHibernate" | "settings.increaseHibernate" => {
                self.fill.prefs.hibernate_minutes = hisyocode_core::ui_prefs::step_hibernate_minutes(
                    self.fill.prefs.hibernate_minutes, command == "settings.increaseHibernate",
                );
                self.save_ui_preferences()
            }
            "app.quit" => {
                self.live.stop_desktop_background()?;
                self.ops.quit_now = true;
                Ok(())
            }
            "settings.close" => {
                self.close_settings();
                Ok(())
            }
            "mcp.add" => {
                self.open_settings();
                self.settings.select_page(crate::settings::Page::Mcp);
                self.remember_settings_page();
                crate::settings::agent_mcp_settings::add(self);
                Ok(())
            }
            "mcp.sharing" => {
                self.open_settings();
                self.settings.select_page(crate::settings::Page::Sharing);
                self.remember_settings_page();
                Ok(())
            }
            "settings.start" => {
                if !self.settings.open {
                    self.open_settings();
                    self.settings.select_page(crate::settings::Page::Connection);
                    self.remember_settings_page();
                }
                let supervisor = self.live.supervisor_handle().ok_or_else(|| "接続サーバーを起動できません".to_string())?;
                self.settings.start(supervisor)
            }
            "settings.stop" => {
                self.settings.stop_background();
                Ok(())
            }
            "settings.phone" => {
                let supervisor = self.live.supervisor_handle().ok_or("接続サーバーを起動できません")?;
                self.settings.connect_phone(supervisor)
            }
            "settings.toggleAutostart" => {
                let enabled = !self.settings.connection_enabled();
                self.settings.set_autostart(enabled);
                Ok(())
            }
            "hermes.toggle" => self.toggle_hermes(),
            "hermes.save" => self.save_hermes(self.hermes.enabled()),
            "hermes.reconnect" => self.reconnect_hermes(),
            "hermes.refresh" => self.refresh_hermes(),
            "hermes.panel" => self.toggle_hermes_panel(),
            "hermes.create" => self.create_hermes(),
            "hermes.approvalSession" => self.respond_hermes("session".into()),
            "settings.link" => self.settings.issue_link_url(),
            "settings.toggleLan" => {
                let supervisor = self.live.supervisor_handle().ok_or("接続サーバーを起動できません")?;
                self.settings.toggle_lan(supervisor);
                Ok(())
            }
            "confirm" => {
                if self.pending_confirm.is_some() {
                    self.confirm_pending()
                } else if self.palette.open {
                    self.submit_palette()
                } else {
                    self.send_composer()
                }
            }
            "composer.send" => self.send_composer(),
            "composer.interruptAndSend" => self.composer_interrupt_and_send(),
            "composer.recallPrevious" => {
                if !self.composer_secret() {
                    self.composer.recall_previous();
                }
                Ok(())
            }
            "composer.recallNext" => {
                self.composer.recall_next();
                Ok(())
            }
            "composer.cyclePermission" => self.cycle_allowed_permission(),
            "composer.cycleEffort" => self.cycle_picker_effort(),
            "composer.toggleFast" => self.toggle_or_set_fast_speed(""),
            "composer.locationPicker" => {
                if !self.new_composer() { self.open_new_thread()?; }
                self.toggle_composer_menu(ComposerMenu::Location);
                Ok(())
            }
            "plan.toggle" => self.toggle_plan_mode(),
            "browser.takeover" | "browser.resume" => {
                self.browser_session().set_takeover(command == "browser.takeover");
                Ok(())
            }
            "browser.allowOrigin" => {
                self.dispatch_inner("palette.open")?;
                self.palette.argument = crate::palette::argument_prompt(command);
                Ok(())
            }
            "panel.plan" => { self.show_panel_tab(PanelTab::Plan); Ok(()) }
            "panel.swarm" => {
                if !self.is_agy_panel_session() {
                    return Err("Antigravity の会話で開けます".into());
                }
                self.toggle_panel_tab(PanelTab::Swarm)
            }
            "plan.start" => self.start_work_from_plan(),
            "composer.permissionPicker" => { self.toggle_composer_menu(ComposerMenu::Approval); Ok(()) },
            "git.branchPicker" => {
                let Some(project) = self.project_git.project.as_ref() else { return Err("Git リポジトリがありません".into()); };
                let has_repo = match project {
                    project_terminal::ProjectTarget::Local(project) => hisyocode_core::git::project_git::branches(project).ok().flatten().is_some(),
                    project_terminal::ProjectTarget::Remote { .. } => self.project_git.branches.is_some(),
                };
                if !has_repo { return Err("Git リポジトリがありません".into()); }
                self.project_git.picker = true;
                if !self.new_composer() { self.thread_info_open = true; }
                Ok(())
            }
            "composer.modelPicker" if self.focus != Focus::Terminal => {
                self.open_model_picker();
                Ok(())
            }
            "composer.effortPicker" if self.focus != Focus::Terminal => {
                self.focus_effort_picker();
                Ok(())
            }
            "composer.stash" if !self.composer_secret() => {
                self.composer.stash_prompt()?;
                self.reset_composer_input();
                self.persist_thread_drafts();
                Ok(())
            }
            "composer.restoreStash" if !self.composer_secret() => {
                self.composer.restore_stash()?;
                self.reset_composer_input();
                self.persist_thread_drafts();
                Ok(())
            }
            "composer.stashes" if !self.composer_secret() => {
                if self.composer.prompt_stashes().is_empty() && !self.composer_has_prompt() {
                    return Err("退避した入力がありません".into());
                }
                self.toggle_composer_menu(ComposerMenu::Stashes);
                Ok(())
            }
            "composer.cite" => self.cite_current(),
            "composer.cycleSendMode" => {
                self.composer.cycle_send_mode();
                Ok(())
            }
            "composer.sendAndNew" => self.send_and_new(),
            "side.toggle" => {
                self.toggle_side_session();
                Ok(())
            }
            "side.sendDraft" => self.send_draft_to_side_session(),
            "side.discard" => self.discard_side_session(),
            "find.open" => {
                if self.displaying_web_plugin() || self.new_thread.open {
                    return Err("この画面では検索できません".into());
                }
                self.palette.close();
                self.settings.finish_archive_key.clear();
                self.settings.open = false;
                if self.session_grid_shown() {
                    self.request_grid_find_open();
                    return Ok(());
                }
                self.find.open = true;
                self.refresh_find();
                self.focus = Focus::Find;
                Ok(())
            }
            "find.next" => {
                self.find.next();
                Ok(())
            }
            "find.prev" => {
                self.find.prev();
                Ok(())
            }
            "list.toggleGroup" => {
                self.list_mode = self.list_mode.toggle();
                Ok(())
            }
            "workspace.toggleGrouping" => self.toggle_workspace_grouping(),
            "folder.remove" => self.request_folder_removal(None),
            "detail.cycleTools" => self.set_transcript_detail(self.fill.prefs.transcript_detail.next()),
            "detail.modeReplies" => self.set_transcript_detail(TranscriptDetail::Replies),
            "detail.modeThinking" => self.set_transcript_detail(TranscriptDetail::Thinking),
            "detail.modeTools" => self.set_transcript_detail(TranscriptDetail::Tools),
            "detail.prevMessage" | "detail.nextMessage" => {
                self.jump_to_message(command == "detail.prevMessage");
                Ok(())
            }
            "detail.actions" => {
                self.composer_menu = None;
                self.close_thread_info();
                self.thread_actions_open = !self.thread_actions_open && self.displayed_key().is_some();
                Ok(())
            }
            "detail.info" => {
                if self.displaying_hermes() || self.displaying_web_plugin() || self.displayed_key().is_none() {
                    return Err("スレッドを選んでください".into());
                }
                self.composer_menu = None;
                self.thread_actions_open = false;
                if self.thread_info_open {
                    self.close_thread_info();
                } else {
                    self.project_git.picker = false;
                    self.thread_info_open = true;
                }
                Ok(())
            }
            "thread.shareGuest" => {
                let key = self.displayed_key().ok_or("未選択")?;
                self.open_guest_share(&key)
            }
            "thread.copyRef" => self.copy_thread_ref(),
            "thread.copyLink" => {
                let key = self.displayed_key().ok_or("コピーする会話を選んでください")?;
                self.fill.clipboard = Some(deep_link::thread_url(&key));
                self.fill.note("会話リンクをコピーしました");
                Ok(())
            }
            "queue.hold" => self.queue_hold(true),
            "queue.resume" => self.queue_hold(false),
            "queue.remove" => self.queue_remove(),
            "queue.moveUp" => self.queue_move(-1),
            "queue.moveDown" => self.queue_move(1),
            "queue.edit" => self.queue_edit(),
            "queue.applyEdit" => self.queue_apply_edit(),
            "settings.toggleTheme" => {
                self.settings.toggle_light();
                self.save_state_file("preferences.theme.save", self.settings.theme_save())
            }
            "settings.cycleColorTheme" => self.apply_color_theme(self.settings.theme_preset.next()),
            "settings.cycleTextSize" => {
                let size = self.fill.prefs.text_size.next();
                self.set_text_size(size)?;
                self.fill.note(format!("文字の大きさ: {}", size.label()));
                Ok(())
            }
            "settings.colorTheme.default" => self.apply_color_theme(ThemePreset::Default),
            "settings.colorTheme.claude" => self.apply_color_theme(ThemePreset::Claude),
            "settings.colorTheme.codex" => self.apply_color_theme(ThemePreset::Codex),
            "settings.colorTheme.antigravity" => self.apply_color_theme(ThemePreset::Antigravity),
            "settings.colorTheme.grok" => self.apply_color_theme(ThemePreset::Grok),
            "features.toggleAutoWorktree" => self.toggle_feature("worktree"),
            "features.toggleAutoTitle" => self.toggle_feature("title"),
            "features.toggleAutoPrLink" => self.toggle_feature("pr"),
            "features.toggleSuggest" => self.toggle_feature("suggest"),
            "features.toggleAutoSettle" => self.toggle_feature("settle"),
            "features.toggleAutoCompact" => self.toggle_feature("compact"),
            "features.setCompactThreshold" => self.set_compact_threshold(),
            "features.decreaseCompactThreshold" => {
                self.save_compact_threshold(self.refresh.frame.features.auto_compact_threshold.saturating_sub(1))
            }
            "features.increaseCompactThreshold" => {
                self.save_compact_threshold(self.refresh.frame.features.auto_compact_threshold.saturating_add(1))
            }
            "features.toggleAutoArchive" => self.toggle_feature("archive"),
            "features.setArchiveAfter" => self.set_archive_after(),
            "features.decreaseArchiveAfter" => self.save_archive_after(
                hisyocode_core::secretary::extra::step_archive_hours(self.refresh.frame.features.auto_archive_hours, false),
            ),
            "features.increaseArchiveAfter" => self.save_archive_after(
                hisyocode_core::secretary::extra::step_archive_hours(self.refresh.frame.features.auto_archive_hours, true),
            ),
            "thread.rollback" => self.rollback_thread(),
            "thread.rollbackChoose" => self.open_rollback_dialog(),
            "thread.export" => self.export_thread(false),
            "thread.exportMessages" => self.export_thread(true),
            "thread.transfer" => self.open_transfer_dialog(),
            "thread.fork" => self.fork_thread(),
            "thread.forkWorktree" => self.fork_thread_with_options(Some(thread_actions::ForkWorktreeOptions::default())),
            "thread.switchProvider" => self.open_provider_switch_picker(),
            "thread.forkChoose" => self.open_fork_dialog(),
            "thread.compact" => self.compact_thread(),
            "thread.goalPause" => self.change_thread_goal(GoalAction::Pause, None, None),
            "thread.goalResume" => self.change_thread_goal(GoalAction::Resume, None, None),
            "thread.goalClear" => self.change_thread_goal(GoalAction::Clear, None, None),
            "pr.review" => self.review_pull_request(),
            "pr.merge" => self.request_merge_pull_request(),
            "pr.merge.confirm" => self.confirm_pending(),
            "pr.stack" => self.list_pr_stack(),
            "pr.status" => self.show_pr_status(),
            "pr.ciFix" => self.open_branch_ci_fix(),
            "pr.logs" => self.show_pr_logs(),
            "pr.rerun" => self.rerun_pr_checks(),
            "pr.watch" => self.watch_pr(),
            "pr.unwatch" => self.unwatch_pr(),
            "pr.threads" => self.list_review_threads(),
            "pr.reply" => self.reply_review_thread(),
            "pr.resolve" => self.resolve_review_thread(),
            "thread.retitle" => self.retitle_thread(),
            "thread.rename" => self.rename_thread(),
            "thread.renameInline" => self.begin_thread_rename(),
            "sidebar.filter" => {
                self.sidebar_menu = None;
                self.focus = Focus::SidebarFilter;
                Ok(())
            }
            "sidebar.filterClear" => {
                self.clear_sidebar_filter();
                Ok(())
            }
            "list.sortRecent" => self.set_thread_sort(hisyocode_core::settings::sidebar_layout::ThreadSort::Recent),
            "list.sortCreated" => self.set_thread_sort(hisyocode_core::settings::sidebar_layout::ThreadSort::Created),
            "list.sortManual" => self.set_thread_sort(hisyocode_core::settings::sidebar_layout::ThreadSort::Manual),
            "titles.setInstructions" => self.set_title_instructions(),
            "git.setBranchPrefix" => self.set_branch_prefix(),
            "git.setBranchInstructions" => self.set_branch_instructions(),
            "git.login" => self.login_git_host(),
            "folder.open" => self.open_folder_from_palette(),
            "files.toggle" => self.toggle_panel_tab(PanelTab::Files),
            "diff.search" => {
                self.toggle_diff_search();
                Ok(())
            }
            "diff.searchNext" | "diff.searchPrev" => {
                self.step_diff_search(command == "diff.searchNext");
                Ok(())
            }
            "diff.modeWorking" => self.select_diff_mode(project_git::DiffMode::Working),
            "diff.modeStaged" => self.select_diff_mode(project_git::DiffMode::Staged),
            "diff.modeUnstaged" => self.select_diff_mode(project_git::DiffMode::Unstaged),
            "diff.modeTurn" => self.select_diff_mode(project_git::DiffMode::Turn),
            "diff.modeBranch" => self.select_diff_mode(project_git::DiffMode::Branch),
            "diff.modeCommit" => self.select_diff_mode(project_git::DiffMode::Commit),
            "diff.openCommit" => self.open_diff_commit(false),
            "diff.generateCommit" => self.open_diff_commit(true),
            "diff.nextChange" | "diff.previousChange" => {
                self.step_diff_change(command == "diff.nextChange");
                Ok(())
            }
            "diff.layout" => {
                self.fill.prefs.diff_split = !self.fill.prefs.diff_split;
                self.save_right_panel();
                Ok(())
            }
            "diff.ignoreWhitespace" => {
                self.fill.prefs.diff_ignore_whitespace = !self.fill.prefs.diff_ignore_whitespace;
                self.save_right_panel();
                self.refresh_diff_search();
                Ok(())
            }
            "file.open" => self.open_file_from_palette(),
            "file.close" => {
                self.close_active_file_tab();
                Ok(())
            }
            "file.conversation" => {
                self.show_conversation();
                Ok(())
            }
            "file.nextTab" | "file.previousTab" => {
                self.cycle_file_tabs(command == "file.previousTab");
                Ok(())
            }
            "models.setPrice" => self.set_model_price(),
            "deepseek.add" => self.add_deepseek_backend(),
            "deepseek.remove" => self.remove_deepseek_backend(),
            "deepseek.setPrice" => self.set_deepseek_price(),
            "deepseek.toggleRouting" => self.update_deepseek_config(|config| {
                config.routing_enabled = !config.routing_enabled;
                Ok(())
            }),
            "deepseek.autoOrder" => self.update_deepseek_config(|config| {
                config.priority.clear();
                Ok(())
            }),
            "deepseek.useDefault" => {
                let id = self.settings.deepseek_edit_id().to_owned();
                self.update_deepseek_config(|config| {
                    if !config.backends.contains_key(&id) {
                        return Err("DeepSeek の接続先がありません".into());
                    }
                    config.active_backend = id;
                    Ok(())
                })
            }
            "deepseek.setBaseUrl" => self.set_deepseek_base_url(),
            "deepseek.setModels" => self.set_deepseek_models(),
            "deepseek.setApiKey" => self.set_deepseek_api_key(),
            "deepseek.clearApiKey" => self.clear_deepseek_api_key(),
            "models.clearPrice" => self.clear_model_price(),
            "models.hide" => self.hide_model(),
            "models.show" => self.show_model(),
            "repo.clone" => self.clone_repo(),
            "repo.init" => self.init_repo(),
            "repo.publish" => self.publish_repo(),
            "project.addRepo" => self.add_project_repo(),
            "project.removeRepo" => self.remove_project_repo(),
            "project.addExclude" => self.add_project_exclude(),
            "repos.switch" => self.cycle_project_repo(),
            "diff.toggle" => self.toggle_panel_tab(PanelTab::Diff),
            "git.createBranch" => self.create_branch(),
            "git.worktreeBase" => self.set_worktree_base(),
            "diff.comment" => self.add_diff_comment(),
            "diff.deleteComment" => self.delete_diff_comment(),
            "diff.openReview" => self.open_diff_review(false, None),
            "diff.runReview" => self.open_diff_review(true, None),
            "diff.insertComments" => self.insert_diff_comments(),
            "diff.sendComments" => self.send_diff_comments(),
            "diff.clearComments" => self.clear_diff_comments(),
            "action.add" => self.add_project_action(),
            "action.run" => self.run_project_action(),
            "action.stop" => self.stop_project_action(),
            "action.remove" => self.remove_project_action(),
            "pr.create" => self.create_pull_request(),
            "settings.resetProject" => self.reset_project_settings(),
            "thread.mention" => self.mention_selected(),
            "thread.openTerminal" => {
                let key = self.list.selected_session().map(ThreadKey::of).ok_or("未選択")?;
                self.continue_in_terminal(&key)
            }
            "thread.addToChat" => self.add_to_chat(),
            "thread.pinUp" => self.move_selected_pin(-1),
            "thread.pinDown" => self.move_selected_pin(1),
            "thread.neverSettle" => self.set_selected_never_settle(true),
            "thread.followSettle" => self.set_selected_never_settle(false),
            "thread.snoozeFor" => self.snooze_selected_for(),
            "prompt.use" => self.use_suggestion(),
            "issue.list" => self.list_issues(),
            "issue.create" => self.create_issue(),
            "providers.probe" => self.probe_providers(),
            "action.start" => self.start_project_action(),
            "action.setWhen" => self.set_action_when(),
            "worktree.addInclude" => self.add_worktree_include(),
            "worktree.removeInclude" => self.remove_worktree_include(),
            "worktree.openInclude" => self.open_worktree_include(),
            "worktree.openSetupError" => self.open_last_worktree_setup_failure(),
            "schedule.open" => self.open_schedule_dialog(),
            "instructions.edit" => self.open_provider_config(false),
            "hooks.edit" => self.open_provider_config(true),
            "automation.open" => self.open_automation(),
            "schedule.add" => self.add_schedule(),
            "schedule.remove" => self.remove_schedule(),
            "project.setName" => self.set_project_name(),
            "project.setIcon" => self.set_project_icon(),
            "project.pin" => self.set_project_pin(true),
            "project.unpin" => self.set_project_pin(false),
            "project.archive" => self.set_project_archived(true),
            "project.unarchive" => self.set_project_archived(false),
            "keys.bind" => self.bind_key(),
            "keys.replace" => self.replace_settings_key(),
            "keys.unassign" => self.unassign_key(),
            "keys.reset" => self.reset_keys(),
            "keys.list" => self.list_keys(),
            "storage.prune" => self.prune_storage(),
            "sidebar.toggle" => {
                self.sidebar.collapsed = !self.sidebar.collapsed;
                self.resources.close_card();
                let _ = self.save_sidebar_width();
                Ok(())
            }
            "sidebar.openArchive" => {
                self.reveal_sidebar_section(ARCHIVE_SECTION)?;
                if self.sidebar.collapsed {
                    self.sidebar.collapsed = false;
                    self.save_sidebar_width()?;
                }
                self.reveal_sidebar_archive.set(true);
                self.focus = Focus::List;
                Ok(())
            }
            "service.install" => self.install_service(),
            "service.remove" => self.remove_service(),
            "service.status" => self.refresh_service(),
            "thread.pin" => self.with_selected_key(|root, key| root.set_thread_pin(&key, true)),
            "thread.unpin" => self.with_selected_key(|root, key| root.set_thread_pin(&key, false)),
            "thread.settle" => self.settle_selected(),
            "thread.unsettle" => self.with_selected_key(|root, key| root.sidebar.unsettle(&root.list.sessions, &key)),
            "thread.snooze" => self.snooze_keys(&self.action_keys()),
            "thread.wake" => self.with_selected_key(|root, key| root.sidebar.wake(&root.list.sessions, &key)),
            "worktree.archive" => self.archive_selected_worktree(),
            "worktree.showArchivedDiff" => self.show_archived_worktree_diff(),
            "worktree.restore" => self.restore_selected_worktree(),
            "worktree.cleanup" => self.queue_worktree_archive(None, false),
            "worktree.cleanup.toggle" | "worktree.cleanup.count" | "worktree.cleanup.age" => self.update_worktree_cleanup(command),
            "thread.archive" => self.archive_keys(&self.action_keys()),
            "thread.unarchive" => self.with_selected_key(|root, key| {
                root.sidebar.unarchive(&root.list.sessions, &key)?;
                root.request_grid_sync();
                Ok(())
            }),
            "thread.delete" => self.delete_keys(&self.action_keys()),
            "thread.addLabel" | "thread.removeLabel" => {
                let labels: Vec<String> = self.palette_query().split([',', '、']).map(|label| label.trim().trim_start_matches('#').trim().to_owned())
                    .filter(|label| !label.is_empty()).collect();
                if labels.is_empty() {
                    return Err("ラベルを入力してください".into());
                }
                let keys = self.action_keys();
                if command == "thread.addLabel" {
                    self.sidebar.change_labels(&self.list.sessions, &keys, &labels, &[])?;
                } else {
                    self.sidebar.change_labels(&self.list.sessions, &keys, &[], &labels)?;
                }
                self.palette.close();
                Ok(())
            }
            terminal_history_ui::COMMAND => {
                self.open_terminal_history();
                Ok(())
            }
            "agentProject.status" => {
                let id = self.displayed_project().cloned()
                    .ok_or_else(|| self.label("プロジェクトを選んでください").to_owned())?;
                self.open_project_board(id);
                Ok(())
            }
            "agentProject.add" => {
                self.edit_agent_project(None);
                Ok(())
            }
            "thread.new" => {
                self.repo_message = None;
                self.open_new_thread()
            },
            "thread.newClose" => {
                self.close_new_thread();
                Ok(())
            }
            "thread.interrupt" => self.control_thread(false),
            "thread.stop" => self.control_thread(true),
            "thread.stopChildren" => self.stop_all_children(),
            "thread.toggleChildControls" => self.toggle_child_controls(),
            "thread.restart" => self.restart_thread(),
            "remote.routes" => {
                self.open_settings();
                self.settings.select_page(crate::settings::Page::Connection);
                Ok(())
            }
            "thread.fanout" => self.fanout(),
            "thread.fanoutDialog" => { self.open_fanout_dialog(); Ok(()) }
            "thread.fanoutCompare" => self.open_fanout_comparison(),
            "thread.delegate" => self.delegate_thread(),
            "thread.workSplit" => self.open_work_split(None),
            "composer.editFrom" => self.edit_from_here(),
            "composer.commitMessage" => self.commit_message_draft(),
            app_control_ui::MANAGE | app_control_ui::TAKE | app_control_ui::RESUME => self.app_control_command(command),
            window_capture_ui::COMMAND => self.open_window_picker(),
            "approval.answer" => self.answer_user_input(),
            "diagnostics.export" => self.export_diagnostics(),
            "thread.undo" => self.sidebar.undo(),
            "thread.settleRange" => {
                let keys = self.action_keys();
                self.settle_keys(&keys)
            }
            "toast.dismiss" => {
                self.sidebar.dismiss_toast();
                Ok(())
            }
            "approval.allow" | "approval.once" => self.decide_current_approval("allow"),
            "approval.always" => self.decide_current_approval("always"),
            "approval.deny" => self.decide_current_approval("deny"),
            "terminal.fullscreen" => self.toggle_fullscreen_terminal(false),
            "terminal.toggle" => self.toggle_project_terminal(),
            "terminal.add" => self.add_project_terminal(),
            "terminal.split" => self.split_project_terminal(false),
            "terminal.splitDown" => self.split_project_terminal(true),
            "terminal.focusNext" => self.focus_next_terminal_pane(),
            "terminal.search" => self.open_terminal_search(),
            "cursor.up" => {
                if self.palette.open {
                    self.palette.move_up();
                } else if !self.move_slash_highlight(-1) {
                    self.move_selection(-1);
                }
                Ok(())
            }
            "cursor.down" => {
                if self.palette.open {
                    self.palette.move_down();
                } else if !self.move_slash_highlight(1) {
                    self.move_selection(1);
                }
                Ok(())
            }
            "thread.prev" => {
                self.step_thread(-1);
                Ok(())
            }
            "thread.next" => {
                self.step_thread(1);
                Ok(())
            }
            "thread.nextAttention" => {
                self.next_attention();
                Ok(())
            }
            "sidebar.unreadOnly" => {
                self.sidebar_filter.unread_only = !self.sidebar_filter.unread_only;
                Ok(())
            }
            "thread.markAllRead" => {
                let keys: Vec<_> = self.unread.threads().iter().cloned().collect();
                self.mark_all_read(&keys);
                Ok(())
            }
            "thread.back" => {
                self.step_thread_history(-1);
                Ok(())
            }
            "thread.forward" => {
                self.step_thread_history(1);
                Ok(())
            }
            goto if goto.strip_prefix("thread.goto").and_then(|n| n.parse::<usize>().ok()).is_some_and(|n| (1..=9).contains(&n)) => {
                self.goto_thread(goto["thread.goto".len()..].parse::<usize>().unwrap() - 1);
                Ok(())
            }
            "cursor.extendUp" => {
                self.extend_selection(-1);
                Ok(())
            }
            "cursor.extendDown" => {
                self.extend_selection(1);
                Ok(())
            }
            "focus.next" => {
                if self.apply_highlighted_completion() {
                    return Ok(());
                }
                if self.apply_next_suggestion() {
                    return Ok(());
                }
                self.cycle_focus()
            }
            "focus.prev" => {
                // 入力欄では他のエージェント UI と同じく Shift+Tab で承認方法を切り替える。
                if self.focus == Focus::Composer {
                    return self.cycle_allowed_permission();
                }
                self.focus = match self.focus {
                    Focus::Composer | Focus::Terminal | Focus::TerminalSearch | Focus::LoginTerminal | Focus::Settings | Focus::Find | Focus::Side | Focus::SidebarFilter | Focus::ThreadRename | Focus::ForkBranch | Focus::ChildFollowUp | Focus::ChildApprovalAnswer => Focus::List,
                    Focus::List | Focus::Palette | Focus::Files | Focus::FileFilter | Focus::DiffSearch | Focus::CommitMessage | Focus::PlanEditor | Focus::FileDocument | Focus::BrowserAddress | Focus::PreviewField(_) | Focus::DeviceText | Focus::IssueSearch | Focus::GithubDraft | Focus::HermesPanel => Focus::Composer,
                };
                Ok(())
            }
            "thread.select" => self.submit_palette(),
            other => {
                if let Some(result) = self.dispatch_plugin_command(other) {
                    return result;
                }
                if let Some(result) = self.dispatch_fill(other) {
                    return result;
                }
                Err(format!("コマンドが見つかりません（{other}）"))
            }
        }
    }

    pub(crate) fn activate_command(&mut self, command: &'static str) -> Result<(), String> {
        if crate::palette::argument_prompt(command).is_some() {
            self.edit_settings_key(command);
            Ok(())
        } else {
            self.dispatch(command)
        }
    }

    pub(crate) fn command_with_value(&mut self, command: &str, value: &str) -> Result<(), String> {
        self.palette.query = value.to_owned();
        let result = self.dispatch(command);
        self.palette.query.clear();
        result
    }

    pub(crate) fn close_overlays(&mut self) {
        self.close_schedule_dialog();
        self.workspace_editor = None;
        self.project_editor = None;
        self.project_memory = None;
        self.project_assignments = None;
        self.project_board = None;
        self.project_thread_picker = None;
        self.session_group_editor = None;
        self.session_group_picker = None;
        self.composer_menu = None;
        self.plugins.bookmarks_open = false;
        self.plugins.page_editing = None;
        self.thread_actions_open = false;
        self.close_thread_info();
        self.sidebar_context = None;
        self.context_menu = None;
        self.project_git.picker = false;
        self.clear_diff_comment_target();
        // Esc で詳細カードを閉じる。計画カードは本文の代わりなので残す。
        self.fill.cards_for = None;
        self.palette.close();
        self.settings.finish_archive_key.clear();
        self.settings.open = false;
        self.pending_confirm = None;
        self.pending_child_worktree = None;
    }
}
