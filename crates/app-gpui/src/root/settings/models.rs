use super::*;

impl RootView {
    pub(in crate::root) fn set_model_price(&mut self) -> Result<(), String> {
        let query = self.palette_query();
        self.manual_command("preferences.models.price", move || {
            let mut parts = query.split_whitespace();
            let model = parts.next().unwrap_or("");
            let input = parts.next().unwrap_or("");
            let output = parts.next().unwrap_or("");
            let cache_read = parts.next();
            let cache_write = parts.next();
            model_prefs::set_price(&hisyocode_core::sys::home_dir(), model, input, output, cache_read, cache_write)
        }, |root, _| {
            root.settings.data_generation += 1;
            root.palette.close();
            Ok(())
        })
    }

    pub(in crate::root) fn add_deepseek_backend(&mut self) -> Result<(), String> {
        let name = self.palette_query();
        if name.is_empty() {
            return Err("接続先の名前を入力してください".into());
        }
        let id = uuid::Uuid::new_v4().to_string();
        self.update_deepseek_config(|config| {
            let mut backend = hisyocode_core::providers::deepseek_config::DeepSeekBackendConfig {
                name, ..Default::default()
            };
            if let Some(active) = config.active_backend_config() {
                backend.default_model = active.default_model.clone();
                backend.models = active.models.clone();
            }
            config.backends.insert(id.clone(), backend);
            Ok(())
        })?;
        self.settings.deepseek_edit_backend = Some(id);
        self.palette.close();
        Ok(())
    }

    pub(in crate::root) fn remove_deepseek_backend(&mut self) -> Result<(), String> {
        let id = self.settings.deepseek_edit_id().to_owned();
        self.update_deepseek_config(|config| {
            if hisyocode_core::providers::deepseek_config::BACKENDS.iter().any(|(preset, _)| *preset == id) {
                return Err("追加した接続先を選んでください".into());
            }
            config.backends.remove(&id);
            config.priority.retain(|entry| entry != &id);
            if config.active_backend == id {
                config.active_backend = "deepseek".into();
            }
            Ok(())
        })?;
        self.settings.deepseek_edit_backend = None;
        Ok(())
    }

    pub(in crate::root) fn set_deepseek_price(&mut self) -> Result<(), String> {
        use hisyocode_core::providers::deepseek_config::ApiPrice;

        let value = self.palette_query();
        let invalid = || "入力と出力の単価を、0 以上の数値で入力してください".to_string();
        let price = if value.is_empty() {
            None
        } else {
            let mut fields = value.split(|c: char| c == ',' || c.is_whitespace())
                .filter(|field| !field.is_empty());
            let mut read = || fields.next().and_then(|field| field.parse().ok()).ok_or_else(invalid);
            let price = ApiPrice { input: read()?, output: read()?, cached_input: None };
            if fields.next().is_some() || price.effective().is_none() {
                return Err(invalid());
            }
            Some(price)
        };
        let id = self.settings.deepseek_edit_id().to_owned();
        let home = self.deepseek_home();
        self.update_deepseek_config(|config| {
            let backend = config.backends.get_mut(&id).ok_or("DeepSeek の接続先がありません")?;
            let model = backend.default_model.trim().to_owned();
            if !backend.model_prices.is_empty() && !model.is_empty() {
                match price { Some(price) => { backend.model_prices.insert(model, price); }, None => { backend.model_prices.remove(&model); backend.price = None; } }
            } else { backend.price = price; }
            let has_key = |id: &str| config.backend_key_and_source(id, &home, &Location::Native).is_some();
            if !config.routes_through_with_key(&id, has_key(&id)) {
                config.priority.retain(|entry| entry != &id);
            }
            Ok(())
        })?;
        self.palette.close();
        Ok(())
    }

    pub(in crate::root) fn update_deepseek_config(&mut self, edit: impl FnOnce(&mut hisyocode_core::providers::deepseek_config::DeepSeekConfig) -> Result<(), String>) -> Result<(), String> {
        let home = self.deepseek_home();
        let mut config = hisyocode_core::providers::deepseek_config::load(&home)?;
        edit(&mut config)?;
        hisyocode_core::providers::deepseek_config::save(&home, &config)?;
        self.settings.deepseek_key_status = config.backend_key_statuses(&home, &Location::Native);
        self.settings.deepseek_config = config;
        hisyocode_core::providers::model_catalog::refresh_deepseek_from_config(&home);
        self.models = hisyocode_core::providers::model_catalog::snapshot(None).unwrap_or_default();
        self.settings.data_generation += 1;
        Ok(())
    }

