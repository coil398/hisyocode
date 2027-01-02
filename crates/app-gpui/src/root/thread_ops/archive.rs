use super::*;

impl RootView {
    pub(in crate::root) fn set_archive_after(&mut self) -> Result<(), String> {
        let hours = hisyocode_core::secretary::extra::parse_archive_after(&self.palette_query())
            .ok_or_else(|| "「3日」「12時間」のように入力".to_string())?;
        self.save_archive_after(hours)?;
        self.palette.close();
        Ok(())
    }

    pub(in crate::root) fn save_archive_after(&mut self, hours: u32) -> Result<(), String> {
        let home = hisyocode_core::sys::home_dir();
        let hours = hisyocode_core::secretary::extra::clamp_archive_hours(hours);
        self.save_state_file("preferences.archive.save", move || hisyocode_core::settings_catalog::update(|| {
            let mut features = hisyocode_core::secretary::extra::get_in(&home);
            features.auto_archive_hours = hours;
            hisyocode_core::secretary::extra::save_in(&home, features).map(|_| ())
        }))?;
        self.refresh.frame.features.auto_archive_hours = hours;
        self.sidebar.auto_archive.idle_hours = hours;
        Ok(())
    }

    pub(in crate::root) fn settle_selected(&mut self) -> Result<(), String> {
        let key = self.selected_key().ok_or_else(|| "未選択".to_string())?;
        self.settle_keys(&[key])
    }

    pub(crate) fn archive_keys(&mut self, keys: &[ThreadKey]) -> Result<(), String> {
        let paths = keys.iter().filter_map(|key| self.archive_worktree_paths(key).map(|paths| (key.clone(), paths)))
            .filter(|(_, paths)| !paths.is_empty()).collect::<Vec<_>>();
        if paths.is_empty() {
            return self.confirm_archive_keys(keys, BTreeMap::new());
        }
        let keys = keys.to_vec();
        let inspect = move || {
            Self::inspect_archive_changes(paths)
        };
        self.local_jobs.push(("thread.archive.inspect", Box::new(move || {
            let changes = inspect();
            Ok(Box::new(move |root| root.confirm_archive_keys(&keys, changes)))
        })));
        Ok(())
    }

    pub(crate) fn begin_mcp_archive_check(
        &mut self,
        key: ThreadKey,
        own_thread: bool,
        reply: hisyocode_server::phone::phone_sidebar::EditReply,
    ) {
        if reply.is_expired() {
            return;
        }
        let Some(paths) = self.archive_worktree_paths(&key) else {
            reply.complete(Err("スレッドが見つかりません".into()));
            return;
        };
        if paths.is_empty() {
            self.finish_mcp_archive_check(key, own_thread, BTreeMap::new(), reply);
            return;
        }
        self.local_jobs.push(("thread.archive.inspect", Box::new(move || {
            let changes = Self::inspect_archive_changes(vec![(key.clone(), paths)]);
            Ok(Box::new(move |root| {
                root.finish_mcp_archive_check(key, own_thread, changes, reply);
                Ok(())
            }))
        })));
    }

    fn finish_mcp_archive_check(
        &mut self,
        key: ThreadKey,
        own_thread: bool,
        changes: BTreeMap<ThreadKey, String>,
        reply: hisyocode_server::phone::phone_sidebar::EditReply,
    ) {
        if reply.is_expired() {
            return;
        }
        let warnings = self.archive_warning_details(std::slice::from_ref(&key), changes, own_thread);
        if !warnings.is_empty() {
            reply.complete(Err(format!("確認が必要です:\n{}", warnings.join("\n"))));
            return;
        }
        if self.list.index_of(&key).is_none() || threads::is_deleted(self.sidebar.store.threads.get(&key)) {
            reply.complete(Err("スレッドが見つかりません".into()));
            return;
        }
        if let Err(error) = self.archive_keys_now(std::slice::from_ref(&key)) {
            reply.complete(Err(error));
            return;
        }
        self.sidebar.confirm_archive_saved(key, reply);
    }

    pub(in crate::root) fn archive_worktree_paths(&self, key: &ThreadKey) -> Option<BTreeSet<PathBuf>> {
        let session = self.sidebar_session(key)?;
        let base = self.worktree_home().join(".hisyocode");
        Some(session.cwd.iter()
            .chain(session.git.iter().filter_map(|git| git.worktree.as_ref()))
            .cloned().map(|path| (path, self.live.session_location(session)))
            .chain(self.saved_worktree_folders(session, key))
            .filter_map(|(path, location)| worktrees::managed_worktree_root(&base, &path, &location))
            .collect())
    }

