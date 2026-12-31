use super::*;

impl RootView {
    pub(in crate::root) fn empty_composer(&self) -> bool {
        !self.new_thread.open
            && !self.displaying_hermes()
            && !self.displaying_web_plugin()
            && self.displayed_key().is_none()
            && self.live.selected_thread().is_none()
    }

    pub(in crate::root) fn new_composer(&self) -> bool { self.new_thread.open || self.empty_composer() }

    pub(in crate::root) fn sync_empty_composer(&mut self) {
        if self.empty_composer() {
            if !self.new_thread.empty_initialized { self.prepare_fresh_context(false); }
        } else {
            self.new_thread.empty_initialized = false;
        }
        if self.new_thread.waiting_default_permission {
            if let Some(permission) = self.frame_data().default_permission.clone() {
                self.new_thread.waiting_default_permission = false;
                if self.new_thread.remote.is_none()
                    && !self.new_thread.permission_overridden
                    && !self.restore_last_permission()
                    && self.composer_permissions().contains(&permission)
                {
                    self.composer.permission = permission;
                }
            }
        }
    }

    pub(super) fn fresh_remote(&self) -> Option<&RemotePanel> {
        let id = self.new_thread.remote.as_deref()?;
        self.remotes.iter().find(|remote| remote.remote.id == id)
    }

    pub(crate) fn composer_remote(&self) -> Option<&RemotePanel> {
        if self.new_composer() {
            self.fresh_remote()
        } else {
            self.selected_remote().map(|(remote, _)| remote)
        }
    }

    pub(crate) fn composer_model_remote_id(&self) -> Option<&str> {
        if self.composer_menu != Some(ComposerMenu::Model) {
            return None;
        }
        self.composer_remote()
            .map(|remote| remote.remote.id.as_str())
    }

    pub(crate) fn thread_provider_location(&self) -> Option<(ProviderId, Location)> {
        if let Some((remote, id)) = self.selected_remote() {
            return remote
                .panel
                .thread_info(id.as_str())
                .map(|thread| (thread.provider.clone(), thread.location.clone()));
        }
        if let Some(session) = self.list.selected_session() {
            let location = self.live.session_location(self.active_switch_session(session));
            if let Some(pending) = self.pending_provider_switch() {
                return Some((ProviderId(pending.provider.clone()), location));
            }
            if let Some(thread) = self.live.thread_info(self.active_switch_thread_id(session)) {
                return Some((thread.provider.clone(), thread.location.clone()));
            }
            let key = ThreadKey::of(session);
            let provider = self.provider_switch.store.active_segment(&key)
                .filter(|segment| segment.key != key)
                .map_or_else(|| session.agent.runtime_name().to_owned(), |segment| segment.provider.clone());
            return Some((ProviderId(provider), location));
        }
        self.live
            .selected_thread()
            .map(|thread| (thread.provider.clone(), thread.location.clone()))
    }

    pub(crate) fn composer_location(&self) -> Location {
        if self.new_composer() {
            if let Some(workspace) = self.current_workspace() {
                return workspace.location.clone();
            }
            return self.new_thread.location.clone();
        }
        self.thread_provider_location()
            .map_or(Location::Native, |(_, location)| location)
    }

    pub(in crate::root) fn composer_location_label(&self) -> String {
        let location = self.composer_location();
        self.composer_remote().map_or_else(
            || crate::live::location_label(&location),
            |remote| remote.destination_label(&location, self.fill.prefs.language),
        )
    }

