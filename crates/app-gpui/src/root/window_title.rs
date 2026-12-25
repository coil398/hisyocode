use super::*;

impl RootView {
    pub(super) fn window_title_parts(&self) -> (Option<String>, Option<RowStatus>) {
        let turn = self.displayed_turn();
        let title = self.active_plugin_title()
            .or_else(|| turn.map(|(title, _)| title))
            .or_else(|| self.hermes.selected.as_deref().filter(|_| self.displaying_hermes()).map(|id| self.hermes.title(id)))
            .map(str::to_owned);
        (title, turn.map(|(_, status)| status))
    }

    pub(super) fn set_window_title(&mut self, window: &mut Window, title: Option<&str>, status: Option<RowStatus>) {
        let unread_count = self.cached_sidebar_layout().unread(&self.unread).total
            + self.unread.hermes_total + self.unread.web_total;
        let title = self.apply_unread_app_badge(window_title_with_status(title, status), unread_count);
        if window.window_title() != title {
            window.set_window_title(&title);
        }
    }

    pub(super) fn sync_window_title(&mut self, window: &mut Window) {
        let (title, status) = self.window_title_parts();
        self.set_window_title(window, title.as_deref(), status);
    }

    /// 入力欄の上に出すエラー。表示中のスレッドのものを先に、なければ全体のものを返す。
    pub fn shown_error(&self) -> Option<&String> {
        self.displayed_key().and_then(|key| self.thread_errors.get(&key)).or(self.last_error.as_ref())
    }

    pub(super) fn dismiss_shown_error(&mut self) {
        if self.displayed_key().and_then(|key| self.thread_errors.remove(&key)).is_none() {
            self.last_error = None;
        }
    }

    /// スレッドの操作の失敗を、そのスレッドを開いている間だけ出す。対象がなければ全体のエラーとして返す。
    pub(crate) fn thread_failed(&mut self, key: Option<ThreadKey>, error: String) -> Result<(), String> {
        let Some(key) = key else { return Err(error) };
        if self.displayed_key().as_ref() == Some(&key) {
            self.fill.announce_error(&error);
        }
        self.thread_errors.insert(key, error);
        Ok(())
    }
}

pub fn window_title(session_title: Option<&str>) -> String {
    match session_title.map(str::trim).filter(|text| !text.is_empty()) {
        Some(title) => format!("{} — {title}", hisyocode_core::app_name()),
        None => hisyocode_core::app_name().to_string(),
    }
}

pub fn window_title_with_status(session_title: Option<&str>, status: Option<RowStatus>) -> String {
    use session_list::AttentionReason;
    let Some(title) = session_title.map(str::trim).filter(|title| !title.is_empty()) else {
        return window_title(None);
    };
    let label = match status {
        Some(RowStatus::Running) => "作業中",
        Some(RowStatus::Completed) => "完了",
        Some(RowStatus::Attention(AttentionReason::Pending { .. })) => "確認が必要",
        Some(RowStatus::Attention(AttentionReason::Failure)) => "失敗",
        Some(RowStatus::Attention(AttentionReason::UsageLimit)) => "利用上限",
        Some(RowStatus::Attention(AttentionReason::Disconnected)) => "切断",
        Some(RowStatus::Attention(AttentionReason::Stopped)) => "停止",
        None => return window_title(Some(title)),
    };
    format!("{} — {label} · {title}", hisyocode_core::app_name())
}