    pub(in crate::root) fn inspect_archive_changes(paths: Vec<(ThreadKey, BTreeSet<PathBuf>)>) -> BTreeMap<ThreadKey, String> {
        use hisyocode_core::git::checkpoint::ArchiveGitStatus;
        let mut checked = BTreeMap::new();
        paths.into_iter().filter_map(|(key, paths)| {
            let warnings = ArchiveGitStatus::warnings(paths.into_iter().map(|path| {
                *checked.entry(path.clone()).or_insert_with(|| ArchiveGitStatus::inspect(&path))
            }));
            (!warnings.is_empty()).then(|| (key, warnings.join("、")))
        }).collect()
    }

    pub(in crate::root) fn show_next_archive_check(&mut self) -> Result<(), String> {
        while self.pending_confirm.is_none() {
            let Some((keys, changes)) = self.pending_archive_checks.pop_front() else { break };
            self.confirm_archive_keys(&keys, changes)?;
        }
        Ok(())
    }

    fn confirm_archive_keys(&mut self, keys: &[ThreadKey], changes: BTreeMap<ThreadKey, String>) -> Result<(), String> {
        if self.pending_confirm.is_some() {
            self.pending_archive_checks.push_back((keys.to_vec(), changes));
            return Ok(());
        }
        let warnings = self.archive_warning_details(keys, changes, false);
        if warnings.is_empty() {
            return self.archive_keys_now(keys);
        }
        self.pending_confirm = Some(PendingConfirm {
            command: "thread.archive".into(),
            title: "会話をアーカイブしますか？".into(),
            detail: warnings.join("\n"),
            thread_keys: keys.to_vec(),
        });
        Ok(())
    }

    fn archive_warning_details(&self, keys: &[ThreadKey], mut changes: BTreeMap<ThreadKey, String>, own_thread: bool) -> Vec<String> {
        keys.iter().filter_map(|key| {
            let session = self.sidebar_session(key)?;
            let mut states = Vec::new();
            match self.sidebar_row_status(key) {
                RowStatus::Running if !own_thread => states.push("作業中".into()),
                RowStatus::Attention(session_list::AttentionReason::Pending { approvals, questions }) => {
                    if approvals > 0 { states.push("承認を待っています".into()); }
                    if questions > 0 { states.push("回答を待っています".into()); }
                }
                _ => {}
            }
            states.extend(changes.remove(key));
            (!states.is_empty()).then(|| format!("{}（{}）", self.presented_title(session), states.join("、")))
        }).collect()
    }

    pub(in crate::root) fn archive_keys_now(&mut self, keys: &[ThreadKey]) -> Result<(), String> {
        let result = if keys.len() == 1 {
            self.sidebar.archive(&self.list.sessions, &keys[0])
        } else {
            self.sidebar.archive_many(&self.list.sessions, keys)
        };
        self.marked.clear();
        result?;
        self.request_grid_sync();
        self.archive_thread_worktrees(keys)
    }

    pub(crate) fn set_closed_pr_action(&mut self, action: hisyocode_core::ui_prefs::ClosedPrAction) -> Result<(), String> {
        let home = self.worktree_home();
        self.save_state_file("preferences.closed_pr_action", move || {
            hisyocode_core::settings_catalog::update(|| {
                let mut prefs = hisyocode_core::ui_prefs::load(&home);
                prefs.closed_pr_action = action;
                hisyocode_core::ui_prefs::save(&home, &prefs)
            })
        })?;
        self.fill.prefs.closed_pr_action = action;
        self.apply_closed_pr_action();
        Ok(())
    }

    pub(in crate::root) fn apply_closed_pr_action(&mut self) {
        use hisyocode_core::ui_prefs::ClosedPrAction;
        let action = self.fill.prefs.closed_pr_action;
        use hisyocode_core::git::prlink::{LinkKind, PrState};
        let keys = threads::due_for_closed_pr_with(
            &self.list.sessions, &self.sidebar.store, action, self.sidebar.now_ms, |_| false,
        );
        let mut deferred = BTreeSet::new();
        let ready: Vec<_> = keys.into_iter().filter(|key| {
            let blocked = self.sidebar_session(key).is_some_and(|session| self.auto_placement_blocked(session));
            if blocked {
                deferred.insert(key.clone());
            }
            !blocked
        }).collect();
        deferred.extend(self.list.sessions.iter().filter_map(|session| {
            let key = ThreadKey::of(session);
            let meta = self.sidebar.store.threads.get(&key)?;
            (threads::resolved(session, Some(meta), self.sidebar.now_ms) == threads::Placement::Active
                && meta.links.iter().any(|link| link.kind == LinkKind::Pr && link.state == PrState::Merged)
                && self.auto_placement_blocked(session)).then_some(key)
        }));
        self.deferred_pr_actions = deferred;
        if ready.is_empty() {
            return;
        }
        let archive = action == ClosedPrAction::Archive;
        let applied = self.apply_auto_placement(&ready, archive, true, false);
        if !applied.is_empty() {
            hisyocode_core::dlog::kv("thread.closed_pr", &[("action", action.label()), ("count", &applied.len().to_string())]);
        }
        if archive {
            self.finish_auto_archive(&applied);
        }
    }