    pub(super) fn composer_provider_tabs(&self) -> Vec<ProviderTab> {
        let remote = self.composer_remote();
        let panel = remote.map_or(&self.live, |remote| &remote.panel);
        let lock = (!self.new_composer() && !self.can_switch_provider())
            .then(|| self.thread_provider_location())
            .flatten()
            .map(|(provider, _)| provider);
        let project = project_label_path(&self.new_thread.cwd);
        let mut ids: Vec<_> = hisyocode_core::providers::provider_status::providers()
            .map(|(name, kind)| {
                use hisyocode_core::providers::provider_login::ProviderLogin;
                ProviderId(match kind {
                    ProviderLogin::Agy => "agy".into(),
                    ProviderLogin::Sakana => "sakana".into(),
                    _ => name.to_ascii_lowercase(),
                })
            })
            .collect();
        for provider in &panel.providers {
            if !ids.contains(&provider.id) {
                ids.push(provider.id.clone());
            }
        }
        if let Some(id) = &lock {
            if !ids.contains(id) {
                ids.push(id.clone());
            }
        }
        let mut tabs: Vec<_> = ids
            .into_iter()
            .map(|id| {
                let location = self.composer_location();
                let catalog = self.composer_catalog().get(id.as_str(), &location);
                let missing = catalog.is_some_and(|entry| entry.failure.as_deref() == Some("not_installed"));
                let available = remote.is_none_or(RemotePanel::connected) && !missing && (
                    catalog.is_some_and(|entry| !entry.models.is_empty()
                        || (entry.state != model_catalog::ModelState::Loading
                            && entry.failure.as_deref() != Some("location")))
                    || panel.providers.iter().any(|provider| {
                        if provider.id != id { return false; }
                        let Availability::Ready { version } = &provider.availability else { return false; };
                        match &location {
                            Location::Native => !version.starts_with("wsl:"),
                            Location::Wsl { distro } => version.strip_prefix("wsl:") == Some(distro),
                        }
                    })
                );
                let enabled = !self.new_composer()
                    || remote.is_some()
                    || project.is_empty()
                    || self.providers.is_enabled(&project, id.as_str());
                let disabled = if missing {
                    catalog.and_then(|entry| entry.failure_label())
                } else {
                    provider_disabled(available, enabled, lock.as_ref(), &id).map(str::to_owned)
                };
                let in_scope = enabled && !missing && lock.as_ref().is_none_or(|active| active == &id);
                ProviderTab { id, disabled, missing, in_scope }
            })
            .collect();
        tabs.sort_by_key(|tab| (tab.missing, tab.disabled.is_some()));
        tabs
    }

    pub(crate) fn composer_provider(&self) -> Option<ProviderId> {
        if !self.new_composer() {
            return self
                .thread_provider_location()
                .map(|(provider, _)| provider);
        }
        let tabs = self.composer_provider_tabs();
        let selected = tabs.iter().find(|tab| {
            tab.disabled.is_none() && Some(&tab.id) == self.new_thread.provider.as_ref()
        });
        let named_account = self.new_thread.account_profile.is_some()
            && self.new_thread.provider.as_ref().is_some_and(|id| hisyocode_core::providers::account_profiles::supported(id.as_str()))
            && self.new_thread.remote.is_none();
        if named_account || self.new_thread.link_provider || (self.new_thread.provider.is_some() && self.composer.model.is_some()) {
            return selected.map(|tab| tab.id.clone());
        }
        selected
            .or_else(|| tabs.iter().find(|tab| tab.disabled.is_none()))
            .map(|tab| tab.id.clone())
    }

    pub(crate) fn composer_supports_images(&self) -> bool {
        if self.displaying_hermes() || self.displaying_web_plugin() { return false; }
        let panel = self.composer_remote().map_or(&self.live, |remote| &remote.panel);
        if !self.new_composer() && self.pending_provider_switch().is_none() {
            let thread = if let Some((_, id)) = self.selected_remote() {
                panel.thread_info(id.as_str())
            } else if let Some(session) = self.list.selected_session() {
                panel.thread_info(self.active_switch_thread_id(session))
            } else {
                panel.selected_thread()
            };
            if let Some(thread) = thread.filter(|thread| !thread.status.is_exited()) {
                return thread.supports_images;
            }
        }
        self.composer_provider().is_some_and(|id| {
            panel.providers.iter().any(|provider| provider.id == id && provider.capabilities.images)
        })
    }

    pub(in crate::root) fn composer_images(&self) -> Result<Vec<std::path::PathBuf>, String> {
        let images = self.composer.image_paths();
        if !images.is_empty() && !self.composer_supports_images() {
            return Err(hisyocode_core::agent::IMAGE_UNSUPPORTED.into());
        }
        Ok(images)
    }

    pub(super) fn composer_catalog(&self) -> &ModelCatalog {
        self.composer_remote()
            .map_or(&self.models, |remote| &remote.models)
    }

    pub(super) fn live_model_options_supported(&self) -> bool {
        self.thread_provider_location().is_some_and(|(id, _)| live_model_options(id.as_str()))
    }

