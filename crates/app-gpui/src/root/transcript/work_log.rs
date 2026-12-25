use super::*;

impl RootView {
    pub(in crate::root) fn reset_tool_expansion_for_thread(&mut self) {
        let thread = self.displayed_key();
        if thread != self.tool_expansion_thread {
            self.tool_expansion_thread = thread;
            self.message_jump = None;
            self.thread_actions_open = false;
            self.close_thread_info();
            self.context_gauge_hovered = false;
            self.expanded_tools.clear();
            self.expanded_reasoning.clear();
        }
    }

    pub(crate) fn set_transcript_detail(&mut self, mode: TranscriptDetail) -> Result<(), String> {
        if self.fill.prefs.transcript_detail != mode {
            self.fill.prefs.transcript_detail = mode;
            self.reset_transcript_expansions();
            self.save_ui_preferences()?;
        }
        Ok(())
    }

    pub(in crate::root) fn reset_transcript_expansions(&mut self) {
        self.reset_tool_expansion_for_thread();
        self.work_logs.clear();
        self.expanded_tools.clear();
        self.expanded_reasoning.clear();
        self.detail_follow.keep_offset();
    }

    pub fn toggle_tool(&mut self, turn: u32, item_index: usize) {
        self.reset_tool_expansion_for_thread();
        let key = (turn, item_index);
        if !self.expanded_tools.remove(&key) {
            self.expanded_tools.insert(key);
        }
        self.detail_follow.keep_offset();
    }

    pub(in crate::root) fn selected_work_logs(&self) -> Option<&session_list::WorkLogs> {
        self.work_logs.get(&self.displayed_key()?)
    }

    pub(crate) fn toggle_work_log(&mut self, key: session_list::WorkLogKey, open: bool) {
        self.reset_tool_expansion_for_thread();
        let Some(thread) = self.displayed_key() else { return };
        let last_block = |rows: &[session_list::TranscriptRow]| {
            matches!(rows.last(), Some(session_list::TranscriptRow::WorkLog { key: last, .. }) if *last == key)
        };
        let virtualized = self.detail_list_key.as_ref() == Some(&thread);
        self.follow_work_log = if virtualized {
            let count = self.detail_list.item_count();
            let at_bottom = self.detail_list.logical_scroll_top().item_ix == count;
            at_bottom || (last_block(&self.detail_rows) && self.detail_list.bounds_for_item(count - 1)
                    .is_some_and(|row| {
                        let viewport = self.detail_list.viewport_bounds();
                        row.top() >= viewport.top() && row.bottom() <= viewport.bottom()
                    }))
        } else {
            let remaining = self.detail_scroll.offset().y + self.detail_scroll.max_offset().height;
            remaining <= px(1.) || (remaining <= crate::theme::SP_4
                && self.transcript_session().is_some_and(|session| {
                    let rows = session_list::transcript_rows(session, self.fill.prefs.transcript_detail,
                        self.transcript_hit(), self.selected_work_logs());
                    last_block(&rows)
                }))
        };
        self.work_logs.entry(thread).or_default().choices.entry(key).or_default().open = Some(!open);
        if !self.follow_work_log {
            self.detail_follow.keep_offset();
        }
    }

    pub(crate) fn show_all_work_log_entries(&mut self, key: session_list::WorkLogKey) {
        self.reset_tool_expansion_for_thread();
        if let Some(thread) = self.displayed_key() {
            self.work_logs.entry(thread).or_default().choices.entry(key).or_default().show_all = true;
        }
        self.detail_follow.keep_offset();
    }

    pub(crate) fn toggle_reasoning(&mut self, key: (u32, usize, bool)) {
        self.reset_tool_expansion_for_thread();
        if !self.expanded_reasoning.remove(&key) {
            self.expanded_reasoning.insert(key);
        }
        self.detail_follow.keep_offset();
    }
}
