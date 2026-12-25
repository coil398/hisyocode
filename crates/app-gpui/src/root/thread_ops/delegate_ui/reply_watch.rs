use super::*;

pub(super) fn same_folder(candidates: &[String], source: &Path) -> Option<String> {
    let name = source
        .to_str()?
        .trim_end_matches(['/', '\\'])
        .rsplit(['/', '\\'])
        .next()?;
    let mut matches = candidates.iter().filter(|path| {
        path.trim_end_matches(['/', '\\'])
            .rsplit(['/', '\\'])
            .next()
            == Some(name)
    });
    let matched = matches.next()?;
    matches.next().is_none().then(|| matched.clone())
}

pub(in crate::root) fn child_key(remote: Option<&str>, provider: &ProviderId, thread: &ThreadId) -> ThreadKey {
    if let Some(remote) = remote {
        return ThreadKey(format!("@{remote}:{}", thread.0));
    }
    let prefix = match provider.as_str() {
        "claude" | "codex" | "cursor" | "grok" | "opencode" | "devin" | "deepseek" | "sakana" => provider.0.clone(),
        other => format!("other:{}", other.to_lowercase()),
    };
    ThreadKey(format!("{prefix}/{}", thread.0))
}

pub(super) fn show_delegate_success(
    root: &mut RootView,
    stopped: bool,
    revision: u64,
    key: &ThreadKey,
    child: &Delegated,
    source_draft: &Option<DelegationDraft>,
) {
    if !stopped && root.selection_revision == revision
        && root.displayed_key().as_ref() == Some(key)
    {
        root.thread_errors.remove(key);
        if matches!(source_draft, Some(DelegationDraft::Prefilled(draft)) if *draft == root.composer.draft) {
            root.composer.set_draft(String::new());
            root.reset_composer_input();
            root.persist_thread_drafts();
        }
        root.fill.note(format!("子スレッドを始めました: {}（{}）", child.child.0,
            child.branch.clone().unwrap_or_else(|| child.cwd.display().to_string())));
    }
}

pub(super) fn start_cross_pc(
    home: &Path,
    client: &dyn AgentClient,
    remote: Option<&RemoteAgent>,
    permission: PermissionMode,
    req: DelegateRequest,
) -> Result<Delegated, DelegateError> {
    let project = RemoteDirectory {
        cwd: req.cwd,
        location: req.location,
    };
    let supervisor = client.supervisor_handle();
    let local_project = || ProjectDirectory::new(&project.cwd, project.location.clone());
    let tree = match req.worktree {
        Some(choice) => Some(match remote {
            Some(remote) => remote
                .create_worktree(&project, &req.task, choice.branch.as_deref(), None)
                .map_err(|error| match error {
                    RemoteStartError::Rejected(error) => DelegateError::Message(error),
                    RemoteStartError::Uncertain(error) => DelegateError::Uncertain(
                        format!("worktree を作成できたか確認できませんでした（{error}）")
                    ),
                })?,
            None => {
                transfer::create_worktree(home, &local_project()?, &req.task, choice.branch, None)?
            }
        }),
        None => None,
    };
    let cwd = tree
        .as_ref()
        .map_or_else(|| project.cwd.clone(), |tree| tree.cwd.clone());
    let declared = hisyocode_core::providers::mode_filter::declared_for(req.provider.as_str());
    let permission_mode = hisyocode_core::providers::mode_filter::allowed(declared.as_deref())
        .into_iter()
        .find(|mode| *mode == permission)
        .unwrap_or(PermissionMode::Supervised);
    let params = StartParams {
        project: None,
        side_session: false,
        account_profile: if remote.is_none() && req.provider.as_str() == "claude" {
            hisyocode_core::providers::account_profiles::last_claude(home, &project.location)
        } else {
            None
        },
        cwd: cwd.clone(),
        additional_folders: Vec::new(),
        model: req.model,
        permission_mode,
        initial_prompt: Some(req.task),
        resume_native_id: None,
        fork_from_native_id: None,
        service_tier: None,
        effort: None,
        location: project.location.clone(),
    };
    let started = match remote {
        Some(remote) => remote.start_remote_child(&req.provider, params),
        None => supervisor
            .as_ref()
            .ok_or_else(|| RemoteStartError::Rejected("子スレッドを起動できませんでした".into()))
            .and_then(|supervisor| {
                supervisor
                    .start_remote_child(&req.provider, params)
                    .map_err(|error| RemoteStartError::Rejected(error.to_string()))
            }),
    };
    match started {
        Ok(child) => Ok(Delegated {
            child,
            cwd,
            branch: tree.map(|tree| tree.branch),
        }),
        Err(error @ RemoteStartError::Uncertain(_)) => Err(error.into_delegation_error()),
        Err(RemoteStartError::Rejected(mut error)) => {
            if let Some(tree) = tree.filter(|tree| tree.created) {
                let branch = tree.branch_created.then_some(tree.branch.as_str());
                let cleanup = match remote {
                    Some(remote) => remote.cleanup_worktree(&project, &tree.worktree_root, branch),
                    None => local_project().and_then(|project| {
                        transfer::cleanup_worktree(
                            home,
                            supervisor.as_ref(),
                            &project,
                            &tree.worktree_root,
                            branch,
                        )
                    }),
                };
                if let Err(cleanup) = cleanup {
                    error.push_str(&format!("（worktree の後始末にも失敗しました: {cleanup}）"));
                }
            }
            Err(DelegateError::Message(error))
        }
    }
}