    pub(in crate::root) fn composer_turn_options(&self) -> TurnOptions {
        let Some(key) = self.displayed_key() else { return TurnOptions::default(); };
        self.thread_turn_options(&key)
    }

    /// スレッドに送るときのオプション。承認方法はスレッドに保存した値を使う。
    pub(in crate::root) fn thread_turn_options(&self, key: &ThreadKey) -> TurnOptions {
        let plan_mode = self.plan_mode_for_thread(key)
            .or_else(|| self.turn_options.get(key).and_then(|options| options.plan_mode));
        let key = self.active_switch_key(key);
        let mut options = self.turn_options.get(key).cloned().unwrap_or_default();
        options.plan_mode = plan_mode;
        if let Some(meta) = self.sidebar.store.threads.get(key) {
            if !self.turn_options.contains_key(key) {
                options.model = meta.model_override.clone();
                options.effort = meta.effort.clone();
            }
            if key.0.starts_with("codex/") || self.sidebar_session(key).is_some_and(|s| s.agent.runtime_name() == "codex") {
                options.service_tier = meta.service_tier;
            }
            options.ultracode = options.ultracode.or(meta.ultracode);
        }
        if let Some(mode) = self.saved_thread_permission(key) {
            options.permission_mode = Some(mode);
        } else if options.permission_mode.is_none() {
            if self.list.index_of(key).and_then(|index| self.list.sessions.get(index))
                .is_some_and(|session| self.session_permission(session) == PermissionMode::Auto)
            {
                options.permission_mode = Some(PermissionMode::Auto);
            }
        }
        // 手元の Claude だけ。接続先の PC はその PC の設定で起動する。
        if key.0.starts_with("claude/") {
            options.auto_compact = Some(self.fill.prefs.claude_auto_compact);
        }
        options
    }

    pub(crate) fn current_model_id(&self) -> Option<String> {
        if self.new_composer() {
            return self.composer.model.clone();
        }
        if let Some(pending) = self.pending_provider_switch() {
            return pending.model.clone();
        }
        self.composer_turn_options().model.or_else(|| {
            if let Some((remote, thread)) = self.selected_remote() {
                return remote
                    .session(thread)
                    .and_then(|session| session.model.model.clone());
            }
            let session = self.list.selected_session()?;
            let active = self.active_switch_session(session);
            if std::ptr::eq(active, session) {
                let key = ThreadKey::of(session);
                if let Some(segment) = self.provider_switch.store.active_segment(&key).filter(|segment| segment.key != key) {
                    return segment.model.clone();
                }
            }
            active.model.model.clone()
        })
    }

    pub(in crate::root) fn current_model(&self) -> Option<&Model> {
        let provider = self.composer_provider()?;
        let entry = self
            .composer_catalog()
            .get(provider.as_str(), &self.composer_location())?;
        match self.current_model_id() {
            Some(id) => entry.models.iter().find(|model| model_matches(model, &id)),
            None => entry.models.iter().find(|model| model.is_default),
        }
    }

    pub(in crate::root) fn current_model_label(&self) -> Option<String> {
        if let Some(id) = self.current_model_id() {
            return Some(match self.composer_provider() {
                Some(provider) => self.composer_catalog().display_name(provider.as_str(), &self.composer_location(), &id).to_owned(),
                None => id,
            });
        }
        self.current_model().map(|model| model.display_name().to_owned())
    }

    pub(super) fn effort_levels(&self) -> &[String] {
        self.current_model().map_or(&[], |model| model.efforts.as_slice())
    }

    pub(crate) fn chosen_effort(&self) -> Option<String> {
        if self.new_composer() {
            return self.composer.effort.as_ref().map(reasoning_effort_id);
        }
        if let Some(pending) = self.pending_provider_switch() {
            return pending.effort.clone();
        }
        let options = self.composer_turn_options();
        options.effort.or_else(|| {
            if options.model.is_some() {
                return None;
            }
            let session = match self.selected_remote() {
                Some((remote, id)) => remote.session(id),
                None => self.list.selected_session().map(|session| self.active_switch_session(session)),
            };
            let effort = session
                .and_then(|session| session.model.effort.as_ref())
                .map(reasoning_effort_id);
            if let Some((_, id)) = self.selected_remote() {
                return self.launched_efforts.get(&id.0).cloned().or(effort);
            }
            let id = session.map(|s| ThreadId(s.id.0.clone()))?;
            self.live
                .supervisor_handle()
                .and_then(|supervisor| supervisor.start_meta(&id))
                .and_then(|(_, params, _)| params.effort)
                .or(effort)
        })
    }

