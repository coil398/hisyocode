use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use gpui::prelude::*;
use gpui::{div, px, rgb, AnyElement, ClickEvent, ClipboardItem, Context, SharedString};
use hisyocode_core::sidebar_plugins::{
    self, PluginBookmark, PluginDescriptor, PluginKind, SidebarPluginsConfig, SidebarPosition,
};

use super::{
    button, disclosure_icon, input_field, plugin_url_field, workspaces, Focus, InputField,
    RootView, Theme,
};
use crate::settings::{control_button, hint, setting_row, toggle_switch, Page};
use crate::ui::{icon, icon_button, icon_close_button, provider_logo, ButtonVariant, Icon};

#[derive(Default)]
pub(crate) struct PluginsPanel {
    pub(crate) descriptors: Vec<PluginDescriptor>,
    pub(crate) config: SidebarPluginsConfig,
    pub(crate) selected: Option<String>,
    pub(crate) url_drafts: BTreeMap<String, String>,
    pub(crate) page_url_draft: String,
    pub(crate) bookmark_title: String,
    pub(crate) bookmark_url: String,
    pub(crate) custom_name: String,
    pub(crate) custom_url: String,
    pub(crate) settings_editing: Option<(InputField, Option<String>)>,
    pub(crate) page_editing: Option<InputField>,
    pub(crate) probe_status: BTreeMap<String, String>,
    pub(crate) probe_busy: BTreeSet<String>,
    pub(crate) bottom_scroll: gpui::ScrollHandle,
}

impl PluginsPanel {
    pub(crate) fn new() -> Self {
        let mut this = Self {
            descriptors: sidebar_plugins::builtins(),
            config: SidebarPluginsConfig::default(),
            ..Self::default()
        };
        this.sync_url_drafts();
        this
    }

    pub(crate) fn descriptor(&self, id: &str) -> Option<&PluginDescriptor> {
        self.descriptors.iter().find(|desc| desc.id == id)
    }

    pub(crate) fn sync_url_drafts(&mut self) {
        let valid_ids: BTreeSet<&str> = self
            .descriptors
            .iter()
            .filter(|d| d.kind == PluginKind::WebPage)
            .map(|d| d.id.as_str())
            .collect();
        self.url_drafts.retain(|id, _| valid_ids.contains(id.as_str()));
        for desc in &self.descriptors {
            if desc.kind != PluginKind::WebPage {
                continue;
            }
            let url = sidebar_plugins::resolved_url(desc, self.config.state(&desc.id))
                .unwrap_or_default();
            self.url_drafts.insert(desc.id.clone(), url);
        }
    }

    pub(crate) fn url_draft(&self, id: &str) -> &str {
        self.url_drafts.get(id).map_or("", String::as_str)
    }

    pub(crate) fn settings_url_filter(&self) -> Option<&str> {
        match &self.settings_editing {
            Some((InputField::PluginSettingsUrl, Some(id))) => Some(id.as_str()),
            _ => None,
        }
    }

    pub(crate) fn editing_url_text(&self) -> &str {
        self.settings_url_filter()
            .map(|id| self.url_draft(id))
            .unwrap_or("")
    }

    pub(crate) fn set_editing_url_text(&mut self, text: String) {
        if let Some((_, Some(id))) = &self.settings_editing {
            self.url_drafts.insert(id.clone(), text);
        }
    }
}

impl RootView {
    fn plugins_home(&self) -> PathBuf {
        self.term_base
            .clone()
            .unwrap_or_else(hisyocode_core::sys::home_dir)
    }

    pub(super) fn start_plugins(&mut self, home: &Path) {
        self.plugins.descriptors = sidebar_plugins::load_descriptors(home);
        self.plugins.config = sidebar_plugins::load_config(home);
        self.hermes.collapsed = self
            .plugins
            .config
            .state("hermes")
            .is_some_and(|state| state.collapsed);
        self.plugins.sync_url_drafts();
    }

    pub(crate) fn is_plugin_enabled(&self, id: &str) -> bool {
        if id == "hermes" {
            self.hermes.enabled()
        } else {
            self.plugins
                .config
                .state(id)
                .is_some_and(|state| state.enabled)
        }
    }

    pub(crate) fn is_plugin_hidden(&self, id: &str) -> bool {
        self.plugins
            .config
            .state(id)
            .is_some_and(|state| state.hidden)
    }

    pub(crate) fn plugin_url(&self, id: &str) -> Option<String> {
        let desc = self.plugins.descriptor(id)?;
        sidebar_plugins::resolved_url(desc, self.plugins.config.state(id))
    }

    pub(crate) fn displaying_web_plugin(&self) -> bool {
        !self.new_thread.open
            && self.plugins.selected.as_deref().is_some_and(|id| {
                self.is_plugin_enabled(id)
                    && self
                        .plugins
                        .descriptor(id)
                        .is_some_and(|desc| desc.kind == PluginKind::WebPage)
            })
    }

    pub(crate) fn active_plugin_title(&self) -> Option<&str> {
        if !self.displaying_web_plugin() {
            return None;
        }
        let id = self.plugins.selected.as_deref()?;
        self.plugins.descriptor(id).map(|desc| desc.name.as_str())
    }

    pub(crate) fn visible_sidebar_plugins(&self) -> Vec<&PluginDescriptor> {
        if self.plugins.config.hidden {
            return Vec::new();
        }
        self.plugins
            .descriptors
            .iter()
            .filter(|desc| self.is_plugin_enabled(&desc.id) && !self.is_plugin_hidden(&desc.id))
            .collect()
    }

    pub(crate) fn has_visible_sidebar_plugins(&self) -> bool {
        !self.visible_sidebar_plugins().is_empty()
    }

    pub(crate) fn show_plugins_at(&self, pos: SidebarPosition) -> bool {
        self.plugins.config.position == pos && self.has_visible_sidebar_plugins()
    }

    pub(super) fn leave_plugin(&mut self) {
        self.plugins.selected = None;
        self.plugins.page_editing = None;
    }

    pub(super) fn select_plugin(&mut self, id: &str) -> Result<(), String> {
        let desc = self
            .plugins
            .descriptor(id)
            .cloned()
            .ok_or("プラグインがない")?;
        if !self.is_plugin_enabled(id) {
            return Err(format!("{} は未接続", desc.name));
        }
        if desc.kind == PluginKind::Hermes {
            self.leave_plugin();
            self.hermes.collapsed = false;
            self.plugins.config.state_mut("hermes").collapsed = false;
            let _ = self.save_plugins_config();
            return Ok(());
        }
        self.leave_hermes();
        self.usage_page.open = false;
        self.cancel_queue_edit();
        if self.new_thread.open {
            self.close_new_thread();
        }
        self.remote_selected = None;
        self.list.selected = None;
        self.live.selected_thread = None;
        self.marked.clear();
        self.find.close();
        self.close_file_view();
        self.composer_menu = None;
        self.thread_actions_open = false;
        self.plugins.selected = Some(desc.id.clone());
        self.plugins.page_url_draft = self.plugin_url(&desc.id).unwrap_or_default();
        self.plugins.bookmark_title.clear();
        self.plugins.bookmark_url.clear();
        self.plugins.page_editing = None;
        self.focus_composer();
        Ok(())
    }

    fn save_plugins_config(&self) -> Result<(), String> {
        let home = self.plugins_home();
        sidebar_plugins::save_config(&home, &self.plugins.config)
    }

    pub(super) fn mark_hermes_connected_visible(&mut self) {
        self.plugins.config.hidden = false;
        self.plugins.config.state_mut("hermes").hidden = false;
        let _ = self.save_plugins_config();
    }

    pub(super) fn toggle_plugins_visible(&mut self) -> Result<(), String> {
        self.plugins.config.hidden = !self.plugins.config.hidden;
        self.save_plugins_config()?;
        if self.plugins.config.hidden {
            self.fill
                .note("プラグインを隠した（設定 → プラグインで再表示）");
        }
        Ok(())
    }

