use super::*;

impl RootView {
    pub(crate) fn remote_sidebar_state(&self, key: &ThreadKey) -> Option<&threads::ThreadSidebarState> {
        let (peer, thread) = key.0.strip_prefix('@')?.rsplit_once(':')?;
        self.remotes.iter().find(|panel| panel.remote.id == peer)?.sidebar_state(&ThreadId(thread.to_owned()))
    }

    pub(crate) fn send_sidebar_change(&mut self, key: &ThreadKey, change: crate::remote::SidebarChange) -> bool {
        let Some((peer, thread)) = key.0.strip_prefix('@').and_then(|key| key.rsplit_once(':')) else { return false };
        let thread = ThreadId(thread.to_owned());
        let Some(panel) = self.remotes.iter_mut().find(|panel| panel.remote.id == peer && panel.sidebar_state(&thread).is_some()) else { return false };
        panel.queue_sidebar_change(thread, change);
        true
    }

    pub(crate) fn set_thread_pin(&mut self, key: &ThreadKey, pinned: bool) -> Result<(), String> {
        let change = if pinned { threads::ThreadPin::Pin } else { threads::ThreadPin::Unpin };
        if self.send_sidebar_change(key, crate::remote::SidebarChange::Pin(change)) {
            return Ok(());
        }
        if pinned { self.sidebar.pin(&self.list.sessions, key) }
        else { self.sidebar.unpin(&self.list.sessions, key) }
    }

    pub(in crate::root) fn move_selected_pin(&mut self, delta: i32) -> Result<(), String> {
        let key = self.selected_key().ok_or_else(|| "未選択".to_string())?;
        self.move_thread_pin(&key, delta)
    }

    pub(crate) fn move_thread_pin(&mut self, key: &ThreadKey, delta: i32) -> Result<(), String> {
        if let Some((peer, _)) = key.0.strip_prefix('@').and_then(|key| key.rsplit_once(':')) {
            let panel = self.remotes.iter().find(|panel| panel.remote.id == peer).ok_or("他の PC が見つかりません")?;
            let pins = panel.effective_pins();
            let index = pins.iter().position(|row| row == key).ok_or("ピン留めされていません")?;
            if let Some(target) = index.checked_add_signed(delta as isize).and_then(|next| pins.get(next)) {
                self.reorder_threads(key, target, delta > 0)?;
            }
            return Ok(());
        }
        self.sidebar.move_pin(&self.list.sessions, key, delta)
    }

    pub(in crate::root) fn set_selected_never_settle(&mut self, never: bool) -> Result<(), String> {
        let key = self.selected_key().ok_or_else(|| "未選択".to_string())?;
        self.sidebar
            .set_never_settle(&self.list.sessions, &key, never)
    }

    pub(in crate::root) fn snooze_selected_for(&mut self) -> Result<(), String> {
        let key = self.selected_key().ok_or_else(|| "未選択".to_string())?;
        let hours: u32 = self
            .palette_query()
            .parse()
            .map_err(|_| "時間を確認".to_string())?;
        self.sidebar
            .snooze_for(&self.list.sessions, &key, hours)?;
        self.palette.close();
        Ok(())
    }
}
