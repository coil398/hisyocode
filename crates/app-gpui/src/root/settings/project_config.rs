use super::*;

impl RootView {
    pub fn current_project(&self) -> String {
        if self.new_thread.open {
            return project_label_path(&self.new_thread.cwd);
        }
        if let Some((remote, thread)) = self.selected_remote() {
            return remote.session(thread).map(threads::project_label).unwrap_or_default();
        }
        if let Some(session) = self.list.selected_session() {
            return threads::project_label(session);
        }
        String::new()
    }

    pub fn provider_ids(&self) -> Vec<String> {
        let ids: Vec<String> = self
            .live
            .providers
            .iter()
            .map(|row| row.id.0.clone())
            .collect();
        if ids.is_empty() {
            vec![
                "codex".into(),
                "claude".into(),
                "opencode".into(),
                "agy".into(),
                "grok".into(),
                "deepseek".into(),
                "sakana".into(),
            ]
        } else {
            ids
        }
    }

    pub fn toggle_provider(&mut self, id: &str) {
        let project = self.current_project();
        if project.is_empty() || project == "その他" && self.list.selected_session().is_none() {
            return;
        }
        let on = !self.providers.is_enabled(&project, id);
        self.providers.set(&project, id, on);
        if let Some(dir) = self.providers_dir.clone() {
            let id = id.to_owned();
            if let Err(error) = self.save_state_file("preferences.project-providers.save", move || {
                use hisyocode_core::settings_catalog;
                settings_catalog::update(|| settings_catalog::set_project_provider(&dir, &project, &id, on))
            }) {
                hisyocode_core::dlog::err("preferences.project-providers.save", &error);
            }
        }
    }

    pub(in crate::root) fn toggle_feature(&mut self, which: &str) -> Result<(), String> {
        let home = hisyocode_core::sys::home_dir();
        let cwd = if which == "compact" {
            self.settings_project_path().or_else(|| self.active_cwd())
        } else {
            self.active_cwd()
        };
        let which = which.to_owned();
        self.save_state_file("preferences.feature.save", move || {
            hisyocode_core::settings_catalog::update(|| {
                hisyocode_core::settings::settings_layers::toggle(&home, cwd.as_deref(), &which).map(|_| ())
            })
        })
    }

    pub(crate) fn settings_cwd(&self) -> Option<&std::path::Path> {
        if self.new_thread.open {
            let cwd = self.new_thread.cwd.trim();
            return (!cwd.is_empty()).then(|| std::path::Path::new(cwd));
        }
        if let Some((remote, thread)) = self.selected_remote() {
            return remote.session(thread)?.cwd.as_deref().filter(|cwd| !cwd.as_os_str().is_empty());
        }
        self.list.selected_session()?.cwd.as_deref().filter(|cwd| !cwd.as_os_str().is_empty())
    }

    pub(crate) fn settings_project_path(&self) -> Option<std::path::PathBuf> {
        let _span = ui_diagnostics::span("wsl.path.settings");
        let path = self.settings_cwd()?;
        if self.composer_remote().is_some() {
            return None;
        }
        Self::local_settings_path(path, &self.composer_location())
    }

    pub(crate) fn local_settings_path(path: &std::path::Path, location: &Location) -> Option<std::path::PathBuf> {
        if cfg!(windows) {
            if let Location::Wsl { distro } = location {
                let raw = path.to_string_lossy();
                if raw.starts_with('/') && !raw.starts_with("//") {
                    return hisyocode_core::agent::location::windows_view(&raw, distro)
                        .ok().map(Into::into);
                }
            }
        }
        Some(path.to_path_buf())
    }

    pub fn active_cwd(&self) -> Option<std::path::PathBuf> {
        let raw = if self.new_thread.open {
            Some(self.new_thread.cwd.trim().to_string())
        } else if self.remote_selected.is_some() || self.displaying_hermes() || self.displaying_web_plugin() {
            None
        } else if let Some(session) = self.list.selected_session() {
            session.cwd.as_ref().map(|path| path.display().to_string())
        } else if !self.live.cwd.trim().is_empty() {
            Some(self.live.cwd.trim().to_string())
        } else {
            None
        };
        raw.filter(|value| !value.is_empty()).map(std::path::PathBuf::from)
    }

