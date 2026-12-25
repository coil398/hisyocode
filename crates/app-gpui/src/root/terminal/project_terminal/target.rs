use super::*;

#[derive(Clone, PartialEq, Eq)]
pub(in crate::root) enum ProjectTarget {
    Local(ProjectDirectory),
    Remote { host: String, directory: RemoteDirectory, agent: RemoteAgent },
}

impl ProjectTarget {
    pub(super) fn cwd(&self) -> &Path {
        match self {
            Self::Local(project) => &project.cwd,
            Self::Remote { directory, .. } => &directory.cwd,
        }
    }

    pub(super) fn location(&self) -> &Location {
        match self {
            Self::Local(project) => &project.location,
            Self::Remote { directory, .. } => &directory.location,
        }
    }

    pub(super) fn with_cwd(&self, cwd: &Path) -> Result<Self, String> {
        match self {
            Self::Local(project) => ProjectDirectory::with_default_location(cwd, project.location.clone()).map(Self::Local),
            Self::Remote { host, directory, agent } => Ok(Self::Remote {
                host: host.clone(),
                directory: match hisyocode_core::agent::location::unc_linux(&cwd.to_string_lossy()) {
                    Some((distro, _)) => RemoteDirectory { cwd: cwd.to_owned(), location: Location::Wsl { distro } },
                    None => RemoteDirectory { cwd: cwd.to_owned(), location: directory.location.clone() },
                },
                agent: agent.clone(),
            }),
        }
    }

    pub(in crate::root) fn key(&self) -> String {
        match self {
            Self::Local(project) => project.key(),
            Self::Remote { host, directory, .. } => {
                let location = match &directory.location {
                    Location::Native => "native".to_owned(),
                    Location::Wsl { distro } => format!("wsl:{}", distro.to_ascii_lowercase()),
                };
                format!("remote:{host}:{location}:{}", directory.cwd.display())
            }
        }
    }
}

#[derive(Clone, Default)]
pub(crate) struct CheckpointFolders {
    pub(super) configured_at: Option<PathBuf>,
    pub(super) additional: Vec<PathBuf>,
}

impl CheckpointFolders {
    pub(crate) fn load(&self, cwd: &Path, location: &Location) -> Vec<PathBuf> {
        if cwd.as_os_str().is_empty() { return Vec::new(); }
        let config = self.configured_at.clone().or_else(|| {
            ProjectDirectory::new(cwd, location.clone()).ok()
                .and_then(|project| hisyocode_core::project::project_files::filesystem_root(&project).ok())
        });
        unique_folders(std::iter::once(cwd.to_owned()).chain(self.additional.iter().cloned())
            .chain(config.into_iter().flat_map(|path| hisyocode_core::project::project_repos::configured_roots(&path)))
            .filter_map(|path| ProjectDirectory::with_default_location(&path, location.clone()).ok()
                .map(|dir| if dir.location == *location { dir.cwd } else { path })), location)
    }
}

fn unique_folders(paths: impl IntoIterator<Item = PathBuf>, location: &Location) -> Vec<PathBuf> {
    let mut unique: Vec<PathBuf> = Vec::new();
    for path in paths {
        let duplicate = unique.iter().any(|other| other == &path
            || hisyocode_core::project::workspaces::same_folder(&other.to_string_lossy(), &path.to_string_lossy(), location));
        if !duplicate { unique.push(path); }
    }
    unique
}

pub(in crate::root) fn repo_targets(paths: Vec<PathBuf>) -> Vec<hisyocode_core::git::checkpoint::RepoTarget> {
    fn basename(path: &Path) -> String {
        // リモート側の区切り文字はこの PC と違うことがある。
        path.to_string_lossy().trim_end_matches(['/', '\\']).rsplit(['/', '\\']).next()
            .filter(|name| !name.is_empty()).map_or_else(|| path.display().to_string(), str::to_owned)
    }
    let names: Vec<_> = paths.iter().map(|path| basename(path)).collect();
    let short_labels: Vec<_> = paths.iter().zip(&names).map(|(path, name)| {
        if names.iter().filter(|other| *other == name).count() == 1 { return name.clone(); }
        let text = path.to_string_lossy();
        let mut parts = text.trim_end_matches(['/', '\\']).rsplit(['/', '\\']);
        parts.next();
        parts.next().filter(|parent| !parent.is_empty()).map_or_else(|| text.to_string(), |parent| format!("{parent}/{name}"))
    }).collect();
    paths.into_iter().zip(&short_labels).map(|(repo, label)| {
        let label = if short_labels.iter().filter(|other| *other == label).count() == 1 {
            label.clone()
        } else { repo.display().to_string() };
        hisyocode_core::git::checkpoint::RepoTarget { repo, label }
    }).collect()
}

