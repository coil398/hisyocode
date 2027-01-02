use super::*;
use hisyocode_core::agent::CodexSpeed;
use hisyocode_core::providers::provider_switch::{
    self, HandoffPreview, PendingSwitch, ProviderSwitchStore, SwitchChain, SwitchSegment,
    TurnAttribution,
};
use hisyocode_core::session::PermissionMode;
use std::path::PathBuf;
use std::sync::Mutex;

pub(in crate::root) type SwitchAcknowledgements =
    Arc<Mutex<BTreeMap<ThreadKey, (PendingSwitch, SwitchSegment, Option<String>)>>>;

pub(in crate::root) fn send_provider_switch(
    client: &dyn AgentClient,
    anchor: ThreadKey,
    pending: PendingSwitch,
    handoff_prompt: &str,
    failed_anchor: Option<(PathBuf, hisyocode_core::event_replay::ThreadMeta, String)>,
    params: StartParams,
    finished: SwitchAcknowledgements,
    text: &str,
    images: &[PathBuf],
    options: TurnOptions,
) -> Result<(ThreadId, Option<String>), String> {
    let started = Instant::now();
    let provider = ProviderId(pending.provider.clone());
    let prompt = provider_switch::wrap_handoff_prompt(handoff_prompt, text);
    let service_tier = params.service_tier;
    let model = params.model.clone();
    let result = client.start(&provider, params).and_then(|thread| {
        let options = TurnOptions {
            send_id: options.send_id,
            plan_mode: options.plan_mode,
            ultracode: options.ultracode,
            service_tier,
            auto_compact: options.auto_compact,
            ..TurnOptions::default()
        };
        let parts = LivePanel::prompt_parts(&prompt, images);
        if let Err(error) = client.send_prompt_with_options(&thread, &parts, &options) {
            if let Err(stop_error) = client.stop(&thread) {
                hisyocode_core::dlog::err(
                    "provider_switch.stop_failed",
                    &format!("thread={} {stop_error}", thread.0),
                );
            }
            return Err(error);
        }
        let prefix = match provider_switch::agent_kind(&pending.provider) {
            AgentKind::Other(name) => format!("other:{}", name.to_lowercase()),
            agent => agent.runtime_name().to_owned(),
        };
        let segment = SwitchSegment {
            key: ThreadKey(format!("{prefix}/{}", thread.0)),
            provider: pending.provider.clone(),
            model,
            started_at: Some(hisyocode_core::sys::now_ms()),
        };
        let anchor_error = failed_anchor.and_then(|(home, meta, error)| {
            client.supervisor_handle().ok_or_else(|| "このスレッドはアプリから操作できません".to_owned())
                .and_then(|supervisor| supervisor.persist_failed_fresh_switch_anchor(&home, &meta, error))
                .err()
        });
        finished
            .lock()
            .unwrap()
            .insert(anchor.clone(), (pending.clone(), segment, anchor_error));
        Ok((thread, None))
    });
    hisyocode_core::dlog::kv(
        "provider_switch.send",
        &[
            ("anchor", &anchor.0),
            ("provider", provider.as_str()),
            ("history_bytes", &handoff_prompt.len().to_string()),
            ("budget_bytes", &pending.budget_bytes.to_string()),
            ("attachments", &images.len().to_string()),
            ("ms", &started.elapsed().as_millis().to_string()),
            ("result", if result.is_ok() { "sent" } else { "failed" }),
        ],
    );
    if let Err(error) = &result {
        hisyocode_core::dlog::err(
            "provider_switch.send",
            &format!("anchor={} provider={} {error}", anchor.0, provider.as_str()),
        );
    }
    result.map_err(|error| format!("切り替え先に送信できませんでした\n{error}"))
}

const DEFAULT_BUDGET: usize = 8 * 1024;

pub(in crate::root) struct ProviderSwitchDialog {
    anchor: ThreadKey,
    from_provider: String,
    from_model: Option<String>,
    provider: ProviderId,
    model: String,
    effort: Option<String>,
    budget: usize,
    preview: HandoffPreview,
    history: Session,
}

