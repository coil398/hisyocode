use super::*;

impl RootView {
    pub(in crate::root) fn provisional_session(&self, meta: &hisyocode_core::event_replay::ThreadMeta) -> Session {
        let id = ThreadId(meta.thread_id.clone());
        let events = if self.desktop_services { None } else { self.live.events_since(&id, 0).ok() };
        self.provisional_session_with_events(meta, events.as_ref().map_or(&[], |window| window.events.as_slice()))
    }

    fn provisional_session_with_events(
        &self, meta: &hisyocode_core::event_replay::ThreadMeta, events: &[hisyocode_core::agent::ThreadEvent],
    ) -> Session {
        let id = ThreadId(meta.thread_id.clone());
        let info = self.live.threads.iter().find(|thread| thread.thread_id == id);
        let mut session = hisyocode_core::event_replay::session_from_events(&id.0, Some(meta), events);
        session.id.0 = id.0;
        if let Some(info) = info {
            session.started_at = Some(info.started_at_ms);
            session.title = session.title.or_else(|| info.prompt_title.clone());
        }
        session
    }

    pub(in crate::root) fn refresh_provisional_owned(&mut self) -> bool {
        self.apply_provisional_events(&BTreeMap::new())
    }

    pub(in crate::root) fn apply_provisional_events(&mut self, windows: &BTreeMap<String, hisyocode_core::agent::EventWindow>) -> bool {
        let mut changed = false;
        for meta in self.provisional_owned.values() {
            let window = windows.get(&meta.thread_id);
            let session = match window {
                Some(window) => self.provisional_session_with_events(meta, &window.events),
                None => self.provisional_session(meta),
            };
            let key = ThreadKey::of(&session);
            if self.desktop_services && window.is_none() && self.list.index_of(&key).is_some() {
                continue;
            }
            if self.fresh_launches.get(&key).is_some_and(|launch| !launch.sent() || !launch.history_ready(&session)) {
                continue;
            }
            changed |= self.list.upsert_provisional(&key, session);
        }
        for (key, launch) in &self.fresh_launches {
            if !launch.sent() || !self.list.index_of(key).is_some_and(|index| launch.history_ready(&self.list.sessions[index])) {
                changed |= self.list.upsert_provisional(key, launch.preview.clone());
            }
        }
        changed
    }

    pub(in crate::root) fn reconcile_owned_list(&mut self) {
        self.fresh_launches.retain(|key, launch| {
            !launch.sent() || !self.list.index_of(key).is_some_and(|index| launch.history_ready(&self.list.sessions[index]))
        });
        self.provisional_owned.retain(|id, _| {
            !self.list.sessions.iter().any(|session| session.id.0 == *id)
                || self.fresh_launches.values().any(|launch| launch.preview.id.0 == *id)
        });
        self.refresh_provisional_owned();
    }

    pub(in crate::root) fn session_permission(&self, session: &Session) -> hisyocode_core::session::PermissionMode {
        use hisyocode_core::{providers::mode_filter, session::PermissionMode};
        let provider = crate::session_list::runtime_name(&session.agent);
        let declared = mode_filter::declared_for(provider);
        let allowed = mode_filter::allowed(declared.as_deref());
        let key = ThreadKey::of(session);
        let raw = self.saved_thread_permission(&key).or_else(|| self
            .turn_options
            .get(&key)
            .and_then(|options| options.permission_mode.clone()))
            .or_else(|| {
                let id = ThreadId(session.id.0.clone());
                self.live
                    .supervisor_handle()
                    .and_then(|supervisor| supervisor.start_meta(&id))
                    .map(|(_, params, _)| params.permission_mode)
            })
            .or_else(|| {
                let previous = self.fill.prefs.new_thread.as_ref()?;
                (provider == "claude"
                    && previous.provider.as_ref().is_some_and(|id| id.as_str() == provider)
                    && previous.remote.is_none()
                    && session.location.as_ref().unwrap_or(&Location::Native) == &previous.location
                    && previous.permission == PermissionMode::Auto)
                    .then_some(PermissionMode::Auto)
            })
            .unwrap_or(PermissionMode::Supervised);
        allowed
            .into_iter()
            .find(|mode| *mode == raw)
            .unwrap_or(PermissionMode::Supervised)
    }

