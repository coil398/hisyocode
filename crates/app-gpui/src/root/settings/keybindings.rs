use super::*;

impl RootView {
    pub(in crate::root) fn bind_key(&mut self) -> Result<(), String> {
        let query = self.palette_query();
        let mut parts = query.split_whitespace();
        let keys = parts.next().unwrap_or("");
        let command = parts.next().unwrap_or("");
        crate::keys::bind(&hisyocode_core::sys::home_dir(), keys, command)?;
        self.settings.data_generation += 1;
        self.fill.note(format!("キーを割り当てました: {keys} → {command}"));
        self.palette.close();
        Ok(())
    }

    pub(in crate::root) fn replace_settings_key(&mut self) -> Result<(), String> {
        let (previous, command) = self
            .settings
            .key_edit
            .as_ref()
            .ok_or("変更するキーを選んでください")?;
        crate::keys::bind_replacing(
            &hisyocode_core::sys::home_dir(),
            &self.palette_query(),
            command,
            Some(previous),
        )?;
        self.settings.key_edit = None;
        self.settings.data_generation += 1;
        self.fill.note("キーを変更しました");
        Ok(())
    }

    pub(in crate::root) fn unassign_key(&mut self) -> Result<(), String> {
        let keys = self.palette_query();
        crate::keys::unassign(&hisyocode_core::sys::home_dir(), &keys)?;
        self.settings.data_generation += 1;
        self.fill.note(format!("割り当てを外しました: {keys}"));
        self.palette.close();
        Ok(())
    }

    /// 割り当ての一覧を出す。
    pub(in crate::root) fn list_keys(&mut self) -> Result<(), String> {
        let lines = crate::keys::display_lines(&hisyocode_core::sys::home_dir(), usize::MAX);
        self.fill.note(format!("キー割り当て\n{}", lines.join("\n")));
        self.palette.close();
        Ok(())
    }

    pub(in crate::root) fn reset_keys(&mut self) -> Result<(), String> {
        crate::keys::reset(&hisyocode_core::sys::home_dir())?;
        self.settings.data_generation += 1;
        self.fill.note("キー割り当てを既定に戻しました");
        self.palette.close();
        Ok(())
    }
}
