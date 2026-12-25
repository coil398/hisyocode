use super::*;

impl RootView {
    pub(in crate::root) fn start_typed_delegation(
        &mut self,
        provider: ProviderId,
        task: String,
        model: Option<String>,
        worktree: Option<WorktreeChoice>,
    ) -> Result<(), String> {
        let parent = self.delegation_parent()?;
        let cwd = parent.cwd().ok_or("フォルダがありません")?.to_owned();
        let destination = Destination {
            remote: parent.remote.clone(),
            location: parent.location.clone(),
        };
        self.launch_delegation(
            parent,
            Target {
                destination,
                provider,
                model,
            },
            cwd,
            task,
            worktree,
            None,
            None,
            false,
        )
    }

    pub(in crate::root) fn work_split_destination(&self, parent: &ThreadKey) -> Result<(Destination, String), String> {
        let parent = self.delegation_parent_for(parent)?;
        Ok((Destination { remote: parent.remote, location: parent.location }, parent.session.agent.runtime_name().to_owned()))
    }

    pub(in crate::root) fn launch_work_split_step(
        &mut self,
        parent: &ThreadKey,
        ticket: super::super::work_split_ui::Ticket,
        assignment: hisyocode_core::project::work_split::Assignment,
        prompt: String,
    ) -> Result<(), String> {
        let parent = self.delegation_parent_for(parent)?;
        let same_pc = assignment.remote == parent.remote;
        let destination = Destination {
            remote: assignment.remote,
            location: if same_pc { parent.location.clone() } else { Location::Native },
        };
        let cwd = match assignment.folder {
            Some(folder) => PathBuf::from(folder),
            None if same_pc => parent.cwd().ok_or("フォルダがありません")?.to_owned(),
            None => {
                let folders = self.folder_candidates(&destination).into_iter().collect::<Vec<_>>();
                parent.cwd().and_then(|source| {
                    folders.iter().find(|folder| Path::new(folder) == source).cloned()
                        .or_else(|| same_folder(&folders, source))
                }).map(PathBuf::from).ok_or("担当のフォルダを入力してください")?
            }
        };
        let target = Target { destination, provider: assignment.provider, model: assignment.model };
        self.launch_delegation_inner(parent, target, cwd, prompt, None, None, None, false, Some(ticket))
    }

    pub(super) fn launch_delegation(
        &mut self,
        parent: Parent,
        target: Target,
        cwd: PathBuf,
        task: String,
        worktree: Option<WorktreeChoice>,
        source_draft: Option<DelegationDraft>,
        dialog: Option<Instant>,
        open_new: bool,
    ) -> Result<(), String> {
        self.launch_delegation_inner(parent, target, cwd, task, worktree, source_draft, dialog, open_new, None)
    }

