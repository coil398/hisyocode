use super::*;

pub(in crate::root) type WorktreePaths = Vec<(std::path::PathBuf, Location)>;

pub(in crate::root) struct WorktreeCandidates {
    pub(in crate::root) primary: Vec<WorktreeCandidate>,
    pub(in crate::root) protected_threads: HashSet<ThreadId>,
    pub(in crate::root) protected_folders: WorktreePaths,
}

#[derive(PartialEq, Eq)]
pub(in crate::root) enum WorktreeArchiveWait {
    Close,
    ReadAndClose,
}

pub(in crate::root) enum WorktreeCheck {
    Archive {
        manual: Option<ThreadKey>,
        archived: Option<ThreadKey>,
        reply: mpsc::Sender<Option<WorktreeCandidates>>,
    },
    Restore {
        key: ThreadKey,
        reply: mpsc::Sender<(WorktreePaths, HashSet<ThreadId>)>,
    },
}

impl RootView {
    pub(in crate::root) fn child_worktree_project(&self, session: &Session) -> Option<ProjectDirectory> {
        let parent_id = session.parent.as_ref()?;
        let project = ProjectDirectory::new(session.cwd.as_ref()?, self.live.session_location(session)).ok()?;
        if !delegate::is_child_worktree_path(&project.cwd) {
            return None;
        }
        let inherits_parent_cwd = self.list.sessions.iter().find(|parent| parent.id == *parent_id)
            .and_then(|parent| ProjectDirectory::new(parent.cwd.as_ref()?, self.live.session_location(parent)).ok())
            .is_some_and(|parent| project == parent);
        (!inherits_parent_cwd).then_some(project)
    }

    pub(in crate::root) fn child_worktree_in_use(supervisor: &hisyocode_core::agent::Supervisor, project: &ProjectDirectory) -> bool {
        supervisor.list().into_iter().any(|thread| {
            matches!(thread.status, SessionStatus::Running | SessionStatus::WaitingApproval)
                && supervisor.start_meta(&thread.thread_id).is_some_and(|(_, params, _)| {
                    ProjectDirectory::new(&params.cwd, params.location).is_ok_and(|working| {
                        working.location == project.location && working.cwd.starts_with(&project.cwd)
                    })
                })
        })
    }

    pub(in crate::root) fn inspect_child_worktree(&mut self, project: ProjectDirectory) -> Result<(), String> {
        let supervisor = self.live.supervisor_handle().ok_or("worktree の状態を確認できません")?;
        self.manual_command("worktree.inspect", move || {
            let status = delegate::child_worktree_status(&project).map_err(|error| {
                hisyocode_core::dlog::err("delegate.worktree.inspect", &format!("{} {error}", project.cwd.display()));
            });
            let path = project.cwd.display();
            let (detail, can_remove) = match status {
                Ok(Some(status)) => {
                    let branch = status.branch.as_deref().unwrap_or("detached HEAD");
                    let changed = if status.dirty { "\n未コミットのファイルがあります" } else { "" };
                    let in_use = Self::child_worktree_in_use(&supervisor, &project);
                    let busy = if in_use { "\nエージェントが作業中" } else { "" };
                    (format!("{path}\nブランチ {branch}{changed}{busy}"), !status.dirty && !in_use)
                }
                Ok(None) => (format!("{path}\nフォルダが見つかりません"), false),
                Err(()) => (format!("{path}\n状態を確認できません"), false),
            };
            Ok((can_remove.then_some(project), detail))
        }, |root, (target, detail)| {
            root.pending_confirm = Some(PendingConfirm {
                command: if target.is_some() { "worktree.remove" } else { "worktree.inspect" }.into(),
                title: "worktree".into(),
                detail,
                thread_keys: Vec::new(),
            });
            root.pending_child_worktree = target;
            root.project_git.picker = false;
            root.palette.close();
            Ok(())
        })
    }
}

impl RootView {
    pub(in crate::root) fn is_archived_thread(&self, key: &ThreadKey) -> bool {
        self.sidebar.store.threads.get(key).is_some_and(|meta| matches!(meta.placement, threads::Placement::Archived { .. }))
    }

