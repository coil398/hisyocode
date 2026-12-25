use super::*;

impl GoalAction {
    pub(in crate::root) fn command(self) -> &'static str {
        match self {
            Self::Pause => "thread.goalPause",
            Self::Resume => "thread.goalResume",
            Self::Clear => "thread.goalClear",
        }
    }

    pub(in crate::root) fn label(self) -> &'static str {
        match self {
            Self::Pause => "一時停止",
            Self::Resume => "再開",
            Self::Clear => "解除",
        }
    }

    pub(in crate::root) fn notice(self) -> String {
        format!("目標を{}しました", self.label())
    }

    pub(in crate::root) fn error(self, error: &str) -> String {
        format!("目標を{}できませんでした（{error}）", self.label())
    }

    pub(in crate::root) fn run(self, client: &dyn crate::live::AgentClient, thread: &ThreadId) -> Result<(), String> {
        let result = match self {
            Self::Pause => client.pause_goal(thread),
            Self::Resume => client.resume_goal(thread),
            Self::Clear => client.clear_goal(thread),
        };
        result.map_err(|error| self.error(&error))
    }
}

/// 表示中のスレッドへの操作。失敗はそのスレッドを開いている間だけ出す。
pub(in crate::root) fn thread_scoped_command(command: &str) -> bool {
    matches!(command, "composer.send" | "composer.justDo" | "composer.interruptAndSend" | "composer.sendAndNew" | "composer.steer" | "composer.cyclePermission"
        | "composer.cycleEffort" | "events.rollback")
        || command.starts_with("queue.") || command.starts_with("approval.")
        || (command.starts_with("thread.")
            && !matches!(command, "thread.new" | "thread.importTerminal" | "thread.newClose" | "thread.select" | "thread.undo" | "thread.settleRange"))
            && !command.starts_with("thread.goto")
            && !matches!(command, "thread.prev" | "thread.next" | "thread.nextAttention" | "thread.back" | "thread.forward")
}

pub(in crate::root) fn log_queue_send(item: &QueueItem, result: &str) {
    hisyocode_core::dlog::kv("queue.send", &[
        ("thread", &item.thread.0), ("item", &item.id), ("result", result),
    ]);
}

impl RootView {
    pub(in crate::root) fn goal_thread(&self) -> Option<&ThreadInfo> {
        self.displayed_key()?;
        let thread = self.composer_command_thread()?;
        let (running, providers) = if let Some((remote, _)) = self.selected_remote() {
            (remote.connected() && !thread.status.is_exited(), &remote.panel.providers)
        } else {
            let running = self.local_thread_state(self.list.selected_session()).is_some_and(|(_, status)| !status.is_exited());
            (running, &self.live.providers)
        };
        (running && providers.iter().any(|provider| provider.id == thread.provider && provider.capabilities.goal_pause))
            .then_some(thread)
    }

    pub(in crate::root) fn change_thread_goal(&mut self, action: GoalAction, composer: Option<(String, Vec<Attachment>, bool)>, voice: Option<u64>) -> Result<(), String> {
        let thread = self.goal_thread().ok_or_else(|| action.error("起動中の対応スレッドを選んでください"))?.thread_id.clone();
        let key = self.displayed_key();
        let remote = self.selected_remote().map(|(remote, _)| remote.agent());
        let remote_composer = remote.is_some() && composer.is_some();
        let target = key.clone();
        let complete = move |root: &mut Self| {
            if let Some(key) = &key {
                root.thread_errors.remove(key);
            }
            let still_selected = root.displayed_key() == key;
            if still_selected {
                root.last_error = None;
                root.fill.note(action.notice());
            }
            if let Some((draft, attachments, open_new)) = composer {
                if !remote_composer {
                    root.finish_remote_composer(key, &draft, &attachments, open_new)?;
                } else if still_selected && open_new && !root.composer_has_prompt() {
                    root.open_new_thread()?;
                }
            } else if still_selected {
                root.palette.close();
            }
            Ok(())
        };
        if let Some(client) = remote {
            let job = move || {
                action.run(&client, &thread)?;
                Ok(Box::new(complete) as RemoteCompletion)
            };
            return if remote_composer {
                self.queue_remote_composer(target, false, voice, None, job)
            } else {
                self.queue_remote(job)
            };
        }
        let client = self.live.client();
        self.serial_command(action.command(), move || action.run(client.as_ref(), &thread), move |root, result| {
            match result {
                Ok(()) => complete(root),
                Err(error) => {
                    root.fill.announce_error(&error);
                    root.last_error = Some(error);
                    Ok(())
                }
            }
        })
    }

    pub(in crate::root) fn send_goal_action(&mut self, action: GoalAction, open_new: bool, voice: Option<u64>) -> Result<(), String> {
        if !self.composer_images()?.is_empty() {
            return Err("スラッシュ操作に画像は付けられません".into());
        }
        self.change_thread_goal(action, Some((self.composer.draft.clone(), self.composer.attachments.clone(), open_new)), voice)
    }

