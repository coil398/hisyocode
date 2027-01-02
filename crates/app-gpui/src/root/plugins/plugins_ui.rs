use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::rc::Rc;

use gpui::prelude::*;
use gpui::{div, px, rgb, AnyElement, ClickEvent, ClipboardItem, Context, Pixels, Point, SharedString};
use hisyocode_core::settings::sidebar_plugins::{
    self, PluginBookmark, PluginDescriptor, PluginKind, SidebarBlock, SidebarPluginsConfig, SidebarPosition,
};

use super::plugin_host::{self, native_plugin, NativeState, NATIVE_PLUGINS};
use super::sidebar_reorder::{drag_handle, reorder_handle, reorder_target, SidebarItem};
use super::{
    button, disclosure_icon, input_field, plugin_url_field, workspaces, InputField, RootView, Theme,
};
use crate::settings::{control_button, hint, setting_row, toggle_switch, Page};
use crate::theme::single_line;
use crate::ui::{icon, icon_button, icon_close_button, provider_logo, ButtonVariant, Icon};
use crate::webview::{WebInsertDispatch, WebInsertOutcome};

mod settings_view;
mod sidebar_view;
mod web_view;

#[derive(Default)]
pub(crate) struct PluginsPanel {
    pub(crate) descriptors: Vec<PluginDescriptor>,
    pub(crate) native_state: NativeState,
    pub(crate) config: SidebarPluginsConfig,
    pub(in crate::root) saved_config: RefCell<SidebarPluginsConfig>,
    pub(crate) selected: Option<String>,
    pub(crate) url_drafts: BTreeMap<String, String>,
    pub(crate) page_url_draft: String,
    pub(crate) bookmark_title: String,
    pub(crate) bookmark_url: String,
    pub(crate) custom_name: String,
    pub(crate) custom_url: String,
    pub(crate) settings_editing: Option<(InputField, Option<String>)>,
    pub(crate) page_editing: Option<InputField>,
    pub(crate) bookmarks_open: bool,
    pub(crate) recording: Option<hisyocode_core::desktop::screen_record::Recording>,
    pub(crate) context_key: Option<hisyocode_core::threads::ThreadKey>,
    pub(crate) context_session: Option<std::sync::Arc<hisyocode_core::session::Session>>,
    pub(crate) context_remote: Option<(String, hisyocode_core::agent::ThreadId)>,
    pub(crate) context_project: Option<hisyocode_core::terminal::ProjectDirectory>,
    pub(crate) context_github: Option<hisyocode_core::terminal::ProjectDirectory>,
    pub(crate) webview: Rc<RefCell<crate::webview::WebViewHost>>,
    pub(crate) bottom_scroll: gpui::ScrollHandle,
}