    pub(in crate::root) fn archive_thread_worktrees(&mut self, keys: &[ThreadKey]) -> Result<(), String> {
        if !self.fill.prefs.worktree_cleanup.archive_on_thread_archive { return Ok(()); }
        let keys: Vec<_> = keys.iter().filter(|key| self.is_archived_thread(key)).cloned().collect();
        if keys.is_empty() { return Ok(()); }
        if let Some(key) = self.displayed_key().filter(|key| keys.contains(key)) {
            let root = self.worktree_home().join(".hisyocode/worktrees");
            if self.sidebar_session(&key).and_then(|session| session.cwd.as_ref())
                .is_some_and(|path| hisyocode_core::git::checkpoint::strip_verbatim(path.clone()).starts_with(&root))
            {
                self.deferred_worktree_archives.entry(key).or_insert(WorktreeArchiveWait::Close);
            }
        }
        self.queue_worktree_archive(Some(keys), false)
    }

    pub(in crate::root) fn update_worktree_cleanup(&mut self, command: &str) -> Result<(), String> {
        fn next(current: u32, values: &[u32]) -> u32 {
            values.iter().position(|value| *value == current)
                .map_or(values[0], |index| values[(index + 1) % values.len()])
        }
        let mut prefs = self.fill.prefs.worktree_cleanup;
        match command {
            "worktree.cleanup.toggle" => prefs.archive_on_thread_archive = !prefs.archive_on_thread_archive,
            "worktree.cleanup.count" => prefs.max_kept = next(prefs.max_kept, &[5, 10, 20, 0]),
            _ => prefs.max_age_days = next(prefs.max_age_days, &[3, 7, 14, 30, 0]),
        }
        let home = self.worktree_home();
        self.save_state_file("worktree.cleanup.preferences", move || hisyocode_core::ui_prefs::set_worktree_cleanup(&home, prefs))?;
        self.fill.prefs.worktree_cleanup = prefs;
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn set_worktree_test_home(&mut self, home: &std::path::Path) {
        self.term_base = Some(home.to_owned());
    }

    pub(in crate::root) fn worktree_home(&self) -> std::path::PathBuf {
        self.term_base.clone().unwrap_or_else(hisyocode_core::sys::home_dir)
    }

    pub(in crate::root) fn reload_archived_worktrees(&mut self, records: Vec<ArchivedWorktree>) {
        self.archived_worktrees = records.into_iter().map(|record| (record.thread_id.clone(), record)).collect();
    }

    pub(crate) fn archived_worktree_for_key(&self, key: &ThreadKey) -> Option<&ArchivedWorktree> {
        self.archived_worktrees.get(&key.0).or_else(|| {
            self.archived_worktrees.values().filter(|record| record.shared_thread_ids.contains(&key.0))
                .max_by_key(|record| (record.archived_at_ms, &record.thread_id))
        })
    }

    fn worktree_session_busy(&self, session: &Session, key: &ThreadKey) -> bool {
        self.thread_send_pending(key) || self.fresh_launch_waiting(key)
            || !session.pending_approvals.is_empty()
            || matches!(self.local_row_status(session), RowStatus::Running | RowStatus::Attention(session_list::AttentionReason::Pending { .. }))
            || self.local_thread_state(Some(session)).is_some_and(|(_, status)| queue_thread_busy(status))
    }

    fn supervisor_worktree_id(&self, session: &Session) -> ThreadId {
        self.live.thread_info(&session.id.0).map_or_else(|| ThreadId(session.id.0.clone()), |thread| thread.thread_id.clone())
    }

    fn managed_worktrees_in_use(
        base: &std::path::Path, supervisor: &hisyocode_core::agent::Supervisor, protected: &HashSet<ThreadId>,
    ) -> BTreeSet<std::path::PathBuf> {
        let mut paths = BTreeSet::new();
        for thread in supervisor.list().into_iter().filter(|thread| queue_thread_busy(thread.status) || protected.contains(&thread.thread_id)) {
            let Some((_, params, _)) = supervisor.start_meta(&thread.thread_id) else { continue };
            let folders = std::iter::once(params.cwd.as_path())
                .chain(params.additional_folders.iter().map(std::path::Path::new));
            paths.extend(folders.filter_map(|path| worktrees::managed_worktree_root(base, path, &params.location)));
        }
        paths
    }

    pub(in crate::root) fn saved_worktree_folders(&self, session: &Session, key: &ThreadKey) -> impl Iterator<Item = (std::path::PathBuf, Location)> + '_ {
        self.workspaces.threads.get(key).and_then(|id| self.workspaces.get(*id))
            .filter(|workspace| workspace.remote.is_none()
                && hisyocode_core::project::workspaces::supports_additional_folders(session.agent.runtime_name()))
            .into_iter().flat_map(|workspace| workspace.folders().map(|folder| (folder.into(), workspace.location.clone())))
    }

