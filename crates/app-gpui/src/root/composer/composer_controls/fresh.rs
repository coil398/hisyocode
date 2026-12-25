use super::*;

impl RootView {
    pub(crate) fn open_new_thread(&mut self) -> Result<(), String> {
        self.pending_deep_link = None;
        self.claim_thread_draft();
        self.usage_page.open = false;
        // 開始中はその画面のまま待つ。エラーではない。
        if self.fresh_starting {
            return Ok(());
        }
        self.leave_plugin();
        if self.new_thread.open {
            self.close_overlays();
            self.focus_composer();
            return Ok(());
        }
        self.attachment_jobs.reset();
        self.selection_revision += 1;
        self.refresh.live_select = None;
        self.cancel_queue_edit();
        self.close_overlays();
        self.find.close();
        if self.empty_composer() {
            self.sync_empty_composer();
            self.new_thread.open = true;
            self.apply_fresh_defaults();
        } else {
            self.prepare_fresh_context(true);
        }
        self.sync_thread_draft();
        self.repo_message = None;
        self.focus_composer();
        Ok(())
    }

    pub(in crate::root) fn open_link_draft(&mut self, draft: &deep_link::Draft, remote: Option<String>) -> Result<(), String> {
        let panel = remote.as_ref().and_then(|id| self.remotes.iter().find(|peer| peer.remote.id == *id));
        let provider = draft.provider.as_ref().map(|provider| {
            let known = hisyocode_core::providers::provider_status::providers().any(|(name, kind)| {
                use hisyocode_core::providers::provider_login::ProviderLogin;
                match kind {
                    ProviderLogin::Agy => provider == "agy",
                    ProviderLogin::Sakana => provider == "sakana",
                    _ => name.eq_ignore_ascii_case(provider),
                }
            }) || panel.map_or(&self.live, |peer| &peer.panel).providers.iter().any(|p| p.id.as_str() == provider);
            known.then(|| ProviderId(provider.clone())).ok_or("指定された AI が見つかりませんでした")
        }).transpose()?;
        let explicit_target = remote.is_some() || draft.location.is_some() || draft.cwd.is_some();
        let location = draft.location.clone().unwrap_or_default();
        const FOLDER_ERROR: &str = "指定された作業フォルダを開けませんでした";
        let remote_folder = panel.zip(draft.cwd.clone()).map(|(peer, cwd)| (peer.agent(), cwd));
        if remote.is_none() {
            use hisyocode_core::agent::location::{HostOs, location_cwd, validate_location, windows_view};

            let host = HostOs::current();
            validate_location(&location, host).map_err(|_| "指定された実行場所を開けませんでした")?;
            if let Some(cwd) = &draft.cwd {
                let path = match &location {
                    Location::Native => PathBuf::from(cwd),
                    Location::Wsl { distro } => {
                        let linux = location_cwd(cwd, &location, host).map_err(|_| FOLDER_ERROR)?;
                        PathBuf::from(windows_view(&linux, distro).map_err(|_| FOLDER_ERROR)?)
                    }
                };
                if !path.is_absolute() || !path.is_dir() {
                    return Err(FOLDER_ERROR.into());
                }
            }
        }

        self.leave_fullscreen_terminal();
        self.close_settings();
        self.open_new_thread()?;
        self.attachment_jobs.reset();
        if explicit_target {
            self.set_fresh_target(remote, location.clone());
        }
        if let Some(cwd) = &draft.cwd {
            self.set_fresh_folder(cwd.clone());
        }
        if let Some(provider) = provider {
            if self.new_thread.provider.as_ref() != Some(&provider) {
                let location = self.composer_location();
                self.new_thread.account_profile = if let Some(account) = self.new_thread.provider_accounts.get(provider.as_str()) {
                    account.clone()
                } else if provider.as_str() == "claude" {
                    self.fresh_claude_account()
                } else if self.new_thread.remote.is_none() {
                    hisyocode_core::providers::account_profiles::launch_choice_from(
                        &self.frame_data().defaults.clone(),
                        &self.fill.prefs,
                        &hisyocode_core::providers::account_profiles::last_launches(&self.refresh_home()),
                        provider.as_str(),
                        &location,
                    )
                } else {
                    None
                };
                self.composer.set_model(None);
                self.composer.effort = None;
                self.composer.service_tier = None;
            }
            self.new_thread.provider = Some(provider);
            self.new_thread.link_provider = true;
        }
        if let Some(model) = &draft.model {
            self.composer.set_model(Some(model.clone()));
            self.new_thread.link_model = self.composer.model.is_some();
        }

        if !self.composer.draft.trim().is_empty() || !self.composer.attachments.is_empty() {
            self.composer.stash_prompt()?;
        }
        self.composer.attachments.clear();
        self.composer.reply = None;
        let text = match (&draft.pr, &draft.prompt) {
            (Some(pr), Some(prompt)) if !prompt.is_empty() => format!("{pr}\n\n{prompt}"),
            (Some(pr), _) => pr.clone(),
            (None, prompt) => prompt.clone().unwrap_or_default(),
        };
        self.composer.set_draft(text);
        self.reset_composer_input();
        self.show_conversation();
        if let Some((agent, cwd)) = remote_folder {
            self.manual_command("link.checkFolder", move || {
                agent.folders(&location, Some(&cwd))
                    .map(|listing| listing.is_some())
                    .map_err(|_| FOLDER_ERROR.into())
            }, |_, exists| if exists { Ok(()) } else { Err(FOLDER_ERROR.into()) })?;
        }
        Ok(())
    }

