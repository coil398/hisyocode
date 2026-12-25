use super::*;

impl RootView {
    pub(crate) fn apply_color_theme(&mut self, preset: ThemePreset) -> Result<(), String> {
        self.settings.set_theme_preset(preset);
        self.save_state_file("preferences.theme.save", self.settings.theme_save())?;
        self.fill.note(format!("カラーセット: {}", preset.label()));
        Ok(())
    }

    pub fn set_language(&mut self, lang: UiLanguage, cx: &mut Context<Self>) {
        self.last_error = self.change_language(lang).err();
        if let Some(error) = &self.last_error {
            self.fill.announce_error(error);
        }
        crate::app_menu::apply_language(self.fill.prefs.language, cx);
        cx.notify();
    }

    pub(in crate::root) fn change_language(&mut self, lang: UiLanguage) -> Result<(), String> {
        if lang == self.fill.prefs.language {
            return Ok(());
        }
        self.fill.prefs.language = lang;
        if self.palette.open && self.palette.argument.is_none() {
            self.palette.invalidate_search();
        }
        self.save_ui_preferences()?;
        self.fill.note(i18n::t(lang, "表示言語を日本語にしました", "Display language set to English."));
        Ok(())
    }

    pub(in crate::root) fn refresh_language(&mut self, cx: &mut Context<Self>) {
        if self.palette.open && self.palette.argument.is_none() {
            self.palette.invalidate_search();
        }
        crate::app_menu::apply_language(self.fill.prefs.language, cx);
    }

    pub(crate) fn label(&self, ja: &'static str) -> &'static str {
        ui_label(self.fill.prefs.language, ja)
    }

    pub(crate) fn set_text_size(&mut self, size: TextSize) -> Result<(), String> {
        if self.fill.prefs.text_size != size {
            self.fill.prefs.text_size = size;
            if self.desktop_services {
                self.save_ui_preferences()?;
            }
        }
        Ok(())
    }

    pub(crate) fn set_editor(&mut self, editor: &str) {
        self.fill.prefs.editor = editor.to_owned();
        if self.desktop_services {
            self.last_error = self.save_ui_preferences().err();
        }
    }

    pub(in crate::root) fn refresh_system_motion(&self, cx: &mut Context<Self>) {
        let preference = cx.background_executor().spawn(async { crate::motion_preference::system_reduced_motion() });
        cx.spawn(async move |root, cx| {
            let system = preference.await;
            let _ = root.update(cx, |root, cx| {
                cx.set_global(crate::theme::MotionPreference { system, setting: root.fill.prefs.reduced_motion });
                cx.notify();
            });
        }).detach();
    }

    pub(crate) fn set_chat_width(&mut self, width: hisyocode_core::ui_prefs::ChatWidth, cx: &mut Context<Self>) {
        self.fill.prefs.chat_width = width;
        if self.desktop_services {
            self.last_error = self.save_ui_preferences().err();
        }
        cx.notify();
    }

    /// 空の名前は標準の書体に戻す。
    pub(crate) fn set_conversation_font(&mut self, code: bool, family: &str, cx: &mut Context<Self>) {
        let target = if code { &mut self.fill.prefs.code_font } else { &mut self.fill.prefs.body_font };
        *target = family.to_owned();
        crate::theme::remeasure_text_rows(&self.detail_list, 1.);
        if self.desktop_services {
            self.last_error = self.save_ui_preferences().err();
        }
        cx.notify();
    }

    pub(crate) fn set_reduced_motion(&mut self, setting: hisyocode_core::ui_prefs::ReducedMotion, cx: &mut Context<Self>) {
        self.fill.prefs.reduced_motion = setting;
        let system = cx.try_global::<crate::theme::MotionPreference>().is_some_and(|preference| preference.system);
        cx.set_global(crate::theme::MotionPreference { system, setting });
        if self.desktop_services {
            self.last_error = self.save_ui_preferences().err();
        }
        cx.notify();
    }

    pub(crate) fn set_notify_sound(&mut self, sound: &str, cx: &mut Context<Self>) {
        self.fill.prefs.notify_sound = sound.to_owned();
        hisyocode_core::desktop::notify::set_sound(sound);
        if self.desktop_services {
            self.last_error = self.save_ui_preferences().err();
        }
        cx.notify();
    }

    pub(in crate::root) fn open_settings(&mut self) {
        self.resources.close_card();
        if !self.palette.open && self.focus != Focus::Palette {
            self.settings.return_focus = self.focus;
        }
        self.palette.close();
        self.composer_menu = None;
        self.pending_confirm = None;
        self.pending_child_worktree = None;
        self.settings.refresh_ips();
        self.settings.data_generation += 1;
        self.settings.open = true;
        self.settings.focus_nav = true;
        self.focus = Focus::Settings;
    }

    pub(crate) fn remember_settings_page(&mut self) {
        self.hermes.editing = None;
        if self.settings.page() != crate::settings::Page::Providers {
            self.settings.account_form = None;
            if self.focus == Focus::LoginTerminal {
                self.focus = Focus::Settings;
            }
        }
        self.plugins.settings_editing = None;
        let id = self.settings.page().id();
        if self.desktop_services && self.fill.prefs.settings_page != id {
            self.fill.prefs.settings_page = id.to_owned();
            self.last_error = self.save_ui_preferences().err();
        }
    }

    pub(in crate::root) fn close_settings(&mut self) {
        self.settings.finish_archive_key.clear();
        self.hermes.editing = None;
        self.settings.account_form = None;
        self.plugins.settings_editing = None;
        self.settings.mcp.issued = None;
        if self.settings.open {
            self.settings.open = false;
            self.settings.select_page(self.settings.page());
            self.settings.focus_nav = true;
            self.focus = if self.settings.return_focus == Focus::LoginTerminal {
                Focus::Composer
            } else {
                self.settings.return_focus
            };
        } else {
            self.focus = Focus::Composer;
        }
    }

    pub(crate) fn edit_settings_key(&mut self, command: &'static str) {
        let _ = self.dispatch("palette.open");
        self.settings.key_edit = None;
        self.palette.argument = crate::palette::argument_prompt(command);
        self.palette.edit_query(String::new());
    }

    pub(crate) fn set_default_permission(&mut self, mode: hisyocode_core::session::PermissionMode) -> Result<(), String> {
        let home = hisyocode_core::sys::home_dir();
        self.manual_command("preferences.defaults.save", move || {
            hisyocode_core::settings_catalog::update(|| hisyocode_core::settings_catalog::set_permission(&home, mode.clone()))?;
            Ok(mode)
        }, |root, mode| {
            root.refresh.frame.defaults.set_permission_mode(mode.clone());
            root.refresh.frame.default_permission = Some(mode);
            root.settings.data_generation += 1;
            Ok(())
        })
    }

    pub(crate) fn save_desktop_view(&self) {
        let home = self.refresh_home();
        let thread = self.list.selected_session().and_then(|session| {
            hisyocode_core::event_replay::thread_id_for(&home, &session.id.0)
        });
        if let Some(thread) = thread {
            if let Err(error) = links::save_background_view(&home, &thread) {
                hisyocode_core::dlog::err("desktop_background.save_view", &error);
            }
        } else {
            links::clear_background_view(&home);
        }
    }
}