    fn worktree_candidates(&self, manual: Option<&ThreadKey>) -> WorktreeCandidates {
        let selected = self.displayed_key();
        let mut protected_threads = HashSet::new();
        let mut protected_folders = Vec::new();
        let primary = self.list.sessions.iter().filter_map(|session| {
            let key = ThreadKey::of(session);
            let meta = self.sidebar.store.threads.get(&key);
            let placement = threads::resolved(session, meta, self.sidebar.now_ms);
            let eligible = manual == Some(&key) || matches!(placement, threads::Placement::Archived { .. } | threads::Placement::Settled { .. });
            let protected = self.worktree_session_busy(session, &key) || meta.is_some_and(|meta| meta.pin.is_some())
                || (manual != Some(&key) && (selected.as_ref() == Some(&key)
                    || (self.deferred_worktree_archives.get(&key) == Some(&WorktreeArchiveWait::ReadAndClose)
                        && self.unread.thread(&key))));
            if protected || !eligible {
                protected_threads.insert(self.supervisor_worktree_id(session));
                protected_folders.extend(self.saved_worktree_folders(session, &key));
            }
            Some(WorktreeCandidate {
                worktree_path: session.cwd.clone()?,
                location: self.live.session_location(session),
                last_activity_ms: session.updated_at.or(session.started_at)
                    .or(meta.map(|meta| meta.changed_at)).unwrap_or(self.sidebar.now_ms),
                eligible, protected, thread_id: key.0,
            })
        }).collect();
        WorktreeCandidates { primary, protected_threads, protected_folders }
    }

    fn worktrees_in_use_for_restore(&self, key: &ThreadKey) -> (WorktreePaths, HashSet<ThreadId>) {
        let mut threads_in_use = HashSet::new();
        let mut paths = Vec::new();
        for session in &self.list.sessions {
            let other = ThreadKey::of(session);
            let meta = self.sidebar.store.threads.get(&other);
            let other_active = &other != key
                && (matches!(threads::resolved(session, meta, self.sidebar.now_ms), threads::Placement::Active | threads::Placement::Snoozed { .. })
                    || meta.is_some_and(|meta| meta.pin.is_some()));
            if !other_active && !self.worktree_session_busy(session, &other) { continue; }
            threads_in_use.insert(self.supervisor_worktree_id(session));
            paths.extend(self.saved_worktree_folders(session, &other));
            if let Some(cwd) = &session.cwd {
                paths.push((cwd.clone(), self.live.session_location(session)));
            }
        }
        (paths, threads_in_use)
    }

    pub(in crate::root) fn drive_worktree_checks(&mut self) {
        if !self.deferred_worktree_archives.is_empty() {
            let selected = self.displayed_key();
            let mut due = Vec::new();
            self.deferred_worktree_archives.retain(|key, wait| {
                if !threads::is_archived(self.sidebar.store.threads.get(key)) {
                    return false;
                }
                if selected.as_ref() == Some(key)
                    || (*wait == WorktreeArchiveWait::ReadAndClose && self.unread.thread(key))
                {
                    return true;
                }
                due.push(key.clone());
                false
            });
            if let Err(error) = self.archive_thread_worktrees(&due) {
                self.last_error = Some(error);
            }
        }
        for check in self.worktree_checks.1.try_iter() {
            match check {
                WorktreeCheck::Archive { manual, archived, reply } => {
                    let candidates = archived.as_ref().is_none_or(|key| self.is_archived_thread(key)
                        && self.fill.prefs.worktree_cleanup.archive_on_thread_archive)
                        .then(|| self.worktree_candidates(manual.as_ref()));
                    let _ = reply.send(candidates);
                }
                WorktreeCheck::Restore { key, reply } => {
                    let _ = reply.send(self.worktrees_in_use_for_restore(&key));
                }
            }
        }
    }

