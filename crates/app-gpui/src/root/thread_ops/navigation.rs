use super::*;

pub(in crate::root) struct MessageJump {
    pub(in crate::root) thread: ThreadKey,
    pub(in crate::root) target: session_list::TranscriptRow,
    pub(in crate::root) backwards: bool,
    pub(in crate::root) needs_reveal: bool,
}

impl RootView {
    pub fn is_fresh_thread(&self) -> bool {
        self.new_thread.open
    }

    pub fn selected_key(&self) -> Option<ThreadKey> {
        self.list.selected_session().map(ThreadKey::of)
    }

    pub(in crate::root) fn lookup_key(&self, stroke: &str) -> Option<String> {
        if self.desktop_services {
            keys::assigned_command(&self.frame_data().key_bindings, stroke, self.focus.name()).map(str::to_owned)
        } else {
            keys::lookup_for(stroke, self.focus.name())
        }
    }

    /// The previous operation's transient notices do not follow the user to another conversation.
    pub(in crate::root) fn dismiss_selection_notices(&mut self) {
        self.reset_github_fix_owner();
        self.hash_mention_dismissed = None;
        self.sidebar.dismiss_toast();
        self.fill.status = None;
        self.fill.announcement = None;
        self.last_error = None;
        self.live.last_error = None;
        self.expanded_error = None;
    }

    fn record_thread_history(&mut self, key: &ThreadKey) {
        const LIMIT: usize = 100;
        if self.thread_history.get(self.history_pos) == Some(key) {
            return;
        }
        if self.thread_history.is_empty() {
            if let Some(current) = self.displayed_key().filter(|current| current != key) {
                self.thread_history.push(current);
            }
        } else {
            self.thread_history.truncate(self.history_pos + 1);
        }
        self.thread_history.push(key.clone());
        if self.thread_history.len() > LIMIT {
            self.thread_history.remove(0);
        }
        self.history_pos = self.thread_history.len() - 1;
    }

    fn active_selection_key(&self) -> Option<ThreadKey> {
        if self.session_grid.open {
            self.session_grid
                .active_key
                .clone()
                .or_else(|| self.displayed_key())
        } else {
            self.displayed_key()
        }
    }

    pub(in crate::root) fn select_key_grid_aware(&mut self, key: &ThreadKey) {
        if !self.session_grid.open {
            self.select_key(key);
            return;
        }
        self.pending_deep_link = None;
        let anchor = self.provider_switch.store.resolve_anchor(key);
        if self.session_grid.threads.contains(&anchor) {
            if !self.history_navigating {
                self.record_thread_history(&anchor);
            }
            self.session_grid.active_key = Some(anchor.clone());
            if self.session_grid.input_mode
                == hisyocode_core::project::session_groups::GridInputMode::SharedComposer
            {
                self.select_key_for_grid(&anchor);
            }
            self.session_grid
                .requests
                .push(session_grid::GridRequest::Activate(anchor));
            return;
        }
        let archived = threads::is_archived(self.sidebar.store.threads.get(&anchor));
        if !archived {
            if let Some(group) = self.session_group_of(&anchor) {
                let group_id = group.id.clone();
                self.session_grid
                    .requests
                    .push(session_grid::GridRequest::OpenGroup {
                        group_id,
                        focus_key: Some(anchor),
                    });
                return;
            }
        }
        self.session_grid
            .requests
            .push(session_grid::GridRequest::CloseAndSelect(anchor));
    }

    /// 見た順に戻る（-1）・進む（1）。消えたスレッドは飛ばす。
    pub(in crate::root) fn step_thread_history(&mut self, delta: isize) {
        let mut index = self.history_pos as isize;
        loop {
            index += delta;
            let Some(key) = usize::try_from(index).ok().and_then(|index| self.thread_history.get(index)).cloned() else {
                return;
            };
            let exists = self.list.index_of(&key).is_some()
                || self.remotes.iter().any(|remote| remote.panel.threads.iter().any(|thread| remote.key(&thread.thread_id) == key));
            if exists {
                self.history_pos = index as usize;
                self.history_navigating = true;
                self.select_key_grid_aware(&key);
                self.history_navigating = false;
                return;
            }
        }
    }

    /// 一覧の表示順で n 番目（0 始まり）のスレッドを開く。フォーカスは動かさない。
    pub(in crate::root) fn goto_thread(&mut self, n: usize) {
        if let Some(key) = self.visible_sidebar_keys().get(n).cloned() {
            self.select_key_grid_aware(&key);
            self.marked.clear();
        }
    }