    fn launch_delegation_inner(
        &mut self,
        parent: Parent,
        target: Target,
        cwd: PathBuf,
        task: String,
        worktree: Option<WorktreeChoice>,
        source_draft: Option<DelegationDraft>,
        dialog: Option<Instant>,
        open_new: bool,
        split: Option<super::super::work_split_ui::Ticket>,
    ) -> Result<(), String> {
        let managed = split.is_some();
        let work_split_attempt = split.as_ref().and_then(|ticket| ticket.attempt().cloned());
        let home = self.worktree_home();
        let child_remote = target.destination.remote.clone();
        let stopped_child_remote = child_remote.clone();
        let remote = self.delegation_remote(&target.destination)?;
        let client: Arc<dyn AgentClient> = remote.as_ref().map_or_else(
            || self.live.client(),
            |remote| Arc::new(remote.clone()) as Arc<dyn AgentClient>,
        );
        let location = &target.destination.location;
        let panel = child_remote.as_ref().and_then(|id| self.remotes.iter().find(|panel| panel.remote.id == *id));
        let target_label = panel.map_or_else(|| crate::live::location_label(location), |panel| panel.location_label(location));
        let launch_route = panel.and_then(RemotePanel::connected_route).cloned();
        let same_pc_route = launch_route.clone().filter(|_| parent.remote == child_remote);
        let same_pc_remote = child_remote.clone();
        let key = parent.key.clone();
        let cancellation = Arc::new(AtomicBool::new(false));
        self.delegation_cancellations.entry(key.clone()).or_default().push(cancellation.clone());
        let stop_revision = *self.delegation_stop_revisions.get(&key).unwrap_or(&0);
        let revision = self.selection_revision;
        let inactive: BTreeSet<_> = self.remote_delegations.iter().filter_map(|link| {
            let status = match &link.child_remote {
                Some(id) => self.remotes.iter().find(|panel| panel.connected() && panel.remote.id == *id)
                    .and_then(|panel| panel.panel.thread_info(&link.child_thread.0)).map(|info| info.status),
                None => self.live.supervisor_handle().and_then(|supervisor| supervisor.status(&link.child_thread)),
            };
            status.is_some_and(SessionStatus::is_exited).then(|| link.child_key.clone())
        }).collect();
        let prune_candidates = inactive.clone();
        self.background_transfer(
            "thread.delegate",
            move || {
                if cancellation.load(Ordering::Acquire) {
                    return Err(DelegateError::Message("親スレッドが停止しました".into()));
                }
                let (parent_thread, resumed) = if managed {
                    (parent.thread.clone(), false)
                } else {
                    parent.ensure_live(&home)?
                };
                if cancellation.load(Ordering::Acquire) {
                    if resumed {
                        let _ = parent.client.stop(&parent_thread);
                    }
                    return Err(DelegateError::Message("親スレッドが停止しました".into()));
                }
                dlog::kv(
                    "delegate.start",
                    &[
                        ("parent", &parent_thread.0),
                        ("target", &target_label),
                        ("provider", &target.provider.0),
                        (
                            "worktree",
                            if worktree.is_some() { "true" } else { "false" },
                        ),
                    ],
                );
                let request = DelegateRequest {
                    parent: parent_thread.clone(),
                    provider: target.provider.clone(),
                    task,
                    model: target.model.clone(),
                    location: target.destination.location,
                    cwd,
                    worktree,
                };
                if parent.remote == child_remote && !managed {
                    if cancellation.load(Ordering::Acquire) {
                        return Err(DelegateError::Message("親スレッドが停止しました".into()));
                    }
                    let launched = match client.supervisor_handle() {
                        Some(supervisor) => {
                            delegate::delegate_detailed_in(&home, &supervisor, request)
                        }
                        None => match &remote {
                            Some(remote) => remote.delegate_child(request).map_err(RemoteStartError::into_delegation_error),
                            None => client.delegate(request).map_err(DelegateError::Message),
                        },
                    };
                    return launched.map(|child| (child, None));
                }
                if cancellation.load(Ordering::Acquire) {
                    return Err(DelegateError::Message("親スレッドが停止しました".into()));
                }
                let child = start_cross_pc(
                    &home,
                    client.as_ref(),
                    remote.as_ref(),
                    parent.permission,
                    request,
                )?;
                let link = RemoteDelegation {
                    parent_key: parent.key,
                    parent_remote: parent.remote,
                    parent_thread,
                    child_key: child_key(child_remote.as_deref(), &target.provider, &child.child),
                    child_remote,
                    child_thread: child.child.clone(),
                    target_label,
                    launch_route,
                    provider: target.provider,
                    model: target.model,
                    cwd: child.cwd.clone(),
                    branch: child.branch.clone(),
                    created_at: std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .unwrap_or_default()
                        .as_millis() as u64,
                    delivered: managed,
                    work_split_attempt,
                };
                let saved = delegate::save_remote_delegation(&home, link.clone(), &inactive);
                Ok((child, Some((link, saved))))
            },
            move |root, result| {
                let dialog_matches = root
                    .delegate_dialog
                    .as_ref()
                    .is_some_and(|state| Some(state.opened) == dialog);
                let (child, saved) = match result {
                    Ok(launched) => launched,
                    Err(error) => {
                        let uncertain = matches!(error, DelegateError::Uncertain(_));
                        let message = error.to_string();
                        if let Some(ticket) = split {
                            if uncertain {
                                dlog::kv("work_split.launch", &[("outcome", "uncertain")]);
                                root.work_split_launch_uncertain(&ticket);
                                return Ok(());
                            }
                            return root.finish_work_split_launch(ticket, Err(message));
                        }
                        if let DelegateError::WorktreeSetup(failure) = error {
                            root.last_worktree_setup_failure = Some(failure);
                        }
                        if dialog_matches {
                            if uncertain {
                                root.delegate_dialog.as_mut().unwrap().source_draft = None;
                                root.close_delegate_dialog();
                            } else if let Some(dialog) = &mut root.delegate_dialog {
                                dialog.sending = false;
                                dialog.error = Some(message);
                                return Ok(());
                            }
                        }
                        if !uncertain {
                            if let Some(draft) = source_draft {
                                draft.restore_on_failure(root, &key);
                            }
                        }
                        if uncertain || root.desktop_services {
                            return root.thread_failed(Some(key), message);
                        }
                        return Err(message);
                    }
                };
                if let (Some(remote_id), Some(route)) = (same_pc_remote, same_pc_route) {
                    let child_key = ThreadKey(format!("@{remote_id}:{}", child.child.0));
                    root.record_remote_launch_route(child_key, Some(route));
                }
                let stopped = root.delegation_stop_revisions.get(&key).copied().unwrap_or(0) != stop_revision;
                if stopped && !managed {
                    root.stop_launched_child(stopped_child_remote.clone(), child.child.clone(), key.clone());
                }
                let mut store_error = None;
                let split_child = saved.as_ref().map(|(link, _)| link.child_key.clone());
                if let Some((link, saved)) = saved {
                    let mut link = link;
                    if stopped { link.delivered = true; }
                    let stopped_child = (link.child_remote.clone(), link.child_thread.clone(), link.child_key.clone());
                    match saved {
                        Ok(links) => {
                            // A different launch or watcher may have finished after this write.
                            root.remote_delegations.retain(|existing| {
                                !prune_candidates.contains(&existing.child_key) || !existing.delivered
                                    || links.iter().any(|saved| saved.child_key == existing.child_key)
                            });
                            if !root.remote_delegations.iter().any(|existing| existing.child_key == link.child_key) {
                                root.remote_delegations.push(link);
                            }
                        }
                        Err(error) => {
                            dlog::kv(
                                "delegate.link",
                                &[("child", &link.child_thread.0), ("outcome", "save_failed")],
                            );
                            root.remote_delegations.push(link);
                            store_error = Some(format!(
                                "子スレッドのつながりを保存できませんでした（{error}）"
                            ));
                        }
                    }
                    if stopped {
                        let home = root.worktree_home();
                        let (_, _, delivered_child) = stopped_child;
                        if root.desktop_services {
                            std::thread::spawn(move || { let _ = delegate::mark_remote_delegation_delivered(&home, &delivered_child); });
                        } else { let _ = delegate::mark_remote_delegation_delivered(&home, &delivered_child); }
                    }
                }
                if !stopped { root.drive_delegation_watches(); }
                if dialog_matches {
                    root.delegate_dialog.as_mut().unwrap().source_draft = None;
                    root.close_delegate_dialog();
                }
                if !root.desktop_services {
                    root.live.refresh();
                }
                if let (Some(ticket), Some(child_key)) = (split, split_child) {
                    root.finish_work_split_launch(ticket, Ok(child_key))?;
                } else {
                    show_delegate_success(root, stopped, revision, &key, &child, &source_draft);
                }
                if open_new && root.displayed_key().as_ref() == Some(&key)
                    && root.composer.draft.is_empty() && root.composer.attachments.is_empty()
                    && root.selection_revision == revision
                {
                    root.open_new_thread()?;
                }
                if let Some(error) = store_error {
                    return root.thread_failed(Some(key), error);
                }
                Ok(())
            },
        )
    }