    pub(in crate::root) fn restart_thread(&mut self) -> Result<(), String> {
        if let Some((remote, thread)) = self.selected_remote() {
            let agent = remote.agent();
            let thread = thread.clone();
            return self.queue_thread_remote(self.displayed_key(), move || {
                agent.clear(&thread)?;
                Ok(Box::new(|_| Ok(())))
            });
        }
        if let Some(session) = self.list.selected.and_then(|index| self.list.sessions.get(index)) {
            let session = self.active_switch_session(session);
            let home = self.term_base.clone().unwrap_or_else(hisyocode_core::sys::home_dir);
            let permission = self.session_permission(session);
            let session = session.clone();
            if !self.desktop_services {
                return self.live.restart_session(&home, &session, permission);
            }
            let id = self.live.find_thread(&session.id.0).unwrap_or_else(|| ThreadId(session.id.0.clone()));
            let client = self.live.client();
            return self.manual_command("thread.restart",
                move || LivePanel::restart_session_in(client.as_ref(), &home, &session, permission, id),
                |_, ()| Ok(()));
        }
        self.select_local_control_target()?;
        if !self.desktop_services {
            return self.live.clear();
        }
        let id = self.live.selected_thread().ok_or("未選択")?.thread_id.clone();
        let client = self.live.client();
        self.manual_command("thread.restart", move || client.clear(&id), |_, ()| Ok(()))
    }

    fn select_local_control_target(&mut self) -> Result<(), String> {
        if let Some(session) = self.list.selected_session() {
            let id = self.live.find_thread(self.active_switch_thread_id(session)).ok_or("このスレッドはアプリから操作できません")?;
            self.live.selected_thread = self.live.threads.iter().position(|thread| thread.thread_id == id);
        }
        self.live.selected_thread().map(|_| ()).ok_or_else(|| "未選択".into())
    }

    pub(in crate::root) fn delegate_thread(&mut self) -> Result<(), String> {
        if self.composer_secret() || self.composer_answers_question() {
            return self.open_delegate_dialog();
        }
        let draft = self.composer.draft.as_str();
        let provider_end = draft.find(char::is_whitespace).unwrap_or(draft.len());
        let provider = &draft[..provider_end];
        let provider_id = match provider { "claude"|"codex"|"opencode"|"grok"|"cursor"|"devin"|"deepseek"|"sakana" => ProviderId(provider.into()), _ => return self.open_delegate_dialog() };
        let mut model = None;
        let mut branch = None;
        let mut use_worktree = false;
        let mut cursor = provider_end;
        let task_start = loop {
            while cursor < draft.len() && draft[cursor..].chars().next().is_some_and(char::is_whitespace) { cursor += draft[cursor..].chars().next().unwrap().len_utf8(); }
            if cursor == draft.len() { break None; }
            let end = draft[cursor..].find(char::is_whitespace).map(|offset| cursor + offset).unwrap_or(draft.len());
            let word = &draft[cursor..end];
            if let Some(value) = word.strip_prefix("model=") { model = Some(value.to_string()); cursor = end; }
            else if word == "wt" || word.starts_with("wt=") { use_worktree = true; branch = word.strip_prefix("wt=").map(str::to_string); cursor = end; }
            else { break Some(cursor); }
        };
        let task = task_start.map(|start| draft[start..].to_string()).unwrap_or_else(|| draft.to_string());
        self.start_typed_delegation(provider_id, task, model,
            use_worktree.then_some(delegate::WorktreeChoice { branch }))
    }

    pub(in crate::root) fn control_thread(&mut self, stop: bool) -> Result<(), String> {
        self.control_thread_with_children(stop)
    }

    pub(in crate::root) fn control_thread_only(&mut self, stop: bool) -> Result<(), String> {
        let _span = ui_diagnostics::span("supervisor.control");
        if self.displaying_web_plugin() {
            return Err("この画面では停止できません".into());
        }
        if self.displaying_hermes() { return self.interrupt_hermes(); }
        let (key, thread, client): (_, _, std::sync::Arc<dyn AgentClient>) = if let Some((remote, thread)) = self.selected_remote() {
            (remote.key(thread).0, thread.clone(), std::sync::Arc::new(remote.agent()))
        } else {
            self.select_local_control_target()?;
            let thread = self.live.selected_thread().ok_or("未選択")?.thread_id.clone();
            (thread.0.clone(), thread, self.live.client())
        };
        self.start_thread_control(key, thread, client, stop, None)
    }