    pub(super) fn toggle_plugins_collapsed(&mut self) -> Result<(), String> {
        self.plugins.config.collapsed = !self.plugins.config.collapsed;
        self.save_plugins_config()
    }

    pub(super) fn set_plugins_position(&mut self, pos: SidebarPosition) -> Result<(), String> {
        self.plugins.config.position = pos;
        self.save_plugins_config()
    }

    pub(super) fn toggle_plugins_position(&mut self) -> Result<(), String> {
        self.set_plugins_position(self.plugins.config.position.toggle())
    }

    pub(super) fn toggle_hermes_collapsed(&mut self) -> Result<(), String> {
        self.hermes.collapsed = !self.hermes.collapsed;
        self.plugins.config.state_mut("hermes").collapsed = self.hermes.collapsed;
        self.save_plugins_config()
    }

    pub(super) fn toggle_plugin_enabled(&mut self, id: &str) -> Result<(), String> {
        if id == "hermes" {
            return self.toggle_hermes();
        }
        if self.plugins.descriptor(id).is_none() {
            return Err("プラグインがない".into());
        }
        let next = !self.is_plugin_enabled(id);
        {
            let state = self.plugins.config.state_mut(id);
            state.enabled = next;
            if next {
                state.hidden = false;
            }
        }
        if next {
            self.plugins.config.hidden = false;
        } else if self.plugins.selected.as_deref() == Some(id) {
            self.leave_plugin();
        }
        self.save_plugins_config()
    }

    pub(super) fn toggle_plugin_hidden(&mut self, id: &str) -> Result<(), String> {
        if self.plugins.descriptor(id).is_none() {
            return Err("プラグインがない".into());
        }
        let next = !self.is_plugin_hidden(id);
        self.plugins.config.state_mut(id).hidden = next;
        if !next {
            self.plugins.config.hidden = false;
        }
        self.save_plugins_config()
    }

    fn toggle_plugin_row_collapsed(&mut self, id: &str) -> Result<(), String> {
        if self.plugins.descriptor(id).is_none() {
            return Err("プラグインがない".into());
        }
        let state = self.plugins.config.state_mut(id);
        state.collapsed = !state.collapsed;
        self.save_plugins_config()
    }

    pub(super) fn save_plugin_url(&mut self, id: &str, raw: &str) -> Result<(), String> {
        let desc = self
            .plugins
            .descriptor(id)
            .cloned()
            .ok_or("プラグインがない")?;
        let url = sidebar_plugins::validate_web_url(raw)?;
        let stored = if desc.default_url.as_deref() == Some(url.as_str()) {
            None
        } else {
            Some(url.clone())
        };
        self.plugins.config.state_mut(id).url = stored;
        self.save_plugins_config()?;
        self.plugins.url_drafts.insert(id.to_owned(), url.clone());
        if self.plugins.selected.as_deref() == Some(id) {
            self.plugins.page_url_draft = url;
            self.plugins.page_editing = None;
        }
        self.plugins.settings_editing = None;
        self.plugins.probe_status.remove(id);
        self.fill.note("保存した");
        Ok(())
    }

    fn reset_plugin_url(&mut self, id: &str) -> Result<(), String> {
        let desc = self
            .plugins
            .descriptor(id)
            .cloned()
            .ok_or("プラグインがない")?;
        self.plugins.config.state_mut(id).url = None;
        self.save_plugins_config()?;
        let default_url = desc.default_url.unwrap_or_default();
        self.plugins
            .url_drafts
            .insert(id.to_owned(), default_url.clone());
        if self.plugins.selected.as_deref() == Some(id) {
            self.plugins.page_url_draft = default_url;
            self.plugins.page_editing = None;
        }
        self.plugins.settings_editing = None;
        self.plugins.probe_status.remove(id);
        self.fill.note("既定に戻した");
        Ok(())
    }

    pub(super) fn open_plugin_url(&self, raw: &str) -> Result<(), String> {
        let url = sidebar_plugins::validate_web_url(raw)?;
        hisyocode_core::sys::open_url(&url)
    }

    pub(super) fn open_plugin_default_url(&self, id: &str) -> Result<(), String> {
        let url = self.plugin_url(id).ok_or("URL がない")?;
        self.open_plugin_url(&url)
    }

    pub(super) fn add_plugin_bookmark(&mut self) -> Result<(), String> {
        let Some(id) = self.plugins.selected.clone() else {
            return Err("プラグインを選ぶ".into());
        };
        let url = sidebar_plugins::validate_web_url(&self.plugins.bookmark_url)?;
        let title = self.plugins.bookmark_title.trim();
        let title = if title.is_empty() {
            sidebar_plugins::host_label(&url)
        } else {
            title.to_owned()
        };
        {
            let state = self.plugins.config.state_mut(&id);
            state.bookmarks.push(PluginBookmark { title, url });
            state.collapsed = false;
        }
        self.save_plugins_config()?;
        self.plugins.bookmark_title.clear();
        self.plugins.bookmark_url.clear();
        self.plugins.page_editing = None;
        self.fill.note("追加した");
        Ok(())
    }

    fn remove_plugin_bookmark(&mut self, id: &str, index: usize) -> Result<(), String> {
        let state = self.plugins.config.state_mut(id);
        if index < state.bookmarks.len() {
            state.bookmarks.remove(index);
            self.save_plugins_config()?;
        }
        Ok(())
    }

    pub(super) fn add_custom_plugin(&mut self) -> Result<(), String> {
        let home = self.plugins_home();
        let desc = sidebar_plugins::save_custom_manifest(
            &home,
            &self.plugins.custom_name,
            &self.plugins.custom_url,
        )?;
        self.plugins.descriptors = sidebar_plugins::load_descriptors(&home);
        {
            let state = self.plugins.config.state_mut(&desc.id);
            state.enabled = true;
            state.hidden = false;
        }
        self.plugins.config.hidden = false;
        self.save_plugins_config()?;
        self.plugins.sync_url_drafts();
        self.plugins.custom_name.clear();
        self.plugins.custom_url.clear();
        self.plugins.settings_editing = None;
        self.fill.note("追加した");
        Ok(())
    }

    pub(super) fn remove_custom_plugin(&mut self, id: &str) -> Result<(), String> {
        let home = self.plugins_home();
        sidebar_plugins::remove_custom_manifest(&home, id)?;
        self.plugins.config.plugins.remove(id);
        self.plugins.url_drafts.remove(id);
        self.plugins.probe_status.remove(id);
        if self.plugins.selected.as_deref() == Some(id) {
            self.leave_plugin();
        }
        self.plugins.descriptors = sidebar_plugins::load_descriptors(&home);
        self.save_plugins_config()?;
        self.fill.note("削除した");
        Ok(())
    }

    pub(super) fn probe_plugin(&mut self, id: String, cx: &mut Context<Self>) -> Result<(), String> {
        let url = self.plugin_url(&id).ok_or("URL がない")?;
        if self.plugins.probe_busy.contains(&id) {
            return Ok(());
        }
        self.plugins.probe_busy.insert(id.clone());
        self.plugins
            .probe_status
            .insert(id.clone(), "確認中…".into());
        cx.spawn(async move |view, cx| {
            let result = cx
                .background_executor()
                .spawn(async move { sidebar_plugins::probe_url(&url) })
                .await;
            let _ = view.update(cx, |root, cx| {
                root.plugins.probe_busy.remove(&id);
                let text = match result {
                    Ok(code) => format!("応答 {code}"),
                    Err(err) => err,
                };
                root.plugins.probe_status.insert(id, text);
                cx.notify();
            });
        })
        .detach();
        Ok(())
    }

    pub(super) fn open_plugin_mcp(&mut self, id: &str) -> Result<(), String> {
        let client = self
            .plugins
            .descriptor(id)
            .and_then(|desc| desc.mcp_client.as_deref())
            .unwrap_or(id);
        self.settings.mcp.select_client(client);
        self.open_settings();
        self.settings.select_page(Page::Sharing);
        self.remember_settings_page();
        Ok(())
    }

