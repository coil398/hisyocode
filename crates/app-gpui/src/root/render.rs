use super::*;

impl Render for RootView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self.companion.is_some() {
            return ui_diagnostics::TimedElement(self.render_companion(window, cx).into_element());
        }
        self.run_conversation_requests(window, cx);
        self.run_grid_requests(window, cx);
        self.run_popout_requests(window, cx);
        self.refresh_app_control_ui(cx);
        let _span = ui_diagnostics::span("render.root");
        #[cfg(any(target_os = "macos", test))]
        crate::app_menu::apply_language(self.fill.prefs.language, cx);
        self.sync_provider_switch(Some(cx));
        self.sync_side_owner();
        self.release_conversation_preview_images(window);
        if self.rollback_dialog_thread.as_ref().is_some_and(|key| self.displayed_key().as_ref() != Some(key)) {
            self.close_rollback_dialog();
        }
        self.persist_thread_drafts();
        window.set_paint_motion_enabled(!crate::theme::reduce_motion(cx));
        window.set_tooltip_show_delay(crate::theme::MOTION_DELAY_TOOLTIP);
        if let Some(spinner) = &self.turn_spinner {
            spinner.clear();
        }
        let rem = crate::theme::text_rem_size(self.fill.prefs.text_size);
        let previous = window.rem_size();
        if previous != rem {
            window.set_rem_size(rem);
            let scale_change = rem / previous;
            crate::theme::remeasure_text_rows(&self.detail_list, scale_change);
            for tabs in self.file_tabs.values() {
                tabs.remeasure_prose(scale_change);
            }
        }
        ui_diagnostics::beat();
        if self.queue_editing.as_ref().is_some_and(|edit| self.queue_key().as_ref() != Some(&edit.key)) {
            self.cancel_queue_edit();
        }
        self.sync_thread_draft();
        self.sync_plan_panel();
        self.restore_failed_send_draft();
        self.drive_app_update(cx);
        self.drive_terminal_history(cx);
        crate::settings::agent_mcp_settings::sync(self, cx);
        crate::settings::bundle_settings::sync(self, cx);
        crate::settings::lsp_settings::sync(self, cx);
        if self.settings.open && matches!(self.settings.page(), crate::settings::Page::Sharing | crate::settings::Page::Connection) {
            crate::settings::mcp_settings::check_tailnet(self, cx);
        }
        if self.settings.open && self.settings.page() == crate::settings::Page::Providers
            && self.settings.provider_status_loading == 0
            && (!self.settings.provider_status_loaded
                || self.settings.provider_checked.is_some_and(|checked| checked.elapsed() >= provider_updates::CHECK_INTERVAL)) {
            self.refresh_provider_status(cx);
        }
        if self.settings.open && self.settings.page() == crate::settings::Page::Providers {
            self.refresh_provider_accounts(cx);
        }
        self.refresh_picker_accounts(cx);
        self.sync_empty_composer();
        if self.fullscreen_terminal() {
            self.plugins.webview.borrow_mut().hide_all();
        }
        self.sync_webview_state(window, cx);
        self.sidebar.sync_clock();
        self.refresh_detail(cx);
        self.sync_settings_data(cx);
        self.sync_model_picker(cx);
        self.sync_find(cx);
        self.refresh_palette_history(cx);
        Theme::set_light(self.settings.light);
        Theme::set_preset(self.settings.theme_preset);
        self.open_pending_folder(cx);
        self.sync_composer_attachments();
        self.drive_window_picker(cx);
        self.sync_file_preview(cx);
        self.sync_image_lightbox(window, cx);
        self.sync_right_panel_reveal(window, cx);
        let closing_right_panel = self.panel_tab().is_none() && self.rendered_right_panel_tab().is_some();
        self.sync_right_panel_content(window, cx);
        self.refresh_lsp_on_focus_or_project_change(self.is_any_window_active(window, cx), cx);
        self.sync_diff_actions(cx);
        if (!self.desktop_services || self.is_any_window_active(window, cx)) && !self.settings.open && !self.usage_page.open {
            self.sync_project_git(cx);
            self.sync_scoped_diff(cx);
            self.sync_diff_review(cx);
            self.sync_git_flow(cx);
        }
        self.sync_folder_browser(cx);
        self.reset_tool_expansion_for_thread();
        let hide_hover = self.lightbox.is_some() || self.annotation.is_some() || self.settings.open || self.palette.open
            || self.pending_confirm.is_some() || self.rollback_dialog.is_some()
            || self.thread_actions_open || self.sidebar_context.is_some();
        crate::theme::hide_hover_tooltips(cx, hide_hover);
        crate::theme::set_conversation_fonts(cx, &self.fill.prefs.body_font, &self.fill.prefs.code_font);
        crate::theme::set_open_triggers(cx, [
            (self.thread_info_open, "thread-info"),
            (self.composer_menu == Some(ComposerMenu::Model), "composer-model"),
            (matches!(self.composer_menu, Some(ComposerMenu::Approval | ComposerMenu::Overflow)), "composer-approval"),
            (self.right_panel.overflow_open, "right-panel-more"),
            (self.terminal_menu_open(), "terminal-menu"),
            (self.sidebar_menu == Some(SidebarMenu::Filter), "sidebar-filter-menu"),
            (self.sidebar_menu == Some(SidebarMenu::Sort), "sidebar-sort-menu"),
        ].into_iter().filter_map(|(open, id)| open.then_some(id)).collect());
        if hide_hover {
            self.resources.close_card();
        }
        let (pane_title, pane_status) = self.window_title_parts();
        self.sync_unread_visibility(window);
        self.sidebar.sync_finish_toast_visibility(self.finish_toast_hidden());
        let theme = Theme::current();
        if self.focus != Focus::List {
            self.clear_child_input_list_focus();
        }
        self.sync_child_answer_target();
        let focus = self.ensure_focus(cx).tab_stop(self.settings.open);
        if let Some(annotation) = &self.annotation {
            annotation.focus(window);
        } else if let Some(lightbox) = &self.lightbox {
            lightbox.focus(window);
        } else if std::mem::take(&mut self.settings.focus_nav) || window.focused(cx).is_none() || self.rollback_dialog.is_some()
            || (self.focus != Focus::List && self.focus != Focus::Settings && self.input_target().is_some()
                && !self.companion_owns_focus()
                && !self.tile_find_owns_focus(cx))
        {
            focus.focus(window);
        }
        self.restore_companion_focus(window, cx);
        self.sync_text_input(window, cx);
        self.init_window_regions(cx);
        let viewport_height = window.viewport_size().height;
        let widths = self.window_widths(window);
        if widths.panel == 0. && !self.popout_open() && self.preview_visible() {
            self.plugins.webview.borrow_mut().hide_all();
        }
        let content_width = self.conversation_content_width(&widths);
        let composer_column = || div().flex().flex_col().w(px(content_width)).min_w_0().mx_auto();
        self.resize_project_terminal(window, widths.available - widths.sidebar);
        let file_open = self.file_preview_visible();
        self.sync_file_preview_image(
            file_open && !self.fullscreen_terminal() && !self.settings.open && !self.usage_page.open,
            window,
            cx,
        );
        let terminal_visible = self.project_terminal_drawing(window, cx)
            && (!self.displaying_web_plugin() || file_open);
        let wide_info = (widths.conversation - widths.content) * 0.5
            >= THREAD_INFO_WIDTH + f32::from(crate::theme::SP_4 + crate::theme::SP_2);
        self.thread_info_card_wide = wide_info;
        self.refresh_usage_on_render(self.is_any_window_active(window, cx), cx);
        let sidebar_layout = self.cached_sidebar_layout();
        self.set_window_title(window, pane_title.as_deref(), pane_status);
        let views = self.window_regions.as_ref().unwrap().clone();
        let detail = (!self.settings.open && !self.usage_page.open && !self.new_thread.open && !file_open && !self.displaying_web_plugin() && !self.session_grid_shown())
            .then(|| views.transcript.clone());
        // Cached regions skip paint when only the composer or animation changes.
        if let Some(durations) = &self.live_durations {
            durations.retain(|view| {
                !self.settings.open && self.can_paint_over_main_view()
                    && (view == views.sidebar.entity_id()
                        || detail.as_ref().is_some_and(|detail| view == detail.entity_id())
                        || self.session_grid.is_visible_tile_entity(view)
                        || (!self.usage_page.open && self.panel_tab().is_some()
                            && view == views.right_panel.entity_id()))
            });
        }
        self.load_provider_config(cx);
        let body = div()
            .id("hisyocode-root")
            .track_focus(&focus)
            .key_context("hisyocode")
            .flex()
            .flex_row()
            .size_full()
            .min_w(crate::theme::WIDE_W)
            .bg(rgb(theme.bg[1]))
            .text_color(rgb(theme.fg[0]))
            .text_size(crate::theme::TEXT_SM)
            .when_some(crate::theme::font_sans(), |root, font| root.font_family(font))
            .capture_any_mouse_down(cx.listener(|this, _, _, cx| {
                if std::mem::replace(&mut this.keyboard_navigation, false) {
                    cx.notify();
                }
            }))
            .on_mouse_down(gpui::MouseButton::Left, cx.listener(|this, _, _, cx| {
                if this.clear_readonly_selection() {
                    cx.notify();
                }
            }))
            .on_mouse_move(cx.listener(|this, event: &gpui::MouseMoveEvent, window, cx| {
                if this.drag_grid_splitter(event) || this.drag_conversation_divider(event) || this.drag_sidebar(event) || this.drag_terminal(event, window) || this.drag_project_files(event, window) || this.drag_side_session(event, window) {
                    cx.notify();
                }
            }))
            .on_mouse_up(gpui::MouseButton::Left, cx.listener(|this, _, _, cx| {
                let terminal_focused = this.focus == Focus::Terminal && this.terminal_input_focused();
                let error = terminal_focused.then(|| this.last_error.clone());
                this.finish_grid_splitter_drag(cx);
                this.finish_conversation_drag();
                this.finish_sidebar_drag();
                this.finish_terminal_drag();
                this.finish_project_files_drag();
                this.finish_side_session_drag();
                if !terminal_focused || error.as_ref() != Some(&this.last_error) {
                    cx.notify();
                }
            }))
            .on_mouse_up_out(gpui::MouseButton::Left, cx.listener(|this, _, _, cx| {
                this.finish_grid_splitter_drag(cx);
                this.finish_conversation_drag();
            }))
            .on_key_up(cx.listener(|this, event: &gpui::KeyUpEvent, _window, _| {
                #[cfg(windows)]
                this.log_ime_key("gpui.key_up", &event.keystroke, false, _window);
                if matches!(event.keystroke.key.as_str(), "enter" | "escape") {
                    this.ime_cancel_key_up();
                }
            }))
            .capture_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                let stroke = keystroke_label(&event.keystroke);
                if this.take_app_control_key(&stroke) {
                    cx.stop_propagation();
                    cx.notify();
                    return;
                }
                if this.app_control.open && !this.palette.open {
                    match stroke.as_str() {
                        "escape" => this.close_app_control(),
                        _ if this.lookup_key(&stroke).as_deref() == Some("palette.open") => {
                            this.last_error = this.dispatch_inner("palette.open").err();
                        }
                        _ => {}
                    }
                    cx.stop_propagation();
                    cx.notify();
                    return;
                }
                if this.transfer_dialog.is_some() || this.delegate_dialog.is_some() || this.terminal_history.is_some() { return; }
                let project_terminal_input = this.focus == Focus::Terminal && this.terminal_input_focused();
                if (this.focus == Focus::List || (event.keystroke.key == "tab" && !project_terminal_input))
                    && !std::mem::replace(&mut this.keyboard_navigation, true)
                {
                    cx.notify();
                }
                if this.provider_config.is_some() { return; }
                if this.capture_conversation_shortcut(&stroke, window, cx) {
                    cx.stop_propagation();
                    return;
                }
                if this.rollback_dialog.is_some() || this.provider_switch.dialog.is_some() {
                    this.last_error = this.handle_key(&stroke).err();
                    this.ensure_focus(cx).focus(window);
                    cx.stop_propagation();
                    cx.notify();
                } else if this.annotation_key(&stroke, window, cx) || this.image_key(&stroke, window, cx) {
                    cx.stop_propagation();
                } else if stroke == "escape" && cx.stop_active_drag(window) {
                    cx.stop_propagation();
                } else if this.pending_confirm.is_some() {
                    this.last_error = this.handle_key(&stroke).err();
                    cx.stop_propagation();
                    cx.notify();
                } else if this.lookup_key(&stroke).as_deref() == Some("terminal.fullscreen") {
                    this.last_error = this.toggle_fullscreen_terminal(false).err();
                    this.ensure_focus(cx).focus(window);
                    cx.stop_propagation();
                    cx.notify();
                } else if this.fullscreen_terminal() {
                    if let Some(result) = this.terminal_search_key(&stroke) {
                        let error = result.err();
                        let changed = stroke == "escape" || this.last_error != error;
                        this.last_error = error;
                        this.ensure_focus(cx).focus(window);
                        cx.stop_propagation();
                        if changed { cx.notify(); } else { this.notify_terminal(cx); }
                    } else if let Some(command) = this.terminal_shortcut(&stroke) {
                        this.last_error = this.dispatch(&command).err();
                        this.ensure_focus(cx).focus(window);
                        cx.stop_propagation();
                        cx.notify();
                    } else if this.focus != Focus::TerminalSearch
                        && (this.ime_commit_key(&event.keystroke.key, cx)
                            || (!this.is_composing() && this.write_terminal_key(&stroke).is_ok()))
                    {
                        cx.stop_propagation();
                    }
                }
            }))
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                if this.companion_owns_focus() { return; }
                if this.guest.dialog.is_some() || this.fanout_modal_open() {
                    let _ = this.handle_key(&keystroke_label(&event.keystroke));
                    cx.stop_propagation();
                    cx.notify();
                    return;
                }
                if this.fullscreen_terminal() {
                    return;
                }
                #[cfg(windows)]
                this.log_ime_key("gpui.key_down", &event.keystroke, event.is_held, window);
                let input = this.platform_input_target(window);
                let focus = this.focus;
                this.reset_text_caret();
                if this.ime_commit_key(&event.keystroke.key, cx)
                    || (event.is_held && event.keystroke.key == "enter" && !event.keystroke.modifiers.shift
                        && matches!(input, Some(InputField::ChildFollowUp | InputField::ChildApprovalAnswer)))
                    || (event.is_held && event.keystroke.key == "enter" && this.input_target() == Some(InputField::Composer)
                        && event.keystroke.modifiers.shift == this.fill.prefs.shift_enter_sends)
                {
                    cx.stop_propagation();
                    this.notify_text_input(input, cx);
                    return;
                }
                if this.is_composing() {
                    // XKB can return a composed character through the platform's key-to-text path.
                    if event.keystroke.key_char.as_deref().is_none_or(|text| text.chars().any(char::is_control)) {
                        cx.stop_propagation();
                    }
                    this.notify_text_input(input, cx);
                    return;
                }
                if this.session_group_editor.is_some() {
                    let stroke = keystroke_label(&event.keystroke);
                    if this.session_group_editor_key(&stroke, event.is_held, cx) {
                        this.ensure_focus(cx).focus(window);
                        cx.notify();
                    } else if this.on_text_edit_key(&stroke, window, cx) {
                        this.notify_text_input(input, cx);
                    } else if input.is_some() && event.keystroke.key_char.as_deref()
                        .is_some_and(|text| !text.chars().any(char::is_control))
                    {
                        return;
                    }
                    cx.stop_propagation();
                    return;
                }
                if this.session_group_picker.is_some() {
                    let stroke = keystroke_label(&event.keystroke);
                    if this.session_group_picker_key(&stroke, event.is_held, cx) {
                        this.ensure_focus(cx).focus(window);
                        cx.notify();
                    } else if this.on_text_edit_key(&stroke, window, cx) {
                        this.notify_text_input(input, cx);
                    } else if input.is_some() && event.keystroke.key_char.as_deref()
                        .is_some_and(|text| !text.chars().any(char::is_control))
                    {
                        return;
                    }
                    cx.stop_propagation();
                    return;
                }
                if this.project_thread_picker.is_some() {
                    let stroke = keystroke_label(&event.keystroke);
                    if this.project_thread_picker_key(&stroke, event.is_held, cx) {
                        this.ensure_focus(cx).focus(window);
                        cx.notify();
                    } else if this.on_text_edit_key(&stroke, window, cx) {
                        this.notify_text_input(input, cx);
                    } else if input.is_some() && event.keystroke.key_char.as_deref()
                        .is_some_and(|text| !text.chars().any(char::is_control))
                    {
                        return;
                    }
                    cx.stop_propagation();
                    return;
                }
                if this.project_board.is_some() {
                    let stroke = keystroke_label(&event.keystroke);
                    if !event.is_held || matches!(stroke.as_str(), "tab" | "shift-tab" | "up" | "down" | "left" | "right") {
                        this.project_board_key(&stroke, cx);
                        this.ensure_focus(cx).focus(window);
                        cx.notify();
                    }
                    cx.stop_propagation();
                    return;
                }
                if (this.project_memory.is_some() || this.project_assignments.is_some()) && this.pending_confirm.is_none() {
                    let stroke = keystroke_label(&event.keystroke);
                    if this.project_assignments_key(&stroke) || this.project_memory_key(&stroke) {
                        this.ensure_focus(cx).focus(window);
                        cx.notify();
                    } else if this.on_text_edit_key(&stroke, window, cx) {
                        this.notify_text_input(input, cx);
                    } else if input.is_some() && event.keystroke.key_char.as_deref()
                        .is_some_and(|text| !text.chars().any(char::is_control))
                    {
                        return;
                    }
                    cx.stop_propagation();
                    return;
                }
                if this.provider_config.is_some() {
                    let stroke = keystroke_label(&event.keystroke);
                    if (!event.is_held || matches!(stroke.as_str(), "tab" | "shift-tab"))
                        && this.provider_config_navigation(&stroke, cx)
                    {
                        this.ensure_focus(cx).focus(window);
                    } else if this.on_text_edit_key(&stroke, window, cx) {
                        this.notify_text_input(input, cx);
                    } else if input.is_some() && event.keystroke.key_char.as_deref()
                        .is_some_and(|text| !text.chars().any(char::is_control))
                    {
                        return;
                    }
                    cx.stop_propagation();
                    cx.notify();
                    return;
                }
                if this.automation_open() && this.pending_confirm.is_none() {
                    let stroke = keystroke_label(&event.keystroke);
                    if stroke == "escape" {
                        this.close_automation();
                    } else if matches!(stroke.as_str(), "tab" | "shift-tab") {
                        this.step_automation_focus(stroke == "shift-tab");
                        this.ensure_focus(cx).focus(window);
                    } else if matches!(stroke.as_str(), "enter" | "space") && !event.is_held
                        && this.activate_automation_button(cx)
                    {
                        this.ensure_focus(cx).focus(window);
                    } else if stroke == "enter" && matches!(input, Some(InputField::Automation(automation_ui::Field::Prompt(_)))) {
                        this.insert_input(input.unwrap(), "\n");
                    } else if !this.on_text_edit_key(&stroke, window, cx)
                        && event.keystroke.key_char.as_deref().is_some_and(|text| !text.chars().any(char::is_control))
                    {
                        return;
                    }
                    cx.stop_propagation();
                    cx.notify();
                    return;
                }
                if this.schedule_ui.dialog.is_some() && this.pending_confirm.is_none() {
                    let stroke = keystroke_label(&event.keystroke);
                    if stroke == "escape" {
                        this.close_schedule_dialog();
                    } else if stroke == "tab" || stroke == "shift-tab" {
                        let backwards = stroke == "shift-tab";
                        if this.step_schedule_field(backwards) {
                            this.ensure_focus(cx).focus(window);
                        } else if backwards {
                            window.focus_prev();
                        } else {
                            window.focus_next();
                        }
                    } else if matches!(stroke.as_str(), "enter" | "space") && !event.is_held
                        && this.activate_schedule_button()
                    {
                        this.ensure_focus(cx).focus(window);
                    } else if stroke == "enter" && input == Some(InputField::Schedule(schedule_ui::ScheduleField::Prompt)) {
                        this.insert_input(InputField::Schedule(schedule_ui::ScheduleField::Prompt), "\n");
                    } else if !this.on_text_edit_key(&stroke, window, cx)
                        && event.keystroke.key_char.as_deref().is_some_and(|text| !text.chars().any(char::is_control))
                    {
                        return;
                    }
                    cx.stop_propagation();
                    cx.notify();
                    return;
                }
                if this.terminal_history.is_some() {
                    let stroke = keystroke_label(&event.keystroke);
                    if matches!(stroke.as_str(), "escape" | "enter" | "up" | "down") {
                        if !event.is_held || matches!(stroke.as_str(), "up" | "down") {
                            this.terminal_history_key(&stroke);
                            this.ensure_focus(cx).focus(window);
                        }
                    } else if !this.on_text_edit_key(&stroke, window, cx)
                        && event.keystroke.key_char.as_deref().is_some_and(|text| !text.chars().any(char::is_control))
                    {
                        return;
                    }
                    cx.stop_propagation();
                    cx.notify();
                    return;
                }
                if this.delegate_dialog.is_some() {
                    let stroke = keystroke_label(&event.keystroke);
                    if matches!(stroke.as_str(), "escape" | "enter" | "shift-enter" | "cmd-enter" | "ctrl-enter" | "tab" | "shift-tab") {
                        if !event.is_held { this.last_error = this.delegate_dialog_key(&stroke).err(); }
                    } else if !this.on_text_edit_key(&stroke, window, cx)
                        && event.keystroke.key_char.as_deref().is_some_and(|text| !text.chars().any(char::is_control))
                    {
                        return;
                    }
                    cx.stop_propagation();
                    cx.notify();
                    return;
                }
                if this.transfer_dialog.is_some() {
                    let stroke = keystroke_label(&event.keystroke);
                    if matches!(stroke.as_str(), "escape" | "enter" | "tab" | "shift-tab") {
                        if !event.is_held {
                            this.last_error = this.transfer_dialog_key(&stroke).err();
                        }
                    } else if !this.on_text_edit_key(&stroke, window, cx)
                        && event.keystroke.key_char.as_deref().is_some_and(|text| !text.chars().any(char::is_control))
                    {
                        return;
                    }
                    cx.stop_propagation();
                    cx.notify();
                    return;
                }
                let modifiers = event.keystroke.modifiers;
                let focused = window.focused(cx);
                let tool_focused = focused.as_ref().is_some_and(|current| Some(current) != this.focus_handle.as_ref());
                if this.settings.open && !this.palette.open && this.pending_confirm.is_none()
                    && !this.terminal_input_focused()
                {
                    let key = keystroke_label(&event.keystroke);
                    if matches!(key.as_str(), "tab" | "shift-tab") {
                        this.settings.search_focused = false;
                        this.settings.focused_filter = None;
                        this.hermes.editing = None;
                        this.plugins.settings_editing = None;
                        if modifiers.shift {
                            window.focus_prev();
                        } else {
                            window.focus_next();
                        }
                        cx.stop_propagation();
                        cx.notify();
                        return;
                    }
                    if key == "enter" && this.input_target() == Some(InputField::BundleSource) {
                        if !event.is_held {
                            crate::settings::bundle_settings::start_preview(this, cx);
                        }
                        cx.stop_propagation();
                        return;
                    }
                    if tool_focused && this.settings.scroll_key(&key) {
                        cx.stop_propagation();
                        cx.notify();
                        return;
                    }
                }
                if event.keystroke.key == "escape" && this.right_panel.overflow_open {
                    this.right_panel.overflow_open = false;
                    cx.stop_propagation();
                    cx.notify();
                    return;
                }
                if event.keystroke.key == "escape" && this.sidebar_menu.take().is_some() {
                    cx.stop_propagation();
                    cx.notify();
                    return;
                }
                if event.keystroke.key == "escape" && this.context_menu.take().is_some() {
                    cx.stop_propagation();
                    cx.notify();
                    return;
                }
                if event.keystroke.key == "escape" && tool_focused && !this.thread_actions_open && !this.thread_info_open
                    && !this.settings.open && !this.palette.open && !this.new_thread.open && this.composer_menu.is_none()
                    && !this.file_preview_visible()
                {
                    this.list_stop_focused = false;
                    this.ensure_focus(cx).focus(window);
                    return;
                }
                if this.list_stop_focused && matches!(event.keystroke.key.as_str(), "up" | "down") {
                    this.list_stop_focused = false;
                    this.ensure_focus(cx).focus(window);
                }
                if event.keystroke.key == "tab"
                    && !modifiers.control && !modifiers.alt && !modifiers.platform && !modifiers.function
                    && this.focus == Focus::List && !this.settings.open && !this.palette.open && !this.new_thread.open
                {
                    let moved = if modifiers.shift { window.focus_prev_no_wrap() } else { window.focus_next_no_wrap() };
                    if moved {
                        this.list_stop_focused = true;
                        cx.stop_propagation();
                        cx.notify();
                        return;
                    }
                    // 最後の操作を過ぎたら入力欄へ出る。
                    this.list_stop_focused = false;
                    this.ensure_focus(cx).focus(window);
                }
                let submit = event.keystroke.key == "enter" && this.palette.open;
                let copy_thread = submit && this.palette.selected_item().is_some_and(|item| matches!(item.id.as_str(), "thread.copyRef" | "thread.copyLink"));
                let stroke = keystroke_label(&event.keystroke);
                if !this.is_composing() && this.window_picker_key(&stroke, cx) {
                    cx.stop_propagation();
                    return;
                }
                if !(stroke == "escape" && this.thread_info_open) && this.on_text_edit_key(&stroke, window, cx) {
                    cx.stop_propagation();
                    this.notify_text_input(input.filter(|_| this.focus == focus), cx);
                    return;
                }
                let (handled, root_changed) = this.on_window_key(event, &stroke, cx);
                if handled {
                    cx.stop_propagation();
                }
                if submit && !this.palette.open && this.last_error.is_none() {
                    if copy_thread && !this.palette_conversation_pending() {
                        this.write_thread_copy_to_clipboard(cx);
                    }
                    if this.settings.open {
                        this.refresh_frame(cx);
                    }
                }
                if root_changed || this.focus != focus {
                    cx.notify();
                } else if !handled {
                    this.notify_text_input(input, cx);
                }
            }));
        if self.fullscreen_terminal() {
            let body = body.child(gpui::AnyView::from(views.sidebar.clone()).cached(
                    div().w(px(widths.sidebar)).h_full().flex_shrink_0().style().clone(),
                ))
                .child(views.terminal.clone())
                .child(self.render_confirm(cx))
                .children(self.render_app_control(theme, cx))
                .when(self.app_control.open && self.palette.open, |body| body.child(self.render_palette_layer(window, cx)));
            return ui_diagnostics::TimedElement(self.wrap_app_control(body.into_any_element(), theme, window, cx));
        }
        let body = body.when(self.settings.open, |view| view.child(crate::settings::element(self, widths.available, window, cx)))
            .when(!self.settings.open, |view| {
                view.child(gpui::AnyView::from(views.sidebar.clone()).cached(
                    div().w(px(widths.sidebar)).h_full().flex_shrink_0().style().clone(),
                ))
            })
            .when(!self.settings.open && self.usage_page.open, |view| view.child(self.render_usage(cx)))
            .when(!self.settings.open && !self.usage_page.open, |view| {
                let conversations = if self.session_grid_shown() {
                    self.render_session_grid(&widths, viewport_height, &views, window, cx)
                } else {
                let readonly_focus = self.readonly_focus(cx);
                let mut composer_popups = (!self.displaying_web_plugin() && (!self.displaying_hermes() || self.hermes.can_compose()))
                    .then(|| self.render_composer_popups(px(content_width), viewport_height, window, cx))
                    .flatten();
                let header_data = self.thread_header_data();
                let show_info = self.show_thread_info_card(header_data.limits.is_some());
                let float_visible = show_info && (wide_info || !self.find.open);
                let primary = div()
                        .flex()
                        .flex_col()
                        .flex_1()
                        .min_w(px(0.))
                        .h_full()
                        .bg(rgb(theme.bg[1]))
                        .when(!self.new_thread.open, |chat| chat
                            .child(self.render_thread_header(&sidebar_layout.statuses, px(content_width), &header_data, window, cx)))
                        .children(self.render_voice_conversation(cx))
                        .when(self.new_thread.open, |chat| {
                            let info = float_visible
                                .then(|| self.render_thread_info_card(&header_data, window, cx).into_any_element());
                            chat.children(self.render_file_tabs(pane_title.as_deref(), cx)).child(
                                self.render_fresh_chat(
                                    views.composer.clone(), composer_popups.take(), info, &readonly_focus, window, cx,
                                ))
                        })
                        .when(!self.new_thread.open, |chat| chat
                        .children(self.render_fanout_bar(cx))
                        .children(self.render_work_splits((viewport_height * 0.3).min(px(270.)), cx))
                        .children(self.render_child_controls_bar((viewport_height * 0.35).min(px(330.)), cx))
                        .children(self.render_thread_goal(cx))
                        .when(!self.archived_worktree_in_panel(), |chat| chat.children(self.render_file_tabs(pane_title.as_deref(), cx)))
                        .child(
                            div().flex().flex_col().flex_1().min_h_0()
                                .child({
                                    let web_full = self.displaying_web_plugin() && !file_open;
                                    div().id("conversation-content").flex().flex_col()
                                        .track_focus(&readonly_focus)
                                        .flex_1().min_h_0()
                                        .when(!web_full, |chat| chat.overflow_y_scroll())
                                        .when(file_open, |chat| chat.child(self.render_file_view(cx)))
                                        .when(web_full, |chat| chat.child(self.render_web_plugin_body(
                                            self.sidebar_thread_menu_right(window.viewport_size().width), cx,
                                        )))
                                        .when(!file_open && !web_full && detail.is_none()
                                            && self.list.sessions.is_empty() && self.remotes.is_empty(), |chat| {
                                            chat.child(self.empty_conversation(theme, cx))
                                        })
                                        .when_some(detail, |chat, detail| {
                                            chat.child(div().relative().flex().flex_col().flex_1().min_h_0().min_w_0().overflow_hidden()
                                                .child(detail)
                                                .when(float_visible, |transcript| transcript.child(
                                                    div().absolute().left(crate::theme::SP_4)
                                                        .right(crate::theme::SP_4)
                                                        .bottom(crate::theme::SP_3)
                                                        .top(crate::theme::SP_3)
                                                        .flex().justify_end().items_start()
                                                        .child(self.render_thread_info_card(&header_data, window, cx)),
                                                )))
                                        })
                                })
                                .when(!self.displaying_web_plugin() && !self.showing_external_thread(), |area| {
                                    area.child(composer_column().relative().min_h_0()
                                        .children(composer_popups)
                                        .child(div().id("composer-dock").flex().flex_col().min_h_0().overflow_y_scroll()
                                            .when(!self.displaying_hermes(), |dock| dock.child(
                                                div().id("composer-context").flex().flex_col().flex_shrink_0()
                                                    .max_h(viewport_height * 0.18).overflow_y_scroll()
                                                    .child(crate::ui::animated_height("composer-queue-height", px(content_width),
                                                        self.render_queue(cx), crate::theme::MOTION_BASE))
                                                    .child(self.render_guest_replies(theme, cx))
                                                    .child(self.render_context_chips(cx))
                                                    .child(self.render_fill_panel(cx))
                                                    .when(self.empty_composer(), |context| context.child(self.render_fresh_context(window, cx)))))
                                            .child(self.render_composer_notices(px(content_width), cx))
                                            .child(crate::ui::animated_height("approval-dock-height", px(content_width),
                                                self.render_approval_dock(cx), crate::theme::MOTION_BASE)))
                                        .when(!file_open, |stack| stack
                                            .children(self.render_turn_progress())
                                            .children(self.render_fresh_launch_status(cx))
                                            .children(self.render_archived_worktree_banner(cx))
                                            .children(self.render_acp_reconnect())))
                                }),
                        )
                        .when(!self.displaying_web_plugin(), |chat| {
                            chat.child(
                                composer_column().flex_shrink_0().pb(crate::theme::SP_6)
                                    .when(!self.displaying_hermes() || self.hermes.can_compose(), |footer| footer.child(
                                        views.composer.clone())),
                            )
                        }));
                self.render_conversation_pair(primary, &widths, cx)
                };
                view.child(
                    div().id("thread-work-area").flex().flex_col().flex_1().min_w_0().min_h_0()
                    .child(div().id("thread-work-row").relative().flex().flex_row().flex_1().min_w_0().min_h_0()
                    .child(conversations)
                    .when(widths.side > 0., |row| {
                        row.child(self.render_side_panel(widths.side, cx))
                    })
                    .when(widths.panel > 0., |row| {
                    let panel = gpui::AnyView::from(views.right_panel.clone()).cached(
                        div().w(px(widths.full_panel)).h_full().flex_shrink_0().style().clone(),
                    );
                    let panel = if widths.panel < widths.full_panel {
                        div().relative().w(px(widths.panel)).h_full().flex_shrink_0()
                            .overflow_hidden().child(panel)
                            .when(closing_right_panel, |panel| {
                                panel.child(div().absolute().inset_0().occlude())
                            })
                            .into_any_element()
                    } else {
                        panel.into_any_element()
                    };
                    if widths.panel_overlay {
                        row.child(div().absolute().top_0().right_0().bottom_0().occlude().child(panel))
                    } else {
                        row.child(panel)
                    }
                })
                    )
                    .when(terminal_visible, |area| area.child(views.terminal.clone()))
                )
                .when(self.right_panel.overflow_open, |root| root.child(
                    div().id("right-panel-more-backdrop").absolute().inset_0().occlude()
                        .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                            this.right_panel.overflow_open = false;
                            this.notify_right_panel(cx);
                        })),
                ))
                .when(self.sidebar_menu.is_some(), |root| root.child(
                    div().id("sidebar-menu-backdrop").absolute().inset_0().occlude()
                        .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                            this.sidebar_menu = None;
                            this.notify_sidebar(cx);
                        })),
                ))
                .when(self.project_git.picker && self.new_thread.open, |root| root.child(
                    div().id("branch-picker-backdrop").absolute().inset_0().occlude()
                        .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                            this.project_git.picker = false;
                            cx.notify();
                        })),
                ))
                .when(self.thread_actions_open || self.thread_info_open, |root| root.child(
                    div().id("thread-actions-backdrop").absolute().inset_0().occlude()
                        .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                            this.thread_actions_open = false;
                            this.close_thread_info();
                            cx.notify();
                        })),
                ))
                .when(self.composer_menu.is_some(), |root| root.child(
                    div().id("composer-popup-backdrop").absolute().inset_0().occlude()
                        .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                            this.focus_composer();
                            this.notify_composer(cx);
                        })),
                ))
            })
            .child(self.render_workspace_editor(window, cx))
            .children(self.render_project_editor(window, cx))
            .children(self.render_project_memory(window, cx))
            .children(self.render_project_assignments(window, cx))
            .children(self.render_project_board_dialog(window, cx))
            .children(self.render_project_thread_picker(window, cx))
            .children(self.render_session_group_editor(cx))
            .children(self.render_session_group_picker(window, cx))
            .child(self.render_sidebar_context(cx))
            .child(self.render_confirm(cx))
            .children(self.render_guest_dialog(theme, cx))
            .child(self.render_fork_dialog(cx))
            .children(self.render_transfer_dialog(cx))
            .children(self.render_delegate_dialog(cx))
            .children(self.render_work_split_editor(cx))
            .children(self.render_fanout_dialog(cx))
            .children(self.render_schedule_dialog(cx))
            .children(self.render_provider_config(cx))
            .children(self.render_automation(cx))
            .children(self.render_fanout_comparison(cx))
            .children(self.render_provider_switch_dialog(cx))
            .child(self.render_rollback_dialog(cx))
            .children(self.render_app_control(theme, cx))
            .when(self.palette.open, |parent| {
                self.palette.queue_send_action = Some(self.conversation_queue_action(cx));
                parent.child(self.render_palette_layer(window, cx))
            })
            .children(self.render_terminal_history(cx))
            .child(crate::settings::mcp_settings::approval(self, theme, cx))
            .child(self.text_mouse_capture(cx))
            .children(self.render_context_menu(cx))
            .children(self.render_image_lightbox(window, cx))
            .children(self.render_annotation(window, cx));
        ui_diagnostics::TimedElement(self.wrap_app_control(body.into_any_element(), theme, window, cx))
    }
}