    pub(super) fn current_effort(&self) -> Option<String> {
        let model = self.current_model()?;
        model.effort_or_default(self.chosen_effort().as_deref()).map(str::to_owned)
    }

    /// 送信欄のモデルで ultracode を切り替えられるか。
    pub(in crate::root) fn ultracode_available(&self) -> bool {
        self.composer_provider()
            .zip(self.current_model())
            .is_some_and(|(provider, model)| supports_ultracode(provider.as_str(), model))
    }

    pub(crate) fn chosen_ultracode(&self) -> bool {
        if self.new_composer() {
            return self.composer.ultracode;
        }
        self.composer_turn_options().ultracode.unwrap_or(false)
    }

    /// 送信欄に出す ultracode。切り替えられないモデルでは出さない。
    pub(in crate::root) fn displayed_ultracode(&self) -> bool {
        self.ultracode_available() && self.chosen_ultracode()
    }

    pub(in crate::root) fn chosen_speed(&self) -> Option<CodexSpeed> {
        if self.new_composer() {
            self.composer.service_tier.or_else(|| {
                self.new_thread.remote.is_none().then(|| CodexSpeed::from_tier_id(&self.frame_data().defaults.service_tier)).flatten()
            })
        } else {
            self.composer_turn_options().service_tier
        }
    }

    fn speed_change_note(&self, speed: CodexSpeed) -> String {
        let next_turn = !self.new_composer() && (self.is_selected_busy()
            || self.displayed_key().is_some_and(|key| self.refresh.reconnecting.contains_key(&key)));
        format!("{}速度を{}にしました", if next_turn { "次のターンの" } else { "" }, speed.label())
    }

    pub(in crate::root) fn toggle_or_set_fast_speed(&mut self, args: &str) -> Result<(), String> {
        let model = self.current_model().ok_or("モデルを選んでください")?;
        if model.service_tiers.is_empty() { return Err("このモデルは速度の切り替えに対応していません".into()); }
        let current = self.chosen_speed().unwrap_or(CodexSpeed::Normal);
        let next = match args.trim() {
            "" => if current == CodexSpeed::Normal {
                if model.service_tiers.contains(&CodexSpeed::Priority) { CodexSpeed::Priority }
                else if model.service_tiers.contains(&CodexSpeed::Ultrafast) { CodexSpeed::Ultrafast }
                else { return Err("このモデルは速度の切り替えに対応していません".into()); }
            } else { CodexSpeed::Normal },
            "normal" | "off" => CodexSpeed::Normal,
            "fast" | "on" => CodexSpeed::Priority,
            "ultrafast" => CodexSpeed::Ultrafast,
            _ => return Err("速度は normal / fast / ultrafast から選んでください".into()),
        };
        if next != CodexSpeed::Normal && !model.service_tiers.contains(&next) { return Err("この速度はこのモデルで使えません".into()); }
        if self.new_composer() { self.composer.service_tier = Some(next); }
        else if let Some(key) = self.displayed_key() {
            self.save_thread_speed(self.active_switch_key(&key).clone(), next);
        }
        if self.new_composer() { self.remember_fresh_choice(); }
        let note = self.speed_change_note(next);
        self.fill.note(note);
        Ok(())
    }

    pub(super) fn fresh_speed(&self) -> Option<CodexSpeed> {
        if self.composer_provider()?.as_str() != "codex" { return None }
        let model = self.current_model()?;
        if model.service_tiers.is_empty() { return None }
        Some(self.chosen_speed().filter(|speed| model.service_tiers.contains(speed)).unwrap_or(CodexSpeed::Normal))
    }

    pub(super) fn save_thread_speed(&mut self, key: ThreadKey, speed: CodexSpeed) {
        let meta = self.sidebar.store.threads.entry(key).or_default();
        if meta.service_tier != Some(speed) {
            meta.service_tier = Some(speed);
            self.sidebar.persist_now();
        }
    }