impl RootView {
    pub(in crate::root) fn terminal_remote(&self) -> bool {
        if self.new_thread.open {
            self.new_thread.remote.is_some()
        } else if self.displaying_web_plugin() {
            self.plugins.context_remote.is_some()
        } else {
            self.remote_selected.is_some()
        }
    }

    pub(in crate::root) fn primary_project(&self) -> Result<ProjectDirectory, String> {
        if self.terminal_remote() {
            return Err("この PC のフォルダを選ぶ".into());
        }
        if self.displaying_web_plugin() {
            if let Some(project) = &self.plugins.context_project {
                return Ok(project.clone());
            }
        }
        let cwd = if let Some(workspace) = self.current_workspace() {
            Some(Path::new(&workspace.folder))
        } else if self.new_thread.open {
            Some(Path::new(self.new_thread.cwd.trim()))
        } else {
            self.list
                .selected_session()
                .and_then(|session| session.cwd.as_deref())
        }
        .ok_or("フォルダを選んでください")?;
        Self::local_project(cwd, self.composer_location())
    }

    pub(in crate::root) fn thread_project(&self) -> Result<ProjectDirectory, String> {
        if self.terminal_remote() {
            return Err("この PC のフォルダを選ぶ".into());
        }
        if !self.new_thread.open && !self.displaying_web_plugin() && !self.displaying_hermes() {
            if let Some(session) = self.list.selected_session() {
                let cwd = session.cwd.as_deref().ok_or("フォルダを選んでください")?;
                return Self::local_project(cwd, self.live.session_location(session));
            }
        }
        self.primary_project()
    }

    pub(super) fn primary_project_target(&self) -> Result<ProjectTarget, String> {
        if !self.terminal_remote() {
            return self.primary_project().map(ProjectTarget::Local);
        }
        let (host, thread) = if self.new_thread.open {
            (self.new_thread.remote.as_ref(), None)
        } else {
            let selected = if self.displaying_web_plugin() {
                &self.plugins.context_remote
            } else {
                &self.remote_selected
            };
            (selected.as_ref().map(|(host, _)| host), selected.as_ref().map(|(_, thread)| thread))
        };
        let remote = host.and_then(|id| self.remotes.iter().find(|remote| &remote.remote.id == id))
            .ok_or("つないだ PC が見つかりません")?;
        let workspace = if let Some(thread) = thread {
            self.workspace_for_key(&remote.key(thread))
        } else {
            self.current_workspace()
        };
        let (cwd, location) = if let Some(workspace) = workspace.filter(|ws| ws.remote.as_ref() == host) {
            (Path::new(&workspace.folder), workspace.location.clone())
        } else if let Some(thread) = thread {
            let session = remote.session(thread).ok_or("スレッドが見つかりません")?;
            (session.cwd.as_deref().ok_or("フォルダを選ぶ")?, remote.panel.session_location(session))
        } else {
            (Path::new(self.new_thread.cwd.trim()), self.new_thread.location.clone())
        };
        if cwd.as_os_str().is_empty() {
            return Err("フォルダを選ぶ".into());
        }
        Ok(ProjectTarget::Remote {
            host: remote.remote.id.clone(),
            directory: RemoteDirectory { cwd: cwd.to_owned(), location },
            agent: remote.agent(),
        })
    }

    pub(in crate::root) fn project_repo_config_path(&self) -> Option<PathBuf> {
        hisyocode_core::project::project_files::filesystem_root(&self.primary_project().ok()?).ok()
    }

    pub(crate) fn checkpoint_folders(&self, key: Option<&super::super::ThreadKey>, cwd: &Path) -> CheckpointFolders {
        let workspace = if let Some(key) = key { self.workspace_for_key(key) } else { self.current_workspace() };
        let Some(workspace) = workspace.filter(|workspace| workspace.remote.is_none()) else {
            return CheckpointFolders::default();
        };
        let additional = if workspace.additional_folders.iter().any(|path| hisyocode_core::project::workspaces::same_folder(path, &cwd.to_string_lossy(), &workspace.location)) {
            workspace.folders().map(PathBuf::from).collect()
        } else {
            workspace.additional_folders.iter().map(PathBuf::from).collect()
        };
        let configured_at = Self::local_project(Path::new(&workspace.folder), workspace.location.clone()).ok()
            .and_then(|project| hisyocode_core::project::project_files::filesystem_root(&project).ok());
        CheckpointFolders { configured_at, additional }
    }