    pub(super) fn prepare_fresh_context(&mut self, open: bool) {
        let remote = self.selected_remote();
        let target = self.thread_provider_location();
        let previous_composer = self.composer.clone();
        let old_model = self.current_model_id();
        let old_effort = self.chosen_effort();
        let mut remote_id = remote.map(|(remote, _)| remote.remote.id.clone());
        let panel = remote.map_or(&self.live, |(remote, _)| &remote.panel);
        let mut location = target.as_ref().map_or_else(|| panel.selected_location(), |(_, place)| place.clone());
        let mut provider = target.map(|(provider, _)| provider).or_else(|| panel.selected_provider_id());
        let mut cwd = if let Some((remote, id)) = remote {
            remote.session(id).and_then(|session| session.cwd.as_ref())
                .map(|path| path.display().to_string()).unwrap_or_default()
        } else {
            self.list.selected_session().and_then(|session| session.cwd.as_ref())
                .map_or_else(|| self.live.cwd.clone(), |path| path.display().to_string())
        };
        if hisyocode_core::git::worktrees::is_scratch_path_str(&cwd) {
            cwd.clear();
        }
        let prefs = &self.fill.prefs;
        let saved = prefs.new_thread.as_ref();
        let last_place = saved.map(|last| (last.remote.as_deref(), &last.location))
            .or_else(|| prefs.last_folder.as_ref().map(|last| (last.remote.as_deref(), &last.location)));
        let mut use_saved_model = false;
        if let Some((host, place)) = last_place {
            if host.is_none_or(|id| self.remotes.iter().any(|remote| remote.remote.id == id)) {
                if remote_id.as_deref() != host || &location != place { cwd.clear(); }
                location = place.clone();
                remote_id = host.map(str::to_owned);
                use_saved_model = saved.is_some();
                if let Some(last) = prefs.last_folder.as_ref().filter(|last| {
                    last.remote.as_deref() == host
                        && &last.location == place && !hisyocode_core::git::worktrees::is_scratch_path_str(&last.cwd)
                }) {
                    cwd.clone_from(&last.cwd);
                }
            }
        }
        let default_permission = self.frame_data().default_permission.clone();
        let waiting_default_permission = remote_id.is_none() && default_permission.is_none();
        let (model, effort, permission) = if let Some(saved) = saved.filter(|_| use_saved_model) {
            provider = saved.provider.clone();
            (saved.model.clone(), saved.effort.clone(), saved.permission.clone())
        } else {
            (old_model, old_effort, default_permission.unwrap_or(PermissionMode::Supervised))
        };
        let account_profile = saved.filter(|_| use_saved_model).and_then(|choice| choice.account_profile.clone());
        let speed = saved.filter(|_| use_saved_model).and_then(|choice| choice.service_tier);
        let mut provider_accounts = BTreeMap::new();
        if let Some(provider) = provider.as_ref() {
            provider_accounts.insert(provider.0.clone(), account_profile.clone());
        }
        let ultracode = saved.filter(|_| use_saved_model).map_or(self.composer.ultracode, |choice| choice.ultracode);
        self.new_thread = FreshThread {
            account_profile,
            provider_accounts,
            project: saved.filter(|_| remote_id.is_none()).and_then(|choice| choice.project.clone()),
            open, cwd, provider: provider.clone(), location, remote: remote_id,
            previous_composer: open.then_some(previous_composer), empty_initialized: !open,
            waiting_default_permission,
            ..FreshThread::default()
        };
        self.composer.set_model(model);
        self.composer.effort = effort.map(parse_reasoning_effort);
        self.composer.service_tier = speed;
        self.composer.ultracode = ultracode;
        self.composer.permission = permission;
        self.apply_fresh_defaults();
    }