#[derive(Default)]
pub(in crate::root) struct ProviderSwitchUi {
    pub(in crate::root) store: ProviderSwitchStore,
    pub(in crate::root) dialog: Option<ProviderSwitchDialog>,
    home: Option<PathBuf>,
    reconnect_selection: Option<(ThreadKey, u64)>,
    cache: Option<ComposedTranscript>,
    compose_job: Option<gpui::Task<()>>,
    pub(in crate::root) finished: SwitchAcknowledgements,
}

struct ComposedTranscript {
    key: ThreadKey,
    revision: (u64, u64),
    chain: SwitchChain,
    session: Arc<Session>,
    attributions: Vec<TurnAttribution>,
}

impl RootView {
    pub(in crate::root) fn can_switch_provider(&self) -> bool {
        !self.new_composer()
            && self.remote_selected.is_none()
            && !self.displaying_hermes()
            && !self.displaying_web_plugin()
            && !self.showing_external_thread()
            && self.selected_key().is_some()
    }

    pub(in crate::root) fn ensure_provider_switch_home(&mut self) {
        let home = self.worktree_home();
        if self.provider_switch.home.as_ref() != Some(&home) {
            self.provider_switch.store = provider_switch::load(&home);
            self.provider_switch.home = Some(home);
            self.provider_switch.cache = None;
            self.provider_switch.compose_job = None;
        }
    }

    pub(in crate::root) fn reconnect_switched_selection(&mut self) -> bool {
        self.ensure_provider_switch_home();
        let Some(key) = self.displayed_key() else {
            return false;
        };
        let active = self.active_switch_key(&key).clone();
        if active == key {
            return false;
        }
        let selection = (active.clone(), self.selection_revision);
        if self.provider_switch.reconnect_selection.as_ref() == Some(&selection) {
            return true;
        }
        if self.refresh.reconnecting.contains_key(&key) || self.thread_send_pending(&key) {
            return true;
        }
        let Some(session) = self
            .sidebar_session(&active)
            .map(session_list::session_metadata)
        else {
            return true;
        };
        self.provider_switch.reconnect_selection = Some(selection);
        if !self.can_reconnect_acp(&active) {
            return true;
        }
        let Some(supervisor) = self.live.supervisor_handle() else {
            return true;
        };
        let home = self.worktree_home();
        let permission = self.session_permission(&session);
        let options = self.thread_turn_options(&key);
        let thread = ThreadId(session.id.0.clone());
        match refresh::ThreadJob::spawn("provider_switch.reconnect", move || {
            supervisor.resume_saved(&home, thread, &session, permission, &options)
                .map(ResumeAttempt::Connected).map_err(|error| error.to_string())
        }) {
            Ok(job) => {
                self.refresh.reconnecting.insert(key, job);
            }
            Err(error) => {
                let _ = self.thread_failed(Some(key), error);
            }
        }
        true
    }

    pub(in crate::root) fn active_switch_key<'a>(&'a self, key: &'a ThreadKey) -> &'a ThreadKey {
        self.provider_switch
            .store
            .active_segment(key)
            .map_or(key, |segment| &segment.key)
    }

    pub(in crate::root) fn active_provider_id(&self) -> Option<ProviderId> {
        let Some(session) = self
            .list
            .selected_session()
            .filter(|_| self.remote_selected.is_none())
        else {
            return self
                .thread_provider_location()
                .map(|(provider, _)| provider);
        };
        let key = ThreadKey::of(session);
        Some(ProviderId(
            self.provider_switch.store.active_segment(&key).map_or_else(
                || session.agent.runtime_name().to_owned(),
                |segment| segment.provider.clone(),
            ),
        ))
    }

    pub(in crate::root) fn active_switch_session<'a>(&'a self, session: &'a Session) -> &'a Session {
        let key = ThreadKey::of(session);
        let active = self.active_switch_key(&key);
        if *active != key {
            if let Some(index) = self.list.index_of(active) {
                return &self.list.sessions[index];
            }
        }
        session
    }

    pub(in crate::root) fn active_switch_thread_id<'a>(&'a self, session: &'a Session) -> &'a str {
        self.provider_switch
            .store
            .chains
            .get(&ThreadKey::of(session))
            .and_then(|chain| chain.segments.get(1..)?.last())
            .and_then(|segment| segment.key.0.split_once('/').map(|(_, id)| id))
            .unwrap_or(&session.id.0)
    }

