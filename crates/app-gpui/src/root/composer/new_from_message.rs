use super::*;

impl RootView {
    pub(crate) fn open_new_thread_from_message(&mut self, text: &str) -> Result<(), String> {
        self.new_thread_from_message(text)?(self)
    }

    pub(in crate::root) fn new_thread_from_message(&self, text: &str) -> Result<impl FnOnce(&mut Self) -> Result<(), String>, String> {
        let (provider, location) = self.thread_provider_location().ok_or("スレッドがありません")?;
        let remote = self.selected_remote().map(|(remote, _)| remote.remote.id.clone());
        let cwd = self.selected_remote().and_then(|(remote, id)| remote.session(id))
            .and_then(|session| session.cwd.as_ref())
            .or_else(|| self.list.selected_session().and_then(|session| session.cwd.as_ref()))
            .map(|cwd| cwd.display().to_string()).ok_or("フォルダがありません")?;
        let cwd = if hisyocode_core::git::worktrees::is_scratch_path_str(&cwd) {
            String::new()
        } else {
            cwd
        };
        let source = self.displayed_key();
        let model = self.current_model_id();
        let effort = self.chosen_effort();
        let speed = self.chosen_speed();
        let permission = self.current_permission();
        let quote = hisyocode_core::scan::decode_message_entities(text).into_owned();

        Ok(move |root: &mut Self| {
            let workspace = source.as_ref().and_then(|key| root.workspace_for_key(key))
                .filter(|workspace| workspace.location == location && workspace.remote == remote)
                .map(|workspace| workspace.id);
            root.open_new_thread()?;
            root.set_fresh_location(remote, location);
            root.set_fresh_folder(cwd);
            root.new_thread.provider = Some(provider);
            root.new_thread.waiting_default_permission = false;
            root.composer.set_model(model);
            root.composer.effort = effort.map(composer_controls::parse_reasoning_effort);
            root.composer.service_tier = speed;
            root.composer.permission = permission;
            root.new_thread.permission_overridden = true;
            if let Some(workspace) = workspace {
                root.new_thread.workspace = Some(workspace);
            }
            root.composer.cite(&quote);
            root.focus = Focus::Composer;
            Ok(())
        })
    }
}