    pub(super) fn fresh_claude_account(&self) -> Option<String> {
        self.new_thread.remote.is_none().then(|| hisyocode_core::providers::account_profiles::last_claude(
            &self.refresh_home(), &self.composer_location(),
        )).flatten()
    }

    pub(super) fn apply_fresh_defaults(&mut self) {
        let restored = self.restore_last_permission();
        if self.new_thread.remote.is_some() { return; }
        let defaults = self.frame_data().defaults.clone();
        let permission = (!defaults.permission.is_empty())
            .then(|| defaults.permission_mode())
            .or_else(|| self.frame_data().default_permission.clone());
        let provider = self.composer_provider();
        let choice = provider.as_ref().map(|provider| defaults.provider(provider.as_str(), &self.models));
        if !restored {
            if let Some(permission) = permission.filter(|mode| self.composer_permissions().contains(mode)) {
                self.composer.permission = permission;
            }
        }
        if let Some(choice) = choice {
            if let Some(model) = choice.model {
                self.composer.set_model((!model.is_empty()).then_some(model));
            }
            if let Some(effort) = choice.effort {
                self.composer.effort = (!effort.is_empty()).then(|| parse_reasoning_effort(effort));
            }
            if self.composer_provider().is_some_and(|id| id.as_str() == "claude") {
                self.new_thread.account_profile = self.fresh_claude_account();
            } else if self.new_thread.remote.is_none() && self.composer_location() == Location::Native {
                if let Some(provider) = provider {
                    self.new_thread.account_profile = hisyocode_core::providers::account_profiles::launch_choice_from(
                        &defaults, &self.fill.prefs,
                        &hisyocode_core::providers::account_profiles::last_launches(&self.refresh_home()),
                        provider.as_str(), &self.composer_location(),
                    );
                }
            }
        }
    }

    pub(in crate::root) fn open_project_thread(&mut self, id: hisyocode_core::project::work_split::UuidString) -> Result<(), String> {
        let folder = self.agent_projects.get(&id).and_then(|project| project.local_folders().next()).cloned();
        self.open_new_thread()?;
        if let Some(folder) = folder {
            self.set_fresh_target(None, folder.location);
            self.set_fresh_folder(folder.path);
        } else if self.new_thread.remote.is_some() {
            self.set_fresh_target(None, Location::Native);
        }
        self.apply_fresh_defaults();
        self.select_fresh_project(Some(id), true);
        Ok(())
    }

    pub(in crate::root) fn select_fresh_project(
        &mut self, project: Option<hisyocode_core::project::work_split::UuidString>, coordinator: bool,
    ) {
        self.new_thread.project = project;
        self.new_thread.ordinary = !coordinator;
        self.remember_fresh_choice();
        self.focus_composer();
    }

    pub(in crate::root) fn open_workspace_thread(&mut self, id: u64) -> Result<(), String> {
        let workspace = self.workspaces.get(id).cloned().ok_or("ワークスペースが見つかりません")?;
        if workspace.remote.as_ref().is_some_and(|id| !self.remotes.iter().any(|remote| &remote.remote.id == id)) {
            return Err("つないだ PC が見つかりません".into());
        }
        self.open_new_thread()?;
        let saved = self.fill.prefs.new_thread.clone();
        self.set_fresh_target(workspace.remote, workspace.location);
        self.set_fresh_folder(workspace.folder);
        if let Some(saved) = saved {
            let usable = saved.provider.as_ref().is_some_and(|id| self.composer_provider_tabs().iter()
                .any(|tab| &tab.id == id && tab.disabled.is_none()));
            if usable || saved.remote == self.new_thread.remote && saved.location == self.composer_location() {
                if saved.remote == self.new_thread.remote && saved.location == self.composer_location() {
                    self.new_thread.account_profile = saved.account_profile;
                }
                self.new_thread.provider = saved.provider;
                self.composer.set_model(saved.model.filter(|id| self.current_model_exists(id)));
                self.composer.effort = saved.effort.map(parse_reasoning_effort);
                self.composer.service_tier = saved.service_tier;
                self.composer.ultracode = saved.ultracode;
                self.composer.permission = saved.permission;
            }
        }
        self.new_thread.workspace = Some(id);
        self.new_thread.project = None;
        self.new_thread.ordinary = false;
        self.apply_fresh_defaults();
        self.remember_fresh_folder();
        Ok(())
    }

