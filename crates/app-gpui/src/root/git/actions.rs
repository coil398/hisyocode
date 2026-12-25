use super::*;

impl RootView {
    pub(in crate::root) fn action_keys(&self) -> Vec<ThreadKey> {
        let Some(selected) = self.selected_key() else {
            return self.marked.clone();
        };
        if self.marked.iter().any(|key| *key == selected) {
            self.marked.clone()
        } else {
            vec![selected]
        }
    }
}

impl RootView {
    pub(in crate::root) fn action_project(&self) -> Result<ProjectDirectory, String> {
        if self.composer_remote().is_some() { return Err("この PC のフォルダを選んでください".into()); }
        ProjectDirectory::new(&self.active_cwd().ok_or("フォルダがありません")?, self.composer_location())
    }

    pub(in crate::root) fn ask_action_permission(&mut self, project: ProjectDirectory, start: Option<ActionStart>) {
        self.palette.close();
        self.pending_confirm = Some(PendingConfirm {
            command: "action.trust".into(),
            title: i18n::ui_label(self.fill.prefs.language, "このフォルダでアクションと AI の定期実行や、PR・Webhook・Slack などをきっかけにした自動実行を許可しますか？").into(),
            detail: project_actions::config_root(&project).unwrap_or_else(|_| project.cwd.clone()).display().to_string(),
            thread_keys: Vec::new(),
        });
        self.pending_action_project = Some((project, start));
    }

    pub(in crate::root) fn record_action_permission(&mut self, allow: bool) -> Result<(), String> {
        let (project, start) = self.pending_action_project.take().ok_or("フォルダを選んでください")?;
        let home = self.term_base.clone().unwrap_or_else(hisyocode_core::sys::home_dir);
        project_actions::set_permission(&home, &project, allow)?;
        self.settings.data_generation += 1;
        match start.filter(|_| allow) {
            Some(ActionStart::Resident(id)) => self.launch_resident_action(&project, &id)?,
            Some(ActionStart::TerminalTab(id)) => self.start_terminal_action(project, &id)?,
            Some(ActionStart::TerminalPresets) => self.open_preset_tabs(project)?,
            None => {}
        }
        Ok(())
    }

    pub(crate) fn allow_project_actions(&mut self) -> Result<(), String> {
        let project = self.action_project()?;
        self.ask_action_permission(project, None);
        Ok(())
    }

    pub(crate) fn revoke_project_actions(&mut self) -> Result<(), String> {
        let project = self.action_project()?;
        let home = self
            .term_base
            .clone()
            .unwrap_or_else(hisyocode_core::sys::home_dir);
        self.save_state_file("preferences.action.permission", move || {
            project_actions::set_permission(&home, &project, false)
        })
    }

    pub(in crate::root) fn add_project_action(&mut self) -> Result<(), String> {
        let cwd = project_actions::config_root(&self.action_project()?)?;
        let query = self.palette_query();
        self.save_state_file("preferences.action.add", move || {
            let mut parts = query.split_whitespace();
            let label = parts.next().unwrap_or("");
            let program = parts.next().unwrap_or("");
            let args = parts.map(str::to_owned).collect();
            hisyocode_core::project::project_actions::add(&cwd, label, program, args).map(|_| ())
        })?;
        self.palette.close();
        Ok(())
    }

    pub(in crate::root) fn run_project_action(&mut self) -> Result<(), String> {
        let project = self.action_project()?;
        let id = self.palette_query();
        self.manual_command("project.action.run", move || project_actions::run(&project, &id), |root, out| {
            root.fill.note(action_summary(&out));
            root.last_action = Some(out);
            root.palette.close();
            Ok(())
        })
    }

    pub(in crate::root) fn stop_project_action(&mut self) -> Result<(), String> {
        let id = self.palette_query();
        let key = (self.settings_project_path(), id.clone());
        let key = if self.running_actions.contains_key(&key) { key } else { (None, id) };
        self.stop_resident_action(key, project_actions::stop)
    }