const CHILD_REPLY_MISSING: &str = "子スレッドの最初の結果を取得できませんでした";

#[derive(Default)]
pub(super) struct ReplyWatch {
    pub(super) reply: delegate::FirstReply,
    pub(super) saved_only: bool,
}

impl ReplyWatch {
    pub(super) fn read(
        &mut self,
        child: &dyn AgentClient,
        remote: Option<&RemoteAgent>,
        link: &RemoteDelegation,
        home: &Path,
        label: &str,
        detail: &str,
    ) -> Option<String> {
        if let Ok(window) = child.events_since(&link.child_thread, self.reply.cursor) {
            let last = window.events.last().map(|event| event.seq);
            if !self.saved_only && !window.truncated {
                if let Ok(result) = self.reply.read(window.events) {
                    return result.map(|result| result.message(label, detail));
                }
            }
            self.saved_only = true;
            if let Some(seq) = last {
                self.reply.cursor = seq;
            }
        }
        // Read status before the log so a completion racing with this poll
        // cannot turn an earlier, incomplete log read into a missing reply.
        let running = child.list().ok().and_then(|threads| threads.iter()
            .find(|info| info.thread_id == link.child_thread)
            .map(|info| !info.status.is_exited()));
        let saved = match remote {
            Some(remote) => remote.first_reply(&link.child_thread),
            None => Ok(delegate::saved_first_reply(home, &link.child_thread, child.supervisor_handle().as_ref())),
        };
        match saved {
            Ok(Some(reply)) => Some(reply.message(label, detail)),
            Ok(None) if running == Some(false) => Some(CHILD_REPLY_MISSING.into()),
            _ => None,
        }
    }
}

#[derive(Default)]
pub(super) struct WatchCancellation {
    pub(super) cancelled: Arc<AtomicBool>,
    pub(super) worker: std::sync::OnceLock<std::thread::Thread>,
}

impl WatchCancellation {
    pub(super) fn cancel(&self) {
        self.cancelled.store(true, Ordering::Release);
        if let Some(worker) = self.worker.get() {
            worker.unpark();
        }
    }

    pub(super) fn cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Acquire)
    }
}

pub(in crate::root) struct DelegationWatch {
    pub(super) parent_key: ThreadKey,
    pub(super) delivery: Arc<Mutex<()>>,
    pub(super) cancellation: Arc<WatchCancellation>,
    pub(super) job: refresh::ThreadJob<Option<String>>,
}