    pub(crate) fn close_new_thread(&mut self) {
        self.claim_thread_draft();
        self.attachment_jobs.reset();
        if self.new_thread.open {
            self.selection_revision += 1;
        }
        if let Some(mut previous) = self.new_thread.previous_composer.take() {
            // 下書きはスレッドごとに入れ替えるので、ここでは設定だけを戻す。
            previous.set_draft(std::mem::take(&mut self.composer.draft));
            previous.attachments = std::mem::take(&mut self.composer.attachments);
            previous.set_prompt_stashes(self.composer.take_prompt_stashes());
            self.composer = previous;
        }
        self.new_thread.open = false;
        self.new_thread.ordinary = false;
        self.new_thread.waiting_default_permission = false;
        self.sync_thread_draft();
        if let Some(key) = self.displayed_key() {
            self.restore_failed_fresh_draft(&key);
        }
        self.focus_composer();
    }

    pub(crate) fn set_fresh_folder(&mut self, folder: String) {
        let previous = self.composer_provider();
        if self.new_thread.cwd != folder {
            self.new_thread.permission_overridden = false;
            self.new_thread.workspace = self.new_thread.workspace.filter(|&id| {
                self.workspaces.get(id).is_some_and(|workspace| {
                    workspace.folders().any(|path| same_folder(path, &folder, &workspace.location))
                })
            });
            self.new_thread.worktree = None;
            self.new_thread.worktree_base = None;
            self.new_thread.worktree_branch = None;
        }
        self.new_thread.cwd = folder;
        self.remember_fresh_folder();
        if self.composer_provider() != previous {
            self.new_thread.account_profile = if self.composer_provider().is_some_and(|id| id.as_str() == "claude") {
                self.fresh_claude_account()
            } else {
                None
            };
            self.composer.set_model(None);
            self.composer.effort = None;
            self.sync_fresh_provider_permission();
        }
    }

    pub(super) fn remember_fresh_folder(&mut self) {
        if self.new_thread.cwd.trim().is_empty()
            || hisyocode_core::git::worktrees::is_scratch_path_str(&self.new_thread.cwd)
        {
            return;
        }
        let folder = hisyocode_core::ui_prefs::FolderChoice {
            cwd: self.new_thread.cwd.clone(),
            location: self.composer_location(),
            remote: self.new_thread.remote.clone(),
        };
        if self.fill.prefs.last_folder.as_ref() != Some(&folder) {
            self.fill.prefs.last_folder = Some(folder);
            if self.desktop_services {
                if let Err(error) = self.save_ui_preferences() {
                    self.last_error = Some(error);
                }
            }
        }
    }

    pub(in crate::root) fn set_fresh_location(&mut self, remote: Option<String>, location: Location) {
        let from_model = self.composer_menu == Some(ComposerMenu::Model);
        if from_model && !self.new_composer() {
            if let Err(error) = self.open_new_thread() {
                self.last_error = Some(error);
                return;
            }
            self.toggle_composer_menu(ComposerMenu::Model);
        }
        self.set_fresh_target(remote, location);
        self.remember_fresh_choice();
        if from_model {
            self.picker.location_open = false;
            self.browse_provider(self.composer_provider());
            self.picker.favorites = false;
            self.picker.expanded.clear();
        } else {
            self.focus_composer();
        }
    }

    pub(in crate::root) fn current_model_exists(&self, id: &str) -> bool {
        self.new_thread.provider.as_ref().and_then(|provider| self.composer_catalog().get(provider.as_str(), &self.composer_location()))
            .is_none_or(|entry| entry.state == model_catalog::ModelState::Loading
                || entry.models.iter().any(|model| model.matches_id(id)))
    }

    pub(super) fn set_fresh_target(&mut self, remote: Option<String>, location: Location) {
        if self.new_thread.remote != remote
            || self.new_thread.location != location
            || self.composer_location() != location
        {
            let provider = self.composer_provider().or_else(|| self.new_thread.provider.clone());
            self.new_thread.workspace = None;
            self.new_thread.account_profile = None;
            self.new_thread.provider_accounts.clear();
            if remote.is_some() {
                self.new_thread.project = None;
                self.new_thread.ordinary = false;
            }
            self.new_thread.remote = remote;
            self.new_thread.location = location;
            self.new_thread.provider = provider;
            let target = self.composer_location();
            if self.composer_provider().is_some_and(|id| id.as_str() == "claude") {
                self.new_thread.account_profile = self.fresh_claude_account();
            }
            let recent = self.fill.prefs.last_folder.as_ref()
                .filter(|last| last.remote == self.new_thread.remote && last.location == target);
            self.new_thread.cwd = recent.map(|last| last.cwd.clone()).unwrap_or_default();
            self.new_thread.worktree = None;
            self.new_thread.worktree_base = None;
            self.new_thread.worktree_branch = None;
            if self.composer_provider().as_ref() != self.new_thread.provider.as_ref()
                || self.composer.model.as_deref().is_some_and(|id| !self.current_model_exists(id)) {
                self.composer.set_model(None);
                self.composer.effort = None;
            }
            if let Some(remote) = self.remotes.iter_mut().find(|r| Some(&r.remote.id) == self.new_thread.remote.as_ref()) {
                remote.refresh_models();
            } else {
                model_catalog::request_refresh(false);
            }
            self.new_thread.permission_overridden = false;
        }
    }

