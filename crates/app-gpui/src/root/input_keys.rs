use super::*;

impl RootView {
    pub fn handle_key(&mut self, keystroke: &str) -> Result<(), String> {
        let normalized = keys::normalize(keystroke);
        if self.terminal_history.is_some() {
            self.terminal_history_key(&normalized);
            return Ok(());
        }
        if self.automation_open() && self.pending_confirm.is_none() {
            match normalized.as_str() {
                "escape" => self.close_automation(),
                "tab" | "shift-tab" => self.step_automation_focus(normalized == "shift-tab"),
                _ => {}
            }
            return Ok(());
        }
        if self.schedule_ui.dialog.is_some() && self.pending_confirm.is_none() {
            if normalized == "escape" { self.close_schedule_dialog(); }
            return Ok(());
        }
        if self.guest.dialog.is_some() {
            if normalized == "escape" {
                self.guest.dialog = None;
                self.focus_composer();
            }
            return Ok(());
        }
        if self.fanout_modal_open() {
            if normalized == "escape" { self.close_fanout_modal(); }
            return Ok(());
        }
        if self.provider_switch.dialog.is_some() {
            return match normalized.as_str() {
                "escape" => { self.close_provider_switch_dialog(); Ok(()) }
                "enter" => self.confirm_provider_switch(),
                _ => Ok(()),
            };
        }
        if let Some(dialog) = &self.rollback_dialog {
            return match normalized.as_str() {
                "escape" => { self.close_rollback_dialog(); self.focus_composer(); Ok(()) }
                "up" => self.select_rollback_entry(dialog.selected.saturating_sub(1)),
                "down" => self.select_rollback_entry((dialog.selected + 1).min(dialog.entries.len() - 1)),
                _ => Ok(()),
            };
        }
        if self.work_splits.editor.is_some() {
            return if normalized == "escape" { self.close_work_split(); Ok(()) } else { Err("unbound".into()) };
        }
        if self.delegate_dialog.is_some() {
            return self.delegate_dialog_key(&normalized);
        }
        if self.transfer_dialog.is_some() {
            return self.transfer_dialog_key(&normalized);
        }
        if self.fork_dialog.is_some() {
            return match normalized.as_str() {
                "escape" => { self.fork_dialog = None; self.fork_dialog_thread = None; self.focus_composer(); Ok(()) }
                "enter" => self.confirm_fork_dialog(),
                _ => Err("unbound".into()),
            };
        }
        if let Some(pending) = &self.pending_confirm {
            return match normalized.as_str() {
                "enter" if !confirm_ignores_enter(&pending.command) => self.dispatch("confirm"),
                "escape" => self.dispatch("palette.close"),
                _ => Ok(()),
            };
        }
        if let Some(result) = self.terminal_search_key(&normalized) {
            return result;
        }
        if self.lookup_key(&normalized).as_deref() == Some("terminal.fullscreen") {
            return self.toggle_fullscreen_terminal(false);
        }
        if let Some(command) = self.terminal_shortcut(&normalized) {
            return self.dispatch(&command);
        }
        if self.fullscreen_terminal() {
            return self.write_terminal_key(&normalized);
        }
        if normalized == "escape" && self.thread_info_open {
            if !std::mem::take(&mut self.project_git.picker) {
                self.close_thread_info();
            }
            return Ok(());
        }
        if normalized == "escape" && self.settings.open && self.settings.menu.take().is_some() {
            return Ok(());
        }
        if normalized == "escape" && self.settings.open && !self.palette.open && self.pending_confirm.is_none() {
            if self.settings.account_form.take().is_some() {
                return Ok(());
            }
            if self.settings.search_focused && !self.settings.query.is_empty() {
                self.settings.set_query(String::new());
                return Ok(());
            }
            if self.settings.focused_filter.is_some() && !self.settings.filter_text().is_empty() {
                self.settings.set_filter_text(String::new());
                return Ok(());
            }
            return self.dispatch("settings.close");
        }
        if self.usage_page.open && !self.settings.open && !self.palette.open {
            let command = if normalized == "escape" {
                Some("usage.close".to_string())
            } else {
                self.lookup_key(keystroke).filter(|command| matches!(
                    command.as_str(), "palette.open" | "settings.open" | "thread.new" | "sidebar.toggle"
                ))
            };
            return self.dispatch(&command.ok_or("unbound")?);
        }
        if self.terminal_input_focused() {
            if let Some(command) = self.terminal_input_shortcut(keystroke, &normalized) {
                return self.dispatch(&command);
            }
            return self.write_terminal_key(&normalized);
        }
        if self.settings.open && !self.palette.open && self.pending_confirm.is_none() {
            return self.handle_settings_key(&normalized);
        }
        if let Some(result) = self.github_search_key(&normalized) {
            return result;
        }
        if let Some(result) = self.device_text_key(&normalized) {
            return result;
        }
        if let Some(result) = self.github_draft_key(&normalized) {
            return result;
        }
        if let Some(result) = self.browser_address_key(&normalized) {
            return result;
        }
        if let Some(result) = self.preview_field_key(&normalized) {
            return result;
        }
        if let Some(result) = self.handle_web_plugin_page_key(&normalized) {
            return result;
        }
        if self.focus == Focus::HermesPanel && self.panel_tab() == Some(PanelTab::Hermes) {
            if let Some(result) = self.handle_hermes_editing_key(&normalized) {
                return result;
            }
        }
        if self.focus == Focus::DiffSearch && self.diff_search_open() && !self.palette.open {
            match normalized.as_str() {
                "escape" => return self.dispatch("diff.search"),
                "enter" => return self.dispatch("diff.searchNext"),
                "shift-enter" => return self.dispatch("diff.searchPrev"),
                "backspace" => return Ok(()),
                _ => {}
            }
        }
        if let Some(result) = self.project_files_key(&normalized) {
            return result;
        }
        if normalized == "escape" && (self.thread_actions_open || self.sidebar_context.is_some()
            || self.context_menu.is_some() || self.project_git.picker)
        {
            self.thread_actions_open = false;
            self.sidebar_context = None;
            self.context_menu = None;
            self.project_git.picker = false;
            return Ok(());
        }
        if !self.palette.open && !self.settings.open && self.pending_confirm.is_none()
            && self.composer_menu_key(&normalized)
        {
            return Ok(());
        }
        if let Some(result) = self.side_session_key(&normalized) {
            return result;
        }
        if normalized == "escape" && self.dismiss_hash_mention() {
            return Ok(());
        }
        if self.new_thread.open && self.file_view().is_none()
            && !self.palette.open && self.pending_confirm.is_none() && normalized == "escape"
        {
            self.close_new_thread();
            return Ok(());
        }
        if self.focus == Focus::ThreadRename && !self.palette.open && self.pending_confirm.is_none() {
            match normalized.as_str() {
                "escape" => {
                    self.cancel_thread_rename();
                    return Ok(());
                }
                "enter" => return self.commit_thread_rename(),
                "backspace" => {
                    if let Some(rename) = &mut self.thread_rename {
                        rename.text.pop();
                    }
                    return Ok(());
                }
                _ => {}
            }
        }
        if self.focus == Focus::SidebarFilter && !self.palette.open && self.pending_confirm.is_none() {
            match normalized.as_str() {
                "escape" => {
                    if self.sidebar_filter.text.is_empty() {
                        self.focus = Focus::List;
                    } else {
                        self.sidebar_filter.text.clear();
                    }
                    return Ok(());
                }
                "enter" => {
                    self.focus = Focus::List;
                    return Ok(());
                }
                "backspace" => {
                    self.sidebar_filter.text.pop();
                    return Ok(());
                }
                _ => {}
            }
        }
        if self.find.open
            && self.focus == Focus::Find
            && !self.palette.open
            && self.pending_confirm.is_none()
        {
            if normalized == "escape" && !self.find.query.is_empty() {
                self.set_find_query(String::new());
                return Ok(());
            }
            if normalized == "backspace" {
                let mut query = self.find.query.clone();
                query.pop();
                self.set_find_query(query);
                return Ok(());
            }
            if normalized == "enter" {
                self.find.next();
                return Ok(());
            }
            if normalized == "shift-enter" {
                self.find.prev();
                return Ok(());
            }
        }
        if self.palette.open {
            if normalized == "escape" && !self.palette.query.is_empty() {
                self.palette.edit_query(String::new());
                self.palette_scroll.scroll_to_item(0);
                return Ok(());
            }
            match normalized.as_str() {
                "up" => self.palette.move_up(),
                "down" => self.palette.move_down(),
                "enter" => return self.dispatch("confirm"),
                "backspace" => self.palette.delete_last(),
                _ => {
                    return self.lookup_key(keystroke)
                        .ok_or_else(|| "unbound".to_string())
                        .and_then(|command| self.dispatch(&command));
                }
            }
            self.palette_scroll.scroll_to_item(self.palette.selected);
            return Ok(());
        }
        if let Some(result) = self.child_input_key(&normalized) { return result; }
        if self.child_input_returned_to_list() && matches!(normalized.as_str(), "enter" | "shift-enter" | "backspace") {
            return Ok(());
        }
        if normalized == "escape" && self.input_target() == Some(InputField::Composer) && self.queue_editing.is_some() {
            self.cancel_queue_edit();
            return Ok(());
        }
        if normalized == "enter" && self.slash_keys_active() && self.slash_highlight == 0
            && !self.fill.prefs.shift_enter_sends && self.app_slash_route().is_some()
        {
            return self.dispatch("composer.send");
        }
        if normalized == "enter" && self.apply_highlighted_completion() {
            return Ok(());
        }
        if let Some(command) = self.lookup_key(keystroke).filter(|command| !is_terminal_only(command)) {
            if self.child_input_returned_to_list() && self.is_parent_composer_command(&command) {
                return Ok(());
            }
            return self.dispatch(&command);
        }
        if matches!(normalized.as_str(), "enter" | "shift-enter") && self.input_target() == Some(InputField::Composer) {
            // 送信と改行のどちらに Shift を付けるかは設定で入れ替える。
            if (normalized == "shift-enter") == self.fill.prefs.shift_enter_sends {
                return self.dispatch("composer.send");
            }
            self.type_text("\n");
            return Ok(());
        }
        if matches!(self.focus, Focus::Files | Focus::FileFilter) {
            return Err("unbound".into());
        }
        if normalized == "backspace" {
            self.composer.backspace();
            return Ok(());
        }
        if normalized == "enter" {
            return self.dispatch("composer.send");
        }
        Err("unbound".into())
    }