    pub(super) fn dispatch_plugin_command(&mut self, command: &str) -> Option<Result<(), String>> {
        match command {
            "plugins.openSettings" => {
                self.open_settings();
                self.settings.select_page(Page::Plugins);
                self.remember_settings_page();
                Some(Ok(()))
            }
            "plugins.toggleVisible" => Some(self.toggle_plugins_visible()),
            "plugins.toggleCollapsed" => Some(self.toggle_plugins_collapsed()),
            "plugins.position.top" => Some(self.set_plugins_position(SidebarPosition::Top)),
            "plugins.position.bottom" => Some(self.set_plugins_position(SidebarPosition::Bottom)),
            "plugins.position.toggle" => Some(self.toggle_plugins_position()),
            "plugin.addCustom" => Some(self.add_custom_plugin()),
            "plugin.addBookmark" => Some(self.add_plugin_bookmark()),
            _ => {
                let (verb, id) = command.split_once(':')?;
                match verb {
                    "plugin.toggle" => Some(self.toggle_plugin_enabled(id)),
                    "plugin.saveUrl" => {
                        let draft = if self.plugins.selected.as_deref() == Some(id)
                            && self.plugins.page_editing == Some(InputField::PluginPageUrl)
                        {
                            self.plugins.page_url_draft.clone()
                        } else {
                            self.plugins.url_draft(id).to_owned()
                        };
                        Some(self.save_plugin_url(id, &draft))
                    }
                    "plugin.open" => Some(self.open_plugin_default_url(id)),
                    "plugin.select" => Some(self.select_plugin(id)),
                    "plugin.toggleHidden" => Some(self.toggle_plugin_hidden(id)),
                    "plugin.removeCustom" => Some(self.remove_custom_plugin(id)),
                    "plugin.openMcp" => Some(self.open_plugin_mcp(id)),
                    _ => None,
                }
            }
        }
    }

    pub(super) fn handle_plugin_settings_key(&mut self, key: &str) -> Option<Result<(), String>> {
        if self.settings.focused_filter.is_some() || self.settings.search_focused {
            return None;
        }
        let (field, target_id) = self.plugins.settings_editing.clone()?;
        match key {
            "enter" => match field {
                InputField::PluginSettingsUrl => {
                    let id = target_id?;
                    let draft = self.plugins.url_draft(&id).to_owned();
                    Some(self.save_plugin_url(&id, &draft))
                }
                InputField::CustomPluginName | InputField::CustomPluginUrl => {
                    Some(self.add_custom_plugin())
                }
                _ => None,
            },
            "backspace" => {
                match field {
                    InputField::PluginSettingsUrl => {
                        if let Some(id) = target_id {
                            if let Some(draft) = self.plugins.url_drafts.get_mut(&id) {
                                draft.pop();
                            }
                        }
                    }
                    InputField::CustomPluginName => {
                        self.plugins.custom_name.pop();
                    }
                    InputField::CustomPluginUrl => {
                        self.plugins.custom_url.pop();
                    }
                    _ => return None,
                }
                Some(Ok(()))
            }
            _ => None,
        }
    }

    pub(super) fn handle_web_plugin_page_key(&mut self, key: &str) -> Option<Result<(), String>> {
        if !self.displaying_web_plugin()
            || self.palette.open
            || self.settings.open
            || self.pending_confirm.is_some()
        {
            return None;
        }
        let field = self.plugins.page_editing?;
        match key {
            "escape" => {
                self.plugins.page_editing = None;
                Some(Ok(()))
            }
            "enter" => match field {
                InputField::PluginPageUrl => {
                    let id = self.plugins.selected.clone()?;
                    let draft = self.plugins.page_url_draft.clone();
                    Some(self.save_plugin_url(&id, &draft))
                }
                InputField::PluginBookmarkTitle | InputField::PluginBookmarkUrl => {
                    Some(self.add_plugin_bookmark())
                }
                _ => None,
            },
            "backspace" => {
                match field {
                    InputField::PluginPageUrl => {
                        self.plugins.page_url_draft.pop();
                    }
                    InputField::PluginBookmarkTitle => {
                        self.plugins.bookmark_title.pop();
                    }
                    InputField::PluginBookmarkUrl => {
                        self.plugins.bookmark_url.pop();
                    }
                    _ => return None,
                }
                Some(Ok(()))
            }
            _ => None,
        }
    }

    pub(super) fn render_plugins_sidebar_section(
        &self,
        pos: SidebarPosition,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = Theme::current();
        let visible = self.visible_sidebar_plugins();
        let open = !self.plugins.config.collapsed;
        let (pos_icon, pos_tip) = match pos {
            SidebarPosition::Top => (Icon::ArrowDown, "プラグインを下へ移動"),
            SidebarPosition::Bottom => (Icon::ArrowUp, "プラグインを上へ移動"),
        };
        let header = div()
            .id("plugins-group-header")
            .debug_selector(|| "plugins-group-header".into())
            .group("plugins-header")
            .flex()
            .items_center()
            .gap_1()
            .min_w_0()
            .px_1()
            .child(
                workspaces::disclosure_header("plugins-group-toggle", theme, cx, |root| {
                    root.toggle_plugins_collapsed()
                })
                .debug_selector(|| "plugins-group-toggle".into())
                .flex()
                .flex_1()
                .min_w_0()
                .items_center()
                .gap_1()
                .px_1()
                .py_1()
                .text_size(crate::theme::TEXT_MICRO)
                .text_color(rgb(theme.fg[1]))
                .child(disclosure_icon(open, theme))
                .child(div().flex_1().min_w_0().child("プラグイン"))
                .child(
                    div()
                        .flex_shrink_0()
                        .px_1()
                        .font_family(crate::theme::font_mono())
                        .child(visible.len().to_string()),
                ),
            )
            .child(
                icon_button(
                    "plugins-position-toggle",
                    pos_icon,
                    pos_tip,
                    ButtonVariant::Ghost,
                    false,
                    true,
                    theme,
                )
                .debug_selector(|| "plugins-position-toggle".into())
                .size(px(22.))
                .on_click(cx.listener(|root, _: &ClickEvent, _, cx| {
                    root.last_error = root.toggle_plugins_position().err();
                    cx.notify();
                })),
            )
            .child(
                icon_button(
                    "plugins-hide",
                    Icon::EyeOff,
                    "サイドバーから隠す",
                    ButtonVariant::Ghost,
                    false,
                    true,
                    theme,
                )
                .debug_selector(|| "plugins-hide".into())
                .size(px(22.))
                .on_click(cx.listener(|root, _: &ClickEvent, _, cx| {
                    root.last_error = root.toggle_plugins_visible().err();
                    cx.notify();
                })),
            );

        let mut root_box = div()
            .id("plugins-group")
            .debug_selector(|| "plugins-group".into())
            .flex()
            .flex_col()
            .w_full()
            .flex_shrink_0()
            .child(header);

        if open {
            let children = visible
                .into_iter()
                .map(|desc| match desc.kind {
                    PluginKind::Hermes => self.render_hermes_group(cx),
                    PluginKind::WebPage => self.render_web_plugin_sidebar_row(desc, theme, cx),
                })
                .collect::<Vec<_>>();
            let body = if pos == SidebarPosition::Bottom {
                div()
                    .id("plugins-bottom-body")
                    .flex()
                    .flex_col()
                    .gap_1()
                    .w_full()
                    .max_h(px(260.))
                    .overflow_y_scroll()
                    .track_scroll(&self.plugins.bottom_scroll)
                    .children(children)
                    .into_any_element()
            } else {
                div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .w_full()
                    .children(children)
                    .into_any_element()
            };
            root_box = root_box.child(body);
        }

        root_box.into_any_element()
    }

