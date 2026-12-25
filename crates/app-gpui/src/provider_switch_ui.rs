use super::*;
use hisyocode_core::agent::CodexSpeed;
use hisyocode_core::provider_switch::{
    self, HandoffPreview, PendingSwitch, ProviderSwitchStore, SwitchChain, SwitchSegment,
    TurnAttribution,
};
use hisyocode_core::session::PermissionMode;
use std::path::PathBuf;
use std::sync::Mutex;

pub(super) type SwitchAcknowledgements =
    Arc<Mutex<BTreeMap<ThreadKey, (PendingSwitch, SwitchSegment, Option<String>)>>>;

pub(super) fn send_provider_switch(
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
            started_at: Some(crate::sidebar::now_ms()),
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
    result.map_err(|error| format!("切り替え先に送信できませんでした\n{error}"))
}

const DEFAULT_BUDGET: usize = 8 * 1024;

pub(super) struct ProviderSwitchDialog {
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
pub(super) struct ProviderSwitchUi {
    pub(super) store: ProviderSwitchStore,
    pub(super) dialog: Option<ProviderSwitchDialog>,
    home: Option<PathBuf>,
    reconnect_selection: Option<(ThreadKey, u64)>,
    cache: Option<ComposedTranscript>,
    compose_job: Option<gpui::Task<()>>,
    pub(super) finished: SwitchAcknowledgements,
}

struct ComposedTranscript {
    key: ThreadKey,
    revision: (u64, u64),
    chain: SwitchChain,
    session: Arc<Session>,
    attributions: Vec<TurnAttribution>,
}

impl RootView {
    pub(super) fn can_switch_provider(&self) -> bool {
        !self.new_composer()
            && self.remote_selected.is_none()
            && !self.displaying_hermes()
            && !self.displaying_web_plugin()
            && !self.showing_external_thread()
            && self.selected_key().is_some()
    }

    pub(super) fn ensure_provider_switch_home(&mut self) {
        let home = self.worktree_home();
        if self.provider_switch.home.as_ref() != Some(&home) {
            self.provider_switch.store = provider_switch::load(&home);
            self.provider_switch.home = Some(home);
            self.provider_switch.cache = None;
            self.provider_switch.compose_job = None;
        }
    }