    pub(in crate::root) fn deepseek_home(&self) -> PathBuf {
        #[cfg(not(test))]
        { hisyocode_core::sys::home_dir() }
        #[cfg(test)]
        { self.worktree_home() }
    }

    pub(in crate::root) fn set_deepseek_base_url(&mut self) -> Result<(), String> {
        let value = self.palette_query();
        hisyocode_core::providers::deepseek_config::chat_completions_url(&value)?;
        let id = self.settings.deepseek_edit_id().to_owned();
        self.update_deepseek_config(|config| {
            config.backends.get_mut(&id).ok_or("DeepSeek の接続先がありません")?.base_url = value;
            Ok(())
        })?;
        self.fill.note("DeepSeek の接続先を保存しました");
        self.palette.close();
        Ok(())
    }

    pub(in crate::root) fn set_deepseek_models(&mut self) -> Result<(), String> {
        let value = self.palette_query();
        let mut seen = std::collections::HashSet::new();
        let models: Vec<String> = value.split(|c: char| c == ',' || c.is_whitespace()).map(str::trim)
            .filter(|model| !model.is_empty() && seen.insert((*model).to_owned())).map(str::to_owned).collect();
        let id = self.settings.deepseek_edit_id().to_owned();
        self.update_deepseek_config(|config| {
            let backend = config.backends.get_mut(&id).ok_or("DeepSeek の接続先がありません")?;
            backend.default_model = models.first().cloned().unwrap_or_default();
            backend.models = models;
            Ok(())
        })?;
        self.fill.note("DeepSeek のモデルを保存しました");
        self.palette.close();
        Ok(())
    }

    pub(in crate::root) fn set_deepseek_api_key(&mut self) -> Result<(), String> {
        let value = self.palette_query();
        let deleting = value.trim().is_empty();
        let id = self.settings.deepseek_edit_id().to_owned();
        self.update_deepseek_config(|config| {
            config.backends.get_mut(&id).ok_or("DeepSeek の接続先がありません")?.api_key = value.trim().to_owned();
            Ok(())
        })?;
        self.fill.note(if deleting { "DeepSeek の API キーを削除しました" } else { "DeepSeek の API キーを保存しました" });
        self.palette.close();
        Ok(())
    }

    pub(in crate::root) fn clear_deepseek_api_key(&mut self) -> Result<(), String> {
        let id = self.settings.deepseek_edit_id().to_owned();
        self.update_deepseek_config(|config| {
            config.backends.get_mut(&id).ok_or("DeepSeek の接続先がありません")?.api_key.clear();
            Ok(())
        })?;
        self.fill.note("DeepSeek の API キーを削除しました");
        Ok(())
    }

    pub(in crate::root) fn clear_model_price(&mut self) -> Result<(), String> {
        let query = self.palette_query();
        self.manual_command("preferences.models.clear-price", move || {
            model_prefs::clear_price(&hisyocode_core::sys::home_dir(), &query)
        }, |root, _| {
            root.settings.data_generation += 1;
            root.palette.close();
            Ok(())
        })
    }

    pub(crate) fn set_model_visibility(&mut self, model: &str, visible: bool) -> Result<(), String> {
        let model = model.to_owned();
        self.manual_command("preferences.models.visibility", move || {
            let home = hisyocode_core::sys::home_dir();
            if visible { model_prefs::show(&home, &model) } else { model_prefs::hide(&home, &model) }
        }, |root, prefs| {
            root.settings.data_generation += 1;
            if root.composer.model.as_deref().is_some_and(|current| prefs.is_hidden(current)) {
                root.composer.set_model(None);
            }
            Ok(())
        })
    }

    pub(crate) fn set_group_model_visibility(
        &mut self, targets: &[model_prefs::FavoriteModel], visible: bool,
    ) -> Result<(), String> {
        let targets = targets.to_vec();
        self.manual_command("preferences.models.group-visibility", move || {
            model_prefs::set_group_visibility(&hisyocode_core::sys::home_dir(), &targets, visible)
        }, |root, prefs| {
            root.settings.data_generation += 1;
            if let Some((model, provider)) = root.current_model().zip(root.composer_provider()) {
                if prefs.is_catalog_model_hidden(model, |id| root.scoped_model(&provider, id)) {
                    root.composer.set_model(None);
                }
            }
            Ok(())
        })
    }

    pub(in crate::root) fn hide_model(&mut self) -> Result<(), String> {
        self.set_model_visibility(&self.palette_query(), false)?;
        self.palette.close();
        Ok(())
    }

    pub(in crate::root) fn show_model(&mut self) -> Result<(), String> {
        self.set_model_visibility(&self.palette_query(), true)?;
        self.palette.close();
        Ok(())
    }
}
