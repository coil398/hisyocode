use super::*;

impl RootView {
    pub(in crate::root) fn progress_turn(&self) -> Option<&hisyocode_core::session::Turn> {
        let session = self.transcript_session()?;
        if self.displaying_hermes() {
            hermes::active_turn(session)
        } else {
            session.turns.last().filter(|turn| turn.status.is_active())
        }
    }

    pub(in crate::root) fn visible_live_durations(&self) -> Option<&live_duration::LiveDurations> {
        self.live_durations.as_ref().filter(|_| self.can_paint_over_main_view())
    }

    pub(crate) fn shimmer_label(&self, id: &str, text: impl Into<SharedString>, theme: Theme) -> gpui::AnyElement {
        if self.can_paint_over_main_view() {
            if let Some(spinner) = &self.turn_spinner {
                return spinner.shimmer_text(id, text, theme.fg[1], theme.fg[0]).into_any_element();
            }
        }
        self.clear_shimmer_label(id);
        div().whitespace_nowrap().text_color(rgb(theme.fg[1])).child(text.into()).into_any_element()
    }

    pub(crate) fn clear_shimmer_label(&self, id: &str) {
        if let Some(spinner) = &self.turn_spinner {
            spinner.clear_shimmer(id);
        }
    }

    pub(in crate::root) fn elapsed_label(&self, start: u64, format: live_duration::Format) -> gpui::Div {
        live_duration::label(self.visible_live_durations(), start, format)
    }

    pub(in crate::root) fn render_turn_progress(&self) -> Option<gpui::Stateful<gpui::Div>> {
        let theme = Theme::current();
        let progress_row = |started_at: Option<u64>| div().id("turn-progress").debug_selector(|| "turn-progress".into())
            .flex().items_center().gap_2().w_full().min_w_0().flex_shrink_0().py_1()
            .text_size(crate::theme::TEXT_XS).text_color(rgb(theme.fg[1]))
            .child(self.turn_spinner_icon(theme.accent))
            .when_some(started_at, |row, at| row.child(self.elapsed_label(at, live_duration::Format::Clock)));
        if let Some(since) = self.transcript_session().and_then(|session| session.compacting_since) {
            return Some(progress_row(Some(since)).child(div().flex_1().min_w_0().overflow_hidden()
                .debug_selector(|| "turn-progress-compacting".into())
                .child(self.shimmer_label("turn-progress-activity", hisyocode_core::session::tool_view::COMPACTING, theme))));
        }
        let Some(turn) = self.progress_turn() else {
            self.clear_shimmer_label("turn-progress-activity");
            return None;
        };
        let TurnProgress { files, commands, activity, activity_monospace, reconnecting } = self.displaying_hermes().then(|| self.hermes.progress()).flatten()
            .or_else(|| self.selected_remote()
                .and_then(|(remote, thread)| remote.progress(thread)))
            .or_else(|| self.displayed_key().and_then(|key| self.refresh.progress_for(&key)))
            .unwrap_or_else(|| self.turn_progress_cache.get_or_init(|| TurnProgress::from_turn(turn)));
        let status = if *reconnecting {
            Some(hisyocode_core::i18n::ui_label(self.fill.prefs.language, "再接続中"))
        } else {
            hisyocode_core::session::tool_view::turn_activity_status(turn)
        };
        // While the agent sleeps, the clock counts the pause named in the label.
        Some(progress_row(hisyocode_core::session::tool_view::sleeping_since(turn).or(turn.started_at))
            .child(div().flex_1().min_w_0().overflow_hidden()
                .when(*activity_monospace && status.is_none(), |label| label.font_family(crate::theme::font_mono()))
                .child(self.shimmer_label("turn-progress-activity", status.map_or_else(|| activity.clone(), Into::into), theme)))
            .when(*files > 0, |row| row.child(progress_count("turn-files", Icon::FileDiff, *files, "編集ファイル", theme)))
            .when(*commands > 0, |row| row.child(progress_count("turn-commands", Icon::Terminal, *commands, "コマンド", theme))))
    }

    pub(in crate::root) fn render_acp_reconnect(&self) -> Option<gpui::Stateful<gpui::Div>> {
        if !self.desktop_services || self.displaying_hermes() || self.displaying_web_plugin() || self.remote_selected.is_some() {
            return None;
        }
        let key = self.selected_key()?;
        let reconnecting = self.local_reconnecting(&key);
        if !reconnecting && !self.can_reconnect_acp(&key) {
            return None;
        }
        let theme = Theme::current();
        let row = div().id("acp-reconnect-row").flex().items_center().py_1()
            .text_size(crate::theme::TEXT_XS).text_color(rgb(theme.fg[1]));
        if reconnecting {
            let label = if self.refresh.waiting_for_wsl.contains_key(&key) { "WSL の応答待ち…" } else { "再接続中…" };
            Some(row.child(self.shimmer_label("acp-reconnect", hisyocode_core::i18n::ui_label(self.fill.prefs.language, label), theme)))
        } else {
            self.clear_shimmer_label("acp-reconnect");
            None
        }
    }
}