    pub(in crate::root) fn pending_provider_switch(&self) -> Option<&PendingSwitch> {
        self.pending_provider_switch_for(&self.displayed_key()?)
    }

    pub(in crate::root) fn pending_provider_switch_for(&self, key: &ThreadKey) -> Option<&PendingSwitch> {
        self.provider_switch
            .store
            .chains
            .get(key)?
            .pending
            .as_ref()
    }

    pub(in crate::root) fn provider_switch_snapshots(&self, chain: &SwitchChain) -> Vec<Option<Session>> {
        chain.segments.iter().skip(1).map(|segment| self.sidebar_session(&segment.key).cloned()).collect()
    }

    pub(in crate::root) fn sync_provider_switch(&mut self, cx: Option<&mut Context<Self>>) {
        self.ensure_provider_switch_home();
        self.sidebar_filter.switch_hidden = self.provider_switch.store.hidden_segments();
        self.sidebar_filter.switch_rows = self
            .provider_switch
            .store
            .chains
            .iter()
            .filter_map(|(key, chain)| {
                let segment = chain.segments.get(1..)?.last()?;
                let status = self
                    .sidebar_session(key)
                    .map_or(RowStatus::Completed, |session| {
                        self.local_row_status(session)
                    });
                Some((key.clone(), (segment.provider.clone(), status)))
            })
            .collect();
        let source = self.displayed_key().and_then(|key| {
            let chain = self.provider_switch.store.chains.get(&key)?;
            (chain.segments.len() > 1).then_some((key, chain))
        });
        let Some((key, chain)) = source else {
            self.provider_switch.cache = None;
            return;
        };
        let revision = (self.refresh.revision, self.list.detail_revision);
        if self.provider_switch.cache.as_ref().is_some_and(|cache| {
            cache.key == key && cache.revision == revision && &cache.chain == chain
        }) {
            return;
        }
        if self.desktop_services && (cx.is_none() || self.provider_switch.compose_job.is_some()) {
            return;
        }
        let Some(anchor) = self.list.selected_session() else { return };
        let snapshots = self.provider_switch_snapshots(chain);
        let previous = self.provider_switch.cache.as_ref().filter(|cache| cache.key == key);
        let (session, attributions) = if let Some(previous) = previous.filter(|_| self.desktop_services) {
            (previous.session.clone(), previous.attributions.clone())
        } else if self.desktop_services {
            (Arc::new(anchor.clone()), Vec::new())
        } else {
            let (session, attributions) = compose_switch_history(anchor, Some(chain), &snapshots, |_| None);
            (Arc::new(session), attributions)
        };
        let chain = chain.clone();
        let anchor = anchor.clone();
        self.provider_switch.cache = Some(ComposedTranscript {
            key: key.clone(),
            revision,
            chain: chain.clone(),
            session,
            attributions,
        });
        let Some(cx) = cx.filter(|_| self.desktop_services) else { return };
        let home = self.worktree_home();
        let supervisor = self.live.supervisor_handle();
        let job = refresh::ThreadJob::spawn("provider_switch.compose", move || {
            let _span = hisyocode_core::dlog::slow("provider_switch.compose");
            Ok(compose_switch_history(&anchor, Some(&chain), &snapshots, |key| {
                load_switch_segment(&home, supervisor.as_ref(), key)
            }))
        });
        match job {
            Ok(job) => {
                self.provider_switch.compose_job = Some(cx.spawn(async move |this, cx| {
                    let result = cx.background_executor().spawn(async move { job.0.recv() }).await;
                    let _ = this.update(cx, |root, cx| {
                        root.provider_switch.compose_job = None;
                        match result {
                            Ok(Ok((session, attributions))) => {
                                if let Some(cache) = &mut root.provider_switch.cache {
                                    if cache.key == key && cache.revision == revision {
                                        cache.session = Arc::new(session);
                                        cache.attributions = attributions;
                                    }
                                }
                            }
                            Ok(Err(error)) => hisyocode_core::dlog::err("provider_switch.compose", &error),
                            Err(error) => hisyocode_core::dlog::err("provider_switch.compose", &error.to_string()),
                        }
                        cx.notify();
                    });
                }));
            }
            Err(error) => hisyocode_core::dlog::err("provider_switch.compose", &error),
        }
    }