    pub(in crate::root) fn drive_delegation_watches(&mut self) -> bool {
        self.remember_live_delegation_ids();
        let mut finished = Vec::new();
        self.delegation_watches.retain(|key, watch| {
            if let Some(result) = watch.job.poll() {
                finished.push((key.clone(), watch.cancellation.cancelled(), result));
                false
            } else {
                true
            }
        });
        let changed = !finished.is_empty();
        for (key, cancelled, result) in finished {
            if cancelled { continue; }
            let Some(link) = self.remote_delegations.iter_mut().find(|link| link.child_key == key) else {
                continue;
            };
            let parent_key = link.parent_key.clone();
            let parent_thread = link.parent_thread.clone();
            let local_parent = link.parent_remote.is_none();
            let error = match result {
                Ok(error) => {
                    link.delivered = true;
                    error
                }
                Err(error) => Some(error),
            };
            if let Some(error) = error {
                let parent_key = if local_parent {
                    self.local_delegation_key(&parent_key, &parent_thread)
                } else {
                    parent_key
                };
                let _ = self.thread_failed(Some(parent_key), error);
            }
        }
        let home = self.worktree_home();
        for link in &self.remote_delegations {
            if link.delivered || self.delegation_watches.contains_key(&link.child_key) {
                continue;
            }
            let connected = |id: &str| self.remotes.iter().find(|panel| panel.connected() && !panel.is_updating() && panel.remote.id == id)
                .map(|panel| panel.agent());
            let remote_parent = match &link.parent_remote {
                Some(id) => match connected(id) { Some(remote) => Some(remote), None => continue },
                None => None,
            };
            let parent: Arc<dyn AgentClient> = match &remote_parent {
                Some(remote) => Arc::new(remote.clone()),
                None => self.live.client(),
            };
            let remote_child = match &link.child_remote {
                Some(id) => match connected(id) { Some(remote) => Some(remote), None => continue },
                None => None,
            };
            let child: Arc<dyn AgentClient> = match &remote_child {
                Some(remote) => Arc::new(remote.clone()),
                None => self.live.client(),
            };
            let delivery_key = link.parent_remote.as_ref().map_or_else(
                || ThreadKey(link.parent_thread.0.clone()),
                |id| ThreadKey(format!("@{id}:{}", link.parent_thread.0)),
            );
            let delivery = self.delegation_watches.values().find(|watch| watch.parent_key == delivery_key)
                .map(|watch| Arc::clone(&watch.delivery)).unwrap_or_default();
            let lock = Arc::clone(&delivery);
            let watched = link.clone();
            let home = home.clone();
            let cancellation = Arc::new(WatchCancellation::default());
            let worker_cancellation = Arc::clone(&cancellation);
            match refresh::ThreadJob::spawn("delegate.reply", move || {
                watch_reply(parent, remote_parent, child, remote_child, &watched, &home, &lock, &worker_cancellation)
            }) {
                Ok(job) => {
                    self.delegation_watches.insert(link.child_key.clone(), DelegationWatch {
                        parent_key: delivery_key, delivery, cancellation, job,
                    });
                }
                Err(error) => dlog::err("delegate.reply.spawn", &error),
            }
        }
        changed
    }