pub(super) fn watch_reply(
    parent: Arc<dyn AgentClient>,
    remote_parent: Option<RemoteAgent>,
    child: Arc<dyn AgentClient>,
    remote_child: Option<RemoteAgent>,
    link: &RemoteDelegation,
    home: &Path,
    delivery: &Mutex<()>,
    cancellation: &WatchCancellation,
) -> Result<Option<String>, String> {
    let _ = cancellation.worker.set(std::thread::current());
    let started = Instant::now();
    let label = format!(
        "{} / {}",
        link.target_label,
        crate::live::provider_label(&link.provider.0)
    );
    let detail = link.model.as_deref().or(link.branch.as_deref());
    let cwd = link.cwd.to_string_lossy();
    let detail = detail.unwrap_or(&cwd);
    let parent_deleted = || hisyocode_core::threads::MetaStore::load(home).is_ok_and(|store| {
        let deleted = |key| hisyocode_core::threads::is_deleted(store.threads.get(key));
        deleted(&link.parent_key) || (link.parent_remote.is_none()
            && hisyocode_core::event_replay::native_session_id(home, &link.parent_thread.0)
                .and_then(|native| link.parent_key.0.split_once('/').map(|(prefix, _)| ThreadKey(format!("{prefix}/{native}"))))
                .as_ref().is_some_and(deleted))
    });
    let mut reply = ReplyWatch::default();
    let result = loop {
        if cancellation.cancelled() {
            return Ok(None);
        }
        if parent_deleted() {
            break None;
        }
        if let Some(result) = reply.read(child.as_ref(), remote_child.as_ref(), link, home, &label, detail) {
            break Some(result);
        }
        if !cancellation.cancelled() {
            std::thread::park_timeout(Duration::from_secs(1));
        }
    };
    let lease = delegate::remote_delegation_lease(home, &link.child_key)?;
    let mut thread = link.parent_thread.clone();
    let mut resumed = false;
    let (outcome, error) = loop {
        if cancellation.cancelled() {
            return Ok(None);
        }
        let mut attempt = || -> Result<Option<(&'static str, Option<String>)>, String> {
            let Ok(_delivery) = delivery.try_lock() else { return Ok(None) };
            match lease.try_lock() {
                Ok(()) => {}
                Err(std::fs::TryLockError::WouldBlock) => return Ok(None),
                Err(error) => return Err(error.to_string()),
            }
            let attempt = (|| {
                if cancellation.cancelled() {
                    return Ok(Some(("cancelled", None)));
                }
                if !delegate::remote_delegations(home)?.iter().any(|saved| {
                    saved.child_key == link.child_key && !saved.delivered
                }) {
                    return Ok(Some(("already_delivered", None)));
                }
                let result = match &result {
                    Some(message) if !parent_deleted() => deliver_reply(
                        parent.as_ref(), remote_parent.as_ref(), link, home,
                        &mut thread, &mut resumed, message, cancellation,
                    ),
                    _ => Some(("parent_deleted", None)),
                };
                if result.is_some() {
                    if let Err(error) = delegate::mark_remote_delegation_delivered(home, &link.child_key) {
                        dlog::err("delegate.reply.save", &error);
                        return Ok(Some(("save_failed", Some(format!("返却状態を保存できませんでした（{error}）")))));
                    }
                }
                Ok(result)
            })();
            let unlocked = lease.unlock().map_err(|error| error.to_string());
            unlocked.and(attempt)
        };
        if let Some(result) = attempt()? {
            break result;
        }
        if !cancellation.cancelled() {
            std::thread::park_timeout(Duration::from_secs(1));
        }
    };
    dlog::kv(
        "delegate.reply",
        &[
            ("parent", &link.parent_thread.0),
            ("child", &link.child_thread.0),
            ("outcome", outcome),
            ("elapsed_ms", &started.elapsed().as_millis().to_string()),
        ],
    );
    Ok(error.map(|error| format!("子スレッドの結果を親に返せませんでした（{error}）")))
}

fn deliver_reply(
    parent: &dyn AgentClient,
    remote: Option<&RemoteAgent>,
    link: &RemoteDelegation,
    home: &Path,
    thread: &mut ThreadId,
    resumed: &mut bool,
    message: &str,
    cancellation: &WatchCancellation,
) -> Option<(&'static str, Option<String>)> {
    let threads = parent.list().ok()?;
    if cancellation.cancelled() {
        return None;
    }
    match threads.iter().find(|info| &info.thread_id == thread).map(|info| info.status) {
        Some(SessionStatus::Idle) => {
            let sent = match remote {
                Some(remote) => remote.send_delegate_reply(thread, message),
                None => parent.send(thread, message).map_err(RemoteStartError::Rejected),
            };
            match sent {
                Ok(()) => Some(("sent", None)),
                Err(RemoteStartError::Rejected(error)) => {
                    let lower = error.to_ascii_lowercase();
                    let busy = ["a prompt is already active", "busy", "処理中", "実行中", "停止中"]
                        .iter().any(|text| lower.contains(text));
                    if busy || (remote.is_some() && parent.list().is_err()) {
                        None
                    } else {
                        Some(("send_rejected", Some(error)))
                    }
                }
                Err(RemoteStartError::Uncertain(error)) => Some(("send_uncertain", Some(error))),
            }
        }
        Some(SessionStatus::Exited { .. }) | None if !*resumed => {
            let next = match remote {
                Some(remote) => remote.resume_thread(thread),
                None => resume_local_delegation_parent(parent, home, link),
            };
            match next {
                Ok(next) => {
                    *thread = next;
                    *resumed = true;
                    None
                }
                Err(error) if parent.list().is_err() => {
                    dlog::err("delegate.reply.resume", &error);
                    None
                }
                Err(error) => Some(("resume_failed", Some(error))),
            }
        }
        Some(SessionStatus::Exited { .. }) | None => {
            Some(("parent_exited", Some("親スレッドを再開できませんでした".into())))
        }
        _ => None,
    }
}