    pub(in crate::root) fn set_companion_switch_history(
        &mut self,
        chain: SwitchChain,
        revision: u64,
        session: Session,
        attributions: Vec<TurnAttribution>,
    ) {
        self.provider_switch.cache = Some(ComposedTranscript {
            key: chain.anchor.clone(),
            revision: (revision, self.list.detail_revision),
            chain,
            session: Arc::new(session),
            attributions,
        });
    }

    pub(in crate::root) fn clear_companion_switch_history(&mut self) {
        self.provider_switch.cache = None;
    }

    pub(in crate::root) fn provider_switch_transcript(&self) -> Option<(&Arc<Session>, &[TurnAttribution])> {
        let cache = self.provider_switch.cache.as_ref()?;
        (self.displayed_key().as_ref() == Some(&cache.key))
            .then_some((&cache.session, &cache.attributions))
    }

    pub(in crate::root) fn open_provider_switch_dialog(
        &mut self,
        provider: ProviderId,
        model: String,
        effort: Option<String>,
    ) -> Result<(), String> {
        self.ensure_provider_switch_home();
        if !self.can_switch_provider() {
            return Err("この会話では AI を替えられません".into());
        }
        let anchor = self.selected_key().ok_or("未選択")?;
        let session = self.list.selected_session().ok_or("未選択")?;
        let chain = self.provider_switch.store.chains.get(&anchor);
        let active = self.active_switch_session(session);
        let from_provider = self.active_provider_id().map_or_else(
            || active.agent.runtime_name().to_owned(),
            |provider| provider.0,
        );
        let from_model = self
            .thread_turn_options(self.active_switch_key(&anchor))
            .model
            .or_else(|| chain.and_then(|chain| chain.segments.last()?.model.clone()))
            .or_else(|| active.model.model.clone());
        let home = self.worktree_home();
        let supervisor = self.live.supervisor_handle();
        let snapshots = chain.map_or_else(Vec::new, |chain| self.provider_switch_snapshots(chain));
        let (history, _) = compose_switch_history(session, chain, &snapshots, |key| {
            load_switch_segment(&home, supervisor.as_ref(), key)
        });
        let preview = provider_switch::prepare_handoff(&history, DEFAULT_BUDGET);
        self.focus_composer();
        self.palette.close();
        self.composer_menu = None;
        self.provider_switch.dialog = Some(ProviderSwitchDialog {
            anchor,
            from_provider,
            from_model,
            provider,
            model,
            effort,
            budget: DEFAULT_BUDGET,
            preview,
            history,
        });
        Ok(())
    }

    fn set_provider_switch_budget(&mut self, budget: usize) {
        if let Some(dialog) = &mut self.provider_switch.dialog {
            dialog.budget = budget;
            dialog.preview = provider_switch::prepare_handoff(&dialog.history, budget);
        }
    }

    pub(in crate::root) fn close_provider_switch_dialog(&mut self) {
        self.provider_switch.dialog = None;
        self.focus_composer();
    }

    pub(in crate::root) fn confirm_provider_switch(&mut self) -> Result<(), String> {
        let dialog = self
            .provider_switch
            .dialog
            .as_ref()
            .ok_or("切り替え先を選んでください")?;
        let session = self
            .list
            .selected_session()
            .filter(|session| {
                self.displayed_key().as_ref() == Some(&dialog.anchor)
                    && ThreadKey::of(session) == dialog.anchor
            })
            .ok_or("会話が切り替わりました")?;
        let mut next = self.provider_switch.store.clone();
        let key = dialog.anchor.clone();
        let chain = next
            .chains
            .entry(key.clone())
            .or_insert_with(|| SwitchChain {
                anchor: key.clone(),
                segments: vec![SwitchSegment {
                    key,
                    provider: session.agent.runtime_name().into(),
                    model: dialog.from_model.clone(),
                    started_at: session.started_at,
                }],
                pending: None,
            });
        chain.pending = Some(PendingSwitch {
            provider: dialog.provider.0.clone(),
            model: Some(dialog.model.clone()),
            effort: dialog.effort.clone(),
            budget_bytes: dialog.budget,
            handoff_prompt: dialog.preview.prompt.clone(),
            handoff_bytes: dialog.preview.bytes,
            handoff_clips: dialog.preview.clips,
            truncated: dialog.preview.truncated,
        });
        self.save_provider_switch(next)?;
        self.close_provider_switch_dialog();
        Ok(())
    }