    pub(in crate::root) fn composer_additional_folders(&self, provider: &ProviderId, cwd: &str) -> Vec<String> {
        self.current_workspace()
            .filter(|_| hisyocode_core::project::workspaces::supports_additional_folders(&provider.0))
            .map(|workspace| workspace.folders()
                .filter(|folder| !same_folder(folder, cwd, &workspace.location))
                .map(str::to_owned)
                .collect())
            .unwrap_or_default()
    }

    pub(super) fn render_workspace_folder_notice(&self, theme: Theme) -> Option<impl IntoElement> {
        let workspace = self.workspaces.get(self.new_thread.workspace?)?;
        let provider = self.composer_provider()?;
        if workspace.additional_folders.is_empty()
            || hisyocode_core::project::workspaces::supports_additional_folders(provider.as_str())
        {
            return None;
        }
        Some(crate::ui::error_banner_shell(theme)
            .id("workspace-folder-notice")
            .debug_selector(|| "workspace-folder-notice".into())
            .child(format!("{} は追加フォルダに未対応", crate::live::provider_label(provider.as_str()))))
    }

    pub(super) fn fresh_start_params(&self) -> Result<(ProviderId, StartParams), String> {
        let cwd = self.new_thread.cwd.trim();
        if cwd.is_empty() && !self.can_start_scratch_thread() {
            return Err("フォルダを選んでください".into());
        }
        if self.new_thread.remote.is_some()
            && !self.fresh_remote().is_some_and(RemotePanel::connected)
        {
            return Err("つながりません".into());
        }
        let provider = self
            .composer_provider()
            .ok_or("選べるプロバイダーがありません")?;
        let selected_permission = self.current_permission();
        let permission = self
            .composer_permissions()
            .into_iter()
            .find(|mode| *mode == selected_permission)
            .unwrap_or(PermissionMode::Supervised);
        let speed = self.fresh_speed();
        let mut model = self.composer.model.clone()
            .filter(|id| self.new_thread.link_model || self.current_model_exists(id));
        if model.is_none() && speed.and_then(CodexSpeed::tier_id).is_some() {
            model = self.current_model().map(|model| model.id.clone());
        }
        let params = StartParams {
            project: self.fresh_project_launch(),
            side_session: false,
            account_profile: if provider.as_str() == "claude" {
                self.fresh_claude_account()
            } else {
                self.new_thread.account_profile.clone().filter(|_| {
                    self.new_thread.provider.as_ref() == Some(&provider) && self.new_thread.remote.is_none()
                        && hisyocode_core::providers::account_profiles::supported(provider.as_str())
                })
            },
            cwd: if cwd.is_empty() { PathBuf::new() } else { PathBuf::from(cwd) },
            additional_folders: if cwd.is_empty() { Vec::new() } else { self.composer_additional_folders(&provider, cwd) },
            model,
            permission_mode: permission,
            initial_prompt: None,
            resume_native_id: None,
            service_tier: speed,
            fork_from_native_id: None,
            effort: self.chosen_effort().filter(|effort| {
                self.current_model().is_some_and(|model| {
                    model.efforts.contains(effort)
                })
            }),
            location: self.composer_location(),
        };
        Ok((provider, params))
    }

    pub(crate) fn can_start_scratch_thread(&self) -> bool {
        self.new_thread.remote.is_none() && matches!(self.composer_location(), Location::Native)
    }

    pub(crate) fn send_fresh_thread(&mut self, open_new: bool) -> Result<(), String> {
        self.send_fresh_prompt(open_new, None)
    }

    pub(in crate::root) fn send_fresh_diff_prompt(&mut self, batch: DiffPromptBatch, text: String) -> Result<(), String> {
        self.send_fresh_prompt(false, Some((batch, text)))
    }
}