fn resume_local_delegation_parent(
    client: &dyn AgentClient,
    home: &Path,
    link: &RemoteDelegation,
) -> Result<ThreadId, String> {
    let supervisor = client.supervisor_handle().ok_or("親スレッドを再開できませんでした")?;
    let session = hisyocode_core::event_replay::replay(home, &link.parent_thread.0)?;
    let permission = supervisor.start_meta_current(&link.parent_thread).map_err(|error| error.to_string())?.map(|(_, params, _)| params.permission_mode)
        .or_else(|| {
            let store = hisyocode_core::threads::MetaStore::load(home).ok()?;
            store.threads.get(&link.parent_key)
                .or_else(|| store.threads.get(&ThreadKey::of(&session)))?.permission_mode.clone()
        }).unwrap_or(PermissionMode::Supervised);
    supervisor.resume_saved(home, link.parent_thread.clone(), &session, permission, &Default::default()).map_err(|error| error.to_string())
}

impl RootView {
    pub(super) fn delegation_parent(&self) -> Result<Parent, String> {
        let key = self
            .displayed_key()
            .filter(|_| !self.displaying_hermes())
            .ok_or("任せる元のスレッドを選んでください")?;
        self.delegation_parent_for(&key)
    }

    pub(super) fn delegation_parent_for(&self, key: &ThreadKey) -> Result<Parent, String> {
        let key = key.clone();
        if let Some((remote_id, thread_id)) = key.0.strip_prefix('@').and_then(|key| key.rsplit_once(':')) {
            let remote = self.remotes.iter().find(|remote| remote.remote.id == remote_id)
                .ok_or("親スレッドの PC に接続できませんでした")?;
            let thread = &ThreadId(thread_id.to_owned());
            if !remote.connected() {
                return Err("親スレッドの PC に接続できませんでした".into());
            }
            let session = remote
                .session_ref(thread)
                .ok_or("親スレッドの履歴がありません")?;
            let remote_live = remote
                .panel
                .thread_info(&thread.0)
                .is_some_and(|info| !info.status.is_exited());
            let permission = self
                .sidebar
                .store
                .threads
                .get(&key)
                .and_then(|meta| meta.permission_mode.clone())
                .unwrap_or(PermissionMode::Supervised);
            return Ok(Parent {
                key,
                remote: Some(remote.remote.id.clone()),
                location: remote.panel.session_location(&session),
                thread: thread.clone(),
                session: session_list::session_metadata(&session),
                permission,
                client: Arc::new(remote.agent()),
                remote_agent: Some(remote.agent()),
                remote_live,
            });
        }
        let session = self.list.selected_session().filter(|session| ThreadKey::of(session) == key)
            .or_else(|| self.sidebar_session(&key)).ok_or("任せる元のスレッドを選んでください")?;
        let active = self.active_switch_session(session);
        let id = self.active_switch_thread_id(session);
        let thread = self
            .live
            .thread_info(id)
            .map(|info| info.thread_id.clone())
            .unwrap_or_else(|| ThreadId(id.to_owned()));
        let mut metadata = session_list::session_metadata(active);
        if metadata
            .cwd
            .as_ref()
            .is_none_or(|cwd| cwd.as_os_str().is_empty())
            && self.displayed_key().as_ref() == Some(&key)
            && !self.live.cwd.is_empty()
        {
            metadata.cwd = Some(PathBuf::from(&self.live.cwd));
        }
        Ok(Parent {
            key,
            remote: None,
            location: self.live.session_location(active),
            thread,
            session: metadata,
            permission: self.session_permission(active),
            client: self.live.client(),
            remote_agent: None,
            remote_live: false,
        })
    }
}