    pub(super) fn pick_speed(&mut self, index: usize, row: &ModelRow, speed: CodexSpeed) {
        if row.provider.as_str() != "codex" || row.model.service_tiers.is_empty()
            || (speed != CodexSpeed::Normal && !row.model.service_tiers.contains(&speed)) {
            return;
        }
        if self.activate_model_row(index, PickerRow::Model(row.clone())) {
            if self.new_composer() {
                self.composer.service_tier = Some(speed);
                self.remember_fresh_choice();
            } else if let Some(key) = self.displayed_key() {
                self.save_thread_speed(self.active_switch_key(&key).clone(), speed);
            }
            let note = self.speed_change_note(speed);
            self.fill.note(note);
        }
    }

    pub(super) fn set_ultracode(&mut self, on: bool) {
        if self.new_composer() {
            self.composer.ultracode = on;
            self.remember_fresh_choice();
        } else if self.live_model_options_supported() {
            if let Some(key) = self.displayed_key() {
                self.save_thread_ultracode(self.active_switch_key(&key).clone(), on);
            }
        }
    }

    pub(super) fn save_thread_ultracode(&mut self, key: ThreadKey, on: bool) {
        if let Some(options) = self.turn_options.get_mut(&key) {
            options.ultracode = Some(on);
        }
        let meta = self.sidebar.store.threads.entry(key).or_default();
        if meta.ultracode != Some(on) {
            meta.ultracode = Some(on);
            self.sidebar.persist_now();
        }
    }

    /// 新しいスレッドの最初の送信で付ける ultracode。
    pub(super) fn fresh_ultracode(&self) -> Option<bool> {
        (self.composer.ultracode && self.ultracode_available()).then_some(true)
    }

    /// 送信欄に出す思考量。未指定でプロバイダーの既定が不明なら空文字（段を出さない）。
    pub(in crate::root) fn displayed_effort(&self) -> Option<String> {
        self.current_effort().or_else(|| (!self.effort_levels().is_empty()).then(String::new))
    }

    pub fn current_permission(&self) -> PermissionMode {
        if self.new_composer() {
            return self.project_permission().unwrap_or_else(|| self.composer.permission.clone());
        }
        if self.displayed_key().is_none() {
            return self.composer.permission.clone();
        }
        if self.remote_selected.is_none() {
            if let Some(session) = self.list.selected_session()
                .filter(|session| self.displayed_key().as_ref() == Some(&ThreadKey::of(session)))
            {
                let permission = self.session_permission(self.active_switch_session(session));
                return self.pending_provider_switch().map_or_else(|| permission.clone(), |pending| self.switch_permission(pending, permission.clone()));
            }
        }
        self.composer_turn_options().permission_mode.unwrap_or(PermissionMode::Supervised)
    }

    pub(crate) fn composer_permissions(&self) -> Vec<PermissionMode> {
        let declared = self
            .composer_provider()
            .and_then(|id| hisyocode_core::providers::mode_filter::declared_for(id.as_str()));
        hisyocode_core::providers::mode_filter::allowed(declared.as_deref())
    }

    fn slash_permission_target(&self) -> Option<&(ThreadKey, ProviderId, PermissionMode)> {
        self.picker.slash_permission.as_ref().filter(|_| self.composer_menu == Some(ComposerMenu::Approval))
    }

    pub(super) fn permission_menu_provider(&self) -> Option<ProviderId> {
        self.slash_permission_target().map(|(_, provider, _)| provider.clone())
            .or_else(|| self.composer_provider())
    }

    pub(super) fn permission_menu_modes(&self) -> Vec<PermissionMode> {
        let declared = self.permission_menu_provider()
            .and_then(|provider| hisyocode_core::providers::mode_filter::declared_for(provider.as_str()));
        hisyocode_core::providers::mode_filter::allowed(declared.as_deref())
    }

    pub(super) fn permission_menu_current(&self) -> PermissionMode {
        self.slash_permission_target().map_or_else(|| self.current_permission(), |(_, _, mode)| mode.clone())
    }

    pub(super) fn permission_menu_enabled(&self) -> bool {
        self.slash_permission_target().map_or_else(|| self.can_change_permission(), |(_, provider, _)| {
            hisyocode_core::providers::mode_filter::declared_for(provider.as_str()).is_some()
        })
    }

    pub(in crate::root) fn open_slash_permissions(&mut self) {
        let target = self.displayed_key().zip(self.composer_provider())
            .map(|(key, provider)| (key, provider, self.current_permission()));
        self.focus_composer();
        self.toggle_composer_menu(ComposerMenu::Approval);
        self.picker.slash_permission = target;
    }