    pub(in crate::root) fn start_thread_control(
        &mut self, key: String, thread: ThreadId, client: std::sync::Arc<dyn AgentClient>,
        stop: bool, notify_key: Option<ThreadKey>,
    ) -> Result<(), String> {
        let key = (key, stop);
        if self.thread_controls.contains_key(&key) {
            return Ok(());
        }
        let (done, result) = std::sync::mpsc::channel();
        let action = if stop { "stop" } else { "interrupt" };
        let wakeup = self.refresh.agent_job_wakeup();
        std::thread::Builder::new().name(format!("thread-{action}")).spawn(move || {
            let started = std::time::Instant::now();
            let outcome = if stop { client.stop(&thread) } else { client.interrupt(&thread) };
            hisyocode_core::dlog::kv("thread.control", &[
                ("thread", &thread.0), ("action", action),
                ("elapsed_ms", &started.elapsed().as_millis().to_string()),
                ("result", outcome.as_ref().map_or_else(|error| error.as_str(), |_| "ok")),
            ]);
            let _ = done.send(outcome);
            if let Some(wakeup) = wakeup {
                wakeup.signal(false);
            }
        }).map_err(|error| error.to_string())?;
        self.thread_controls.insert(key, (notify_key, result));
        Ok(())
    }

    pub(in crate::root) fn finish_thread_controls(&mut self) -> bool {
        let mut failures = Vec::new();
        self.thread_controls.retain(|_, (notify_key, result)| match result.try_recv() {
            Ok(Ok(())) => false,
            Ok(Err(message)) => {
                failures.push((notify_key.clone(), message));
                false
            }
            Err(std::sync::mpsc::TryRecvError::Empty) => true,
            Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                failures.push((notify_key.clone(), "操作結果を受け取れません".into()));
                false
            }
        });
        let changed = !failures.is_empty();
        for (notify_key, message) in failures {
            let message = match notify_key {
                Some(_) => format!("子スレッドを停止できませんでした\n{message}"),
                None => message,
            };
            if let Err(error) = self.thread_failed(notify_key, message) {
                self.fill.announce_error(&error);
                self.last_error = Some(error);
            }
        }
        changed
    }
}

impl RootView {
    pub(in crate::root) fn retitle_thread(&mut self) -> Result<(), String> {
        let key = self.selected_key().ok_or_else(|| "未選択".to_owned())?;
        self.request_thread_title(&key)?;
        self.palette.close();
        Ok(())
    }

    pub(in crate::root) fn rename_thread(&mut self) -> Result<(), String> {
        let title = self.palette_query();
        self.rename_selected(title)
    }

    pub(in crate::root) fn rename_selected(&mut self, title: String) -> Result<(), String> {
        if title.trim().is_empty() {
            return Err("タイトルを入力してください".into());
        }
        if let Some((remote, thread)) = self.selected_remote() {
            let agent = remote.agent();
            let thread = thread.clone();
            return self.queue_remote(move || {
                agent.set_name(&thread, &title)?;
                Ok(Box::new(|root| { root.palette.close(); Ok(()) }))
            });
        }
        let session = self.list.selected_session().ok_or_else(|| "未選択".to_string())?.clone();
        let key = hisyocode_core::threads::ThreadKey::of(&session);
        let now = self.sidebar.now_ms.max(1);
        let undo = self.sidebar.store.set_title(key, &title, now);
        self.sidebar.persist_title_change(undo);
        if let Some(thread_id) = self.live.find_thread(&session.id.0) {
            if let Err(err) = self.live.set_thread_name(&thread_id, &title) {
                // Codex 以外は公式の改名が無いので、ローカルの題だけ残す
                if !err.contains("Unsupported") && !err.contains("set_name") && !err.contains("unsupported") {
                    return Err(err);
                }
            }
        }
        if let Some(session) = self.list.selected_session_mut() {
            session.title = Some(title);
        }
        self.palette.close();
        Ok(())
    }
}