    pub(super) fn project_repo_candidates(&self, primary: &ProjectTarget) -> Vec<ProjectTarget> {
        let mut candidates = vec![primary.clone()];
        if self.displaying_web_plugin() { return candidates; }
        let mut add = |target: ProjectTarget| {
            if !candidates.iter().any(|candidate| candidate.key() == target.key()
                || candidate.location() == target.location() && hisyocode_core::project::workspaces::same_folder(
                    &candidate.cwd().to_string_lossy(), &target.cwd().to_string_lossy(), target.location(),
                ))
            {
                candidates.push(target);
            }
        };
        if matches!(primary, ProjectTarget::Local(_)) && !self.new_thread.open {
            if let Some(session) = self.list.selected_session() {
                if let Some(cwd) = &session.cwd {
                    if let Ok(project) = Self::local_project(cwd, self.live.session_location(session)) {
                        add(ProjectTarget::Local(project));
                    }
                }
            }
        }
        if let Some(workspace) = self.current_workspace() {
            for path in &workspace.additional_folders {
                if let Ok(target) = primary.with_cwd(Path::new(path)) { add(target); }
            }
        }
        if let Some((path, roots)) = &self.refresh.frame.repo_roots {
            if self.project_repo_config_path().as_ref() == Some(path) {
                for root in roots {
                    if let Ok(target) = primary.with_cwd(root) { add(target); }
                }
            }
        }
        candidates
    }

    fn repo_selection_key(&self, primary: &ProjectTarget) -> (Option<super::super::ThreadKey>, String) {
        ((!self.new_thread.open).then(|| self.displayed_key()).flatten(), primary.key())
    }

    pub(super) fn select_project_repo(&mut self, primary: &ProjectTarget, selected: &ProjectTarget) {
        let key = self.repo_selection_key(primary);
        if selected.key() == primary.key() {
            self.selected_repos.remove(&key);
        } else {
            self.selected_repos.insert(key, selected.key());
        }
    }

    pub(in crate::root) fn project_target(&self) -> Result<ProjectTarget, String> {
        let primary = self.primary_project_target()?;
        if let Some(selected) = self.selected_repos.get(&self.repo_selection_key(&primary)) {
            if let Some(candidate) = self.project_repo_candidates(&primary).into_iter().find(|candidate| candidate.key() == *selected) {
                return Ok(candidate);
            }
        }
        Ok(primary)
    }

    pub(in crate::root) fn terminal_project(&self) -> Result<ProjectDirectory, String> {
        match self.project_target()? {
            ProjectTarget::Local(project) => Ok(project),
            ProjectTarget::Remote { .. } => Err("この PC のフォルダを選ぶ".into()),
        }
    }

    pub(in crate::root) fn cycle_project_repo(&mut self) -> Result<(), String> {
        let primary = self.primary_project_target()?;
        let candidates = self.project_repo_candidates(&primary);
        if candidates.len() < 2 { return Ok(()); }
        let current = self.project_target()?;
        let index = candidates.iter().position(|repo| repo.key() == current.key()).unwrap_or(0);
        let next = &candidates[(index + 1) % candidates.len()];
        let keep_terminal = self.project_terminal_open() && self.terminal_tab_project().is_ok_and(|project| project.is_some());
        self.select_project_repo(&primary, next);
        self.switch_diff_repo();
        if keep_terminal {
            let panel = self.project_terminals.projects.entry(next.key()).or_default();
            if panel.tabs.is_empty() {
                self.open_project_tabs(next.clone())?;
            } else {
                panel.open = true;
                panel.closed_at = None;
            }
            if let Some(fullscreen) = &mut self.project_terminals.fullscreen {
                fullscreen.project = Some(next.clone());
            }
        }
        Ok(())
    }

    pub(in crate::root) fn render_repo_switch(&self, id: &'static str, cx: &mut Context<Self>) -> Option<gpui::AnyElement> {
        let candidates = self.project_repo_candidates(&self.primary_project_target().ok()?);
        if candidates.len() < 2 { return None; }
        let current = self.project_target().ok()?;
        let index = candidates.iter().position(|repo| repo.key() == current.key())?;
        let candidates = repo_targets(candidates.iter().map(|repo| repo.cwd().to_owned()).collect());
        let next = &candidates[(index + 1) % candidates.len()].label;
        let theme = Theme::current();
        Some(super::super::toolbar_button(id, &candidates[index].label, &format!("次のリポジトリ（{next}）"), theme)
            .max_w(CONTROL_H * 5.)
            .child(crate::ui::icon(crate::ui::Icon::ChevronRight, crate::theme::SP_3, theme.fg[1]))
            .debug_selector(move || id.into())
            .on_click(cx.listener(|root, _: &ClickEvent, _, cx| {
                root.last_error = root.cycle_project_repo().err();
                cx.notify();
            }))
            .into_any_element())
    }

    pub(in crate::root) fn local_project(cwd: &Path, location: Location) -> Result<ProjectDirectory, String> {
        #[cfg(unix)]
        let location = match (location, std::env::var("WSL_DISTRO_NAME")) {
            (Location::Native, Ok(distro))
                if cwd.is_absolute()
                    && hisyocode_core::agent::location::unc_linux(&cwd.to_string_lossy())
                        .is_none() =>
            {
                Location::Wsl { distro }
            }
            (location, _) => location,
        };
        ProjectDirectory::new(cwd, location)
    }
}