    pub(in crate::root) fn queue_worktree_archive(&mut self, keys: Option<Vec<ThreadKey>>, manual: bool) -> Result<(), String> {
        let home = self.worktree_home();
        let base = home.join(".hisyocode");
        let manual_key = if manual { keys.as_ref().and_then(|keys| keys.first()).cloned() } else { None };
        let mut candidates = self.worktree_candidates(manual_key.as_ref());
        if let Some(keys) = &keys {
            let has_target = candidates.primary.iter().any(|c| c.eligible && !c.protected
                && keys.iter().any(|key| key.0 == c.thread_id));
            if !has_target {
                return if manual { Err("保管できる worktree はありません".into()) } else { Ok(()) };
            }
        }
        let prefs = self.fill.prefs.worktree_cleanup;
        let now = self.sidebar.now_ms;
        let cleanup = keys.is_none();
        let checks = self.desktop_services.then(|| self.worktree_checks.0.clone());
        let supervisor = self.live.supervisor_handle();
        let command = if cleanup { "worktree.cleanup" } else { "worktree.archive" };
        self.serial_command(command, move || {
            let resolve_paths = |candidates: &mut WorktreeCandidates| {
                // 起動直後で会話一覧にまだないスレッドも、作業先から保護する。
                let mut in_use = supervisor.as_ref().map_or_else(BTreeSet::new, |supervisor| {
                    Self::managed_worktrees_in_use(&base, supervisor, &candidates.protected_threads)
                });
                in_use.extend(candidates.protected_folders.iter().filter_map(|(folder, location)| {
                    worktrees::managed_worktree_root(&base, folder, location)
                }));
                candidates.primary.retain_mut(|candidate| {
                    let Some(path) = worktrees::managed_worktree_root(&base, &candidate.worktree_path, &candidate.location) else { return false };
                    candidate.protected |= in_use.contains(&path);
                    candidate.worktree_path = path;
                    candidate.worktree_path.is_dir()
                });
            };
            resolve_paths(&mut candidates);
            let candidates = candidates.primary;
            let targets = if let Some(keys) = keys {
                let blocked: BTreeSet<_> = candidates.iter().filter(|c| c.protected || !c.eligible)
                    .map(|c| &c.worktree_path).collect();
                let mut handled = BTreeSet::new();
                keys.iter().filter_map(|key| {
                    let c = candidates.iter().find(|c| c.thread_id == key.0 && c.eligible && !c.protected)?;
                    (!blocked.contains(&c.worktree_path) && handled.insert(&c.worktree_path)).then(|| c.clone())
                }).collect()
            } else {
                worktrees::select_worktrees_to_archive(&candidates, prefs, now, &base)
            };
            let results = targets.iter().filter_map(|c| {
                let shared = candidates.iter().filter(|item| item.worktree_path == c.worktree_path && item.thread_id != c.thread_id)
                    .map(|item| item.thread_id.clone()).collect();
                worktrees::archive_worktree_for_threads_if(&home, &c.thread_id, &c.worktree_path, &c.location, now, shared, || {
                    // スナップショットの作成中に会話を開いたり作業を再開した場合も保護する。
                    let mut latest;
                    let current = if let Some(checks) = &checks {
                        let (reply, result) = mpsc::channel();
                        let archived = (!cleanup && !manual).then(|| ThreadKey(c.thread_id.clone()));
                        if checks.send(WorktreeCheck::Archive { manual: manual_key.clone(), archived, reply }).is_err() { return false; }
                        let Ok(Some(value)) = result.recv() else { return false };
                        latest = value;
                        resolve_paths(&mut latest);
                        &latest.primary
                    } else {
                        &candidates
                    };
                    let mut owner_present = false;
                    for item in current.iter().filter(|item| item.worktree_path == c.worktree_path) {
                        if item.protected || !item.eligible { return false; }
                        if item.thread_id == c.thread_id {
                            owner_present = true;
                        }
                    }
                    owner_present
                }).transpose()
            }).collect::<Vec<_>>();
            Ok((results, worktrees::list_archived_worktrees(&home)))
        }, move |root, result| {
            let (results, records) = result?;
            root.reload_archived_worktrees(records);
            let count = results.iter().filter(|result| result.is_ok()).count();
            if cleanup || count != 0 {
                root.fill.note(format!("worktree を {count} 件保管して片づけました"));
            }
            let mut errors = results.into_iter().filter_map(Result::err);
            if let Some(error) = errors.next() {
                return Err(format!("worktree を {} 件保管できませんでした\n{error}", errors.count() + 1));
            }
            if manual && count == 0 { return Err("保管できる worktree はありません".into()); }
            Ok(())
        })
    }

    pub(in crate::root) fn archive_selected_worktree(&mut self) -> Result<(), String> {
        let key = self.displayed_key().ok_or("会話が選ばれていません")?;
        self.queue_worktree_archive(Some(vec![key]), true)
    }

    pub(in crate::root) fn show_archived_worktree_diff(&mut self) -> Result<(), String> {
        let key = self.displayed_key().ok_or("保管した worktree はありません")?;
        let thread_id = self.archived_worktree_for_key(&key).ok_or("保管した worktree はありません")?.thread_id.clone();
        let home = self.worktree_home();
        self.manual_command("worktree.showArchivedDiff",
            move || {
                let record = worktrees::load_archived_worktree(&home, &thread_id).ok_or("保管した worktree はありません")?;
                worktrees::write_archived_worktree_diff(&home, &record)
            },
            move |root, path| {
                root.load_file_view(&path)?;
                root.archived_worktree_previews.insert(key, path);
                root.show_panel_tab(right_panel::PanelTab::Diff);
                Ok(())
            })
    }