    pub fn feature_chip_labels(&self) -> Vec<String> {
        let resolved = hisyocode_core::settings::settings_layers::resolve(self.active_cwd().as_deref());
        vec![
            resolved.auto_worktree.label("自動 worktree"),
            resolved.auto_title.label("自動タイトル"),
            resolved.auto_pr_link.label("自動 PR リンク"),
            resolved.suggest_prompts.label("次の提案"),
            resolved.auto_settle.label("自動完了"),
            resolved.auto_compact.label("自動圧縮"),
            resolved.auto_archive.label("自動アーカイブ"),
        ]
    }

    pub fn usage_banner(&self) -> Option<&'static str> {
        (self.list.selected_session().is_some_and(usage_limited)
            || self.history_stubs().is_some_and(|stubs| stubs.values().any(|turn| turn.usage_limited)))
            .then_some("要対応 · 利用上限")
    }

    pub(crate) fn frame_data(&self) -> &refresh::FrameData {
        &self.refresh.frame
    }

    pub fn resolved_features(&self) -> hisyocode_core::secretary::extra::Features {
        if self.desktop_services {
            return self.refresh.frame.features.clone();
        }
        let mut features = hisyocode_core::secretary::extra::get();
        hisyocode_core::settings::settings_layers::resolve(self.active_cwd().as_deref()).apply_to(&mut features);
        features
    }

    pub(crate) fn palette_query(&self) -> String {
        self.palette.query.trim().to_string()
    }

    pub(crate) fn require_cwd(&self) -> Result<std::path::PathBuf, String> {
        self.active_cwd()
            .filter(|path| path.is_dir())
            .ok_or_else(|| "フォルダがありません".to_string())
    }

    pub(in crate::root) fn open_file_from_palette(&mut self) -> Result<(), String> {
        let raw = self.palette_query();
        if raw.is_empty() {
            return Err("パスを入力してください".into());
        }
        let path = std::path::Path::new(&raw);
        if self.palette.open && self.palette.argument.is_some_and(|(id, _)| id == "file.open") {
            return self.load_file_view_from_palette(path);
        }
        self.load_file_view(path)?;
        self.palette.close();
        Ok(())
    }

    pub(in crate::root) fn set_title_instructions(&mut self) -> Result<(), String> {
        let instructions = self.palette_query();
        self.save_state_file("preferences.title.save", move || {
            hisyocode_core::session::titles::save_instructions(&hisyocode_core::sys::home_dir(), &instructions)
        })?;
        self.palette.close();
        Ok(())
    }

    pub(in crate::root) fn set_branch_prefix(&mut self) -> Result<(), String> {
        let prefix = self.palette_query();
        self.save_state_file("preferences.branch.prefix", move || {
            hisyocode_core::generate::save_branch_prefix(&hisyocode_core::sys::home_dir(), &prefix)
        })?;
        self.palette.close();
        Ok(())
    }

    pub(in crate::root) fn set_branch_instructions(&mut self) -> Result<(), String> {
        let instructions = self.palette_query();
        self.save_state_file("preferences.branch.instructions", move || {
            hisyocode_core::generate::save_branch_instructions(&hisyocode_core::sys::home_dir(), &instructions)
        })?;
        self.palette.close();
        Ok(())
    }

    pub(in crate::root) fn reset_project_settings(&mut self) -> Result<(), String> {
        let home = hisyocode_core::sys::home_dir();
        let cwd = self.settings_project_path().or_else(|| self.active_cwd());
        self.save_state_file("preferences.project.reset", move || {
            hisyocode_core::settings_catalog::update(|| {
                hisyocode_core::settings::settings_layers::reset_layer(&home, cwd.as_deref(), hisyocode_core::settings::settings_layers::Layer::Project)
                    .and_then(|()| match cwd.as_deref() {
                        Some(cwd) => hisyocode_core::project::project_meta::set_default_permission(&home, cwd, None).map(|_| ()),
                        None => Ok(()),
                    })
            })
        })
    }

    pub(in crate::root) fn add_schedule(&mut self) -> Result<(), String> {
        let home = self.schedule_home();
        let cwd = project_actions::config_root(&self.action_project()?)?;
        let query = self.palette_query();
        let mut parts = query.split_whitespace();
        let action_id = parts.next().unwrap_or("");
        let mins: u32 = parts
            .next()
            .unwrap_or("")
            .parse()
            .map_err(|_| "間隔を確認".to_string())?;
        let action_id = action_id.to_owned();
        let now = self.sidebar.now_ms;
        self.manual_command("preferences.schedule.add", move || hisyocode_core::automation::schedule::add(&home, &cwd, &action_id, mins, now),
            |root, job| {
                root.fill.note(format!("予定を足しました: {} を {} 分ごと", job.action_id, job.every_mins));
                root.last_schedule = Some(format!("{} {} {}分後", job.id, job.action_id, job.every_mins));
                root.palette.close();
                Ok(())
            })
    }

    pub(in crate::root) fn remove_schedule(&mut self) -> Result<(), String> {
        let home = self.schedule_home();
        let cwd = project_actions::config_root(&self.action_project()?)?;
        let id = self.palette_query();
        self.manual_command("preferences.schedule.remove", move || hisyocode_core::automation::schedule::remove(&home, &cwd, &id),
            |root, _| { root.palette.close(); Ok(()) })
    }

    pub fn poll_schedule(&mut self) {
        let Ok(project) = self.action_project() else { return };
        let now = self.sidebar.now_ms;
        let result = schedule_ui::ScheduleProject::load_automatic(project.clone(), &self.schedule_home(), now)
            .and_then(|loaded| {
                self.observe_schedule(&loaded, now);
                self.schedule_attempt(loaded, now, true, None).run_with_clock(|| now)
            });
        self.apply_schedule(project, result);
    }

    pub(crate) fn set_project_default_permission(
        &mut self, mode: Option<hisyocode_core::session::PermissionMode>,
    ) -> Result<(), String> {
        let cwd = self.settings_project_path().ok_or("フォルダを選んでください")?;
        let home = self.term_base.clone().unwrap_or_else(|| self.refresh_home());
        self.serial_command("preferences.project.default_permission", move || {
            hisyocode_core::settings_catalog::update(|| hisyocode_core::project::project_meta::set_default_permission(&home, &cwd, mode))
        }, |root, result| {
            root.refresh.update_project(result?);
            Ok(())
        })
    }

    pub(in crate::root) fn set_project_name(&mut self) -> Result<(), String> {
        let cwd = self.require_cwd()?;
        let name = self.palette_query();
        self.manual_command("preferences.project.name", move || {
            hisyocode_core::settings_catalog::update(|| hisyocode_core::project::project_meta::set_name(&hisyocode_core::sys::home_dir(), &cwd, &name))
        }, Self::apply_project_meta)
    }

    pub(in crate::root) fn set_project_icon(&mut self) -> Result<(), String> {
        let cwd = self.require_cwd()?;
        let icon = self.palette_query();
        self.manual_command("preferences.project.icon", move || {
            hisyocode_core::settings_catalog::update(|| hisyocode_core::project::project_meta::set_icon(&hisyocode_core::sys::home_dir(), &cwd, &icon))
        }, Self::apply_project_meta)
    }

    pub(in crate::root) fn set_project_pin(&mut self, pin: bool) -> Result<(), String> {
        let cwd = self.require_cwd()?;
        self.manual_command("preferences.project.pin", move || {
            hisyocode_core::settings_catalog::update(|| hisyocode_core::project::project_meta::set_pin(&hisyocode_core::sys::home_dir(), &cwd, pin))
        }, Self::apply_project_meta)
    }

    pub(in crate::root) fn set_project_archived(&mut self, archived: bool) -> Result<(), String> {
        let cwd = self.require_cwd()?;
        self.manual_command("preferences.project.archive", move || {
            hisyocode_core::settings_catalog::update(|| hisyocode_core::project::project_meta::set_archived(&hisyocode_core::sys::home_dir(), &cwd, archived))
        }, Self::apply_project_meta)
    }

    fn apply_project_meta(&mut self, meta: hisyocode_core::project::project_meta::ProjectMeta) -> Result<(), String> {
        self.refresh.update_project(meta);
        self.palette.close();
        Ok(())
    }
}