    pub(super) fn pick_composer_permission(&mut self, mode: PermissionMode) {
        if let Some((key, provider, _)) = self.slash_permission_target().cloned() {
            if self.permission_menu_enabled() && self.permission_menu_modes().contains(&mode) {
                self.set_thread_permission(key, Some(provider), mode);
            }
        } else {
            self.set_composer_permission(mode);
        }
    }

    pub(super) fn can_change_permission(&self) -> bool {
        self.new_composer()
            || self
                .thread_provider_location()
                .is_some_and(|(id, _)| hisyocode_core::providers::mode_filter::declared_for(id.as_str()).is_some())
    }

    pub(crate) fn set_composer_permission(&mut self, mode: PermissionMode) {
        if self.new_composer() {
            self.remember_permission(self.fresh_permission_provider(), &mode);
            self.composer.permission = mode;
            self.new_thread.permission_overridden = true;
            self.new_thread.waiting_default_permission = false;
            self.remember_fresh_choice();
            return;
        }
        if !self.can_change_permission() || !self.composer_permissions().contains(&mode) {
            return;
        }
        let Some(key) = self.displayed_key() else { return; };
        self.set_thread_permission(key, self.composer_provider(), mode);
    }

    fn set_thread_permission(&mut self, key: ThreadKey, provider: Option<ProviderId>, mode: PermissionMode) {
        if self.pending_provider_switch_for(&key).is_some() {
            self.remember_permission(provider, &mode);
            return;
        }
        let active = if let Some((remote, id)) = self.remote_conversation(&key) {
            remote.panel.thread_info(id.as_str())
                .filter(|thread| !thread.status.is_exited())
                .map(|thread| (remote.panel.client(), thread.thread_id.clone()))
        } else {
            self.sidebar_session(&key).and_then(|session| self.live.thread_info(self.active_switch_thread_id(session)))
                .filter(|thread| !thread.status.is_exited())
                .map(|thread| (self.live.client(), thread.thread_id.clone()))
        };
        let key = self.active_switch_key(&key).clone();
        // Save the user's choice even if the current connection drops before it applies.
        self.remember_permission(provider, &mode);
        self.save_thread_permission(key.clone(), mode.clone());
        if let Some((agent, thread)) = active {
            let owner = Some(key);
            if let Err(error) = self.queue_thread_remote(owner.clone(), move || {
                agent.set_permission_mode(&thread, &mode)?;
                Ok(Box::new(|_| Ok(())))
            }) {
                let _ = self.thread_failed(owner, error);
            }
        }
    }

    fn project_permission(&self) -> Option<PermissionMode> {
        if self.new_thread.permission_overridden || self.new_thread.remote.is_some()
            || self.new_thread.cwd.trim().is_empty()
        {
            return None;
        }
        let path = Self::local_settings_path(std::path::Path::new(&self.new_thread.cwd), &self.composer_location())?;
        hisyocode_core::project::project_meta::get(&self.frame_data().projects, &path)?
            .default_permission.clone().filter(|mode| self.composer_permissions().contains(mode))
    }

    fn fresh_permission_provider(&self) -> Option<ProviderId> {
        self.composer_provider().or_else(|| self.new_thread.provider.clone())
    }

    /// 選んだ承認方法を、そのプロバイダーの新規スレッドの初期値として覚える。
    pub(in crate::root) fn remember_permission(&mut self, provider: Option<ProviderId>, mode: &PermissionMode) {
        let Some(provider) = provider else { return; };
        if self.fill.prefs.remember_permission(provider.as_str(), mode.clone()) && self.desktop_services {
            if let Err(error) = self.save_ui_preferences() {
                self.last_error = Some(error);
            }
        }
    }

    /// 新規スレッドは、そのプロバイダーで最後に選んだ承認方法から始める。
    pub(super) fn restore_last_permission(&mut self) -> bool {
        let provider = self.fresh_permission_provider();
        if let Some(mode) = provider.and_then(|provider| self.fill.prefs.picked_permission(provider.as_str())) {
            self.composer.permission = mode;
            true
        } else {
            false
        }
    }