    pub(in crate::root) fn cancel_watches_for_remote(&self, id: &str) {
        for link in &self.remote_delegations {
            if link.parent_remote.as_deref() == Some(id) || link.child_remote.as_deref() == Some(id) {
                if let Some(watch) = self.delegation_watches.get(&link.child_key) {
                    watch.cancellation.cancel();
                }
            }
        }
    }

    pub(in crate::root) fn suppress_delegation_replies(
        &mut self,
        targets: &BTreeSet<(Option<String>, String)>,
    ) -> Result<(), String> {
        if targets.is_empty() {
            return Ok(());
        }
        let keys: BTreeSet<_> = self.remote_delegations.iter()
            .filter(|link| !link.delivered && (
                targets.contains(&(link.child_remote.clone(), link.child_thread.0.clone()))
                    || targets.contains(&(link.parent_remote.clone(), link.parent_thread.0.clone()))
            ))
            .map(|link| link.child_key.clone()).collect();
        for key in &keys {
            if let Some(watch) = self.delegation_watches.get(key) {
                watch.cancellation.cancel();
            }
        }
        for key in &keys {
            if let Some(link) = self.remote_delegations.iter_mut().find(|link| link.child_key == *key) {
                link.delivered = true;
            }
        }
        let home = self.worktree_home();
        if !self.desktop_services {
            let disk_links = delegate::remote_delegations(&home).unwrap_or_default();
            let keys: BTreeSet<_> = disk_links.iter().filter(|link| !link.delivered && (
                targets.contains(&(link.child_remote.clone(), link.child_thread.0.clone()))
                    || targets.contains(&(link.parent_remote.clone(), link.parent_thread.0.clone()))
            )).map(|link| link.child_key.clone()).collect();
            for key in keys { let _ = delegate::mark_remote_delegation_delivered(&home, &key); }
        } else {
            let targets = targets.clone();
            std::thread::spawn(move || {
                let disk_links = delegate::remote_delegations(&home).unwrap_or_default();
                let keys: BTreeSet<_> = disk_links.iter().filter(|link| !link.delivered && (
                    targets.contains(&(link.child_remote.clone(), link.child_thread.0.clone()))
                        || targets.contains(&(link.parent_remote.clone(), link.parent_thread.0.clone()))
                )).map(|link| link.child_key.clone()).collect();
                for key in keys { let _ = delegate::mark_remote_delegation_delivered(&home, &key); }
            });
        }
        Ok(())
    }
}