    pub(in crate::root) fn auto_placement_blocked(&self, session: &Session) -> bool {
        let key = ThreadKey::of(session);
        if self.refresh.owned_previews.contains_key(&key) {
            return true;
        }
        let busy = |status| matches!(status,
            RowStatus::Running | RowStatus::Attention(session_list::AttentionReason::Pending { .. }));
        !self.is_thread_anchor(&key)
            || busy(session_list::row_status(session))
            || busy(session_list::row_status(self.active_switch_session(session)))
            || busy(self.local_row_status(session))
            || self.has_working_children(&key)
    }

    pub(in crate::root) fn apply_auto_placement(
        &mut self, keys: &[ThreadKey], archive: bool, closed_pr: bool, finished_reply: bool,
    ) -> Vec<ThreadKey> {
        let candidates: Vec<_> = keys.iter().filter_map(|key| {
            self.sidebar_session(key).map(|session| {
                if archive || closed_pr {
                    threads::AutoPlacementCandidate::new(key.clone(), session, &self.sidebar.store)
                } else {
                    threads::AutoPlacementCandidate::for_settle(
                        key.clone(), session, &self.sidebar.store, threads::AutoSettlePolicy::default(), self.sidebar.now_ms,
                    )
                }
            })
        }).collect();
        self.sidebar.apply_auto_placement(&candidates, archive, closed_pr, finished_reply)
    }

    pub(in crate::root) fn auto_archive_threads(&mut self) {
        let keys = threads::due_for_archive_with(&self.list.sessions, &self.sidebar.store, self.sidebar.auto_archive,
            self.sidebar.now_ms, |session| self.auto_placement_blocked(session));
        let applied = self.apply_auto_placement(&keys, true, false, false);
        self.finish_auto_archive(&applied);
    }

    pub(in crate::root) fn finish_auto_archive(&mut self, keys: &[ThreadKey]) {
        if !keys.is_empty() {
            self.request_grid_sync();
        }
        if let Err(error) = self.archive_thread_worktrees(keys) {
            self.last_error = Some(error);
        }
    }

    pub(crate) fn snooze_keys(&mut self, keys: &[ThreadKey]) -> Result<(), String> {
        let result = if keys.len() == 1 {
            self.sidebar.snooze(&self.list.sessions, &keys[0])
        } else {
            self.sidebar.snooze_many(&self.list.sessions, keys)
        };
        self.marked.clear();
        result
    }

    pub(crate) fn delete_keys(&mut self, keys: &[ThreadKey]) -> Result<(), String> {
        if keys.is_empty() {
            return Err("未選択".into());
        }
        for key in keys {
            if self.sidebar_session(key).is_none() && !key.0.starts_with('@') {
                return Err("スレッドが見つかりません".into());
            }
        }
        self.sidebar.delete_many(keys);
        self.remove_threads_from_session_groups(keys);
        self.marked.clear();
        Ok(())
    }

    pub(in crate::root) fn settle_keys(&mut self, keys: &[ThreadKey]) -> Result<(), String> {
        if keys.is_empty() {
            return Err("未選択".into());
        }
        if keys.len() == 1 {
            self.sidebar.settle(&self.list.sessions, &keys[0])?;
        } else {
            self.sidebar.settle_range(&self.list.sessions, keys)?;
        }
        let projects: BTreeMap<_, _> = keys.iter().filter_map(|key| {
            let session = self.sidebar_session(key)?;
            let project = ProjectDirectory::new(session.cwd.as_deref()?, self.live.session_location(session)).ok()?;
            Some((project.key(), project))
        }).collect();
        let home = self.term_base.clone().unwrap_or_else(hisyocode_core::sys::home_dir);
        self.serial_command("project.action.settle", move || {
            let mut results = Vec::new();
            for project in projects.into_values() {
                if project_actions::permission(&home, &project)? != Some(true) { continue; }
                let list = project_actions::load(&project_actions::config_root(&project)?);
                for action in hisyocode_core::project::project_actions::for_when(&list, "settle") {
                    results.push(hisyocode_core::project::project_actions::run(&project, &action.id));
                }
            }
            Ok(results)
        }, |root, results| {
            for result in results? {
                match result {
                    Ok(out) => {
                        root.fill.note(format!("完了時の{}", action_summary(&out)));
                        root.last_action = Some(out);
                    }
                    Err(error) => root.fill.note(error),
                }
            }
            Ok(())
        })
    }
}