    pub(in crate::root) fn sync_fresh_provider_permission(&mut self) {
        if self.restore_last_permission() { return; }
        let permissions = self.composer_permissions();
        if self.new_thread.remote.is_some() {
            if !permissions.contains(&self.composer.permission) {
                self.composer.permission = permissions.first().cloned().unwrap_or(PermissionMode::Supervised);
            }
            return;
        }
        let defaults = self.frame_data().defaults.clone();
        let default = (!defaults.permission.is_empty()).then(|| defaults.permission_mode())
            .or_else(|| self.frame_data().default_permission.clone())
            .filter(|mode| permissions.contains(mode));
        self.composer.permission = default
            .or_else(|| permissions.first().cloned())
            .unwrap_or(PermissionMode::Supervised);
    }

    pub(in crate::root) fn saved_thread_permission(&self, key: &ThreadKey) -> Option<PermissionMode> {
        self.sidebar.store.threads.get(key)?.permission_mode.clone()
    }

    pub(in crate::root) fn save_thread_permission(&mut self, key: ThreadKey, mode: PermissionMode) {
        let now = self.sidebar.now_ms;
        let meta = self.sidebar.store.threads.entry(key).or_default();
        if meta.permission_mode.as_ref() != Some(&mode) {
            meta.permission_mode = Some(mode);
            meta.changed_at = now;
            self.sidebar.persist_now();
        }
    }

    pub(in crate::root) fn mark_side_thread(&mut self, key: ThreadKey, side: bool) {
        let now = self.sidebar.now_ms;
        let meta = self.sidebar.store.threads.entry(key).or_default();
        if meta.side_session != side {
            meta.side_session = side;
            meta.changed_at = now;
            self.sidebar.persist_now();
        }
    }

    pub(in crate::root) fn save_thread_model_effort(&mut self, key: ThreadKey, model: Option<String>, effort: Option<String>) {
        let meta = self.sidebar.store.threads.entry(key).or_default();
        if meta.model_override != model || meta.effort != effort {
            meta.model_override = model;
            meta.effort = effort;
            self.sidebar.persist_now();
        }
    }

    pub(super) fn set_effort(&mut self, effort: String) {
        if !self.new_composer() && !self.live_model_options_supported() {
            return;
        }
        if self.new_composer() {
            self.composer.effort = Some(parse_reasoning_effort(effort));
            self.remember_fresh_choice();
        } else if let Some(key) = self.displayed_key() {
            let key = self.active_switch_key(&key).clone();
            let model = self.thread_turn_options(&key).model;
            self.save_thread_model_effort(key.clone(), model.clone(), Some(effort.clone()));
            let options = self.turn_options.entry(key).or_default();
            options.model = model;
            options.effort = Some(effort);
        }
    }

    /// 今のモデルの項目を替える。`model` は項目つきの ID。
    pub(super) fn set_model_options(&mut self, model: String) {
        if self.new_composer() {
            self.composer.set_model(Some(model));
            self.remember_fresh_choice();
        } else if let Some(key) = self.displayed_key() {
            let key = self.active_switch_key(&key).clone();
            let effort = self.current_effort();
            self.save_thread_model_effort(key.clone(), Some(model.clone()), effort.clone());
            let options = self.turn_options.entry(key).or_default();
            options.model = Some(model);
            options.effort = effort;
        }
    }

    pub(crate) fn cycle_picker_effort(&mut self) -> Result<(), String> {
        let levels = self.effort_levels();
        let next = self
            .current_effort()
            .and_then(|current| levels.iter().position(|level| *level == current))
            .map_or(0, |index| (index + 1) % levels.len());
        if let Some(effort) = levels.get(next).cloned() {
            self.set_effort(effort);
        }
        Ok(())
    }

    /// いま選んでいる設定を、名前を付けたプリセットにする。
    pub(crate) fn preset_from_choice(&self, name: &str) -> hisyocode_core::settings::presets::Preset {
        let speed = self.fresh_speed().or(self.composer.service_tier);
        hisyocode_core::settings::presets::Preset {
            name: name.into(),
            cwd: self.active_cwd().map(|path| path.display().to_string()).unwrap_or_default(),
            provider: self.composer_provider().map(|id| id.0).unwrap_or_default(),
            model: self.current_model_id().unwrap_or_default(),
            effort: self.chosen_effort().unwrap_or_default(),
            speed: speed.map(|speed| format!("{speed:?}").to_ascii_lowercase()).unwrap_or_default(),
            permission: format!("{:?}", self.current_permission()).to_ascii_lowercase(),
            instructions: String::new(),
        }
    }

