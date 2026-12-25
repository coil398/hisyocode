use super::*;

impl RootView {
    pub(in crate::root) fn commit_message_draft(&mut self) -> Result<(), String> {
        if !self.composer.draft.trim().is_empty() {
            return self.set_commit_message_draft(&self.composer.draft.clone());
        }
        let session = self.list.selected_session().ok_or("未選択")?;
        let read = self.read_owned_history(session);
        self.manual_command("history.commit_message", move || {
            let session = read();
            let turn = session.turns.last().map_or(0, |turn| turn.index);
            let (_, text) = hisyocode_core::text::edit::user_text(&session, turn)?;
            Ok(text)
        }, |root, source| root.set_commit_message_draft(&source))
    }

    fn set_commit_message_draft(&mut self, source: &str) -> Result<(), String> {
        let text = hisyocode_core::generate::commit_message(source).ok_or_else(|| "空".to_string())?;
        self.composer.set_draft(text);
        self.focus = Focus::Composer;
        Ok(())
    }
}

impl RootView {
    pub(in crate::root) fn clone_repo(&mut self) -> Result<(), String> {
        let query = self.palette_query();
        let (url, dest) = match query.split_once(char::is_whitespace) {
            Some((url, dest)) => (url.to_string(), dest.trim().to_string()),
            None => (query, String::new()),
        };
        if url.is_empty() {
            return Err("URLを入力してください".into());
        }
        let cwd = self.active_cwd();
        self.manual_command("git.clone", move || {
            let dest = if dest.is_empty() {
                let name = url.trim_end_matches('/').trim_end_matches(".git")
                    .rsplit('/').next().unwrap_or("repo");
                let base = hisyocode_core::settings::plugins::load_config(&hisyocode_core::sys::home_dir())
                    .clone_path.filter(|value| !value.trim().is_empty()).map(std::path::PathBuf::from)
                    .or(cwd).ok_or("複製先を入力してください")?;
                base.join(name)
            } else {
                std::path::PathBuf::from(dest)
            };
            hisyocode_core::git::git_ops::clone(&url, &dest)
        }, |root, path| {
            root.open_fresh_local_folder(path.display().to_string())?;
            root.report_repo(format!("複製しました: {}", path.display()));
            root.palette.close();
            Ok(())
        })
    }

    /// clone / 新規作成 / push の結果。新規スレッドのシートの中と、結果の行の両方に出す。
    fn report_repo(&mut self, text: String) {
        self.fill.note(text.clone());
        self.repo_message = Some(text);
    }

    pub(in crate::root) fn init_repo(&mut self) -> Result<(), String> {
        let raw = self.palette_query();
        let path = if raw.is_empty() { self.require_cwd()? } else { raw.into() };
        self.manual_command("git.init", move || hisyocode_core::git::git_ops::init(&path), |root, path| {
            root.open_fresh_local_folder(path.display().to_string())?;
            root.report_repo(format!("リポジトリを作りました: {}", path.display()));
            root.palette.close();
            Ok(())
        })
    }

    pub(in crate::root) fn publish_repo(&mut self) -> Result<(), String> {
        let cwd = self.require_cwd()?;
        let url = self.palette_query();
        self.manual_command("git.publish", move || hisyocode_core::git::git_ops::publish(&cwd, &url), |root, out| {
            root.report_repo(if out.is_empty() { "公開しました".into() } else { out });
            root.palette.close();
            Ok(())
        })
    }

    pub(in crate::root) fn add_project_repo(&mut self) -> Result<(), String> {
        let cwd = self.project_repo_config_path().ok_or("フォルダがありません")?;
        let query = self.palette_query();
        self.save_state_file("preferences.repos.add", move || hisyocode_core::project::project_repos::add_root(&cwd, &query).map(|_| ()))?;
        self.refresh.frame.repo_roots = None;
        self.palette.close();
        Ok(())
    }

    pub(in crate::root) fn remove_project_repo(&mut self) -> Result<(), String> {
        let cwd = self.project_repo_config_path().ok_or("フォルダがありません")?;
        let query = self.palette_query();
        self.save_state_file("preferences.repos.remove", move || hisyocode_core::project::project_repos::remove_root(&cwd, &query).map(|_| ()))?;
        self.refresh.frame.repo_roots = None;
        self.palette.close();
        Ok(())
    }

    pub(in crate::root) fn add_project_exclude(&mut self) -> Result<(), String> {
        let cwd = self.project_repo_config_path().ok_or("フォルダがありません")?;
        let query = self.palette_query();
        self.save_state_file("preferences.repos.exclude", move || hisyocode_core::project::project_repos::add_exclude(&cwd, &query).map(|_| ()))?;
        self.refresh.frame.repo_roots = None;
        self.palette.close();
        Ok(())
    }

    pub fn project_repo_lines(&self) -> Vec<String> {
        let Some(cwd) = self.project_repo_config_path() else {
            return Vec::new();
        };
        repo_lines(&cwd)
    }

    pub(crate) fn refresh_git_status(&mut self) {
        let Some(session) = self.list.selected_session() else {
            self.git_status = None;
            self.git_status_cwd = None;
            return;
        };
        let Some(cwd) = session.cwd.clone() else {
            self.git_status = None;
            self.git_status_cwd = None;
            return;
        };
        let now = self.sidebar.now_ms;
        if self.git_status_cwd.as_ref() == Some(&cwd) && now.saturating_sub(self.git_status_at) < 3_000 {
            return;
        }
        self.git_status = Some(refresh::git_status(&cwd));
        self.git_status_cwd = Some(cwd);
        self.git_status_at = now;
    }
}

pub(crate) fn repo_lines(cwd: &std::path::Path) -> Vec<String> {
    hisyocode_core::project::project_repos::list(cwd)
        .into_iter()
        .map(|entry| {
            let mut line = display_path(&entry.path);
            if entry.excluded {
                line.push_str("（除外）");
            }
            if !entry.submodules.is_empty() {
                line.push_str(&format!(" サブモジュール {}", entry.submodules.join(", ")));
            }
            line
        })
        .collect()
}

pub(in crate::root) fn is_linux_path(path: &std::path::Path) -> bool {
    let text = path.to_string_lossy();
    (text.starts_with('/') && !text.starts_with("//"))
        || hisyocode_core::agent::location::unc_linux(&text).is_some()
}

pub(in crate::root) fn display_path(path: &std::path::Path) -> String {
    display_path_with_style(path, is_linux_path(path))
}

pub(in crate::root) fn display_path_with_style(path: &std::path::Path, linux: bool) -> String {
    let text = path.to_string_lossy();
    if linux {
        hisyocode_core::agent::location::unc_linux(&text).map_or_else(|| text.replace('\\', "/"), |(_, path)| path)
    } else {
        text.into_owned()
    }
}
