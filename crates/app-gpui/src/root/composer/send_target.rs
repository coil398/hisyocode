use super::*;

impl RootView {
    pub(in crate::root) fn cache_compact_cutoff(&self, session: Option<&Session>, text: &str) -> Option<u64> {
        if parse_slash(text).is_some() {
            return None;
        }
        let session = session?;
        let context = session.context.as_ref()?;
        let last_activity = session.turns.iter().rev().find_map(|turn| {
            let has_response = turn.usage.is_some() || turn.items.iter().any(|item| {
                matches!(item, TurnItem::AssistantMessage { .. } | TurnItem::Reasoning { .. })
                    || hisyocode_core::session::tool_view::is_tool(item)
            });
            turn.completed_at.filter(|_| has_response)
        })?;
        self.fill.prefs.cache_compact.expired_cache_cutoff(
            session_list::runtime_name(&session.agent), context.used, last_activity, hisyocode_core::sys::now_ms(),
        )
    }

    pub(in crate::root) fn local_send_target(&self, text: &str, scheduled: bool) -> Result<LocalSendTarget, String> {
        if let Some(key) = self.selected_key() {
            return self.local_send_target_for(&key, text, scheduled);
        }
        let session = self.list.selected_session();
        let slash_command = !scheduled && parse_slash(text).is_some();
        if let Some((thread, status)) = self.local_thread_state(session) {
            if !status.is_exited() {
                return Ok(self.active_send_target(&ThreadKey(thread.0.clone()), thread));
            }
        }
        let session = session.ok_or("未選択")?;
        if slash_command {
            return Err("この操作は起動中のプロバイダーにだけ送れます".into());
        }
        Ok(self.saved_send_target(session))
    }

    pub(in crate::root) fn local_send_target_for(&self, key: &ThreadKey, text: &str, scheduled: bool) -> Result<LocalSendTarget, String> {
        let session = self.list.index_of(key).map(|index| &self.list.sessions[index]);
        let slash_command = !scheduled && parse_slash(text).is_some();
        if let Some(session) = session {
            if threads::is_deleted(self.sidebar.store.threads.get(&ThreadKey::of(session))) {
                return Err("このスレッドは削除されています".into());
            }
        }
        if let Some(session) = session {
            if let Some(pending) = self.pending_provider_switch_for(key).filter(|_| !slash_command) {
                return self.provider_switch_target(session, pending);
            }
        }
        if self.refresh.reconnecting.contains_key(key) {
            return Err("再接続中".into());
        }
        if let Some((thread, status)) = self.local_thread_state(session) {
            if !status.is_exited() {
                return Ok(self.active_send_target(&session.map_or_else(|| key.clone(), |session| self.active_switch_key(&ThreadKey::of(session)).clone()), thread));
            }
        }
        let session = session.ok_or("未選択")?;
        if slash_command {
            return Err("この操作は起動中のプロバイダーにだけ送れます".into());
        }
        Ok(self.saved_send_target(session))
    }

    pub(in crate::root) fn active_send_target(&self, key: &ThreadKey, thread: ThreadId) -> LocalSendTarget {
        let home = self.term_base.clone().unwrap_or_else(hisyocode_core::sys::home_dir);
        let folders = self.list.index_of(key).and_then(|index| self.list.sessions[index].cwd.as_deref())
            .map(|cwd| self.checkpoint_folders(Some(key), cwd)).unwrap_or_default();
        LocalSendTarget::Active { thread, home, folders }
    }

    pub(in crate::root) fn saved_send_target(&self, session: &Session) -> LocalSendTarget {
        let session = self.active_switch_session(session);
        let home = self.term_base.clone().unwrap_or_else(hisyocode_core::sys::home_dir);
        let permission = self.session_permission(session);
        let folders = session.cwd.as_deref()
            .map(|cwd| self.checkpoint_folders(Some(&ThreadKey::of(session)), cwd)).unwrap_or_default();
        // The worker reloads the saved conversation; the fallback only needs its metadata.
        let session = session_list::session_metadata(session);
        LocalSendTarget::Saved { home, session: Box::new(session), permission, folders }
    }

    pub(crate) fn resume_owned_session(&mut self, session: &Session) -> Result<ThreadId, String> {
        let anchor = self.provider_switch.store.resolve_anchor(&ThreadKey::of(session));
        let session = self.active_switch_session(session).clone();
        let home = self.term_base.clone().unwrap_or_else(hisyocode_core::sys::home_dir);
        let permission = self.session_permission(&session);
        let options = self.thread_turn_options(&anchor);
        self.live.resume_session_with_options(&home, &session, &options, permission)
    }
}