impl PluginsPanel {
    pub(crate) fn new() -> Self {
        let mut this = Self {
            descriptors: plugin_host::builtins().to_vec(),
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

    #[cfg(test)]
    pub(in crate::root) fn start_plugins(&mut self, home: &Path) {
        self.apply_plugins(home, sidebar_plugins::load_descriptors(home, plugin_host::builtins()), sidebar_plugins::load_config(home));
    }

    pub(in crate::root) fn apply_plugins(&mut self, home: &Path, descriptors: Vec<PluginDescriptor>, config: SidebarPluginsConfig) {
        self.plugins.descriptors = descriptors;
        self.plugins.saved_config.replace(config.clone());
        self.plugins.config = config;
        self.plugins
            .webview
            .borrow_mut()
            .set_data_dir(home.join(".hisyocode").join("webview"));
        self.plugins.sync_url_drafts();
    }

    pub(in crate::root) fn start_native_plugins(&mut self, home: &Path, cx: &mut Context<Self>) {
        for plugin in NATIVE_PLUGINS {
            plugin.start(self, home, cx);
        }
    }

    pub(crate) fn is_plugin_enabled(&self, id: &str) -> bool {
        if let Some(plugin) = native_plugin(id) {
            plugin.enabled(self)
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
            .config
            .ordered_plugins(&self.plugins.descriptors)
            .into_iter()
            .filter(|desc| desc.id != "hermes" && self.is_plugin_enabled(&desc.id) && !self.is_plugin_hidden(&desc.id))
            .collect()
    }

    pub(crate) fn has_visible_sidebar_plugins(&self) -> bool {
        !self.visible_sidebar_plugins().is_empty()
    }

    pub(in crate::root) fn sidebar_blocks(&self) -> Vec<SidebarBlock> {
        self.plugins.config.blocks().into_iter().filter(|block| match block {
            SidebarBlock::Plugins => self.has_visible_sidebar_plugins(),
            SidebarBlock::Hermes => !self.plugins.config.hidden
                && self.is_plugin_enabled("hermes") && !self.is_plugin_hidden("hermes"),
            SidebarBlock::Workspaces => true,
        }).collect()
    }

    pub(in crate::root) fn render_sidebar_plugin_block(
        &self, block: SidebarBlock, theme: Theme, cx: &mut Context<Self>,
    ) -> AnyElement {
        match block {
            SidebarBlock::Plugins => self.render_plugins_sidebar_section(cx),
            SidebarBlock::Hermes => native_plugin("hermes").expect("registered Hermes plugin")
                .render_sidebar(self, theme, cx),
            SidebarBlock::Workspaces => unreachable!("workspace block is rendered in the sidebar list"),
        }
    }

    pub(crate) fn web_plugin_obstructed(&self) -> bool {
        self.settings.open
            || self.usage_page.open
            || self.palette.open
            || self.pending_confirm.is_some()
            || self.file_view().is_some()
            || self.folder_editor_open()
            || (self.sidebar_context.is_some() && !self.web_plugin_thread_menu_open())
            || self.context_menu.is_some()
            || self.thread_actions_open
            || self.thread_info_open
            || self.composer_menu.is_some()
            || self.project_git.picker
            || self.plugins.bookmarks_open
    }

    pub(crate) fn sync_webview_nav_updates(&mut self) -> bool {
        let updates = self.plugins.webview.borrow_mut().take_nav_updates();
        let mut changed = false;
        if let Some(url) = updates.get(crate::webview::preview_protocol::ID) {
            self.set_browser_page(url);
            if self.preview_visible() && self.focus != super::Focus::BrowserAddress && self.right_panel.address != *url {
                self.right_panel.address.clone_from(url);
                changed = true;
            }
        }
        if let Some(selected) = self.plugins.selected.as_deref() {
            if self.plugins.page_editing != Some(InputField::PluginPageUrl) {
                for (id, url) in updates {
                    if id == selected && self.plugins.page_url_draft != url {
                        self.plugins.page_url_draft = url;
                        changed = true;
                    }
                }
            }
        }
        changed
    }

    pub(crate) fn can_show_webview(&self, id: &str) -> bool {
        if id == crate::webview::preview_protocol::ID {
            return self.can_show_development_preview();
        }
        self.plugins.selected.as_deref() == Some(id)
            && self.displaying_web_plugin()
            && !self.web_plugin_obstructed()
    }

    pub(crate) fn can_place_webview(&self, id: &str, window: &gpui::Window, cx: &gpui::App) -> bool {
        if !self.can_show_webview(id) {
            return false;
        }
        if id != crate::webview::preview_protocol::ID {
            return true;
        }
        if self.popout_open() {
            self.popout_sidebar_visible(cx)
        } else {
            self.window_widths(window).panel > 0.
        }
    }

    pub(crate) fn sync_webview_state(&mut self, window: &gpui::Window, cx: &Context<Self>) {
        self.sync_webview_nav_updates();
        self.sync_development_preview();
        let keep_preview = self.can_show_development_preview()
            && (!self.popout_open() || self.popout_sidebar_visible(cx));
        if !(keep_preview
            || self.displaying_web_plugin() && !self.web_plugin_obstructed())
            || cx.has_active_drag() {
            self.plugins.webview.borrow_mut().hide_all();
        }
        crate::webview::WebViewHost::schedule(&self.plugins.webview, cx.weak_entity(), window, cx);
    }

    pub(in crate::root) fn focus_webview_parent(
        &self, reason: crate::webview::FocusReason, window: &gpui::Window, cx: &Context<Self>,
    ) {
        self.plugins.webview.borrow_mut().request_parent_focus(reason);
        crate::webview::WebViewHost::schedule(&self.plugins.webview, cx.weak_entity(), window, cx);
    }

    pub(in crate::root) fn leave_plugin(&mut self) {
        self.plugins.selected = None;
        self.plugins.page_editing = None;
        self.plugins.bookmarks_open = false;
        self.plugins.context_key = None;
        self.plugins.context_session = None;
        self.plugins.context_remote = None;
        self.plugins.context_project = None;
        self.plugins.context_github = None;
        self.plugins.webview.borrow_mut().hide_all();
    }

    pub(in crate::root) fn select_plugin(&mut self, id: &str) -> Result<(), String> {
        self.select_plugin_with_url(id, None)
    }

    pub(in crate::root) fn select_plugin_with_url(
        &mut self,
        id: &str,
        target_url: Option<&str>,
    ) -> Result<(), String> {
        let desc = self
            .plugins
            .descriptor(id)
            .cloned()
            .ok_or("プラグインがありません")?;
        if !self.is_plugin_enabled(id) {
            return Err(format!("{} は未接続", desc.name));
        }
        if let Some(plugin) = native_plugin(id) {
            return plugin.select(self);
        }
        let target_url = target_url.map(sidebar_plugins::validate_web_url).transpose()?;
        if self.plugins.selected.as_deref() != Some(id) {
            self.selection_revision += 1;
            self.refresh.live_select = None;
        }
        if !self.displaying_web_plugin() {
            self.plugins.context_key = self.displayed_key();
            self.plugins.context_remote = self.remote_selected.clone();
            self.plugins.context_session = match self.selected_remote() {
                Some((remote, thread)) => remote.session_ref(thread),
                None => self.list.selected_snapshot(),
            };
            self.plugins.context_project = self.terminal_project().ok();
            self.plugins.context_github = self.github_project().ok();
        }
        self.leave_hermes();
        if self.session_grid.open {
            self.session_grid
                .requests
                .push(super::session_grid::GridRequest::Close);
        }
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
        self.composer_menu = None;
        self.thread_actions_open = false;
        self.plugins.bookmarks_open = false;
        self.plugins.bookmark_title.clear();
        self.plugins.bookmark_url.clear();
        self.plugins.page_editing = None;
        self.fill.status = None;
        if let Some(url) = target_url {
            self.plugins.webview.borrow_mut().navigate(&desc.id, &url);
            self.plugins.page_url_draft = url;
        } else {
            let existing = self
                .plugins
                .webview
                .borrow()
                .current_url(&desc.id)
                .map(str::to_owned);
            self.plugins.page_url_draft =
                existing.or_else(|| self.plugin_url(&desc.id)).unwrap_or_default();
        }
        self.plugins.selected = Some(desc.id.clone());
        self.reopen_unread_item();
        self.show_conversation();
        Ok(())
    }

    pub(in crate::root) fn apply_shared_plugin_config(&mut self, config: SidebarPluginsConfig) {
        if self.plugins.config == config {
            return;
        }
        for desc in &self.plugins.descriptors {
            if desc.kind == PluginKind::WebPage && self.is_plugin_enabled(&desc.id)
                && !config.state(&desc.id).is_some_and(|state| state.enabled)
            {
                self.plugins.webview.borrow_mut().remove(&desc.id);
                self.unread.forget_web(&desc.id);
            }
        }
        self.plugins.saved_config.replace(config.clone());
        self.plugins.config = config;
        if self.plugins.selected.as_deref().is_some_and(|id| !self.is_plugin_enabled(id)) {
            self.leave_plugin();
        }
    }

    pub(in crate::root) fn save_plugins_config(&self) -> Result<(), String> {
        let home = self.plugins_home();
        let config = self.plugins.config.clone();
        let previous = self.plugins.saved_config.replace(config.clone());
        self.save_state_file("preferences.plugins.save", move || {
            hisyocode_core::settings_catalog::update(|| sidebar_plugins::save_changes(&home, &previous, config))
        })
    }

    pub(in crate::root) fn mark_plugin_visible(&mut self, id: &str) {
        self.plugins.config.hidden = false;
        self.plugins.config.state_mut(id).hidden = false;
        let _ = self.save_plugins_config();
    }

    pub(in crate::root) fn toggle_plugins_visible(&mut self) -> Result<(), String> {
        self.plugins.config.hidden = !self.plugins.config.hidden;
        self.save_plugins_config()?;
        if self.plugins.config.hidden {
            self.fill
                .note("プラグインを隠しました（設定 → 一般 → 表示で再表示）");
        }
        Ok(())
    }

    pub(in crate::root) fn toggle_plugins_collapsed(&mut self) -> Result<(), String> {
        self.plugins.config.collapsed = !self.plugins.config.collapsed;
        self.save_plugins_config()
    }

    pub(in crate::root) fn set_plugins_position(&mut self, pos: SidebarPosition) -> Result<(), String> {
        self.plugins.config.place_plugins(pos);
        self.save_plugins_config()
    }

    pub(in crate::root) fn toggle_plugins_position(&mut self) -> Result<(), String> {
        self.set_plugins_position(self.plugins.config.position.toggle())
    }

    pub(in crate::root) fn toggle_plugin_enabled(&mut self, id: &str) -> Result<(), String> {
        if let Some(plugin) = native_plugin(id) {
            return plugin.toggle(self);
        }
        if self.plugins.descriptor(id).is_none() {
            return Err("プラグインがありません".into());
        }
        let next = !self.is_plugin_enabled(id);
        hisyocode_core::settings_catalog::set_plugin_enabled(&mut self.plugins.config, id, next);
        if !next {
            self.plugins.webview.borrow_mut().remove(id);
            self.unread.forget_web(id);
            if self.plugins.selected.as_deref() == Some(id) {
                self.leave_plugin();
            }
        }
        self.save_plugins_config()
    }

    pub(in crate::root) fn toggle_plugin_hidden(&mut self, id: &str) -> Result<(), String> {
        if self.plugins.descriptor(id).is_none() {
            return Err("プラグインがありません".into());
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
            return Err("プラグインがありません".into());
        }
        let state = self.plugins.config.state_mut(id);
        state.collapsed = !state.collapsed;
        self.save_plugins_config()
    }

    pub(in crate::root) fn save_plugin_url(&mut self, id: &str, raw: &str) -> Result<(), String> {
        let desc = self
            .plugins
            .descriptor(id)
            .cloned()
            .ok_or("プラグインがありません")?;
        let url = sidebar_plugins::validate_web_url(raw)?;
        let stored = if desc.default_url.as_deref() == Some(url.as_str()) {
            None
        } else {
            Some(url.clone())
        };
        self.plugins.config.state_mut(id).url = stored;
        self.save_plugins_config()?;
        self.plugins.url_drafts.insert(id.to_owned(), url.clone());
        if self.plugins.webview.borrow().current_url(id) != Some(url.as_str()) {
            self.plugins.webview.borrow_mut().navigate(id, &url);
        }
        if self.plugins.selected.as_deref() == Some(id) {
            self.plugins.page_url_draft = url;
            self.plugins.page_editing = None;
        }
        self.plugins.settings_editing = None;
        self.fill.note("保存しました");
        Ok(())
    }

    fn reset_plugin_url(&mut self, id: &str) -> Result<(), String> {
        let desc = self
            .plugins
            .descriptor(id)
            .cloned()
            .ok_or("プラグインがありません")?;
        self.plugins.config.state_mut(id).url = None;
        self.save_plugins_config()?;
        let default_url = desc.default_url.unwrap_or_default();
        self.plugins
            .url_drafts
            .insert(id.to_owned(), default_url.clone());
        if !default_url.is_empty() {
            self.plugins.webview.borrow_mut().navigate(id, &default_url);
        }
        if self.plugins.selected.as_deref() == Some(id) {
            self.plugins.page_url_draft = default_url;
            self.plugins.page_editing = None;
        }
        self.plugins.settings_editing = None;
        self.fill.note("既定に戻しました");
        Ok(())
    }

    pub(in crate::root) fn open_plugin_url(&mut self, raw: &str) -> Result<(), String> {
        let url = sidebar_plugins::validate_web_url(raw)?;
        self.open_external_url(url);
        Ok(())
    }

    pub(in crate::root) fn open_plugin_default_url(&mut self, id: &str) -> Result<(), String> {
        let url = self.plugin_url(id).ok_or("URL がありません")?;
        self.open_plugin_url(&url)
    }

    pub(in crate::root) fn open_plugin_current_url(&mut self, id: &str) -> Result<(), String> {
        let url = if self.plugins.selected.as_deref() == Some(id) {
            sidebar_plugins::validate_web_url(&self.plugins.page_url_draft)
                .ok()
                .or_else(|| self.plugin_url(id))
        } else {
            self.plugins
                .webview
                .borrow()
                .current_url(id)
                .map(str::to_owned)
                .or_else(|| self.plugin_url(id))
        }
        .ok_or("URL がありません")?;
        self.open_plugin_url(&url)
    }

    #[cfg(all(target_os = "linux", not(test)))]
    fn open_plugin_web_app(&self, id: &str) -> Result<(), String> {
        let url = if self.plugins.selected.as_deref() == Some(id) {
            sidebar_plugins::validate_web_url(&self.plugins.page_url_draft)
                .ok()
                .or_else(|| self.plugin_url(id))
        } else {
            self.plugin_url(id)
        }
        .ok_or("URL がない")?;
        let title = &self.plugins.descriptor(id).ok_or("プラグインがない")?.name;
        self.plugins.webview.borrow_mut().open_linux_window(id, title, url, true);
        Ok(())
    }

    pub(crate) fn can_insert_webview(&self, id: &str, selection_revision: u64) -> bool {
        self.selection_revision == selection_revision && self.can_show_webview(id)
    }

    pub(crate) fn insert_link_to_web_plugin(
        &mut self,
        id: &str,
        text: &str,
        drop_window_pos: Option<Point<Pixels>>,
        cx: &mut Context<Self>,
    ) {
        self.context_menu = None;
        self.close_thread_info();
        self.plugins.bookmarks_open = false;
        self.plugins.page_editing = None;
        self.last_error = None;

        let trimmed = text.trim();
        if trimmed.is_empty() {
            return;
        }
        let drop_pos = drop_window_pos.and_then(|pos| {
            let bounds = self.plugins.webview.borrow().last_bounds(id)?;
            let rel_x = f32::from(pos.x) as f64 - bounds.x;
            let rel_y = f32::from(pos.y) as f64 - bounds.y;
            if rel_x >= 0.0 && rel_y >= 0.0 && rel_x <= bounds.width && rel_y <= bounds.height {
                Some((rel_x, rel_y))
            } else {
                None
            }
        });

        self.plugins
            .webview
            .borrow_mut()
            .insert_text(id, trimmed, drop_pos, self.selection_revision);
        cx.notify();
    }

    pub(crate) fn finish_web_insert(
        &mut self,
        id: &str,
        text: &str,
        dispatch: WebInsertDispatch,
        cx: &mut Context<Self>,
    ) {
        match dispatch {
            WebInsertDispatch::Immediate(outcome) => {
                self.apply_web_insert_outcome(id, text, outcome, cx);
            }
            WebInsertDispatch::Pending(rx) => {
                let plugin_id = id.to_owned();
                let fallback_text = text.to_owned();
                cx.spawn(async move |view, cx| {
                    let outcome = cx
                        .background_executor()
                        .spawn(async move {
                            use std::sync::mpsc::RecvTimeoutError;

                            match rx.recv_timeout(std::time::Duration::from_secs(2)) {
                                Ok(outcome) => outcome,
                                Err(RecvTimeoutError::Timeout) => WebInsertOutcome::TimedOut,
                                Err(RecvTimeoutError::Disconnected) => WebInsertOutcome::Failed,
                            }
                        })
                        .await;
                    let _ = view.update(cx, |root, cx| {
                        root.apply_web_insert_outcome(&plugin_id, &fallback_text, outcome, cx);
                        cx.notify();
                    });
                })
                .detach();
            }
        }
    }

    fn apply_web_insert_outcome(
        &mut self,
        id: &str,
        text: &str,
        outcome: WebInsertOutcome,
        cx: &mut Context<Self>,
    ) {
        let (reason, note) = match outcome {
            WebInsertOutcome::Inserted => {
                let plugin_name = self
                    .plugins
                    .descriptor(id)
                    .map(|desc| desc.name.as_str())
                    .unwrap_or("Web");
                self.fill.note(format!("{plugin_name} の入力欄に追加しました"));
                return;
            }
            WebInsertOutcome::NoInput => ("no_input", "入力欄が見つからないためコピーしました"),
            WebInsertOutcome::TimedOut => ("timeout", "リンクをコピーしました"),
            WebInsertOutcome::Failed => ("failed", "リンクをコピーしました"),
        };
        hisyocode_core::dlog::kv(
            "webview.insert_fallback",
            &[("plugin", id), ("reason", reason)],
        );
        cx.write_to_clipboard(ClipboardItem::new_string(text.to_owned()));
        self.fill.note(note);
    }

    pub(in crate::root) fn navigate_plugin_url_draft(&mut self) -> Result<(), String> {
        let id = self.plugins.selected.clone().ok_or("プラグインを選んでください")?;
        let url = sidebar_plugins::validate_web_url(&self.plugins.page_url_draft)?;
        self.plugins.webview.borrow_mut().navigate(&id, &url);
        self.plugins.page_url_draft = url;
        self.plugins.page_editing = None;
        self.plugins.bookmarks_open = false;
        self.focus_composer();
        Ok(())
    }

    fn plugin_go_back(&mut self) -> Result<(), String> {
        let id = self.plugins.selected.clone().ok_or("プラグインを選んでください")?;
        self.plugins.webview.borrow_mut().go_back(&id);
        Ok(())
    }

    fn plugin_go_forward(&mut self) -> Result<(), String> {
        let id = self.plugins.selected.clone().ok_or("プラグインを選んでください")?;
        self.plugins.webview.borrow_mut().go_forward(&id);
        Ok(())
    }

    fn plugin_reload(&mut self) -> Result<(), String> {
        let id = self.plugins.selected.clone().ok_or("プラグインを選んでください")?;
        self.plugins.webview.borrow_mut().reload(&id);
        Ok(())
    }

    fn plugin_go_home(&mut self) -> Result<(), String> {
        let id = self.plugins.selected.clone().ok_or("プラグインを選んでください")?;
        let url = self.plugin_url(&id).ok_or("URL がありません")?;
        self.plugins.webview.borrow_mut().navigate(&id, &url);
        self.plugins.page_url_draft = url;
        self.plugins.page_editing = None;
        self.plugins.bookmarks_open = false;
        Ok(())
    }

    fn toggle_plugin_bookmarks(&mut self) -> Result<(), String> {
        self.plugins.bookmarks_open = !self.plugins.bookmarks_open;
        if self.plugins.bookmarks_open {
            if let Some(id) = self.plugins.selected.as_deref() {
                self.plugins.bookmark_url = if !self.plugins.page_url_draft.trim().is_empty() {
                    self.plugins.page_url_draft.clone()
                } else {
                    self.plugin_url(id).unwrap_or_default()
                };
            }
            self.plugins.bookmark_title.clear();
        }
        self.plugins.page_editing = None;
        Ok(())
    }

    pub(in crate::root) fn add_plugin_bookmark(&mut self) -> Result<(), String> {
        let Some(id) = self.plugins.selected.clone() else {
            return Err("プラグインを選んでください".into());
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
        self.fill.note("追加しました");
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

    pub(in crate::root) fn add_custom_plugin(&mut self) -> Result<(), String> {
        let home = self.plugins_home();
        let name = self.plugins.custom_name.clone();
        let url = self.plugins.custom_url.clone();
        self.serial_command("preferences.plugin.add", move || {
            let desc = sidebar_plugins::save_custom_manifest(&home, &name, &url, plugin_host::builtins())?;
            Ok((desc.id, sidebar_plugins::load_descriptors(&home, plugin_host::builtins()), name, url))
        }, |root, result| {
            let (id, descriptors, name, url) = result?;
            root.plugins.descriptors = descriptors;
            let state = root.plugins.config.state_mut(&id);
            state.enabled = true;
            state.hidden = false;
            root.plugins.config.hidden = false;
            root.save_plugins_config()?;
            root.plugins.sync_url_drafts();
            if root.plugins.custom_name == name && root.plugins.custom_url == url {
                root.plugins.custom_name.clear();
                root.plugins.custom_url.clear();
                root.plugins.settings_editing = None;
            }
            root.fill.note("追加しました");
            Ok(())
        })
    }

    pub(in crate::root) fn remove_custom_plugin(&mut self, id: &str) -> Result<(), String> {
        let home = self.plugins_home();
        let id = id.to_owned();
        self.serial_command("preferences.plugin.remove", move || {
            sidebar_plugins::remove_custom_manifest(&home, &id, plugin_host::builtins())?;
            Ok((id, sidebar_plugins::load_descriptors(&home, plugin_host::builtins())))
        }, |root, result| {
            let (id, descriptors) = result?;
            root.plugins.config.plugins.remove(&id);
            root.plugins.url_drafts.remove(&id);
            root.plugins.webview.borrow_mut().remove(&id);
            root.unread.forget_web(&id);
            if root.plugins.selected.as_deref() == Some(&id) {
                root.leave_plugin();
            }
            root.plugins.descriptors = descriptors;
            root.save_plugins_config()?;
            root.fill.note("削除しました");
            Ok(())
        })
    }

    pub(in crate::root) fn open_plugin_mcp(&mut self, id: &str) -> Result<(), String> {
        let client = self
            .plugins
            .descriptor(id)
            .and_then(|desc| desc.mcp_client.as_deref());
        self.settings.mcp.select_client(client);
        self.open_settings();
        self.settings.select_page(Page::Sharing);
        self.remember_settings_page();
        Ok(())
    }

    pub(in crate::root) fn dispatch_plugin_command(&mut self, command: &str) -> Option<Result<(), String>> {
        match command {
            crate::settings::bundle_settings::COMMAND => {
                self.open_settings();
                self.settings.jump(Page::Plugins, crate::settings::bundle_settings::ROW);
                self.remember_settings_page();
                Some(Ok(()))
            }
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
            "plugin.back" => Some(self.plugin_go_back()),
            "plugin.forward" => Some(self.plugin_go_forward()),
            "plugin.reload" => Some(self.plugin_reload()),
            "plugin.home" => Some(self.plugin_go_home()),
            "plugin.toggleBookmarks" => Some(self.toggle_plugin_bookmarks()),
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

    pub(in crate::root) fn handle_plugin_settings_key(&mut self, key: &str) -> Option<Result<(), String>> {
        if self.settings.focused_filter.is_some() || self.settings.search_focused {
            return None;
        }
        let (field, target_id) = self.plugins.settings_editing.clone()?;
        match key {
            "enter" => match field {
                InputField::NativePlugin(id, key) => {
                    Some(native_plugin(id)?.submit_field(self, key))
                }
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
                    InputField::NativePlugin(id, key) => {
                        let plugin = native_plugin(id)?;
                        let mut text = plugin.field_text(self, key).to_owned();
                        text.pop();
                        plugin.set_field_text(self, key, text);
                    }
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

    pub(in crate::root) fn handle_web_plugin_page_key(&mut self, key: &str) -> Option<Result<(), String>> {
        if !self.displaying_web_plugin()
            || self.palette.open
            || self.settings.open
            || self.pending_confirm.is_some()
        {
            return None;
        }
        if key == "escape" && (self.plugins.page_editing.is_some() || self.plugins.bookmarks_open) {
            self.plugins.page_editing = None;
            self.plugins.bookmarks_open = false;
            return Some(Ok(()));
        }
        let field = self.plugins.page_editing?;
        match key {
            "enter" => match field {
                InputField::PluginPageUrl => Some(self.navigate_plugin_url_draft()),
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

    fn toggle_plugin_recording(&mut self, window: &gpui::Window, cx: &mut Context<Self>) {
        if let Some(recording) = self.plugins.recording.take() {
            self.finish_plugin_recording(recording, cx);
            return;
        }
        let Some(id) = self.plugins.selected.clone() else { return };
        let Some(web) = self.plugins.webview.borrow().last_bounds(&id) else {
            self.last_error = Some("録画する画面がありません".into());
            return;
        };
        let origin = window.bounds().origin;
        let scale = if cfg!(windows) { f64::from(window.scale_factor()) } else { 1. };
        let region = hisyocode_core::desktop::screen_record::Region {
            x: (f64::from(f32::from(origin.x)) + web.x) * scale,
            y: (f64::from(f32::from(origin.y)) + web.y) * scale,
            width: web.width * scale,
            height: web.height * scale,
        };
        let home = self.term_base.clone().unwrap_or_else(hisyocode_core::sys::home_dir);
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |elapsed| elapsed.as_nanos());
        match hisyocode_core::desktop::screen_record::start(region, &home.join(".hisyocode").join("attachments"), stamp) {
            Ok(recording) => {
                self.plugins.recording = Some(recording);
                self.last_error = None;
                let recorded_id = id.clone();
                cx.spawn(async move |root, cx| loop {
                    cx.background_executor().timer(std::time::Duration::from_millis(500)).await;
                    let alive = root
                        .update(cx, |root, cx| {
                            if root.plugins.selected.as_deref() != Some(recorded_id.as_str()) || !root.displaying_web_plugin() {
                                root.plugins.recording = None;
                                cx.notify();
                                return false;
                            }
                            let ended = root.plugins.recording.as_mut().map(|recording| recording.exited());
                            match ended {
                                None => false,
                                Some(true) => {
                                    if let Some(recording) = root.plugins.recording.take() {
                                        root.finish_plugin_recording(recording, cx);
                                    }
                                    false
                                }
                                Some(false) => {
                                    cx.notify();
                                    true
                                }
                            }
                        })
                        .unwrap_or(false);
                    if !alive {
                        break;
                    }
                })
                .detach();
            }
            Err(error) => self.last_error = Some(error),
        }
    }

    fn finish_plugin_recording(&mut self, recording: hisyocode_core::desktop::screen_record::Recording, cx: &mut Context<Self>) {
        cx.spawn(async move |root, cx| {
            let result = cx.background_executor().spawn(async move { recording.stop() }).await;
            let _ = root.update(cx, |root, cx| {
                match result {
                    Ok(path) => root.attach_recording(path, cx),
                    Err(error) => root.last_error = Some(error),
                }
                cx.notify();
            });
        })
        .detach();
    }

}

#[cfg(test)]
mod tests;