    pub(in crate::root) fn restore_selected_worktree(&mut self) -> Result<(), String> {
        let key = self.displayed_key().ok_or("保管した worktree はありません")?;
        let record = self.archived_worktree_for_key(&key).ok_or("保管した worktree はありません")?.clone();
        let home = self.worktree_home();
        let base = home.join(".hisyocode");
        let checks = self.desktop_services.then(|| self.worktree_checks.0.clone());
        let in_use = checks.is_none().then(|| self.worktrees_in_use_for_restore(&key));
        let supervisor = self.live.supervisor_handle();
        self.serial_command("worktree.restore", move || {
            let (paths, protected_threads) = if let Some(checks) = checks {
                let (reply, result) = mpsc::channel();
                let error = "worktree を使用中の会話を確認できませんでした";
                checks.send(WorktreeCheck::Restore { key, reply }).map_err(|_| error)?;
                result.recv().map_err(|_| error)?
            } else {
                in_use.unwrap()
            };
            if paths.iter().any(|(cwd, location)| worktrees::managed_worktree_root(&base, cwd, location).as_ref() == Some(&record.worktree_path))
                || supervisor.as_ref().is_some_and(|supervisor| {
                    Self::managed_worktrees_in_use(&base, supervisor, &protected_threads).contains(&record.worktree_path)
                })
            {
                return Err("worktree を使用中の会話があります".into());
            }
            let restored = worktrees::restore_archived_worktree(&home, &record.thread_id)
                .map_err(|error| format!("worktree を復元できませんでした\n{error}"))?;
            let diff_path = worktrees::archived_worktree_diff_path(&home, &record.thread_id);
            Ok((restored, diff_path, worktrees::list_archived_worktrees(&home)))
        }, |root, result| {
            let (restored, diff_path, records) = result?;
            root.reload_archived_worktrees(records);
            root.close_archived_worktree_preview(&diff_path);
            root.fill.note(if restored.detached_at_archived_head {
                "元のブランチが進んでいたため、保管時のコミットで worktree を復元しました"
            } else {
                "worktree を復元しました"
            });
            Ok(())
        })
    }

    pub(in crate::root) fn add_worktree_include(&mut self) -> Result<(), String> {
        let repo = project_actions::config_root(&self.action_project()?)?;
        let pattern = self.palette_query();
        let saved_repo = repo.clone(); let saved_pattern = pattern.clone();
        self.save_state_file("worktree.include.add", move || hisyocode_core::git::worktrees::add_worktree_include(&saved_repo, &saved_pattern).map(|_| ()))?;
        self.settings.data_generation += 1;
        self.palette.close();
        Ok(())
    }

    pub(in crate::root) fn remove_worktree_include(&mut self) -> Result<(), String> {
        let repo = project_actions::config_root(&self.action_project()?)?;
        let pattern = self.palette_query();
        let saved_repo = repo.clone(); let saved_pattern = pattern.clone();
        self.save_state_file("worktree.include.remove", move || hisyocode_core::git::worktrees::remove_worktree_include(&saved_repo, &saved_pattern).map(|_| ()))?;
        self.settings.data_generation += 1;
        self.palette.close();
        Ok(())
    }

    pub(crate) fn open_worktree_setup_failure(&mut self, failure: &hisyocode_core::git::worktrees::WorktreeSetupFailure) -> Result<(), String> {
        if let Some(path) = failure.log_path.as_ref().filter(|path| path.exists()) { self.load_file_view(path) }
        else { Err(failure.detail.clone()) }
    }

    pub(in crate::root) fn open_last_worktree_setup_failure(&mut self) -> Result<(), String> {
        let Some(failure) = self.last_worktree_setup_failure.clone() else { return Err("worktree 準備の失敗はありません".into()); };
        let result = self.open_worktree_setup_failure(&failure); self.palette.close(); result
    }

    pub(in crate::root) fn open_worktree_include(&mut self) -> Result<(), String> {
        let repo = project_actions::config_root(&self.action_project()?)?;
        let path = hisyocode_core::git::worktrees::worktree_include_path(&repo);
        self.load_file_view(&path)?;
        self.palette.close();
        Ok(())
    }
}