    fn save_provider_switch(&mut self, next: ProviderSwitchStore) -> Result<(), String> {
        provider_switch::save(&self.worktree_home(), &next)
            .map_err(|error| format!("AI の切り替えを保存できませんでした\n{error}"))?;
        let mut changed = Vec::new();
        for (key, chain) in &next.chains {
            if self.provider_switch.store.chains.get(key) != Some(chain) {
                changed.push(key.clone());
            }
        }
        for key in self.provider_switch.store.chains.keys() {
            if !next.chains.contains_key(key) {
                changed.push(key.clone());
            }
        }
        self.provider_switch.store = next;
        for key in changed {
            self.bump_thread_revision(&key);
        }
        Ok(())
    }

    pub(in crate::root) fn clear_provider_switch(&mut self) -> Result<(), String> {
        let key = self.displayed_key().ok_or("未選択")?;
        let mut next = self.provider_switch.store.clone();
        if let Some(chain) = next.chains.get_mut(&key) {
            chain.pending = None;
            if chain.segments.len() == 1 {
                next.chains.remove(&key);
            }
            self.save_provider_switch(next)?;
        }
        Ok(())
    }

    pub(in crate::root) fn switch_permission(
        &self,
        pending: &PendingSwitch,
        permission: PermissionMode,
    ) -> PermissionMode {
        let allowed = hisyocode_core::providers::mode_filter::allowed(
            hisyocode_core::providers::mode_filter::declared_for(&pending.provider).as_deref(),
        );
        self.fill
            .prefs
            .last_permission(&pending.provider)
            .filter(|mode| allowed.contains(mode))
            .or_else(|| allowed.contains(&permission).then_some(permission))
            .or_else(|| allowed.into_iter().next())
            .unwrap_or(PermissionMode::Supervised)
    }

