use super::*;

impl RootView {
    pub(crate) fn confirm_palette_click(&mut self, cx: &mut Context<Self>) {
        let copy_thread = self.palette.selected_item().is_some_and(|item| matches!(item.id.as_str(), "thread.copyRef" | "thread.copyLink"));
        if self.dispatch("confirm").is_ok() {
            if copy_thread && !self.palette_conversation_pending() {
                self.write_thread_copy_to_clipboard(cx);
            }
            if self.settings.open && !self.palette.open {
                self.refresh_frame(cx);
            }
        }
        cx.notify();
    }

    pub(super) fn write_thread_copy_to_clipboard(&self, cx: &mut Context<Self>) {
        if let Some(text) = self.fill.clipboard.clone() {
            cx.write_to_clipboard(gpui::ClipboardItem::new_string(text));
        }
    }

    pub(super) fn render_palette_layer(&self, window: &Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = Theme::current();
        let height = (window.viewport_size().height - crate::theme::PALETTE_TOP - px(64.))
            .clamp(px(120.), px(680.));
        div()
            .id("palette-layer")
            .absolute()
            .inset_0()
            .flex()
            .items_start()
            .justify_center()
            .pt(crate::theme::PALETTE_TOP)
            .when(self.diff_comment_target().is_none(), |layer| layer
                .child(crate::ui::scrim("palette-backdrop-motion", theme).absolute().inset_0()
                    .child(div().id("palette-backdrop").absolute().inset_0().occlude()
                        .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                            let _ = this.dispatch("palette.close");
                            cx.notify();
                        })))))
            .child(crate::ui::surface_motion("palette-motion", div().id("palette-hit").occlude().max_w_full()
                .child(self.palette.element(&self.text_input, &self.palette_scroll, &self.palette_shortcuts,
                    height, window.rem_size(), self.last_error.as_deref(), self.fill.prefs.language, cx)),
                crate::theme::MOTION_BASE, -crate::theme::MOTION_SHIFT))
    }

    pub(super) fn submit_palette(&mut self) -> Result<(), String> {
        let Some(item) = self.palette.selected_item().cloned() else {
            return Ok(());
        };
        if let Some(key) = item.thread_key {
            self.close_settings();
            if !self.pick_split_conversation(&key) { self.select_sidebar_conversation(&key); }
            self.palette.close();
            return Ok(());
        }
        let Some(command) = item.command else { return Ok(()); };
        if command == "palette.searchThreads" {
            return self.dispatch_inner(&command);
        }
        if let Some((id, _)) = self.palette.argument {
            if self.palette.query.trim().is_empty()
                && !matches!(id, "deepseek.setPrice" | "deepseek.setApiKey")
            {
                return Ok(());
            }
            let value = self.palette_query();
            match id {
                "link.open" => self.open_deep_link(value.trim())?,
                "browser.allowOrigin" => self.allow_browser_origin(&value)?,
                "remote.link" => self.link_remote(&value)?,
                "remote.routeValue" => self.submit_remote_route(&value)?,
                "remote.unlink" => self.unlink_remote_named(&value)?,
                "provider.login" => {
                    self.dispatch(id)?;
                    if let Some(pending) = &mut self.pending_login {
                        pending.palette_query = Some(value);
                    }
                    return Ok(());
                }
                "file.open" => return self.dispatch(id),
                _ => self.dispatch_palette_conversation(self.palette.conversation.clone(), id, None, Some(value))?,
            }
            self.palette.close();
            self.clear_diff_comment_target();
            if matches!(id, "repo.clone" | "repo.init") {
                self.close_settings();
            } else if self.focus == Focus::Palette {
                self.focus = if self.settings.open { Focus::Settings } else { Focus::Composer };
                self.settings.focus_nav = self.settings.open;
            }
            return Ok(());
        } else if let Some(prompt) = crate::palette::argument_prompt(&command) {
            self.palette.argument = Some(prompt);
            self.palette.edit_query(String::new());
            self.palette_scroll.set_offset(gpui::point(px(0.), px(0.)));
            return Ok(());
        }
        let queue_send_action = self.palette.queue_send_action;
        let conversation = self.palette.conversation.clone();
        self.palette.close();
        if command.starts_with("language.set:") {
            self.focus = if self.settings.open { Focus::Settings } else { Focus::Composer };
            self.settings.focus_nav = self.settings.open;
            return self.dispatch_inner(&command);
        }
        if matches!(command.as_str(), "settings.open" | "usage.open" | "terminal.fullscreen" | app_control_ui::MANAGE | app_control_ui::TAKE | app_control_ui::RESUME) {
            return self.dispatch_inner(&command);
        }
        self.close_settings();
        if let Some(value) = command.strip_prefix("remote.link:") {
            return self.link_remote(value);
        }
        if let Some(name) = command.strip_prefix("remote.unlink:") {
            return self.unlink_remote_named(name);
        }
        if command == "thread.select" {
            return Ok(());
        }
        self.dispatch_palette_conversation(conversation, &command, queue_send_action, None)
    }
}
