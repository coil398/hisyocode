use super::*;

impl RootView {
    pub(in crate::root) fn mention_selected(&mut self) -> Result<(), String> {
        let session = self
            .list
            .selected_session()
            .ok_or_else(|| "未選択".to_string())?;
        let key = ThreadKey::of(session);
        self.insert_chip(&format!("@{}", key.0));
        self.palette.close();
        Ok(())
    }

    pub(in crate::root) fn add_to_chat(&mut self) -> Result<(), String> {
        let query = self.palette_query();
        let key = if !query.is_empty() {
            query
        } else {
            let current = self
                .list
                .selected_session()
                .ok_or_else(|| "未選択".to_string())?;
            let cwd = current.cwd.clone();
            let other = self.list.sessions.iter().find(|session| {
                session.id != current.id && session.cwd == cwd
            });
            let session = other.ok_or_else(|| "関連スレッドがありません".to_string())?;
            ThreadKey::of(session).0
        };
        self.insert_chip(&format!("@{key}"));
        self.palette.close();
        Ok(())
    }

    pub(in crate::root) fn open_folder_from_palette(&mut self) -> Result<(), String> {
        let raw = self.palette.query.trim().to_string();
        if raw.is_empty() {
            return self.open_new_thread();
        }
        self.open_folder_path(std::path::Path::new(&raw))
    }

    pub fn open_folder_path(&mut self, path: &std::path::Path) -> Result<(), String> {
        let folder = if path.is_file() {
            path.parent().unwrap_or(path)
        } else {
            path
        };
        if !folder.exists() {
            return Err("フォルダがありません".into());
        }
        self.open_fresh_local_folder(folder.display().to_string())
    }

    pub(in crate::root) fn open_fresh_local_folder(&mut self, cwd: String) -> Result<(), String> {
        self.open_new_thread()?;
        self.set_fresh_location(None, self.live.selected_location());
        self.set_fresh_folder(cwd);
        Ok(())
    }

    pub fn open_dropped_paths(&mut self, paths: &[std::path::PathBuf]) -> Result<(), String> {
        let Some(first) = paths.first() else {
            return Err("パスがありません".into());
        };
        self.open_folder_path(first)
    }

    pub(in crate::root) fn insert_chip(&mut self, text: &str) {
        if text.is_empty() {
            return;
        }
        self.composer.insert_text(text);
        self.focus = Focus::Composer;
    }
}