    pub(in crate::root) fn provider_switch_target(
        &self,
        session: &Session,
        pending: &PendingSwitch,
    ) -> Result<LocalSendTarget, String> {
        let anchor = ThreadKey::of(session);
        let active = self.active_switch_session(session);
        let cwd = active
            .cwd
            .clone()
            .or_else(|| session.cwd.clone())
            .ok_or("作業フォルダがありません")?;
        let location = self.live.session_location(active);
        let additional_folders = self.composer_additional_folders(
            &ProviderId(pending.provider.clone()),
            &cwd.to_string_lossy(),
        );
        let home = self.worktree_home();
        let thread_key = self.live.thread_info(&session.id.0).map(ThreadKey::of_agent)
            .or_else(|| hisyocode_core::event_replay::thread_id_for(&home, &session.id.0)
                .map(|thread| ThreadKey::with_id(session, &thread)))
            .unwrap_or_else(|| anchor.clone());
        let params = StartParams {
            project: hisyocode_core::agent_projects::launch_for_thread(&home, &thread_key)
                .map(|project| hisyocode_core::agent::ProjectLaunch {
                    coordinator: self.coordinated_project(&anchor).is_some_and(|id| id.to_string() == project.id),
                    ..project
                }),
            side_session: false,
            account_profile: None,
            cwd,
            additional_folders,
            model: pending.model.clone(),
            effort: pending.effort.clone(),
            service_tier: if pending.provider == "codex" { self.switch_service_tier(&anchor) } else { None },
            permission_mode: self.switch_permission(pending, self.session_permission(active)),
            initial_prompt: None,
            resume_native_id: None,
            fork_from_native_id: None,
            location,
        };
        let budget = pending.budget_bytes;
        let failed_anchor = self.failed_fresh_switch_anchor(&anchor).map(|(meta, error)| (home.clone(), meta, error));
        let chain = self.provider_switch.store.chains.get(&anchor).cloned();
        let snapshots = chain.as_ref().map_or_else(Vec::new, |chain| self.provider_switch_snapshots(chain));
        let session = session.clone();
        let supervisor = self.live.supervisor_handle();
        let prepare_handoff = move || {
            if budget == 0 {
                return String::new();
            }
            let _span = hisyocode_core::dlog::slow("provider_switch.handoff");
            let (latest_session, _) = compose_switch_history(&session, chain.as_ref(), &snapshots, |key| {
                let (_, id) = key.0.split_once('/')?;
                let mut loaded = hisyocode_core::event_replay::replay_with_supervisor(&home, id, supervisor.as_ref()).ok()?;
                loaded.id.0 = id.to_owned();
                let snapshot = if ThreadKey::of(&session) == *key {
                    Some(&session)
                } else {
                    chain.as_ref().and_then(|chain| chain.segments.iter().skip(1).zip(&snapshots)
                        .find_map(|(segment, snapshot)| (&segment.key == key).then_some(snapshot.as_ref())).flatten())
                };
                (ThreadKey::of(&loaded) == *key && snapshot.is_none_or(|snapshot| {
                    snapshot.turns.is_empty()
                        || (!loaded.turns.is_empty() && loaded.updated_at >= snapshot.updated_at)
                })).then_some(loaded)
            });
            provider_switch::prepare_handoff(&latest_session, budget).prompt
        };
        Ok(LocalSendTarget::SwitchProvider {
            anchor,
            pending: Box::new(pending.clone()),
            prepare_handoff: Box::new(prepare_handoff),
            failed_anchor,
            params: Box::new(params),
            finished: self.provider_switch.finished.clone(),
        })
    }

    fn switch_service_tier(&self, key: &ThreadKey) -> Option<CodexSpeed> {
        let key = self.active_switch_key(key);
        self.sidebar.store.threads.get(key).and_then(|meta| meta.service_tier)
            .or_else(|| self.turn_options.get(key).and_then(|options| options.service_tier))
    }

    pub(in crate::root) fn finish_provider_switch(&mut self, key: &ThreadKey) -> bool {
        let Some((pending, segment, anchor_error)) = self.provider_switch.finished.lock().unwrap().remove(key)
        else {
            return false;
        };
        let new_key = segment.key.clone();
        if let Some(error) = anchor_error {
            hisyocode_core::dlog::err("provider_switch.save_anchor", &error);
            self.last_error = Some(error);
        }
        let ultracode = self.thread_turn_options(key).ultracode;
        let service_tier = self.switch_service_tier(key);
        let mut next = self.provider_switch.store.clone();
        if let Some(chain) = next.chains.get_mut(key) {
            chain.segments.push(segment);
            if chain.pending.as_ref() == Some(&pending) {
                chain.pending = None;
            }
        } else if let Some(session) = self.sidebar_session(key) {
            next.chains.insert(
                key.clone(),
                SwitchChain {
                    anchor: key.clone(),
                    segments: vec![
                        SwitchSegment {
                            key: key.clone(),
                            provider: session.agent.runtime_name().into(),
                            model: session.model.model.clone(),
                            started_at: session.started_at,
                        },
                        segment,
                    ],
                    pending: None,
                },
            );
        }
        if let Err(error) = self.save_provider_switch(next.clone()) {
            self.provider_switch.store = next;
            self.bump_thread_revision(key);
            self.last_error = Some(error);
        }
        if ultracode.is_some() || service_tier.is_some() {
            let meta = self.sidebar.store.threads.entry(new_key.clone()).or_default();
            meta.ultracode = meta.ultracode.or(ultracode);
            meta.service_tier = meta.service_tier.or(service_tier);
            self.sidebar.persist_now();
        }
        if !self.desktop_services {
            self.live.refresh();
        }
        if self.list.index_of(&new_key).is_none() {
            if let Some((_, id)) = new_key.0.split_once('/') {
                let home = self.worktree_home();
                let supervisor = self.live.supervisor_handle();
                let session = (!self.desktop_services)
                    .then(|| load_switch_segment(&home, supervisor.as_ref(), &new_key))
                    .flatten()
                    .or_else(|| {
                        let (provider, params, native_session_id) =
                            supervisor.as_ref()?.start_meta(&ThreadId(id.into()))?;
                        let meta = hisyocode_core::event_replay::ThreadMeta {
                            thread_id: id.into(),
                            agent: provider.0,
                            cwd: Some(params.cwd.to_string_lossy().into_owned()),
                            location: Some(params.location),
                            title: None,
                            native_session_id,
                            model: params.model,
                            parent: None,
                            side_session: false,
                            account_profile: params.account_profile,
                        };
                        let session = self.provisional_session(&meta);
                        self.provisional_owned.insert(id.into(), meta);
                        Some(session)
                    });
                if let Some(session) = session {
                    self.list.push(session);
                }
            }
        }
        self.sync_provider_switch(None);
        if self.desktop_services {
            self.schedule_switched_pr_refresh(key, &new_key);
        }
        true
    }