    /// 新しいスレッドの入力欄へプリセットの設定を一度に反映する。
    pub(crate) fn apply_preset_choice(&mut self, preset: &hisyocode_core::settings::presets::Preset) {
        self.new_thread.link_provider = false;
        self.new_thread.link_model = false;
        if !preset.cwd.is_empty() {
            let _ = hisyocode_core::settings::presets::touch_folder(&hisyocode_core::sys::home_dir(), &preset.cwd);
            self.set_fresh_folder(preset.cwd.clone());
        }
        if !preset.provider.is_empty() && self.composer_provider().map(|id| id.0) != Some(preset.provider.clone()) {
            let provider = ProviderId(preset.provider.clone());
            self.new_thread.account_profile = self.new_thread.provider_accounts.get(provider.as_str()).cloned().flatten();
            self.new_thread.provider = Some(provider);
            self.new_thread.permission_overridden = false;
        }
        self.composer.set_model((!preset.model.is_empty()).then(|| preset.model.clone()));
        self.composer.effort = (!preset.effort.is_empty()).then(|| parse_reasoning_effort(preset.effort.clone()));
        self.composer.service_tier = match preset.speed.as_str() {
            "normal" => Some(CodexSpeed::Normal),
            "priority" => Some(CodexSpeed::Priority),
            "ultrafast" => Some(CodexSpeed::Ultrafast),
            _ => None,
        };
        let permission = match preset.permission.as_str() {
            "autoedits" => Some(PermissionMode::AutoEdits),
            "autoreview" => Some(PermissionMode::AutoReview),
            "auto" => Some(PermissionMode::Auto),
            "fullaccess" => Some(PermissionMode::FullAccess),
            "supervised" => Some(PermissionMode::Supervised),
            _ => None,
        };
        if let Some(mode) = permission.filter(|mode| self.composer_permissions().contains(mode)) {
            self.new_thread.permission_overridden = true;
            self.composer.permission = mode;
        }
        if !preset.instructions.is_empty() {
            let draft = self.composer.draft.trim_end();
            let text = if draft.is_empty() {
                preset.instructions.clone()
            } else {
                format!("{}\n{draft}", preset.instructions)
            };
            self.composer.set_draft(text);
        }
        self.remember_fresh_choice();
    }

    pub(super) fn remember_fresh_choice(&mut self) {
        let choice = hisyocode_core::ui_prefs::NewThreadChoice {
            account_profile: self.new_thread.account_profile.clone(),
            location: self.composer_location(),
            remote: self.new_thread.remote.clone(),
            provider: self.composer_provider().or_else(|| self.new_thread.provider.clone()),
            model: self.composer.model.clone(),
            effort: self.composer.effort.as_ref().map(reasoning_effort_id),
            service_tier: self.composer.service_tier,
            ultracode: self.composer.ultracode,
            permission: self.composer.permission.clone(),
        };
        if self.fill.prefs.new_thread.as_ref() == Some(&choice) { return; }
        self.fill.prefs.new_thread = Some(choice);
        if self.desktop_services {
            if let Err(error) = self.save_ui_preferences() {
                self.last_error = Some(error);
            }
        }
    }
}

fn reasoning_effort_id(effort: &hisyocode_core::session::ReasoningEffort) -> String {
    use hisyocode_core::session::ReasoningEffort::*;
    match effort {
        Minimal => "minimal",
        Low => "low",
        Medium => "medium",
        High => "high",
        XHigh => "xhigh",
        Other(value) => value,
    }
    .to_string()
}

pub(crate) fn parse_reasoning_effort(effort: String) -> hisyocode_core::session::ReasoningEffort {
    use hisyocode_core::session::ReasoningEffort::*;
    match effort.as_str() {
        "minimal" => Minimal,
        "low" => Low,
        "medium" => Medium,
        "high" => High,
        "xhigh" => XHigh,
        _ => Other(effort),
    }
}

/// Claude CLI の ultracode は xhigh + ワークフローなので、xhigh を使えるモデルだけで切り替えられる。
pub(in crate::root) fn supports_ultracode(provider: &str, model: &Model) -> bool {
    provider == "claude" && model.efforts.iter().any(|level| level == "xhigh")
}