    pub(in crate::root) fn stop_resident_action(
        &mut self,
        key: (Option<std::path::PathBuf>, String),
        stop: impl FnOnce(&mut std::process::Child) -> std::io::Result<()> + Send + 'static,
    ) -> Result<(), String> {
        let mut child = self.running_actions.remove(&key).ok_or("アクションがありません")?;
        let owner = (self.selection_revision, self.displayed_key(), self.active_cwd());
        let palette = (self.palette.open, self.palette.argument, self.palette.query.clone());
        self.serial_command("project.action.stop", move || {
            Ok(stop(&mut child).err().map(|error| (child, error)))
        }, move |root, result| {
            let current = owner == (root.selection_revision, root.displayed_key(), root.active_cwd())
                && (!root.palette.open || (root.palette.open, root.palette.argument, &root.palette.query)
                    == (palette.0, palette.1, &palette.2));
            if let Some((child, error)) = result? {
                root.running_actions.insert(key, child);
                hisyocode_core::dlog::err("project.action.stop_failed", &error.to_string());
                if current {
                    return Err("起動コマンドを停止できませんでした".to_owned());
                }
                return Ok(());
            }
            if current {
                root.palette.close();
            }
            Ok(())
        })
    }

    pub(in crate::root) fn remove_project_action(&mut self) -> Result<(), String> {
        let home = self.schedule_home();
        let cwd = project_actions::config_root(&self.action_project()?)?;
        let id = self.palette_query();
        self.save_state_file("preferences.action.remove", move || hisyocode_core::project::project_actions::remove(&home, &cwd, &id).map(|_| ()))?;
        self.palette.close();
        Ok(())
    }

    pub(in crate::root) fn start_project_action(&mut self) -> Result<(), String> {
        let project = self.action_project()?;
        self.request_resident_action(project, self.palette_query())
    }

    pub(in crate::root) fn request_resident_action(&mut self, project: ProjectDirectory, id: String) -> Result<(), String> {
        let home = self.term_base.clone().unwrap_or_else(hisyocode_core::sys::home_dir);
        match project_actions::permission(&home, &project)? {
            Some(true) => self.launch_resident_action(&project, &id),
            None => { self.ask_action_permission(project, Some(ActionStart::Resident(id))); Ok(()) }
            Some(false) => Err("設定の「フォルダ」でこのフォルダを許可してください".into()),
        }
    }

    fn launch_resident_action(&mut self, project: &ProjectDirectory, id: &str) -> Result<(), String> {
        let cwd = project_actions::config_root(project)?;
        let list = project_actions::load(&cwd);
        let action = project_actions::find(&list, id).ok_or("アクションがありません")?;
        let key = (Some(cwd), action.id.clone());
        if let Some(child) = self.running_actions.get_mut(&key) {
            if child.try_wait().map_err(|err| err.to_string())?.is_none() {
                return Err("すでに動いています".into());
            }
        }
        let home = self.term_base.clone().unwrap_or_else(hisyocode_core::sys::home_dir);
        let child = project_actions::spawn_permitted(&home, project, action)?;
        self.running_actions.insert(key, child);
        self.palette.close();
        Ok(())
    }

    pub fn running_server_ids(&self) -> Vec<String> {
        let Some(cwd) = self.settings_project_path() else { return Vec::new(); };
        self.running_actions.keys().filter_map(|(project, id)| {
            (project.as_deref() == Some(cwd.as_path())).then(|| id.clone())
        }).collect()
    }

    pub(in crate::root) fn set_action_when(&mut self) -> Result<(), String> {
        let cwd = project_actions::config_root(&self.action_project()?)?;
        let query = self.palette_query();
        self.save_state_file("preferences.action.when", move || {
            let mut parts = query.split_whitespace();
            let id = parts.next().unwrap_or("");
            let when = parts.next();
            hisyocode_core::project::project_actions::set_when(&cwd, id, when).map(|_| ())
        })?;
        self.palette.close();
        Ok(())
    }
}