    pub(in crate::root) fn provider_switch_banner(
        &self,
        theme: Theme,
        cx: &mut Context<Self>,
    ) -> Option<gpui::Stateful<gpui::Div>> {
        let pending = self.pending_provider_switch()?;
        Some(
            crate::ui::toast("provider-switch-pending", theme)
                .child(format!(
                    "次の送信から {} に引き継ぎます",
                    crate::live::provider_label(&pending.provider)
                ))
                .child(
                    crate::ui::compact_button(
                        "provider-switch-clear",
                        "取り消す",
                        ButtonVariant::Ghost,
                        false,
                        true,
                        theme,
                    )
                    .debug_selector(|| "provider-switch-clear".into())
                    .on_click(cx.listener(|root, _: &ClickEvent, _, cx| {
                        root.last_error = root.clear_provider_switch().err();
                        cx.notify();
                    })),
                ),
        )
    }

    pub(in crate::root) fn render_provider_switch_dialog(
        &self,
        cx: &mut Context<Self>,
    ) -> Option<gpui::AnyElement> {
        let dialog = self.provider_switch.dialog.as_ref()?;
        if self.displayed_key().as_ref() != Some(&dialog.anchor) {
            return None;
        }
        let theme = Theme::current();
        let budget_buttons = [
            (4096, "4 KB"),
            (8192, "8 KB"),
            (16384, "16 KB"),
            (0, "履歴なし"),
        ];
        let budgets = crate::ui::segment_control("provider-switch-budgets", theme);
        let summary = format!(
            "{} 件 · {} B{}",
            dialog.preview.clips,
            dialog.preview.bytes,
            if dialog.preview.truncated {
                " · 新しい発言から収めました"
            } else {
                ""
            }
        );
        Some(
            div()
                .id("provider-switch-dialog")
                .absolute()
                .inset_0()
                .flex()
                .items_center()
                .justify_center()
                .child(
                    crate::ui::scrim("provider-switch-scrim", theme)
                        .id("provider-switch-scrim-hitbox")
                        .absolute()
                        .inset_0()
                        .occlude()
                        .on_click(cx.listener(|root, _: &ClickEvent, _, cx| {
                            root.close_provider_switch_dialog();
                            cx.notify();
                        })),
                )
                .child(
                    crate::ui::modal_surface(theme)
                        .id("provider-switch-body")
                        .occlude()
                        .w(crate::theme::SHEET_W)
                        .max_w_full()
                        .max_h_full()
                        .flex()
                        .flex_col()
                        .p(crate::theme::SP_4)
                        .gap_3()
                        .child(
                            div()
                                .text_size(crate::theme::TEXT_BASE)
                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                .child("別の AI に替える"),
                        )
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap_2()
                                .child(provider_badge(
                                    &dialog.from_provider,
                                    dialog.from_model.as_deref(),
                                    theme,
                                ))
                                .child("→")
                                .child(provider_badge(
                                    &dialog.provider.0,
                                    Some(&dialog.model),
                                    theme,
                                )),
                        )
                        .child(
                            budgets.row(budget_buttons.into_iter().map(|(bytes, label)| {
                                budgets.item(("provider-switch-budget", bytes), label, dialog.budget == bytes, true)
                                    .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                                        root.set_provider_switch_budget(bytes);
                                        cx.notify();
                                    }))
                            })),
                        )
                        .child(div().text_size(crate::theme::TEXT_XS).child(summary))
                        .child(
                            crate::ui::popover_surface(theme)
                                .id("provider-switch-preview")
                                .h(crate::theme::SHEET_W / 3.)
                                .min_h_0()
                                .overflow_y_scroll()
                                .p(crate::theme::SP_2)
                                .text_size(crate::theme::TEXT_SM)
                                .child(if dialog.preview.prompt.is_empty() {
                                    "履歴は渡しません".into()
                                } else {
                                    dialog.preview.prompt.clone()
                                }),
                        )
                        .child(
                            div()
                                .flex()
                                .justify_end()
                                .gap_2()
                                .child(
                                    crate::ui::compact_button(
                                        "provider-switch-cancel",
                                        "キャンセル",
                                        ButtonVariant::Secondary,
                                        false,
                                        true,
                                        theme,
                                    )
                                    .debug_selector(|| "provider-switch-cancel".into())
                                    .on_click(cx.listener(
                                        |root, _: &ClickEvent, _, cx| {
                                            root.close_provider_switch_dialog();
                                            cx.notify();
                                        },
                                    )),
                                )
                                .child(
                                    crate::ui::compact_button(
                                        "provider-switch-confirm",
                                        "切り替える",
                                        ButtonVariant::Primary,
                                        false,
                                        true,
                                        theme,
                                    )
                                    .debug_selector(|| "provider-switch-confirm".into())
                                    .on_click(cx.listener(
                                        |root, _: &ClickEvent, _, cx| {
                                            root.last_error = root.confirm_provider_switch().err();
                                            cx.notify();
                                        },
                                    )),
                                ),
                        ),
                )
                .into_any_element(),
        )
    }
}