    /// 表示順で前後のスレッドを開く。端では止まらず反対側へ回る。フォーカスは動かさない。
    pub(in crate::root) fn step_thread(&mut self, delta: isize) {
        let keys = self.visible_sidebar_keys();
        if keys.is_empty() {
            return;
        }
        let len = keys.len() as isize;
        let current = self.active_selection_key().and_then(|key| keys.iter().position(|row| row == &key));
        let next = match current {
            Some(index) => (index as isize + delta).rem_euclid(len),
            None if delta < 0 => len - 1,
            None => 0,
        };
        self.select_key_grid_aware(&keys[next as usize]);
        self.marked.clear();
    }

    pub(in crate::root) fn next_attention(&mut self) {
        let mut candidates = Vec::<ThreadKey>::new();
        let mut seen = std::collections::BTreeSet::new();
        fn append_tree(key: &ThreadKey, children: &BTreeMap<ThreadKey, Vec<ThreadKey>>, ordered: &mut Vec<ThreadKey>) {
            ordered.push(key.clone());
            if let Some(kids) = children.get(key) {
                for child in kids { append_tree(child, children, ordered); }
            }
        }
        let index = self.compute_sidebar_index();
        let mut ordered = Vec::new();
        for (_, _, keys) in &index.layout.0 {
            for key in keys.iter().filter(|key| !index.layout.1.contains_key(*key)) {
                append_tree(key, &index.layout.2, &mut ordered);
            }
        }
        for key in ordered.iter().filter(|key| !key.0.starts_with('@')) {
            let meta = self.sidebar.store.threads.get(key);
            if threads::is_deleted(meta) || threads::is_archived(meta)
                || matches!(meta.map(|meta| meta.placement), Some(threads::Placement::Snoozed { until }) if until > self.sidebar.now_ms) { continue; }
            if self.sidebar_session(key).is_some_and(|session| matches!(self.local_row_status(session), RowStatus::Attention(_)))
                && seen.insert(key.clone()) { candidates.push(key.clone()); }
        }
        for remote in &self.remotes {
            for key in ordered.iter().filter(|key| key.0.starts_with(&format!("@{}:", remote.remote.id))) {
                let Some(thread) = remote.panel.threads.iter().find(|thread| remote.key(&thread.thread_id) == *key) else { continue };
                let meta = self.sidebar.store.threads.get(key);
                if threads::is_deleted(meta) || threads::is_archived(meta)
                    || matches!(meta.map(|meta| meta.placement), Some(threads::Placement::Snoozed { until }) if until > self.sidebar.now_ms) { continue; }
                if matches!(remote.thread_status(&thread.thread_id), RowStatus::Attention(_)) && seen.insert(key.clone()) {
                    candidates.push(key.clone());
                }
            }
        }
        candidates.extend(self.hermes.waiting_keys());
        if candidates.is_empty() {
            self.fill.note("要対応の会話はありません");
            return;
        }
        let current = self.active_selection_key().and_then(|key| candidates.iter().position(|candidate| candidate == &key));
        let next = current.map_or(0, |index| (index + 1) % candidates.len());
        let key = candidates[next].clone();
        if self.settings.open { let _ = self.dispatch("settings.close"); }
        self.usage_page.open = false;
        self.palette.close();
        if self.file_preview_visible() { self.show_conversation(); }
        if let Some(id) = key.0.strip_prefix("hermes:") {
            let _ = self.select_hermes(id.to_owned(), None);
        } else {
            self.reveal_thread_in_sidebar(&key, true);
            self.select_key_grid_aware(&key);
            self.show_conversation();
        }
    }