    fn handle_hermes_editing_key(&mut self, key: &str) -> Option<Result<(), String>> {
        let field = self.hermes.editing?;
        match key {
            "escape" => {
                self.hermes.editing = None;
                if !self.settings.open {
                    self.focus_composer();
                }
                Some(Ok(()))
            }
            "enter" => Some(if self.settings.open {
                self.dispatch("hermes.save")
            } else {
                self.reconnect_hermes()
            }),
            "backspace" => {
                match field {
                    InputField::HermesHost => self.hermes.host.pop(),
                    _ => self.hermes.profile.pop(),
                };
                Some(Ok(()))
            }
            _ => None,
        }
    }

    fn handle_settings_key(&mut self, key: &str) -> Result<(), String> {
        if matches!(key, "up" | "down") && self.input_target() == Some(InputField::BundleSource) {
            return Ok(());
        }
        if let Some(result) = self.handle_plugin_settings_key(key) {
            return result;
        }
        if self.settings.focused_filter.is_none() && !self.settings.search_focused {
            if let Some(result) = self.handle_hermes_editing_key(key) {
                return result;
            }
        }
        match key {
            "enter" if self.input_target() == Some(InputField::ProviderAccountName) => return self.add_provider_account(),
            "up" | "down" if matches!(self.input_target(), Some(InputField::AgentMcp(_))) => {}
            "up" | "down" => {
                let delta = if key == "up" { -1 } else { 1 };
                if self.settings.query.trim().is_empty() {
                    self.settings.move_page(delta);
                    self.remember_settings_page();
                } else {
                    crate::settings::move_search(self, delta);
                }
            }
            "enter" if self.settings.search_focused => crate::settings::submit_search(self),
            "backspace" if self.settings.focused_filter.is_some() => {
                let mut query = self.settings.filter_text().to_owned();
                query.pop();
                self.settings.set_filter_text(query);
            }
            "backspace" if self.settings.search_focused => {
                let mut query = self.settings.query.clone();
                query.pop();
                self.settings.set_query(query);
            }
            _ if self.settings.scroll_key(key) => {}
            _ => return self.lookup_key(key)
                .filter(|command| matches!(command.as_str(), "palette.open" | "settings.open"))
                .ok_or_else(|| "unbound".to_string())
                .and_then(|command| self.dispatch(&command)),
        }
        Ok(())
    }