    pub(super) fn reconnect_switched_selection(&mut self) -> bool {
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
            supervisor.resume_saved(&home, thread, &session, permission, &options).map_err(|error| error.to_string())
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

    pub(super) fn active_switch_key<'a>(&'a self, key: &'a ThreadKey) -> &'a ThreadKey {
        self.provider_switch
            .store
            .active_segment(key)
            .map_or(key, |segment| &segment.key)
    }

    pub(super) fn active_provider_id(&self) -> Option<ProviderId> {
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

    pub(super) fn active_switch_session<'a>(&'a self, session: &'a Session) -> &'a Session {
        let key = ThreadKey::of(session);
        let active = self.active_switch_key(&key);
        if *active != key {
            if let Some(index) = self.list.index_of(active) {
                return &self.list.sessions[index];
            }
        }
        session
    }

    pub(super) fn active_switch_thread_id<'a>(&'a self, session: &'a Session) -> &'a str {
        self.provider_switch
            .store
            .chains
            .get(&ThreadKey::of(session))
            .and_then(|chain| chain.segments.get(1..)?.last())
            .and_then(|segment| segment.key.0.split_once('/').map(|(_, id)| id))
            .unwrap_or(&session.id.0)
    }

    pub(super) fn pending_provider_switch(&self) -> Option<&PendingSwitch> {
        self.pending_provider_switch_for(&self.displayed_key()?)
    }

    pub(super) fn pending_provider_switch_for(&self, key: &ThreadKey) -> Option<&PendingSwitch> {
        self.provider_switch
            .store
            .chains
            .get(key)?
            .pending
            .as_ref()
    }

    pub(super) fn provider_switch_snapshots(&self, chain: &SwitchChain) -> Vec<Option<Session>> {
        chain.segments.iter().skip(1).map(|segment| self.sidebar_session(&segment.key).cloned()).collect()
    }

    pub(super) fn sync_provider_switch(&mut self, cx: Option<&mut Context<Self>>) {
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

    pub(super) fn set_companion_switch_history(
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

    pub(super) fn clear_companion_switch_history(&mut self) {
        self.provider_switch.cache = None;
    }

    pub(super) fn provider_switch_transcript(&self) -> Option<(&Arc<Session>, &[TurnAttribution])> {
        let cache = self.provider_switch.cache.as_ref()?;
        (self.displayed_key().as_ref() == Some(&cache.key))
            .then_some((&cache.session, &cache.attributions))
    }

    pub(super) fn open_provider_switch_dialog(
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

    pub(super) fn close_provider_switch_dialog(&mut self) {
        self.provider_switch.dialog = None;
        self.focus_composer();
    }

    pub(super) fn confirm_provider_switch(&mut self) -> Result<(), String> {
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
        self.provider_switch.store = next;
        Ok(())
    }

    pub(super) fn clear_provider_switch(&mut self) -> Result<(), String> {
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

    pub(super) fn switch_permission(
        &self,
        pending: &PendingSwitch,
        permission: PermissionMode,
    ) -> PermissionMode {
        let allowed = hisyocode_core::mode_filter::allowed(
            hisyocode_core::mode_filter::declared_for(&pending.provider).as_deref(),
        );
        self.fill
            .prefs
            .last_permission(&pending.provider)
            .filter(|mode| allowed.contains(mode))
            .or_else(|| allowed.contains(&permission).then_some(permission))
            .or_else(|| allowed.into_iter().next())
            .unwrap_or(PermissionMode::Supervised)
    }

    pub(super) fn provider_switch_target(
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

    pub(super) fn finish_provider_switch(&mut self, key: &ThreadKey) -> bool {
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

    pub(super) fn provider_switch_banner(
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

    pub(super) fn render_provider_switch_dialog(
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

pub(super) fn load_switch_segment(
    home: &std::path::Path,
    supervisor: Option<&hisyocode_core::agent::Supervisor>,
    key: &ThreadKey,
) -> Option<Session> {
    let (_, id) = key.0.split_once('/')?;
    session_list::load_thread(home, id, supervisor).filter(|session| &ThreadKey::of(session) == key)
}

pub(super) fn compose_switch_history(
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
mod provider_switch_tests {
    use super::*;
    use hisyocode_core::agent::{Adapter, AgentError, AgentEvent, Availability, Live, PromptPart};
    use std::sync::{
        atomic::{AtomicBool, Ordering},
        mpsc::Sender,
    };

    #[derive(Default)]
    struct Recording {
        fail_start: AtomicBool,
        fail: AtomicBool,
        starts: Mutex<Vec<StartParams>>,
        events: Mutex<Option<Sender<AgentEvent>>>,
        sends: Mutex<Vec<Vec<PromptPart>>>,
        options: Mutex<Vec<TurnOptions>>,
        interrupts: Mutex<usize>,
    }

    struct TestAdapter(&'static str, Arc<Recording>);
    struct TestLive(Arc<Recording>, Sender<AgentEvent>);

    impl Adapter for TestAdapter {
        fn id(&self) -> ProviderId {
            ProviderId(self.0.into())
        }
        fn capabilities(&self) -> Capabilities {
            Capabilities::all()
        }
        fn probe(&self) -> Availability {
            Availability::Ready {
                version: "test".into(),
            }
        }

        fn start(
            &self,
            params: StartParams,
            events: Sender<AgentEvent>,
        ) -> Result<Box<dyn Live>, AgentError> {
            let model = params.model.clone().unwrap_or_default();
            self.1.starts.lock().unwrap().push(params);
            if self.1.fail_start.load(Ordering::SeqCst) {
                return Err(AgentError::Rejected { message: "test start rejection".into() });
            }
            *self.1.events.lock().unwrap() = Some(events.clone());
            events
                .send(AgentEvent::Started {
                    native_session_id: format!("native-{}", self.0),
                    model,
                })
                .unwrap();
            Ok(Box::new(TestLive(self.1.clone(), events)))
        }
    }

    impl Live for TestLive {
        fn native_session_id(&self) -> Option<String> {
            None
        }

        fn send(&self, text: &str) -> Result<(), AgentError> {
            self.send_prompt_with_options(&[PromptPart::Text(text.into())], &TurnOptions::default())
        }

        fn send_prompt_with_options(
            &self,
            parts: &[PromptPart],
            options: &TurnOptions,
        ) -> Result<(), AgentError> {
            use hisyocode_core::agent::{ItemKind, ItemPhase, TurnOutcome};
            self.0.options.lock().unwrap().push(options.clone());
            self.0.sends.lock().unwrap().push(parts.to_vec());
            if self.0.fail.load(Ordering::SeqCst) {
                return Err(AgentError::Rejected {
                    message: "test rejection".into(),
                });
            }
            let turn_id = format!("turn-{}", self.0.sends.lock().unwrap().len());
            self.1
                .send(AgentEvent::TurnStarted {
                    turn_id: turn_id.clone(),
                })
                .unwrap();
            for (item_id, kind, text) in [
                (
                    "user",
                    ItemKind::UserMessage,
                    parts
                        .iter()
                        .find_map(|part| match part {
                            PromptPart::Text(text) => Some(text.as_str()),
                            _ => None,
                        })
                        .unwrap_or(""),
                ),
                ("answer", ItemKind::AgentMessage, "続きの返答"),
            ] {
                self.1
                    .send(AgentEvent::Item {
                        turn_id: turn_id.clone(),
                        item_id: item_id.into(),
                        phase: ItemPhase::Completed,
                        kind,
                        text: text.into(),
                        exit_code: None,
                        outcome: None,
                    })
                    .unwrap();
            }
            self.1
                .send(AgentEvent::TurnCompleted {
                    turn_id,
                    outcome: TurnOutcome::Completed,
                })
                .unwrap();
            Ok(())
        }

        fn steer(&self, text: &str) -> Result<(), AgentError> {
            self.send(text)
        }

        fn interrupt(&self) -> Result<(), AgentError> {
            *self.0.interrupts.lock().unwrap() += 1;
            Ok(())
        }

        fn respond(&self, _: &str, _: ApprovalDecision) -> Result<(), AgentError> {
            Ok(())
        }

        fn stop(&self) -> Result<(), AgentError> {
            let _ = self.1.send(AgentEvent::Exited { code: Some(0) });
            Ok(())
        }
    }

    fn fixture() -> (
        tempfile::TempDir,
        RootView,
        ThreadKey,
        Arc<Recording>,
        Arc<Recording>,
    ) {
        let home = tempfile::tempdir().unwrap();
        let mut anchor = super::super::tests::session("anchor", "会話", TurnStatus::Completed);
        anchor.cwd = Some(home.path().to_owned());
        anchor.model.model = Some("first-model".into());
        anchor.turns[0].items = vec![
            TurnItem::UserMessage {
                text: "最初の質問".into(),
            },
            TurnItem::AssistantMessage {
                text: "最初の返答".into(),
            },
        ];
        let key = ThreadKey::of(&anchor);
        let claude = Arc::new(Recording::default());
        let codex = Arc::new(Recording::default());
        let client = crate::live::LocalAgent::new(vec![
            Arc::new(TestAdapter("claude", claude.clone())),
            Arc::new(TestAdapter("codex", codex.clone())),
        ]);
        let mut root = RootView::with_sessions(vec![anchor]);
        root.term_base = Some(home.path().to_owned());
        root.live = LivePanel::new(Box::new(client));
        root.live.refresh();
        hisyocode_core::event_replay::persist_supervised(
            home.path().to_owned(),
            &root.live.supervisor_handle().unwrap(),
        );
        root.list.select(0);
        (home, root, key, claude, codex)
    }

    fn open(root: &mut RootView, provider: &str, model: &str) {
        root.open_provider_switch_dialog(
            ProviderId(provider.into()),
            model.into(),
            Some("high".into()),
        )
        .unwrap();
    }

    fn send(root: &mut RootView, key: &ThreadKey, text: &str) {
        let switching = root.pending_provider_switch().is_some();
        root.composer.set_draft(text);
        root.send_composer().unwrap();
        if switching {
            assert!(root.thread_send_pending(key));
        }
        refresh::wait_agent_jobs(root);
    }

    fn wait_for_turns(root: &mut RootView, turns: usize) {
        let until = Instant::now() + Duration::from_secs(3);
        loop {
            root.live.refresh();
            root.refresh.revision += 1;
            let home = root.worktree_home();
            let supervisor = root.live.supervisor_handle();
            for key in root.provider_switch.store.hidden_segments() {
                if let Some(session) = load_switch_segment(&home, supervisor.as_ref(), &key) {
                    if let Some(index) = root.list.index_of(&key) {
                        root.list.sessions[index] = session;
                    }
                }
            }
            root.sync_provider_switch(None);
            if root.transcript_session().is_some_and(|session| {
                session.turns.get(turns - 1).is_some_and(|turn| {
                    turn.status == TurnStatus::Completed
                        && turn
                            .items
                            .iter()
                            .any(|item| matches!(item, TurnItem::AssistantMessage { .. }))
                })
            }) && root
                .local_thread_state(root.list.selected_session())
                .is_some_and(|(_, status)| status == SessionStatus::Idle)
            {
                return;
            }
            assert!(
                Instant::now() < until,
                "combined transcript did not reach {turns} turns"
            );
            std::thread::yield_now();
        }
    }

    #[gpui::test]
    fn provider_switch_confirmation_and_clear_are_clickable(cx: &mut gpui::TestAppContext) {
        let (_home, mut root, _, _, _) = fixture();
        open(&mut root, "claude", "next-model");
        let (view, cx) = cx.add_window_view(move |_, _| root);
        let click = |cx: &mut gpui::VisualTestContext, selector: &'static str| {
            cx.update(|window, cx| window.draw(cx).clear());
            let center = cx.debug_bounds(selector).unwrap().center();
            cx.simulate_click(center, gpui::Modifiers::default());
        };
        click(cx, "provider-switch-confirm");
        view.update(cx, |root, _| {
            assert!(root.pending_provider_switch().is_some())
        });
        click(cx, "provider-switch-clear");
        view.update(cx, |root, _| {
            assert!(root.pending_provider_switch().is_none());
            open(root, "claude", "next-model");
        });
        cx.update(|window, cx| window.draw(cx).clear());
        cx.simulate_click(gpui::point(px(8.), px(8.)), gpui::Modifiers::default());
        view.read_with(cx, |root, _| assert!(root.provider_switch.dialog.is_none()));
    }

    #[test]
    fn provider_switch_dialog_budget_cancel_and_reload() {
        let (home, mut root, key, _, _) = fixture();
        root.dispatch("thread.switchProvider").unwrap();
        assert_eq!(root.composer_menu, Some(ComposerMenu::Model));
        open(&mut root, "claude", "next-model");
        assert_eq!(root.composer_menu, None);
        let dialog = root.provider_switch.dialog.as_ref().unwrap();
        assert_eq!(dialog.budget, 8192);
        assert!(dialog.preview.prompt.contains("最初の質問"));
        root.set_provider_switch_budget(0);
        assert!(
            root.provider_switch
                .dialog
                .as_ref()
                .unwrap()
                .preview
                .prompt
                .is_empty()
        );
        root.handle_key("escape").unwrap();
        assert!(root.provider_switch.dialog.is_none());
        assert!(root.pending_provider_switch().is_none());

        open(&mut root, "claude", "next-model");
        root.set_provider_switch_budget(16384);
        root.handle_key("enter").unwrap();
        assert_eq!(root.selected_key(), Some(key.clone()));
        assert_eq!(root.composer_provider().unwrap().as_str(), "claude");
        assert_eq!(root.current_model_id().as_deref(), Some("next-model"));
        assert_eq!(root.chosen_effort().as_deref(), Some("high"));
        assert_eq!(
            provider_switch::load(home.path()).chains[&key]
                .pending
                .as_ref(),
            root.pending_provider_switch()
        );
        root.clear_provider_switch().unwrap();
        assert_eq!(root.composer_provider().unwrap().as_str(), "codex");
        assert!(provider_switch::load(home.path()).chains.is_empty());
    }

    #[test]
    fn provider_switch_keeps_selection_routes_continuation_and_can_switch_back() {
        let (home, mut root, key, claude, codex) = fixture();
        open(&mut root, "claude", "second-model");
        root.handle_key("enter").unwrap();
        send(&mut root, &key, "続きその一");
        wait_for_turns(&mut root, 2);
        let saved = provider_switch::load(home.path());
        let active = saved.active_segment(&key).unwrap().key.clone();
        assert_eq!(root.displayed_key(), Some(key.clone()));
        assert_eq!(saved.resolve_anchor(&active), key);
        assert!(saved.chains[&key].pending.is_none());
        assert_eq!(root.sidebar_filter.switch_provider(&key), Some("claude"));
        let visible = root
            .sidebar_sections()
            .into_iter()
            .flat_map(|(_, _, keys)| keys)
            .collect::<Vec<_>>();
        assert_eq!(visible.iter().filter(|row| *row == &key).count(), 1);
        assert!(!visible.contains(&active));
        assert!(root.list.index_of(&active).is_some());
        assert_eq!(
            root.provider_switch_transcript()
                .unwrap()
                .1
                .iter()
                .map(|turn| turn.provider.as_str())
                .collect::<Vec<_>>(),
            ["codex", "claude"]
        );
        assert_eq!(claude.starts.lock().unwrap()[0].cwd, home.path());
        assert_eq!(
            claude.starts.lock().unwrap()[0].effort.as_deref(),
            Some("high")
        );
        assert!(
            matches!(&claude.sends.lock().unwrap()[0][0], PromptPart::Text(text)
            if text.starts_with("<hisyocode_handoff>") && text.contains("最初の返答") && text.ends_with("続きその一"))
        );

        send(&mut root, &key, "同じ AI に続ける");
        assert_eq!(claude.starts.lock().unwrap().len(), 1);
        assert_eq!(
            claude.sends.lock().unwrap()[1],
            [PromptPart::Text("同じ AI に続ける".into())]
        );
        wait_for_turns(&mut root, 3);
        root.control_thread(false).unwrap();
        let deadline = Instant::now() + Duration::from_secs(3);
        while !root.thread_controls.is_empty() {
            root.finish_thread_controls();
            assert!(Instant::now() < deadline, "interrupt did not finish");
            std::thread::yield_now();
        }
        assert_eq!(*claude.interrupts.lock().unwrap(), 1);
        assert_eq!(*codex.interrupts.lock().unwrap(), 0);

        open(&mut root, "codex", "third-model");
        let preview = &root.provider_switch.dialog.as_ref().unwrap().preview.prompt;
        assert!(
            preview.contains("最初の質問")
                && preview.contains("続きその一")
                && preview.contains("同じ AI に続ける")
        );
        assert!(!preview.contains("<hisyocode_handoff>"));
        root.handle_key("enter").unwrap();
        send(&mut root, &key, "別の AI から続き");
        wait_for_turns(&mut root, 4);
        assert_eq!(codex.starts.lock().unwrap().len(), 1);
        assert_eq!(root.selected_key(), Some(key.clone()));
        assert_eq!(
            provider_switch::load(home.path()).chains[&key]
                .segments
                .len(),
            3
        );
        assert_eq!(
            root.provider_switch_transcript()
                .unwrap()
                .1
                .last()
                .unwrap()
                .model
                .as_deref(),
            Some("third-model")
        );
    }

    #[test]
    fn plan_start_finishes_pending_provider_switch_after_sending_plan_and_handoff() {
        let (home, mut root, key, _claude, codex) = fixture();
        open(&mut root, "codex", "new-model");
        root.handle_key("enter").unwrap();
        root.select_key(&key);
        root.sync_plan_panel();
        root.plan.draft = "- [ ] 確定した計画".into();
        root.save_plan_draft().unwrap();

        assert!(root.pending_provider_switch_for(&key).is_some());
        root.start_work_from_plan().unwrap();

        assert_eq!(codex.sends.lock().unwrap().len(), 1);
        let sent = &codex.sends.lock().unwrap()[0];
        assert!(matches!(sent.first(), Some(PromptPart::Text(text))
            if text.contains("確定した計画") && text.contains("<hisyocode_handoff>") && text.contains("最初の質問")));
        assert!(root.pending_provider_switch_for(&key).is_none());
        let chain = provider_switch::load(home.path()).chains[&key].clone();
        assert!(chain.pending.is_none());
        assert_eq!(chain.segments.len(), 2);
        assert_eq!(chain.segments[1].provider, "codex");
    }

    #[gpui::test]
    fn provider_switch_desktop_composes_history_in_a_background_job(cx: &mut gpui::TestAppContext) {
        let (_home, mut root, key, _, _) = fixture();
        open(&mut root, "claude", "next-model");
        root.confirm_provider_switch().unwrap();
        send(&mut root, &key, "バックグラウンドで読む");
        wait_for_turns(&mut root, 2);

        let active = root.active_switch_key(&key).clone();
        let index = root.list.index_of(&active).unwrap();
        root.list.sessions[index].turns.clear();
        root.provider_switch.cache = None;
        root.desktop_services = true;
        let view = cx.new(|_| root);
        view.update(cx, |root, cx| {
            root.sync_provider_switch(Some(cx));
            assert!(root.provider_switch.compose_job.is_some());
            assert_eq!(root.transcript_session().unwrap().turns.len(), 1);
        });
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            cx.run_until_parked();
            if view.read_with(cx, |root, _| root.provider_switch.compose_job.is_none()) {
                break;
            }
            assert!(Instant::now() < deadline, "composing the switched transcript timed out");
            std::thread::yield_now();
        }
        view.update(cx, |root, cx| {
            assert_eq!(root.transcript_session().unwrap().turns.len(), 2);
            root.sync_provider_switch(Some(cx));
            assert!(root.provider_switch.compose_job.is_none());
            root.refresh.revision += 1;
            root.sync_provider_switch(Some(cx));
            assert!(root.provider_switch.compose_job.is_some());
            assert_eq!(root.transcript_session().unwrap().turns.len(), 2);
        });
        cx.run_until_parked();
    }

    #[test]
    fn provider_switch_plan_mode_stays_on_anchor_and_reaches_first_prompt() {
        let (_home, mut root, key, claude, _) = fixture();
        root.set_thread_plan_mode(&key, true).unwrap();
        root.turn_options.entry(key.clone()).or_default().ultracode = Some(true);
        root.turn_options.entry(key.clone()).or_default().auto_compact = Some(false);
        open(&mut root, "claude", "next-model");
        root.confirm_provider_switch().unwrap();
        send(&mut root, &key, "計画を続ける");
        {
            let calls = claude.options.lock().unwrap();
            assert_eq!(calls[0].plan_mode, Some(true));
            assert_eq!(calls[0].ultracode, Some(true));
            assert_eq!(calls[0].auto_compact, Some(false));
            assert!(calls[0].send_id.is_some());
        }

        let active = root.active_switch_key(&key).clone();
        assert_ne!(active, key);
        assert!(root.chosen_ultracode());
        assert_eq!(root.thread_turn_options(&key).ultracode, Some(true));
        wait_for_turns(&mut root, 2);
        send(&mut root, &key, "設定を保って続ける");
        assert_eq!(claude.options.lock().unwrap()[1].ultracode, Some(true));
        root.set_thread_plan_mode(&key, false).unwrap();
        root.toggle_plan_mode().unwrap();
        assert_eq!(root.thread_turn_options(&key).plan_mode, Some(true));
        let (_, id) = active.0.split_once('/').unwrap();
        root.live.record_resolved_exit_plans(vec![ThreadId(id.into())]);
        assert!(root.apply_resolved_exit_plans());
        assert_eq!(root.thread_turn_options(&key).plan_mode, Some(false));
    }

    #[test]
    fn provider_switch_keeps_speed_on_the_new_codex_segment() {
        let (_home, mut root, key, claude, codex) = fixture();
        open(&mut root, "claude", "next-model");
        root.set_provider_switch_budget(0);
        root.confirm_provider_switch().unwrap();
        send(&mut root, &key, "Claude に切り替える");
        wait_for_turns(&mut root, 2);
        assert_eq!(claude.sends.lock().unwrap()[0], [PromptPart::Text("Claude に切り替える".into())]);
        let previous = root.active_switch_key(&key).clone();
        assert_ne!(previous, key);

        open(&mut root, "codex", "fast-model");
        root.confirm_provider_switch().unwrap();
        let speed = Some(CodexSpeed::Priority);
        root.sidebar.store.threads.entry(previous).or_default().service_tier = speed;
        send(&mut root, &key, "Codex に切り替える");

        assert_eq!(codex.starts.lock().unwrap()[0].service_tier, speed);
        assert_eq!(root.thread_turn_options(&key).service_tier, speed);
        wait_for_turns(&mut root, 3);
        send(&mut root, &key, "同じ速度で続ける");
        let calls = codex.options.lock().unwrap();
        assert_eq!(calls[0].service_tier, speed);
        assert_eq!(calls[1].service_tier, speed);
    }

    #[test]
    fn provider_switch_queue_waits_for_the_busy_segment_then_sends_to_the_new_ai() {
        use hisyocode_core::agent::{ItemKind, ItemPhase, RunStatus, TurnOutcome};

        let (home, mut root, key, claude, codex) = fixture();
        let supervisor = root.live.supervisor_handle().unwrap();
        let thread = ThreadId(root.list.selected_session().unwrap().id.0.clone());
        let params = StartParams {
            project: None,
            side_session: false, account_profile: None, cwd: home.path().to_owned(),
            additional_folders: Vec::new(), model: None, effort: None, service_tier: None,
            permission_mode: PermissionMode::Supervised, initial_prompt: None,
            resume_native_id: Some("native-codex".into()), fork_from_native_id: None, location: Location::Native,
        };
        supervisor.resume_owned(&ProviderId("codex".into()), params, thread.clone(), 0).unwrap();
        let events = codex.events.lock().unwrap().clone().unwrap();
        let wait_status = |expected: SessionStatus| {
            let deadline = Instant::now() + Duration::from_secs(3);
            while supervisor.status(&thread) != Some(expected.clone()) {
                assert!(Instant::now() < deadline, "old provider did not reach {expected:?}");
                std::thread::yield_now();
            }
        };
        let turn_id = "old-provider-last-turn".to_owned();
        events.send(AgentEvent::TurnStarted { turn_id: turn_id.clone() }).unwrap();
        wait_status(SessionStatus::Running);
        root.composer.send_mode = "steer".into();
        open(&mut root, "claude", "next-model");
        root.confirm_provider_switch().unwrap();
        root.composer.set_draft("予約した続き");
        root.send_composer().unwrap();
        let item = &root.queue.threads[&key].items[0];
        assert_eq!(item.text, "予約した続き");
        assert!(matches!(root.queue_send_plan(item), Ok((QueueSendAction::Wait, None))));
        assert!(!root.try_start_queue_send(&key).unwrap());
        events.send(AgentEvent::Status { status: RunStatus::WaitingApproval }).unwrap();
        wait_status(SessionStatus::WaitingApproval);
        assert!(!root.try_start_queue_send(&key).unwrap());
        assert!(claude.starts.lock().unwrap().is_empty());
        assert!(codex.sends.lock().unwrap().is_empty());

        let last_reply = "切り替え確定後に届いた旧 AI の返答";
        assert!(!root.pending_provider_switch_for(&key).unwrap().handoff_prompt.contains(last_reply));
        events.send(AgentEvent::Item {
            turn_id: turn_id.clone(), item_id: "answer".into(), phase: ItemPhase::Completed,
            kind: ItemKind::AgentMessage, text: last_reply.into(), exit_code: None, outcome: None,
        }).unwrap();
        events.send(AgentEvent::TurnCompleted { turn_id, outcome: TurnOutcome::Completed }).unwrap();
        wait_status(SessionStatus::Idle);
        root.list.selected = None;
        assert!(root.try_start_queue_send(&key).unwrap());
        refresh::wait_agent_jobs(&mut root);
        assert!(root.queue.threads.get(&key).is_none_or(|queue| queue.items.is_empty()));
        assert!(root.pending_provider_switch_for(&key).is_none());
        assert_eq!(claude.starts.lock().unwrap().len(), 1);
        assert!(matches!(&claude.sends.lock().unwrap()[0][0],
            PromptPart::Text(text) if text.starts_with("<hisyocode_handoff>")
                && text.ends_with("予約した続き") && text.contains(last_reply)));
        assert!(codex.sends.lock().unwrap().is_empty());
    }

    #[test]
    fn provider_switch_resumes_the_queued_image_after_the_first_start_fails() {
        let (home, mut root, _, claude, codex) = fixture();
        claude.fail_start.store(true, Ordering::SeqCst);
        root.refresh.home = Some(home.path().to_owned());
        root.open_new_thread().unwrap();
        root.set_fresh_folder(home.path().display().to_string());
        root.new_thread.provider = Some(ProviderId("claude".into()));
        root.composer.set_draft("最初の質問");
        root.desktop_services = true;
        root.send_composer().unwrap();
        let (name, reserve) = root.local_jobs.pop().unwrap();
        assert_eq!(name, "supervisor.reserve");
        reserve().unwrap()(&mut root).unwrap();
        let key = root.selected_key().unwrap();
        let image = home.path().join("image.png");
        std::fs::write(&image, b"test").unwrap();
        root.enqueue_queue_prompt(key.clone(), "画像付きの続き", vec![image.clone()], 1).unwrap();
        root.dispatch("queue.hold").unwrap();
        let job = root.local_jobs.pop().unwrap().1;
        job().unwrap()(&mut root).unwrap();
        assert!(root.fresh_launch_failed(&key));
        assert!(root.fresh_launch_waiting(&key));

        open(&mut root, "codex", "next-model");
        root.confirm_provider_switch().unwrap();
        root.dispatch("queue.resume").unwrap();
        assert!(root.try_start_queue_send(&key).unwrap());
        refresh::wait_agent_jobs(&mut root);

        assert!(root.queue.list(&key).is_empty());
        assert!(root.pending_provider_switch_for(&key).is_none());
        assert!(!root.fresh_launch_waiting(&key));
        assert!(!root.fresh_launch_failed(&key));
        assert_eq!(root.selected_key(), Some(key.clone()));
        assert_eq!(claude.starts.lock().unwrap().len(), 1);
        let calls = codex.sends.lock().unwrap();
        assert_eq!(calls.as_slice(), &[vec![
            PromptPart::Text("画像付きの続き".into()),
            PromptPart::LocalImage { path: image },
        ]]);
        let (_, id) = key.0.split_once('/').unwrap();
        assert!(hisyocode_core::event_replay::list_thread_ids(home.path()).iter().any(|saved| saved == id));
        let anchor = hisyocode_core::event_replay::replay(home.path(), id).unwrap();
        assert_eq!(ThreadKey::of(&anchor), key);
    }

    #[test]
    fn provider_switch_failed_send_restores_draft_and_image_and_retains_pending() {
        let (home, mut root, key, claude, _) = fixture();
        claude.fail.store(true, Ordering::SeqCst);
        open(&mut root, "claude", "next-model");
        root.handle_key("enter").unwrap();
        let attachment = Attachment {
            path: home.path().join("image.png"),
            bytes: 4,
            is_dir: false,
        };
        std::fs::write(&attachment.path, b"test").unwrap();
        root.composer.attachments.push(attachment.clone());
        send(&mut root, &key, "失敗したら戻す");
        assert_eq!(root.composer.draft, "失敗したら戻す");
        assert_eq!(root.composer.attachments, [attachment.clone()]);
        assert!(
            claude.sends.lock().unwrap()[0].contains(&PromptPart::LocalImage {
                path: attachment.path
            })
        );
        assert!(root.thread_errors[&key].contains("切り替え先に送信できませんでした"));
        let store = provider_switch::load(home.path());
        assert_eq!(store.chains[&key].segments.len(), 1);
        assert_eq!(
            store.chains[&key].pending.as_ref(),
            root.pending_provider_switch()
        );

        claude.fail.store(false, Ordering::SeqCst);
        root.send_composer().unwrap();
        refresh::wait_agent_jobs(&mut root);
        assert!(root.composer.draft.is_empty());
        assert!(root.composer.attachments.is_empty());
        assert!(root.pending_provider_switch().is_none());
        assert!(!root.thread_errors.contains_key(&key));
    }
}