    pub fn select_key(&mut self, key: &ThreadKey) {
        self.conversations.reset_active();
        self.pending_deep_link = None;
        let anchor = self.provider_switch.store.resolve_anchor(key);
        let key = &anchor;
        self.close_transfer_on_selection(key);
        self.close_delegate_on_selection(key);
        if self.displayed_key().as_ref() != Some(key) && self.provider_switch.dialog.is_some() {
            self.close_provider_switch_dialog();
        }
        if self.rollback_dialog_thread.as_ref().is_some_and(|thread| thread != key) {
            self.close_rollback_dialog();
        }
        if self.fork_dialog.is_some() && self.fork_dialog_thread.as_ref().is_some_and(|thread| thread != key) {
            self.fork_dialog = None;
            self.fork_dialog_thread = None;
            if self.focus == Focus::ForkBranch { self.focus = Focus::List; }
        }
        if !self.history_navigating {
            self.record_thread_history(key);
        }
        if self.thread_rename.as_ref().is_some_and(|rename| &rename.key != key) {
            self.thread_rename = None;
            if self.focus == Focus::ThreadRename {
                self.focus = Focus::List;
            }
        }
        self.claim_thread_draft();
        self.leave_fullscreen_terminal();
        if self.displayed_key().as_ref() != Some(key) {
            self.reset_child_controls_input();
            self.close_diff_discard();
            self.selection_revision += 1;
            self.close_conversation_preview();
            self.refresh.live_select = None;
            self.dismiss_selection_notices();
        }
        self.clear_readonly_selection();
        self.usage_page.open = false;
        if self.queue_key().as_ref() != Some(key) {
            self.cancel_queue_edit();
        }
        if self.new_thread.open {
            self.close_new_thread();
        }
        if let Some((remote_id, thread_id)) = self.remotes.iter().find_map(|remote| {
            let thread = remote.panel.threads.iter().find(|thread| remote.key(&thread.thread_id) == *key)?;
            Some((remote.remote.id.clone(), thread.thread_id.clone()))
        }) {
            self.select_remote(remote_id, thread_id);
            return;
        }
        self.resolve_owned_preview_rows(std::slice::from_ref(key));
        if let Some(index) = self.list.index_of(key) {
            self.reopen_unread_item();
            self.leave_hermes();
            self.leave_plugin();
            self.reveal_sidebar_selection.set(true);
            self.remote_selected = None;
            self.list.select(index);
            self.load_thread_account_profile(key);
            self.reveal_thread_in_sidebar(key, self.list.sessions[index].parent.is_some());
            self.live.selected_thread = self.live.threads.iter()
                .position(|thread| thread.thread_id.0 == self.list.sessions[index].id.0);
            self.sync_thread_draft();
            self.restore_failed_fresh_draft(key);
        }
        if self.focus == Focus::Terminal && !self.project_terminal_open() {
            self.focus_composer();
        }
        self.refresh_find();
        if self.desktop_services {
            self.wake_send_jobs(|root, cx| {
                root.refresh_detail(cx);
                root.drive_selected_reconnect(cx);
            });
        }
    }

    pub fn open_deep_link(&mut self, raw: &str) -> Result<(), String> {
        let link = deep_link::parse(raw)?;
        self.pending_open = None;
        self.pending_deep_link = None;
        if !self.apply_deep_link(&link)? {
            self.pending_deep_link = Some((link, Instant::now() + Duration::from_secs(15)));
        }
        Ok(())
    }

    // false means the data needed to resolve the link is still loading.
    pub(in crate::root) fn apply_deep_link(&mut self, link: &DeepLink) -> Result<bool, String> {
        const NOT_FOUND: &str = "指定された会話が見つかりませんでした";
        match link {
            DeepLink::Thread(key) => {
                let key = self.provider_switch.store.resolve_anchor(key);
                if let Some(id) = key.0.strip_prefix("hermes:") {
                    if !self.hermes.keys().any(|candidate| candidate == key) {
                        return if self.hermes.enabled() { Ok(false) } else { Err(NOT_FOUND.into()) };
                    }
                    self.leave_fullscreen_terminal();
                    self.select_hermes(id.to_owned(), None)?;
                    self.usage_page.open = false;
                } else {
                    if threads::is_deleted(self.sidebar.store.threads.get(&key)) {
                        return Err(NOT_FOUND.into());
                    }
                    if let Some((remote_id, _)) = key.0.strip_prefix('@').and_then(|key| key.rsplit_once(':')) {
                        let remote = self.remotes.iter().find(|remote| remote.remote.id == remote_id)
                            .ok_or(NOT_FOUND)?;
                        if !remote.panel.threads.iter().any(|thread| remote.key(&thread.thread_id) == key) {
                            return if remote.has_history { Err(NOT_FOUND.into()) } else { Ok(false) };
                        }
                    } else if self.sidebar_session(&key).is_none() {
                        return if self.refresh.revision == 0 { Ok(false) } else { Err(NOT_FOUND.into()) };
                    }
                    self.select_key_grid_aware(&key);
                }
                self.close_settings();
                self.palette.close();
                self.show_conversation();
            }
            DeepLink::NewDraft(draft) => {
                let remote = if let Some(name) = &draft.remote {
                    let mut named = self.remotes.iter().filter(|remote| remote.remote.name == *name);
                    let remote = self.remotes.iter().find(|remote| remote.remote.id == *name)
                        .or_else(|| named.next().filter(|_| named.next().is_none()))
                        .ok_or("指定された接続先 PC が見つかりませんでした")?;
                    if !remote.connected() {
                        return Ok(false);
                    }
                    Some(remote.remote.id.clone())
                } else {
                    None
                };
                if self.fresh_starting {
                    return Ok(false);
                }
                self.open_link_draft(draft, remote)?;
            }
        }
        Ok(true)
    }