pub(in crate::root) fn load_switch_segment(
    home: &std::path::Path,
    supervisor: Option<&hisyocode_core::agent::Supervisor>,
    key: &ThreadKey,
) -> Option<Session> {
    let (_, id) = key.0.split_once('/')?;
    session_list::load_thread(home, id, supervisor).filter(|session| &ThreadKey::of(session) == key)
}

pub(in crate::root) fn compose_switch_history(
    anchor: &Session,
    chain: Option<&SwitchChain>,
    snapshots: &[Option<Session>],
    load: impl Fn(&ThreadKey) -> Option<Session>,
) -> (Session, Vec<TurnAttribution>) {
    let loaded = load(&ThreadKey::of(anchor))
        .filter(|session| !session.turns.is_empty() || anchor.turns.is_empty());
    let anchor = loaded.as_ref().unwrap_or(anchor);
    let Some(chain) = chain.filter(|chain| !chain.segments.is_empty()) else {
        return (anchor.clone(), Vec::new());
    };
    let loaded = chain.segments.iter().skip(1).map(|segment| load(&segment.key)).collect::<Vec<_>>();
    let inputs = std::iter::once((chain.segments[0].clone(), Some(anchor)))
        .chain(chain.segments.iter().skip(1).zip(loaded.iter().zip(snapshots)).map(|(segment, (loaded, snapshot))| {
            (segment.clone(), loaded.as_ref().or(snapshot.as_ref()))
        }))
        .collect::<Vec<_>>();
    provider_switch::compose_session(anchor, &inputs, chain.pending.as_ref())
}

pub(crate) fn provider_badge(provider: &str, model: Option<&str>, theme: Theme) -> gpui::Div {
    div()
        .flex()
        .items_center()
        .gap_1()
        .min_w_0()
        .text_size(crate::theme::TEXT_XS)
        .text_color(rgb(theme.fg[1]))
        .children(crate::ui::provider_logo(provider, crate::theme::SP_3))
        .child(crate::theme::single_line(match model {
            Some(model) => format!("{} · {model}", crate::live::provider_label(provider)),
            None => crate::live::provider_label(provider).to_owned(),
        }))
}

#[cfg(test)]
mod provider_switch_tests;