    pub(in crate::root) fn compact_thread(&mut self) -> Result<(), String> {
        if let Some((remote, thread)) = self.selected_remote() {
            let agent = remote.agent();
            let thread = thread.clone();
            return self.queue_thread_remote(self.displayed_key(), move || {
                agent.compact(&thread)?;
                Ok(Box::new(|root| { root.last_compact = Some("圧縮しました".into()); root.palette.close(); Ok(()) }))
            });
        }
        let session = self.list.selected_session().ok_or_else(|| "未選択".to_string())?;
        let session_id = self.active_switch_thread_id(session).to_owned();
        let Some(thread_id) = self.live.find_thread(&session_id) else {
            return Err("起動中のセッションだけで圧縮できます".into());
        };
        let client = self.live.client();
        self.manual_command("thread.compact", move || client.compact(&thread_id), |root, ()| {
            if !root.desktop_services {
                root.live.refresh();
            }
            root.last_compact = Some("圧縮しました".into());
            root.fill.note("圧縮しました");
            root.palette.close();
            Ok(())
        })
    }

    pub(in crate::root) fn auto_compact_project(session: &Session, thread: &ThreadInfo) -> Option<std::path::PathBuf> {
        session.cwd.as_deref().filter(|cwd| !cwd.as_os_str().is_empty())
            .and_then(|cwd| Self::local_settings_path(cwd, &thread.location))
    }

    pub(in crate::root) fn auto_compact_targets(
        &mut self,
        projects: &BTreeMap<Option<std::path::PathBuf>, bool>,
        threshold: u8,
    ) -> Vec<(ThreadId, f64)> {
        let mut targets = Vec::new();
        for session in &self.list.sessions {
            let Some(context) = &session.context else { continue };
            let Some(thread) = self.live.thread_info(&session.id.0) else { continue };
            let Some(&enabled) = projects.get(&Self::auto_compact_project(session, thread)) else {
                continue;
            };
            if !hisyocode_core::secretary::extra::should_auto_compact(enabled, threshold, context.used, context.max, false) {
                self.auto_compacted.remove(&thread.thread_id.0);
            } else if thread.status == SessionStatus::Idle
                && !self.auto_compacted.contains(&thread.thread_id.0)
                && !self.thread_send_pending(&ThreadKey::of(session))
            {
                if let Some(percent) = hisyocode_core::usage::used_percentage(context.used, context.max) {
                    targets.push((thread.thread_id.clone(), percent));
                }
            }
        }
        targets
    }

    pub(in crate::root) fn did_auto_compact(&mut self) {
        let text = "自動圧縮を開始しました".to_string();
        self.last_compact = Some(text.clone());
        self.fill.note(text);
    }

    pub(in crate::root) fn set_compact_threshold(&mut self) -> Result<(), String> {
        let raw = self.palette_query();
        let value: u8 = raw.parse().map_err(|_| "使用率を数字で入力".to_string())?;
        self.save_compact_threshold(value)?;
        self.palette.close();
        Ok(())
    }

    pub(crate) fn save_compact_threshold(&mut self, value: u8) -> Result<(), String> {
        let home = hisyocode_core::sys::home_dir();
        let threshold = hisyocode_core::secretary::extra::clamp_compact_threshold(value);
        self.save_state_file("preferences.compact.save", move || hisyocode_core::settings_catalog::update(|| {
            let mut features = hisyocode_core::secretary::extra::get_in(&home);
            features.auto_compact_threshold = threshold;
            hisyocode_core::secretary::extra::save_in(&home, features).map(|_| ())
        }))?;
        self.refresh.frame.features.auto_compact_threshold = threshold;
        Ok(())
    }

    /// 自動圧縮を、ユーザー層とフォルダ層の両方でオフ・既定の使用率へ戻す。
    pub(crate) fn reset_compaction_features(&mut self) -> Result<(), String> {
        let home = self.refresh_home();
        let mut dirs: Vec<std::path::PathBuf> = self.active_cwd().into_iter().collect();
        if let Some(path) = self.settings_project_path().filter(|path| !dirs.contains(path)) {
            dirs.push(path);
        }
        self.save_state_file("preferences.compact.reset", move || {
            hisyocode_core::settings_catalog::update(|| crate::settings::reset_compaction_features_in(&home, &dirs))
        })?;
        let frame = &mut self.refresh.frame;
        frame.features.auto_compact = false;
        frame.features.auto_compact_threshold = hisyocode_core::secretary::extra::compact_threshold();
        if let Some(resolved) = frame.resolved.as_mut() {
            resolved.auto_compact = hisyocode_core::settings::settings_layers::ResolvedFlag {
                value: false,
                source: hisyocode_core::settings::settings_layers::Layer::Default,
                mixed: false,
            };
        }
        Ok(())
    }
}