    fn terminal_input_shortcut(&self, stroke: &str, normalized: &str) -> Option<String> {
        self.lookup_key(stroke).filter(|command| {
            matches!(command.as_str(), "terminal.toggle" | "files.toggle")
                || (command == "palette.open" && (self.focus == Focus::LoginTerminal || normalized == "cmd-k"))
        })
    }

    pub(super) fn on_window_key(&mut self, event: &KeyDownEvent, stroke: &str, cx: &mut Context<Self>) -> (bool, bool) {
        let root_key = |handled| (handled, handled);
        if stroke == "escape" && self.thread_info_open {
            return root_key(self.handle_key(stroke).is_ok());
        }
        if self.project_editor_key(stroke) || self.workspace_editor_key(stroke) {
            return (true, true);
        }
        if let Some(result) = self.terminal_search_key(stroke) {
            let error = result.err();
            let changed = stroke == "escape" || self.last_error != error;
            self.last_error = error;
            if !changed {
                self.notify_terminal(cx);
            }
            return (true, changed);
        }
        if self.usage_page.open && !self.settings.open && !self.palette.open {
            return root_key(self.handle_key(stroke).is_ok());
        }
        if self.focus == Focus::Terminal && self.terminal_input_focused() {
            match stroke {
                "ctrl-shift-c" | "cmd-c" => {
                    self.copy_project_terminal();
                    return (true, false);
                }
                "ctrl-shift-v" | "cmd-v" => {
                    let error = self.last_error.clone();
                    self.paste_terminal_clipboard(cx);
                    return (true, self.last_error != error);
                }
                _ => {}
            }
        }
        if self.focus == Focus::LoginTerminal && self.terminal_input_focused() {
            use terminal_worker::Command;
            match stroke {
                "ctrl-shift-c" | "cmd-c" => {
                    if let Some(terminal) = self.active_login_terminal_ref() {
                        terminal.worker.send(Command::Copy);
                    }
                    return (true, false);
                }
                "ctrl-v" | "ctrl-shift-v" | "cmd-v" => {
                    if let Some(text) = cx.read_from_clipboard().and_then(|item| item.text()) {
                        if let Some(terminal) = self.active_login_terminal_ref() {
                            terminal.worker.send(Command::Paste(text));
                        }
                    }
                    return (true, false);
                }
                _ => {}
            }
        }
        if self.composer_menu.is_some() && self.composer_menu_key(stroke) {
            return (true, true);
        }
        if self.folder_editor_open() && self.pending_confirm.is_none() {
            return (false, false);
        }
        if self.terminal_input_focused() {
            let normalized = keys::normalize(stroke);
            let root_changed = self.focus != Focus::Terminal
                || self.rollback_dialog.is_some() || self.fork_dialog.is_some()
                || self.lookup_key(&normalized).as_deref() == Some("terminal.fullscreen")
                || self.terminal_shortcut(&normalized).is_some()
                || self.terminal_input_shortcut(stroke, &normalized).is_some();
            let handled = if root_changed {
                self.handle_key(stroke).is_ok()
            } else {
                self.write_terminal_key(&normalized).is_ok()
            } || event.keystroke.key_char.as_deref().is_some_and(|text| text.chars().any(char::is_control));
            return (handled, root_changed && handled);
        }
        if self.settings.open && !self.palette.open && self.pending_confirm.is_none() {
            return root_key(self.handle_key(stroke).is_ok());
        }
        if let Some(result) = self.project_files_key(stroke) {
            self.last_error = result.err();
            return (true, true);
        }
        if let Some(command) = self.lookup_key(stroke) {
            if command.starts_with("approval.") {
                if !self.desktop_services && self.remote_selected.is_none() && !self.displaying_hermes() && !self.displaying_web_plugin() {
                    self.live.refresh();
                }
                if !self.has_open_approval() {
                    return (true, true);
                }
            }
            if self.handle_key(stroke).is_ok() && matches!(command.as_str(), "thread.copyRef" | "thread.copyLink") {
                self.write_thread_copy_to_clipboard(cx);
            }
            return (true, true);
        }
        root_key(self.handle_key(stroke).is_ok()
            || event.keystroke.key_char.as_deref().is_some_and(|text| text.chars().any(char::is_control)))
    }
}

pub(super) fn keystroke_label(keystroke: &Keystroke) -> String {
    let mut parts = Vec::new();
    if keystroke.modifiers.control {
        parts.push("ctrl");
    }
    if keystroke.modifiers.alt {
        parts.push("alt");
    }
    if keystroke.modifiers.shift {
        parts.push("shift");
    }
    if keystroke.modifiers.platform {
        parts.push("cmd");
    }
    parts.push(keystroke.key.as_str());
    keys::normalize(&parts.join("-"))
}

impl RootView {
    pub(crate) fn ensure_focus(&mut self, cx: &mut Context<Self>) -> FocusHandle {
        self.focus_handle
            .get_or_insert_with(|| cx.focus_handle())
            .clone()
    }
}