    pub(in crate::root) fn resolve_pending_deep_link(&mut self, cx: &mut Context<Self>) {
        self.resolve_schedule_history_thread(cx);
        let Some((link, deadline)) = self.pending_deep_link.take() else { return };
        let error = match self.apply_deep_link(&link) {
            Ok(true) => None,
            Ok(false) if Instant::now() < deadline => {
                self.pending_deep_link = Some((link, deadline));
                return;
            }
            Ok(false) => Some(match link {
                DeepLink::Thread(_) => "指定された会話が見つかりませんでした",
                DeepLink::NewDraft(draft) if draft.remote.is_some() => "指定された PC に接続できませんでした",
                DeepLink::NewDraft(_) => "指定された下書きを開けませんでした",
            }.to_owned()),
            Err(error) => Some(error),
        };
        self.report_deep_link_error(error);
        cx.notify();
    }

    pub(in crate::root) fn report_deep_link_error(&mut self, error: Option<String>) {
        if let Some(error) = error.as_ref() {
            self.fill.announce(hisyocode_core::desktop::announce::error(error));
        }
        self.last_error = error;
    }

    pub(in crate::root) fn copy_thread_ref(&mut self) -> Result<(), String> {
        let session = self.list.selected_session().ok_or_else(|| "未選択".to_string())?;
        let key = ThreadKey::of(session);
        let mention = hisyocode_core::session::thread_ref::format_mention(&key.0);
        self.last_copied = Some(key.0.clone());
        self.fill.clipboard = Some(mention);
        self.fill.note("スレッド参照をコピーしました");
        Ok(())
    }

    pub(crate) fn displayed_key(&self) -> Option<ThreadKey> {
        if self.new_thread.open || self.displaying_web_plugin() {
            return None;
        }
        if let Some(id) = &self.hermes.selected {
            return Some(hermes::hermes_key(id));
        }
        self.selected_remote().map(|(remote, thread)| remote.key(thread)).or_else(|| self.selected_key())
    }

    pub(in crate::root) fn with_selected_key(
        &mut self,
        op: impl FnOnce(&mut Self, ThreadKey) -> Result<(), String>,
    ) -> Result<(), String> {
        let key = self.selected_key().ok_or_else(|| "未選択".to_string())?;
        op(self, key)
    }

    pub(crate) fn visible_sidebar_keys(&self) -> Vec<ThreadKey> {
        let snapshot;
        let index = if let Some(index) = self.sidebar_layout_cache.as_deref().filter(|index| {
            index.owned_revision == (self.refresh.revision, self.list.sidebar_revision)
        }) {
            index
        } else {
            snapshot = self.compute_sidebar_index();
            &snapshot
        };
        let (sections, parents, children) = index.view();
        sections.iter().flat_map(|(name, _, keys)| {
            self.section_rows(name, keys, parents, children, &index.statuses).into_iter().map(|(_, key, _, _, _)| key)
        }).collect()
    }

    pub(in crate::root) fn move_selection(&mut self, delta: i32) {
        let keys = self.visible_sidebar_keys();
        if keys.is_empty() {
            return;
        }
        let current = self.active_selection_key().and_then(|key| keys.iter().position(|row| row == &key));
        let next = current.map_or(if delta < 0 { keys.len() - 1 } else { 0 }, |index| {
            index.saturating_add_signed(delta as isize).min(keys.len() - 1)
        });
        self.select_key_grid_aware(&keys[next]);
        self.marked.clear();
        self.focus = Focus::List;
        self.keyboard_navigation = true;
    }

    pub(in crate::root) fn extend_selection(&mut self, delta: i32) {
        let mut marked = self.marked.clone();
        if marked.is_empty() {
            marked.extend(self.selected_key());
        }
        self.move_selection(delta);
        if let Some(key) = self.selected_key() {
            if !marked.contains(&key) {
                marked.push(key);
            }
            self.marked = marked;
        }
    }
}

impl RootView {
    pub(crate) fn session_for_key<'a>(remotes: &'a [RemotePanel], list: &'a SessionList, key: &ThreadKey) -> Option<&'a Session> {
        if key.0.starts_with('@') {
            let (remote_id, thread_id) = key.0[1..].rsplit_once(':')?;
            let remote = remotes.iter().find(|remote| remote.remote.id == remote_id)?;
            return remote.session(&ThreadId(thread_id.to_string()));
        }
        list.index_of(key).and_then(|index| list.sessions.get(index))
    }
}