    fn render_web_plugin_sidebar_row(
        &self,
        desc: &PluginDescriptor,
        theme: Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let id = desc.id.clone();
        let selected =
            self.displaying_web_plugin() && self.plugins.selected.as_deref() == Some(id.as_str());
        let state = self.plugins.config.state(&id);
        let bookmarks = state.map_or(&[][..], |s| s.bookmarks.as_slice());
        let open_bookmarks = !state.is_some_and(|s| s.collapsed);
        let url = self.plugin_url(&id).unwrap_or_default();
        let host = sidebar_plugins::host_label(&url);
        let logo = desc
            .icon
            .as_deref()
            .and_then(|name| provider_logo(name, px(14.)))
            .unwrap_or_else(|| {
                div()
                    .size(px(14.))
                    .flex_shrink_0()
                    .child(icon(Icon::Globe, px(14.), theme.fg[1]))
            });

        let select_id = id.clone();
        let open_id = id.clone();
        let collapse_id = id.clone();
        let row_id = format!("plugin-row-{id}");
        let row_selector = row_id.clone();
        let open_btn_id = format!("plugin-open-{id}");
        let open_btn_selector = open_btn_id.clone();

        let row = div()
            .id(SharedString::from(row_id))
            .debug_selector(move || row_selector.clone())
            .flex()
            .items_center()
            .gap_1()
            .w_full()
            .min_w_0()
            .px_2()
            .py_1()
            .rounded(crate::theme::R_SM)
            .cursor_pointer()
            .when(selected, |row| row.bg(rgb(theme.bg[2])))
            .when(!selected, |row| {
                row.hover(|style| style.bg(Theme::mix(theme.bg[2], theme.bg[0], 60)))
            })
            .when(!bookmarks.is_empty(), |row| {
                let btn_id = format!("plugin-collapse-{collapse_id}");
                row.child(
                    div()
                        .id(SharedString::from(btn_id))
                        .p_0p5()
                        .rounded(crate::theme::R_XS)
                        .hover(|style| style.bg(rgb(theme.bg[2])))
                        .child(disclosure_icon(open_bookmarks, theme))
                        .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                            cx.stop_propagation();
                            root.last_error = root.toggle_plugin_row_collapsed(&collapse_id).err();
                            cx.notify();
                        })),
                )
            })
            .child(
                div()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_w_0()
                    .gap_1()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_1()
                            .min_w_0()
                            .child(logo)
                            .child(
                                crate::theme::single_line(desc.name.clone()).font_weight(
                                    if selected {
                                        gpui::FontWeight::SEMIBOLD
                                    } else {
                                        gpui::FontWeight::MEDIUM
                                    },
                                ),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_1()
                            .min_w_0()
                            .text_size(crate::theme::TEXT_MICRO)
                            .text_color(rgb(theme.fg[1]))
                            .child(crate::theme::dot(theme.success))
                            .child(crate::theme::single_line(host)),
                    ),
            )
            .child(
                icon_button(
                    SharedString::from(open_btn_id),
                    Icon::ExternalLink,
                    "ブラウザで開く",
                    ButtonVariant::Ghost,
                    false,
                    true,
                    theme,
                )
                .debug_selector(move || open_btn_selector.clone())
                .size(px(22.))
                .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                    cx.stop_propagation();
                    root.last_error = root.open_plugin_default_url(&open_id).err();
                    cx.notify();
                })),
            )
            .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                root.last_error = root.select_plugin(&select_id).err();
                cx.notify();
            }));

        let mut container = div().flex().flex_col().w_full().min_w_0().child(row);
        if !bookmarks.is_empty() && open_bookmarks {
            let plugin_id = id;
            container = container.children(bookmarks.iter().enumerate().map(|(index, item)| {
                let target_url = item.url.clone();
                let item_id = format!("plugin-bookmark-row-{plugin_id}-{index}");
                div()
                    .id(SharedString::from(item_id))
                    .flex()
                    .items_center()
                    .gap_1()
                    .w_full()
                    .min_w_0()
                    .pl_6()
                    .pr_2()
                    .py_1()
                    .rounded(crate::theme::R_SM)
                    .cursor_pointer()
                    .text_size(crate::theme::TEXT_XS)
                    .text_color(rgb(theme.fg[1]))
                    .hover(|style| style.bg(rgb(theme.bg[2])).text_color(rgb(theme.fg[0])))
                    .child(icon(Icon::ExternalLink, px(12.), theme.fg[1]))
                    .child(crate::theme::single_line(item.title.clone()).flex_1())
                    .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                        root.last_error = root.open_plugin_url(&target_url).err();
                        cx.notify();
                    }))
            }));
        }
        container.into_any_element()
    }

    pub(super) fn render_plugins_rail_items(&self, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let theme = Theme::current();
        self.visible_sidebar_plugins()
            .into_iter()
            .map(|desc| {
                if desc.kind == PluginKind::Hermes {
                    return super::command_button_with_tooltip(
                        cx,
                        "sidebar.toggle",
                        "H",
                        "Hermes · サイドバーを開く",
                        theme,
                    )
                    .id("hermes-rail")
                    .into_any_element();
                }
                let id = desc.id.clone();
                let rail_id = format!("plugin-rail-{id}");
                let selected = self.displaying_web_plugin()
                    && self.plugins.selected.as_deref() == Some(id.as_str());
                let initial: String = desc.name.chars().take(1).collect();
                let url = self.plugin_url(&id).unwrap_or_default();
                let tip = format!("{} · {}", desc.name, sidebar_plugins::host_label(&url));
                div()
                    .id(SharedString::from(rail_id))
                    .flex()
                    .items_center()
                    .justify_center()
                    .w(crate::theme::SP_8)
                    .h(crate::theme::SP_8)
                    .rounded(crate::theme::R_MD)
                    .cursor_pointer()
                    .bg(rgb(if selected { theme.bg[2] } else { theme.card }))
                    .text_size(crate::theme::TEXT_XS)
                    .text_color(rgb(theme.fg[0]))
                    .hover(|style| style.bg(rgb(theme.bg[2])))
                    .tooltip(crate::theme::tooltip(tip))
                    .child(SharedString::from(initial))
                    .relative()
                    .child(
                        crate::theme::dot(theme.success)
                            .absolute()
                            .top(px(3.))
                            .right(px(3.)),
                    )
                    .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                        root.last_error = root.select_plugin(&id).err();
                        cx.notify();
                    }))
                    .into_any_element()
            })
            .collect()
    }

    pub(super) fn render_web_plugin_header(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = Theme::current();
        let Some(id) = self.plugins.selected.clone() else {
            return div().into_any_element();
        };
        let Some(desc) = self.plugins.descriptor(&id) else {
            return div().into_any_element();
        };
        let url = self.plugin_url(&id).unwrap_or_default();
        let host = sidebar_plugins::host_label(&url);
        let logo = desc
            .icon
            .as_deref()
            .and_then(|name| provider_logo(name, px(16.)))
            .unwrap_or_else(|| {
                div()
                    .size(px(16.))
                    .flex_shrink_0()
                    .child(icon(Icon::Globe, px(16.), theme.fg[1]))
            });
        let open_id = id.clone();
        let copy_url = url.clone();

        div()
            .id("plugin-page-header")
            .debug_selector(|| "plugin-page-header".into())
            .h(crate::theme::TOPBAR_H)
            .flex()
            .items_center()
            .w_full()
            .min_w_0()
            .gap_2()
            .px(crate::theme::SP_4)
            .flex_shrink_0()
            .border_b_1()
            .border_color(rgb(theme.line))
            .child(logo)
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .child(crate::theme::single_line(desc.name.clone())),
            )
            .child(
                div()
                    .text_color(rgb(theme.fg[1]))
                    .text_size(crate::theme::TEXT_XS)
                    .child(crate::theme::single_line(host)),
            )
            .child(
                control_button("plugin-page-copy", "URL をコピー", false, theme).on_click(
                    cx.listener(move |root, _: &ClickEvent, _, cx| {
                        cx.write_to_clipboard(ClipboardItem::new_string(copy_url.clone()));
                        root.fill.note("コピーした");
                        cx.notify();
                    }),
                ),
            )
            .child(
                control_button("plugin-page-settings", "設定", false, theme).on_click(
                    cx.listener(|root, _: &ClickEvent, _, cx| {
                        root.last_error = root.dispatch("plugins.openSettings").err();
                        cx.notify();
                    }),
                ),
            )
            .child(
                div()
                    .id("plugin-page-open")
                    .debug_selector(|| "plugin-page-open".into())
                    .h(crate::theme::CONTROL_SM_H)
                    .px_3()
                    .rounded(crate::theme::R_SM)
                    .bg(rgb(theme.accent))
                    .text_color(rgb(theme.on_accent))
                    .text_size(crate::theme::TEXT_XS)
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .flex()
                    .items_center()
                    .gap_1()
                    .cursor_pointer()
                    .child(icon(Icon::ExternalLink, px(13.), theme.on_accent))
                    .child("ブラウザで開く")
                    .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                        root.last_error = root.open_plugin_default_url(&open_id).err();
                        cx.notify();
                    })),
            )
            .into_any_element()
    }

    pub(super) fn render_web_plugin_body(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = Theme::current();
        let Some(id) = self.plugins.selected.clone() else {
            return div().into_any_element();
        };
        let Some(desc) = self.plugins.descriptor(&id) else {
            return div().into_any_element();
        };
        let url = self.plugin_url(&id).unwrap_or_default();
        let bookmarks = self
            .plugins
            .config
            .state(&id)
            .map_or(&[][..], |state| state.bookmarks.as_slice());
        let dirty = self.plugins.page_url_draft.trim() != url.trim();
        let custom_saved = desc
            .default_url
            .as_deref()
            .is_some_and(|default| default != url);
        let probe = self.plugins.probe_status.get(&id).cloned();

        let save_id = id.clone();
        let reset_id = id.clone();
        let probe_id = id.clone();
        let mcp_id = id.clone();

        let url_card = div()
            .flex()
            .flex_col()
            .gap_3()
            .p_4()
            .rounded(crate::theme::R_MD)
            .border_1()
            .border_color(rgb(theme.line))
            .bg(rgb(theme.card))
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap_1()
                            .child(
                                div()
                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                    .child("接続先 URL"),
                            )
                            .child(hint(desc.description.clone(), theme)),
                    )
                    .when_some(probe, |row, status| {
                        row.child(hint(status, theme))
                    }),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(
                        div()
                            .id("plugin-page-url")
                            .debug_selector(|| "plugin-page-url".into())
                            .flex_1()
                            .min_w_0()
                            .h(crate::theme::CONTROL_H)
                            .px_2()
                            .flex()
                            .items_center()
                            .rounded(crate::theme::R_SM)
                            .border_1()
                            .bg(rgb(theme.bg[1]))
                            .cursor_text()
                            .border_color(rgb(
                                if self.plugins.page_editing == Some(InputField::PluginPageUrl) {
                                    theme.ring
                                } else {
                                    theme.line_strong
                                },
                            ))
                            .child(input_field(
                                &self.text_input,
                                InputField::PluginPageUrl,
                                &self.plugins.page_url_draft,
                                "https://...",
                                cx,
                            ))
                            .on_mouse_down(
                                gpui::MouseButton::Left,
                                cx.listener(|root, _, window, cx| {
                                    root.plugins.page_editing = Some(InputField::PluginPageUrl);
                                    root.focus_composer();
                                    root.ensure_focus(cx).focus(window);
                                    cx.notify();
                                }),
                            ),
                    )
                    .when(dirty, |row| {
                        row.child(
                            control_button("plugin-page-url-save", "保存", true, theme).on_click(
                                cx.listener(move |root, _: &ClickEvent, _, cx| {
                                    let draft = root.plugins.page_url_draft.clone();
                                    root.last_error = root.save_plugin_url(&save_id, &draft).err();
                                    cx.notify();
                                }),
                            ),
                        )
                    })
                    .when(custom_saved, |row| {
                        row.child(
                            control_button("plugin-page-url-reset", "既定に戻す", false, theme)
                                .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                                    root.last_error = root.reset_plugin_url(&reset_id).err();
                                    cx.notify();
                                })),
                        )
                    })
                    .child(
                        control_button("plugin-page-probe", "接続確認", false, theme).on_click(
                            cx.listener(move |root, _: &ClickEvent, _, cx| {
                                root.last_error = root.probe_plugin(probe_id.clone(), cx).err();
                                cx.notify();
                            }),
                        ),
                    ),
            );

        let bookmark_card = div()
            .flex()
            .flex_col()
            .gap_3()
            .p_4()
            .rounded(crate::theme::R_MD)
            .border_1()
            .border_color(rgb(theme.line))
            .bg(rgb(theme.card))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child(
                        div()
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .child("よく使うページ"),
                    )
                    .child(hint("ボットやワークスペースの個別 URL を追加するとサイドバーからも開ける", theme)),
            )
            .when(!bookmarks.is_empty(), |card| {
                let bm_plugin = id.clone();
                card.child(div().flex().flex_col().gap_1().children(bookmarks.iter().enumerate().map(
                    |(index, item)| {
                        let open_target = item.url.clone();
                        let del_plugin = bm_plugin.clone();
                        div()
                            .id(("plugin-bookmark", index))
                            .flex()
                            .items_center()
                            .gap_2()
                            .px_2()
                            .py_1()
                            .rounded(crate::theme::R_SM)
                            .bg(rgb(theme.bg[1]))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .flex()
                                    .flex_col()
                                    .child(crate::theme::single_line(item.title.clone()))
                                    .child(
                                        div()
                                            .text_size(crate::theme::TEXT_MICRO)
                                            .text_color(rgb(theme.fg[1]))
                                            .child(crate::theme::single_line(item.url.clone())),
                                    ),
                            )
                            .child(
                                control_button(format!("plugin-bm-open-{index}"), "開く", false, theme)
                                    .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                                        root.last_error = root.open_plugin_url(&open_target).err();
                                        cx.notify();
                                    })),
                            )
                            .child(
                                icon_close_button(("plugin-bm-del", index), theme)
                                    .tooltip(crate::theme::tooltip("削除"))
                                    .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                                        root.last_error =
                                            root.remove_plugin_bookmark(&del_plugin, index).err();
                                        cx.notify();
                                    })),
                            )
                    },
                )))
            })
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(
                        div()
                            .id("plugin-bookmark-title")
                            .w(px(160.))
                            .h(crate::theme::CONTROL_H)
                            .px_2()
                            .flex()
                            .items_center()
                            .rounded(crate::theme::R_SM)
                            .border_1()
                            .bg(rgb(theme.bg[1]))
                            .cursor_text()
                            .border_color(rgb(
                                if self.plugins.page_editing == Some(InputField::PluginBookmarkTitle)
                                {
                                    theme.ring
                                } else {
                                    theme.line_strong
                                },
                            ))
                            .child(input_field(
                                &self.text_input,
                                InputField::PluginBookmarkTitle,
                                &self.plugins.bookmark_title,
                                "名前（任意）",
                                cx,
                            ))
                            .on_mouse_down(
                                gpui::MouseButton::Left,
                                cx.listener(|root, _, window, cx| {
                                    root.plugins.page_editing =
                                        Some(InputField::PluginBookmarkTitle);
                                    root.focus_composer();
                                    root.ensure_focus(cx).focus(window);
                                    cx.notify();
                                }),
                            ),
                    )
                    .child(
                        div()
                            .id("plugin-bookmark-url")
                            .flex_1()
                            .min_w_0()
                            .h(crate::theme::CONTROL_H)
                            .px_2()
                            .flex()
                            .items_center()
                            .rounded(crate::theme::R_SM)
                            .border_1()
                            .bg(rgb(theme.bg[1]))
                            .cursor_text()
                            .border_color(rgb(
                                if self.plugins.page_editing == Some(InputField::PluginBookmarkUrl) {
                                    theme.ring
                                } else {
                                    theme.line_strong
                                },
                            ))
                            .child(input_field(
                                &self.text_input,
                                InputField::PluginBookmarkUrl,
                                &self.plugins.bookmark_url,
                                "https://...",
                                cx,
                            ))
                            .on_mouse_down(
                                gpui::MouseButton::Left,
                                cx.listener(|root, _, window, cx| {
                                    root.plugins.page_editing = Some(InputField::PluginBookmarkUrl);
                                    root.focus_composer();
                                    root.ensure_focus(cx).focus(window);
                                    cx.notify();
                                }),
                            ),
                    )
                    .child(button(
                        cx,
                        "plugin-bookmark-add",
                        "追加",
                        theme.accent,
                        theme.on_accent,
                        "plugin.addBookmark",
                    )),
            );

        let mut body = div()
            .id("plugin-page-body")
            .debug_selector(|| "plugin-page-body".into())
            .w_full()
            .max_w(crate::theme::CHAT_W)
            .mx_auto()
            .px(crate::theme::SP_4)
            .py(crate::theme::SP_6)
            .flex()
            .flex_col()
            .gap_3()
            .child(url_card)
            .child(bookmark_card);

        if desc.mcp_client.is_some() {
            body = body.child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_3()
                    .p_4()
                    .rounded(crate::theme::R_MD)
                    .border_1()
                    .border_color(rgb(theme.line))
                    .bg(rgb(theme.card))
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap_1()
                            .child(
                                div()
                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                    .child("MCP で hisyocode へつなぐ"),
                            )
                            .child(hint(
                                format!(
                                    "{} の設定画面へ貼る接続手順を「共有とアクセス」で確認できる",
                                    desc.name
                                ),
                                theme,
                            )),
                    )
                    .child(
                        control_button("plugin-page-mcp", "MCP 共有を開く", false, theme).on_click(
                            cx.listener(move |root, _: &ClickEvent, _, cx| {
                                root.last_error = root.open_plugin_mcp(&mcp_id).err();
                                cx.notify();
                            }),
                        ),
                    ),
            );
        }

        body.into_any_element()
    }

    pub(crate) fn render_plugins_visibility_settings(
        &self,
        theme: Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let visible = !self.plugins.config.hidden;
        div()
            .id("plugins-visibility")
            .debug_selector(|| "settings-row-plugins-visibility".into())
            .flex()
            .flex_col()
            .w_full()
            .min_w_0()
            .border_b_1()
            .border_color(rgb(theme.line))
            .child(setting_row(
                "左サイドバーに表示",
                "接続中のプラグインを一覧に出す",
                toggle_switch("plugins-visibility-toggle", "左サイドバーに表示", visible, theme)
                    .on_click(cx.listener(|root, _: &ClickEvent, _, cx| {
                        root.last_error = root.dispatch("plugins.toggleVisible").err();
                        cx.notify();
                    })),
                theme,
            ))
            .into_any_element()
    }

    pub(crate) fn render_plugins_position_settings(
        &self,
        theme: Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let pos = self.plugins.config.position;
        let control = div()
            .flex()
            .gap_1()
            .child(
                control_button(
                    "plugins-pos-top",
                    "上",
                    pos == SidebarPosition::Top,
                    theme,
                )
                .on_click(cx.listener(|root, _: &ClickEvent, _, cx| {
                    root.last_error = root.dispatch("plugins.position.top").err();
                    cx.notify();
                })),
            )
            .child(
                control_button(
                    "plugins-pos-bottom",
                    "下",
                    pos == SidebarPosition::Bottom,
                    theme,
                )
                .on_click(cx.listener(|root, _: &ClickEvent, _, cx| {
                    root.last_error = root.dispatch("plugins.position.bottom").err();
                    cx.notify();
                })),
            );
        div()
            .id("plugins-position")
            .debug_selector(|| "settings-row-plugins-position".into())
            .flex()
            .flex_col()
            .w_full()
            .min_w_0()
            .border_b_1()
            .border_color(rgb(theme.line))
            .child(setting_row(
                "左サイドバーの位置",
                "ワークスペースの上か下に出す",
                control,
                theme,
            ))
            .into_any_element()
    }

    pub(crate) fn render_web_plugin_settings(
        &self,
        id: &str,
        theme: Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let Some(desc) = self.plugins.descriptor(id) else {
            return div().into_any_element();
        };
        let enabled = self.is_plugin_enabled(id);
        let hidden = self.is_plugin_hidden(id);
        let saved_url = self.plugin_url(id).unwrap_or_default();
        let draft_url = self.plugins.url_draft(id);
        let dirty = draft_url.trim() != saved_url.trim();
        let editing = self.plugins.settings_editing.as_ref()
            == Some(&(InputField::PluginSettingsUrl, Some(desc.id.clone())));

        let toggle_id = desc.id.clone();
        let edit_id = desc.id.clone();
        let save_id = desc.id.clone();
        let open_id = desc.id.clone();
        let hide_id = desc.id.clone();
        let mcp_id = desc.id.clone();
        let del_id = desc.id.clone();
        let row_id = format!("settings-row-plugin-{}", desc.id);
        let row_selector = row_id.clone();
        let url_box_id = format!("plugin-url-{}", desc.id);
        let url_box_selector = url_box_id.clone();
        let switch_id = format!("plugin-toggle-{}", desc.id);
        let logo = desc
            .icon
            .as_deref()
            .and_then(|name| provider_logo(name, px(14.)))
            .unwrap_or_else(|| {
                div()
                    .size(px(14.))
                    .flex_shrink_0()
                    .child(icon(Icon::Globe, px(14.), theme.fg[1]))
            });

        let status = if enabled {
            format!("接続中 · {}", sidebar_plugins::host_label(&saved_url))
        } else {
            "オフ".into()
        };

        div()
            .id(SharedString::from(row_id))
            .debug_selector(move || row_selector.clone())
            .flex()
            .flex_col()
            .gap_2()
            .p_3()
            .my_1()
            .bg(rgb(theme.card))
            .rounded(crate::theme::R_MD)
            .border_1()
            .border_color(rgb(theme.line))
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap_1()
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap_1()
                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                    .child(logo)
                                    .child(format!("{} をつなぐ", desc.name)),
                            )
                            .child(hint(status, theme)),
                    )
                    .child(
                        toggle_switch(
                            switch_id,
                            &format!("{} をつなぐ", desc.name),
                            enabled,
                            theme,
                        )
                        .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                            root.last_error = root.toggle_plugin_enabled(&toggle_id).err();
                            cx.notify();
                        })),
                    ),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(
                        div()
                            .id(SharedString::from(url_box_id))
                            .debug_selector(move || url_box_selector.clone())
                            .flex_1()
                            .min_w_0()
                            .h(crate::theme::CONTROL_H)
                            .flex()
                            .items_center()
                            .px_2()
                            .bg(rgb(theme.bg[1]))
                            .rounded(crate::theme::R_SM)
                            .border_1()
                            .cursor_text()
                            .border_color(rgb(if editing {
                                theme.ring
                            } else {
                                theme.line_strong
                            }))
                            .child(div().flex_1().min_w_0().child(plugin_url_field(
                                &self.text_input,
                                &desc.id,
                                draft_url,
                                "https://...",
                                cx,
                            )))
                            .on_mouse_down(
                                gpui::MouseButton::Left,
                                cx.listener(move |root, _, window, cx| {
                                    root.hermes.editing = None;
                                    root.settings.search_focused = false;
                                    root.settings.focused_filter = None;
                                    root.plugins.settings_editing =
                                        Some((InputField::PluginSettingsUrl, Some(edit_id.clone())));
                                    root.focus = Focus::Settings;
                                    root.ensure_focus(cx).focus(window);
                                    cx.notify();
                                }),
                            ),
                    )
                    .when(dirty, |row| {
                        row.child(
                            control_button(
                                format!("plugin-save-{}", desc.id),
                                "保存",
                                true,
                                theme,
                            )
                            .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                                let draft = root.plugins.url_draft(&save_id).to_owned();
                                root.last_error = root.save_plugin_url(&save_id, &draft).err();
                                cx.notify();
                            })),
                        )
                    })
                    .child(
                        control_button(
                            format!("plugin-settings-open-{}", desc.id),
                            "開く",
                            false,
                            theme,
                        )
                        .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                            root.last_error = root.open_plugin_default_url(&open_id).err();
                            cx.notify();
                        })),
                    ),
            )
            .when(enabled || desc.mcp_client.is_some() || !desc.builtin, |card| {
                card.child(
                    div()
                        .flex()
                        .flex_wrap()
                        .items_center()
                        .justify_between()
                        .gap_2()
                        .child(
                            div()
                                .flex()
                                .flex_wrap()
                                .gap_2()
                                .when(enabled, |row| {
                                    row.child(
                                        control_button(
                                            format!("plugin-hide-{}", desc.id),
                                            if hidden { "サイドバーに出す" } else { "サイドバーから隠す" },
                                            false,
                                            theme,
                                        )
                                        .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                                            root.last_error =
                                                root.toggle_plugin_hidden(&hide_id).err();
                                            cx.notify();
                                        })),
                                    )
                                })
                                .when(desc.mcp_client.is_some(), |row| {
                                    row.child(
                                        control_button(
                                            format!("plugin-mcp-{}", desc.id),
                                            "MCP 共有",
                                            false,
                                            theme,
                                        )
                                        .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                                            root.last_error = root.open_plugin_mcp(&mcp_id).err();
                                            cx.notify();
                                        })),
                                    )
                                }),
                        )
                        .when(!desc.builtin, |row| {
                            row.child(
                                control_button(
                                    format!("plugin-remove-{}", desc.id),
                                    "削除",
                                    false,
                                    theme,
                                )
                                .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                                    root.last_error = root.remove_custom_plugin(&del_id).err();
                                    cx.notify();
                                })),
                            )
                        }),
                )
            })
            .into_any_element()
    }

    pub(crate) fn render_custom_plugins_settings(
        &self,
        theme: Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let customs: Vec<&PluginDescriptor> = self
            .plugins
            .descriptors
            .iter()
            .filter(|desc| !desc.builtin)
            .collect();
        let editing_name = matches!(
            self.plugins.settings_editing,
            Some((InputField::CustomPluginName, _))
        );
        let editing_url = matches!(
            self.plugins.settings_editing,
            Some((InputField::CustomPluginUrl, _))
        );

        let add_card = div()
            .id("settings-row-plugins-custom-add")
            .debug_selector(|| "settings-row-plugins-custom-add".into())
            .flex()
            .flex_col()
            .gap_2()
            .p_3()
            .my_1()
            .bg(rgb(theme.card))
            .rounded(crate::theme::R_MD)
            .border_1()
            .border_color(rgb(theme.line))
            .child(
                div()
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .child("Web プラグインを追加"),
            )
            .child(hint(
                "任意の Web ページを ~/.hisyocode/sidebar-plugins に追加して左サイドバーへ出す",
                theme,
            ))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(
                        div()
                            .id("custom-plugin-name")
                            .debug_selector(|| "custom-plugin-name".into())
                            .w(px(160.))
                            .h(crate::theme::CONTROL_H)
                            .px_2()
                            .flex()
                            .items_center()
                            .rounded(crate::theme::R_SM)
                            .border_1()
                            .bg(rgb(theme.bg[1]))
                            .cursor_text()
                            .border_color(rgb(if editing_name {
                                theme.ring
                            } else {
                                theme.line_strong
                            }))
                            .child(div().flex_1().min_w_0().child(input_field(
                                &self.text_input,
                                InputField::CustomPluginName,
                                &self.plugins.custom_name,
                                "名前",
                                cx,
                            )))
                            .on_mouse_down(
                                gpui::MouseButton::Left,
                                cx.listener(|root, _, window, cx| {
                                    root.hermes.editing = None;
                                    root.settings.search_focused = false;
                                    root.settings.focused_filter = None;
                                    root.plugins.settings_editing =
                                        Some((InputField::CustomPluginName, None));
                                    root.focus = Focus::Settings;
                                    root.ensure_focus(cx).focus(window);
                                    cx.notify();
                                }),
                            ),
                    )
                    .child(
                        div()
                            .id("custom-plugin-url")
                            .debug_selector(|| "custom-plugin-url".into())
                            .flex_1()
                            .min_w_0()
                            .h(crate::theme::CONTROL_H)
                            .px_2()
                            .flex()
                            .items_center()
                            .rounded(crate::theme::R_SM)
                            .border_1()
                            .bg(rgb(theme.bg[1]))
                            .cursor_text()
                            .border_color(rgb(if editing_url {
                                theme.ring
                            } else {
                                theme.line_strong
                            }))
                            .child(div().flex_1().min_w_0().child(input_field(
                                &self.text_input,
                                InputField::CustomPluginUrl,
                                &self.plugins.custom_url,
                                "https://...",
                                cx,
                            )))
                            .on_mouse_down(
                                gpui::MouseButton::Left,
                                cx.listener(|root, _, window, cx| {
                                    root.hermes.editing = None;
                                    root.settings.search_focused = false;
                                    root.settings.focused_filter = None;
                                    root.plugins.settings_editing =
                                        Some((InputField::CustomPluginUrl, None));
                                    root.focus = Focus::Settings;
                                    root.ensure_focus(cx).focus(window);
                                    cx.notify();
                                }),
                            ),
                    )
                    .child(button(
                        cx,
                        "custom-plugin-add",
                        "追加",
                        theme.accent,
                        theme.on_accent,
                        "plugin.addCustom",
                    )),
            );

        div()
            .id("plugins-custom")
            .debug_selector(|| "settings-row-plugins-custom".into())
            .flex()
            .flex_col()
            .w_full()
            .min_w_0()
            .children(
                customs
                    .into_iter()
                    .map(|desc| self.render_web_plugin_settings(&desc.id, theme, cx)),
            )
            .child(add_card)
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    use gpui::px;
    use hisyocode_core::session::TurnStatus;
    use hisyocode_core::sidebar_plugins;
    use hisyocode_core::threads::ThreadKey;
    use hisyocode_core::workspaces::Workspace;

    use crate::root::RootView;
    use crate::settings::Page;

    struct TmpHome(PathBuf);

    impl TmpHome {
        fn new(tag: &str) -> Self {
            static NEXT: AtomicU64 = AtomicU64::new(0);
            let n = NEXT.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "hisyocode-plugins-ui-{tag}-{}-{n}",
                std::process::id()
            ));
            fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
    }

    impl Drop for TmpHome {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn setup_root(
        cx: &mut gpui::TestAppContext,
        sessions: Vec<hisyocode_core::session::Session>,
    ) -> (TmpHome, gpui::Entity<RootView>, &mut gpui::VisualTestContext) {
        let home = TmpHome::new("view");
        let dir = home.0.clone();
        let (view, cx) = cx.add_window_view(|_, _| {
            let mut root = RootView::with_sessions(sessions);
            root.term_base = Some(dir.clone());
            root.start_plugins(&dir);
            root
        });
        cx.simulate_resize(gpui::size(px(1100.), px(880.)));
        (home, view, cx)
    }

    #[gpui::test]
    fn disconnected_plugins_stay_hidden_and_connected_appear_in_sidebar(
        cx: &mut gpui::TestAppContext,
    ) {
        let (_home, view, cx) = setup_root(cx, Vec::new());
        cx.update(|window, cx| window.draw(cx).clear());
        assert!(cx.debug_bounds("plugins-group").is_none());

        view.update(cx, |root, cx| {
            root.dispatch("plugin.toggle:muse").unwrap();
            root.dispatch("plugin.toggle:grok-bot").unwrap();
            cx.notify();
        });
        cx.update(|window, cx| window.draw(cx).clear());
        assert!(cx.debug_bounds("plugins-group").is_some());
        assert!(cx.debug_bounds("plugin-row-muse").is_some());
        assert!(cx.debug_bounds("plugin-row-grok-bot").is_some());
    }

    #[gpui::test]
    fn sidebar_plugins_collapse_and_persist(cx: &mut gpui::TestAppContext) {
        let (home, view, cx) = setup_root(cx, Vec::new());
        view.update(cx, |root, cx| {
            root.dispatch("plugin.toggle:muse").unwrap();
            cx.notify();
        });
        cx.update(|window, cx| window.draw(cx).clear());
        assert!(cx.debug_bounds("plugin-row-muse").is_some());
        let expanded_h = cx.debug_bounds("plugins-group").unwrap().size.height;

        let toggle = cx.debug_bounds("plugins-group-toggle").unwrap().center();
        cx.simulate_click(toggle, gpui::Modifiers::default());
        cx.update(|window, cx| window.draw(cx).clear());
        let collapsed_h = cx.debug_bounds("plugins-group").unwrap().size.height;
        assert!(collapsed_h < expanded_h);
        assert!(view.read_with(cx, |root, _| root.plugins.config.collapsed));
        assert!(sidebar_plugins::load_config(&home.0).collapsed);

        let toggle = cx.debug_bounds("plugins-group-toggle").unwrap().center();
        cx.simulate_click(toggle, gpui::Modifiers::default());
        cx.update(|window, cx| window.draw(cx).clear());
        assert_eq!(cx.debug_bounds("plugins-group").unwrap().size.height, expanded_h);
        assert!(view.read_with(cx, |root, _| !root.plugins.config.collapsed));
        assert!(!sidebar_plugins::load_config(&home.0).collapsed);
    }

    #[gpui::test]
    fn sidebar_plugins_hide_keeps_connections_and_can_restore(cx: &mut gpui::TestAppContext) {
        let (_home, view, cx) = setup_root(cx, Vec::new());
        view.update(cx, |root, cx| {
            root.workspaces.put(Workspace {
                id: 0,
                name: "Sample".into(),
                folder: "/tmp/sample".into(),
                ..Default::default()
            });
            root.dispatch("plugin.toggle:muse").unwrap();
            root.dispatch("plugin.toggle:grok-bot").unwrap();
            cx.notify();
        });
        cx.update(|window, cx| window.draw(cx).clear());
        let plugins_before = cx.debug_bounds("plugins-group").unwrap();
        let ws_before = cx.debug_bounds("workspace-heading").unwrap();
        assert!(plugins_before.top() < ws_before.top());

        let hide = cx.debug_bounds("plugins-hide").unwrap().center();
        cx.simulate_click(hide, gpui::Modifiers::default());
        cx.update(|window, cx| window.draw(cx).clear());
        let ws_hidden = cx.debug_bounds("workspace-heading").unwrap();
        assert!(ws_hidden.top() < ws_before.top());
        assert!(view.read_with(cx, |root, _| {
            root.plugins.config.hidden
                && !root.has_visible_sidebar_plugins()
                && root.is_plugin_enabled("muse")
                && root.is_plugin_enabled("grok-bot")
        }));

        view.update(cx, |root, cx| {
            root.dispatch("plugins.toggleVisible").unwrap();
            cx.notify();
        });
        cx.update(|window, cx| window.draw(cx).clear());
        let plugins_after = cx.debug_bounds("plugins-group").unwrap();
        let ws_after = cx.debug_bounds("workspace-heading").unwrap();
        assert!(plugins_after.top() < ws_after.top());
        assert_eq!(ws_after.top(), ws_before.top());
        assert!(view.read_with(cx, |root, _| {
            !root.plugins.config.hidden && root.has_visible_sidebar_plugins()
        }));
    }

    #[gpui::test]
    fn sidebar_plugins_switch_between_top_and_bottom(cx: &mut gpui::TestAppContext) {
        let (_home, view, cx) = setup_root(cx, Vec::new());
        view.update(cx, |root, cx| {
            root.workspaces.put(Workspace {
                id: 0,
                name: "Sample".into(),
                folder: "/tmp/sample".into(),
                ..Default::default()
            });
            root.dispatch("plugin.toggle:muse").unwrap();
            cx.notify();
        });
        cx.update(|window, cx| window.draw(cx).clear());

        let plugins = cx.debug_bounds("plugins-group").unwrap();
        let workspace = cx.debug_bounds("workspace-heading").unwrap();
        assert!(plugins.top() < workspace.top());

        let move_btn = cx.debug_bounds("plugins-position-toggle").unwrap().center();
        cx.simulate_click(move_btn, gpui::Modifiers::default());
        cx.update(|window, cx| window.draw(cx).clear());

        let plugins = cx.debug_bounds("plugins-group").unwrap();
        let workspace = cx.debug_bounds("workspace-heading").unwrap();
        assert!(plugins.top() > workspace.top());

        let move_btn = cx.debug_bounds("plugins-position-toggle").unwrap().center();
        cx.simulate_click(move_btn, gpui::Modifiers::default());
        cx.update(|window, cx| window.draw(cx).clear());

        let plugins = cx.debug_bounds("plugins-group").unwrap();
        let workspace = cx.debug_bounds("workspace-heading").unwrap();
        assert!(plugins.top() < workspace.top());
    }

    #[gpui::test]
    fn selecting_web_plugin_opens_page_and_selecting_thread_leaves_it(
        cx: &mut gpui::TestAppContext,
    ) {
        let session = crate::root::tests::session("s1", "thread one", TurnStatus::Completed);
        let key = ThreadKey::of(&session);
        let (_home, view, cx) = setup_root(cx, vec![session]);
        view.update(cx, |root, cx| {
            root.dispatch("plugin.toggle:muse").unwrap();
            cx.notify();
        });
        cx.update(|window, cx| window.draw(cx).clear());

        let row = cx.debug_bounds("plugin-row-muse").unwrap().center();
        cx.simulate_click(row, gpui::Modifiers::default());
        cx.update(|window, cx| window.draw(cx).clear());
        assert!(cx.debug_bounds("plugin-page-header").is_some());
        assert!(cx.debug_bounds("plugin-page-body").is_some());
        assert!(cx.debug_bounds("detail-header").is_none());
        assert!(view.read_with(cx, |root, _| root.displaying_web_plugin()));

        view.update(cx, |root, cx| {
            root.select_key(&key);
            cx.notify();
        });
        cx.update(|window, cx| window.draw(cx).clear());
        assert!(cx.debug_bounds("detail-header").is_some());
        assert!(view.read_with(cx, |root, _| {
            !root.displaying_web_plugin() && root.displayed_key() == Some(key.clone())
        }));
    }

    #[gpui::test]
    fn plugins_settings_page_renders_all_cards_and_adds_custom_plugin(
        cx: &mut gpui::TestAppContext,
    ) {
        let (_home, view, cx) = setup_root(cx, Vec::new());
        view.update(cx, |root, cx| {
            root.dispatch("settings.open").unwrap();
            root.settings.select_page(Page::Plugins);
            cx.notify();
        });
        cx.update(|window, cx| window.draw(cx).clear());

        for selector in [
            "settings-row-plugins-visibility",
            "settings-row-plugins-position",
            "settings-row-hermes",
            "settings-row-plugin-muse",
            "settings-row-plugin-grok-bot",
            "settings-row-plugins-custom",
        ] {
            assert!(cx.debug_bounds(selector).is_some(), "missing {selector}");
        }

        view.update(cx, |root, cx| {
            root.plugins.custom_name = "My Docs".into();
            root.plugins.custom_url = "example.com/docs".into();
            root.dispatch("plugin.addCustom").unwrap();
            root.dispatch("settings.close").unwrap();
            cx.notify();
        });
        cx.update(|window, cx| window.draw(cx).clear());
        assert!(cx.debug_bounds("plugin-row-my-docs").is_some());
    }
}

