use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::rc::Rc;

use gpui::prelude::*;
use gpui::{div, px, rgb, AnyElement, ClickEvent, ClipboardItem, Context, Pixels, Point, SharedString};
use hisyocode_core::sidebar_plugins::{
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

#[derive(Default)]
pub(crate) struct PluginsPanel {
    pub(crate) descriptors: Vec<PluginDescriptor>,
    pub(crate) native_state: NativeState,
    pub(crate) config: SidebarPluginsConfig,
    pub(super) saved_config: RefCell<SidebarPluginsConfig>,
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
    pub(crate) recording: Option<hisyocode_core::screen_record::Recording>,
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
    pub(super) fn start_plugins(&mut self, home: &Path) {
        self.apply_plugins(home, sidebar_plugins::load_descriptors(home, plugin_host::builtins()), sidebar_plugins::load_config(home));
    }

    pub(super) fn apply_plugins(&mut self, home: &Path, descriptors: Vec<PluginDescriptor>, config: SidebarPluginsConfig) {
        self.plugins.descriptors = descriptors;
        self.plugins.saved_config.replace(config.clone());
        self.plugins.config = config;
        self.plugins
            .webview
            .borrow_mut()
            .set_data_dir(home.join(".hisyocode").join("webview"));
        self.plugins.sync_url_drafts();
    }

    pub(super) fn start_native_plugins(&mut self, home: &Path, cx: &mut Context<Self>) {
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

    pub(super) fn sidebar_blocks(&self) -> Vec<SidebarBlock> {
        self.plugins.config.blocks().into_iter().filter(|block| match block {
            SidebarBlock::Plugins => self.has_visible_sidebar_plugins(),
            SidebarBlock::Hermes => !self.plugins.config.hidden
                && self.is_plugin_enabled("hermes") && !self.is_plugin_hidden("hermes"),
            SidebarBlock::Workspaces => true,
        }).collect()
    }

    pub(super) fn render_sidebar_plugin_block(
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
        if let Some(url) = updates.get(crate::preview_protocol::ID) {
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
        if id == crate::preview_protocol::ID {
            return self.can_show_development_preview();
        }
        self.plugins.selected.as_deref() == Some(id)
            && self.displaying_web_plugin()
            && !self.web_plugin_obstructed()
    }

    pub(crate) fn can_place_webview(&self, id: &str, window: &gpui::Window) -> bool {
        self.can_show_webview(id)
            && (id != crate::preview_protocol::ID || self.window_widths(window).panel > 0.)
    }

    pub(crate) fn sync_webview_state(&mut self, window: &gpui::Window, cx: &Context<Self>) {
        self.sync_webview_nav_updates();
        self.sync_development_preview();
        if !(self.can_show_development_preview()
            || self.displaying_web_plugin() && !self.web_plugin_obstructed())
            || cx.has_active_drag() {
            self.plugins.webview.borrow_mut().hide_all();
        }
        crate::webview::WebViewHost::schedule(&self.plugins.webview, cx.weak_entity(), window, cx);
    }

    pub(super) fn focus_webview_parent(
        &self, reason: crate::webview::FocusReason, window: &gpui::Window, cx: &Context<Self>,
    ) {
        self.plugins.webview.borrow_mut().request_parent_focus(reason);
        crate::webview::WebViewHost::schedule(&self.plugins.webview, cx.weak_entity(), window, cx);
    }

    pub(super) fn leave_plugin(&mut self) {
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

    pub(super) fn select_plugin(&mut self, id: &str) -> Result<(), String> {
        self.select_plugin_with_url(id, None)
    }

    pub(super) fn select_plugin_with_url(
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

    pub(super) fn apply_shared_plugin_config(&mut self, config: SidebarPluginsConfig) {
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

    pub(super) fn save_plugins_config(&self) -> Result<(), String> {
        let home = self.plugins_home();
        let config = self.plugins.config.clone();
        let previous = self.plugins.saved_config.replace(config.clone());
        self.save_state_file("preferences.plugins.save", move || {
            hisyocode_core::settings_catalog::update(|| sidebar_plugins::save_changes(&home, &previous, config))
        })
    }

    pub(super) fn mark_plugin_visible(&mut self, id: &str) {
        self.plugins.config.hidden = false;
        self.plugins.config.state_mut(id).hidden = false;
        let _ = self.save_plugins_config();
    }

    pub(super) fn toggle_plugins_visible(&mut self) -> Result<(), String> {
        self.plugins.config.hidden = !self.plugins.config.hidden;
        self.save_plugins_config()?;
        if self.plugins.config.hidden {
            self.fill
                .note("プラグインを隠しました（設定 → 一般 → 表示で再表示）");
        }
        Ok(())
    }

    pub(super) fn toggle_plugins_collapsed(&mut self) -> Result<(), String> {
        self.plugins.config.collapsed = !self.plugins.config.collapsed;
        self.save_plugins_config()
    }

    pub(super) fn set_plugins_position(&mut self, pos: SidebarPosition) -> Result<(), String> {
        self.plugins.config.place_plugins(pos);
        self.save_plugins_config()
    }

    pub(super) fn toggle_plugins_position(&mut self) -> Result<(), String> {
        self.set_plugins_position(self.plugins.config.position.toggle())
    }

    pub(super) fn toggle_plugin_enabled(&mut self, id: &str) -> Result<(), String> {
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

    pub(super) fn toggle_plugin_hidden(&mut self, id: &str) -> Result<(), String> {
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

    pub(super) fn save_plugin_url(&mut self, id: &str, raw: &str) -> Result<(), String> {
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

    pub(super) fn open_plugin_url(&self, raw: &str) -> Result<(), String> {
        let url = sidebar_plugins::validate_web_url(raw)?;
        hisyocode_core::sys::open_url(&url)
    }

    pub(super) fn open_plugin_default_url(&self, id: &str) -> Result<(), String> {
        let url = self.plugin_url(id).ok_or("URL がありません")?;
        self.open_plugin_url(&url)
    }

    pub(super) fn open_plugin_current_url(&self, id: &str) -> Result<(), String> {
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

    pub(super) fn navigate_plugin_url_draft(&mut self) -> Result<(), String> {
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

    pub(super) fn add_plugin_bookmark(&mut self) -> Result<(), String> {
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

    pub(super) fn add_custom_plugin(&mut self) -> Result<(), String> {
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

    pub(super) fn remove_custom_plugin(&mut self, id: &str) -> Result<(), String> {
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

    pub(super) fn open_plugin_mcp(&mut self, id: &str) -> Result<(), String> {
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

    pub(super) fn dispatch_plugin_command(&mut self, command: &str) -> Option<Result<(), String>> {
        match command {
            crate::bundle_settings::COMMAND => {
                self.open_settings();
                self.settings.jump(Page::Plugins, crate::bundle_settings::ROW);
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

    pub(super) fn handle_plugin_settings_key(&mut self, key: &str) -> Option<Result<(), String>> {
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

    pub(super) fn handle_web_plugin_page_key(&mut self, key: &str) -> Option<Result<(), String>> {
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

    pub(super) fn render_plugins_sidebar_section(
        &self,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = Theme::current();
        let visible = self.visible_sidebar_plugins();
        let open = !self.plugins.config.collapsed;
        let (pos_icon, pos_tip) = match self.plugins.config.position {
            SidebarPosition::Top => (Icon::ArrowDown, "プラグインを下へ移動"),
            SidebarPosition::Bottom => (Icon::ArrowUp, "プラグインを上へ移動"),
        };
        let item = SidebarItem::Block(SidebarBlock::Plugins);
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
                drag_handle(
                    workspaces::disclosure_header("plugins-group-toggle", theme, self.keyboard_navigation, cx, |root| {
                        root.toggle_plugins_collapsed()
                    }),
                    item.clone(), "プラグイン", theme,
                )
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
                .children(crate::ui::unread_badge(
                    if open {
                        self.unread.web_total - visible.iter()
                            .map(|desc| u64::from(self.unread.web_count(&desc.id))).sum::<u64>()
                    } else {
                        self.unread.web_total
                    }, theme,
                ))
                .on_mouse_down(gpui::MouseButton::Right, cx.listener(|root, event: &gpui::MouseDownEvent, _, cx| {
                    cx.stop_propagation();
                    let web = root.plugins.descriptors.iter()
                        .filter(|desc| desc.kind == PluginKind::WebPage && root.is_plugin_enabled(&desc.id))
                        .map(|desc| desc.id.clone()).collect();
                    root.open_mark_all_menu(Vec::new(), web, event.position);
                    cx.notify();
                }))
                .child(
                    workspaces::sidebar_count(visible.len(), theme),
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
            .child(reorder_target(header, item, theme, cx));

        if open {
            let children = visible
                .into_iter()
                .map(|desc| match native_plugin(&desc.id) {
                    Some(plugin) => plugin.render_sidebar(self, theme, cx),
                    None => self.render_web_plugin_sidebar_row(desc, theme, cx),
                });
            root_box = root_box.child(div().flex().flex_col().gap_1().w_full().pl(crate::theme::SP_3).children(children));
        }

        root_box.into_any_element()
    }

    fn dot_open_button(
        id: &'static str,
        theme: Theme,
        cx: &mut Context<Self>,
    ) -> gpui::Stateful<gpui::Div> {
        control_button(id, "ChatGPTで開く", false, theme).on_click(
            cx.listener(|root, _: &ClickEvent, _, cx| {
                cx.stop_propagation();
                cx.open_url(sidebar_plugins::DOT_URL);
                root.last_error = None;
                cx.notify();
            }),
        )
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
        let dot = id == sidebar_plugins::DOT_ID;
        let unread = self.unread.web_count(&id);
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
                            .children(if self.unread.web_has_number(&id) {
                                crate::ui::unread_badge(u64::from(unread), theme)
                            } else {
                                (unread > 0).then(|| crate::theme::dot(theme.accent))
                            })
                            .child(
                                crate::theme::single_line(desc.name.clone()).font_weight(
                                    if unread > 0 {
                                        gpui::FontWeight::BOLD
                                    } else if selected {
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
            .when(!dot || url != sidebar_plugins::DOT_URL, |row| {
                row.child(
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
            })
            .when(dot, |row| {
                row.child(Self::dot_open_button("plugin-open-dot-chatgpt", theme, cx))
            })
            .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                root.last_error = root.select_plugin(&select_id).err();
                cx.notify();
            }));

        let row = reorder_handle(row, SidebarItem::Plugin(id.clone()), desc.name.clone(), theme, cx);
        let mut container = div().flex().flex_col().w_full().min_w_0().child(row);
        if !bookmarks.is_empty() && open_bookmarks {
            let plugin_id = id;
            container = container.children(bookmarks.iter().enumerate().map(|(index, item)| {
                let target_url = item.url.clone();
                let open_plugin = plugin_id.clone();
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
                    .text_color(rgb(theme.fg[1]))
                    .hover(|style| style.bg(rgb(theme.bg[2])).text_color(rgb(theme.fg[0])))
                    .child(icon(Icon::Bookmark, px(12.), theme.fg[1]))
                    .child(crate::theme::single_line(item.title.clone()).flex_1().text_size(crate::theme::TEXT_XS))
                    .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                        root.last_error = root
                            .select_plugin_with_url(&open_plugin, Some(&target_url))
                            .err();
                        cx.notify();
                    }))
            }));
        }
        container.into_any_element()
    }

    pub(super) fn render_plugins_rail_items(&self, block: SidebarBlock, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let theme = Theme::current();
        let visible = match block {
            SidebarBlock::Plugins => self.visible_sidebar_plugins(),
            SidebarBlock::Hermes => self.plugins.descriptor("hermes").into_iter().collect(),
            SidebarBlock::Workspaces => Vec::new(),
        };
        visible
            .into_iter()
            .map(|desc| {
                if desc.kind == PluginKind::Native {
                    let initial: String = desc.name.chars().take(1).collect();
                    return super::command_button_with_tooltip(
                        cx,
                        "sidebar.toggle",
                        &initial,
                        &format!("{} · サイドバーを開く", desc.name),
                        theme,
                    )
                    .id(SharedString::from(format!("{}-rail", desc.id)))
                    .into_any_element();
                }
                let id = desc.id.clone();
                let rail_id = format!("plugin-rail-{id}");
                let rail_selector = rail_id.clone();
                let selected = self.displaying_web_plugin()
                    && self.plugins.selected.as_deref() == Some(id.as_str());
                let initial: String = desc.name.chars().take(1).collect();
                let url = self.plugin_url(&id).unwrap_or_default();
                let mut tip = format!("{} · {}", desc.name, sidebar_plugins::host_label(&url));
                if id == sidebar_plugins::DOT_ID {
                    let key = if cfg!(target_os = "macos") { "⌘" } else { "Ctrl" };
                    tip.push_str(&format!(" · ChatGPTで開く（{key}+クリック）"));
                }
                div()
                    .id(SharedString::from(rail_id))
                    .debug_selector(move || rail_selector.clone())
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
                    .when(self.unread.web_count(&id) > 0, |row| row
                        .font_weight(gpui::FontWeight::BOLD)
                        .child(crate::theme::dot(theme.accent).absolute().top(px(3.)).left(px(3.))))
                    .child(
                        crate::theme::dot(theme.success)
                            .absolute()
                            .top(px(3.))
                            .right(px(3.)),
                    )
                    .on_click(cx.listener(move |root, event: &ClickEvent, _, cx| {
                        root.last_error = if id == sidebar_plugins::DOT_ID && event.modifiers().secondary() {
                            cx.open_url(sidebar_plugins::DOT_URL);
                            None
                        } else {
                            root.select_plugin(&id).err()
                        };
                        cx.notify();
                    }))
                    .into_any_element()
            })
            .collect()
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
        let region = hisyocode_core::screen_record::Region {
            x: (f64::from(f32::from(origin.x)) + web.x) * scale,
            y: (f64::from(f32::from(origin.y)) + web.y) * scale,
            width: web.width * scale,
            height: web.height * scale,
        };
        let home = self.term_base.clone().unwrap_or_else(hisyocode_core::sys::home_dir);
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |elapsed| elapsed.as_nanos());
        match hisyocode_core::screen_record::start(region, &home.join(".hisyocode").join("attachments"), stamp) {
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

    fn finish_plugin_recording(&mut self, recording: hisyocode_core::screen_record::Recording, cx: &mut Context<Self>) {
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

    pub(super) fn render_web_plugin_header(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = Theme::current();
        let Some(id) = self.plugins.selected.clone() else {
            return div().into_any_element();
        };
        let Some(desc) = self.plugins.descriptor(&id) else {
            return div().into_any_element();
        };
        let saved_url = self.plugin_url(&id).unwrap_or_default();
        let dirty = self.plugins.page_url_draft.trim() != saved_url.trim();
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
        let save_id = id.clone();
        let recording = self.plugins.recording.as_ref().map(|recording| recording.elapsed_secs());
        let home_tip = format!("{} のホームへ戻る", desc.name);
        let editing_url = self.plugins.page_editing == Some(InputField::PluginPageUrl);
        let status_chip = self
            .last_error
            .as_deref()
            .map(|err| (err.to_string(), true))
            .or_else(|| self.fill.status.as_deref().map(|note| (note.to_string(), false)));

        div()
            .id("plugin-page-header")
            .debug_selector(|| "plugin-page-header".into())
            .h(crate::theme::TOPBAR_H)
            .flex()
            .items_center()
            .w_full()
            .min_w_0()
            .gap_1()
            .px(crate::theme::SP_3)
            .flex_shrink_0()
            .border_b_1()
            .border_color(rgb(theme.line))
            .child(
                div()
                    .id("plugin-nav-home")
                    .debug_selector(|| "plugin-nav-home".into())
                    .size(crate::theme::CONTROL_SM_H)
                    .rounded(crate::theme::R_SM)
                    .flex()
                    .items_center()
                    .justify_center()
                    .flex_shrink_0()
                    .cursor_pointer()
                    .hover(|style| style.bg(rgb(theme.bg[2])))
                    .tooltip(crate::theme::tooltip(home_tip))
                    .child(logo)
                    .on_click(cx.listener(|root, _: &ClickEvent, _, cx| {
                        root.last_error = root.dispatch("plugin.home").err();
                        cx.notify();
                    })),
            )
            .child(
                icon_button(
                    "plugin-nav-back",
                    Icon::ArrowLeft,
                    "戻る",
                    ButtonVariant::Ghost,
                    false,
                    true,
                    theme,
                )
                .debug_selector(|| "plugin-nav-back".into())
                .on_click(cx.listener(|root, _: &ClickEvent, _, cx| {
                    root.last_error = root.dispatch("plugin.back").err();
                    cx.notify();
                })),
            )
            .child(
                icon_button(
                    "plugin-nav-forward",
                    Icon::ArrowRight,
                    "進む",
                    ButtonVariant::Ghost,
                    false,
                    true,
                    theme,
                )
                .debug_selector(|| "plugin-nav-forward".into())
                .on_click(cx.listener(|root, _: &ClickEvent, _, cx| {
                    root.last_error = root.dispatch("plugin.forward").err();
                    cx.notify();
                })),
            )
            .child(
                icon_button(
                    "plugin-nav-reload",
                    Icon::RefreshCw,
                    "再読み込み",
                    ButtonVariant::Ghost,
                    false,
                    true,
                    theme,
                )
                .debug_selector(|| "plugin-nav-reload".into())
                .on_click(cx.listener(|root, _: &ClickEvent, _, cx| {
                    root.last_error = root.dispatch("plugin.reload").err();
                    cx.notify();
                })),
            )
            .child(
                div()
                    .id("plugin-page-url")
                    .debug_selector(|| "plugin-page-url".into())
                    .flex_1()
                    .min_w_0()
                    .h(crate::theme::CONTROL_SM_H)
                    .px_2()
                    .flex()
                    .items_center()
                    .rounded(crate::theme::R_SM)
                    .border_1()
                    .bg(rgb(theme.card))
                    .cursor_text()
                    .border_color(rgb(if editing_url {
                        theme.ring
                    } else {
                        theme.line_strong
                    }))
                    .child(div().flex_1().min_w_0().child(input_field(
                        &self.text_input,
                        InputField::PluginPageUrl,
                        &self.plugins.page_url_draft,
                        "https://...",
                        cx,
                    )))
                    .on_mouse_down(
                        gpui::MouseButton::Left,
                        cx.listener(|root, _, window, cx| {
                            root.plugins.bookmarks_open = false;
                            root.plugins.page_editing = Some(InputField::PluginPageUrl);
                            root.focus_composer();
                            root.ensure_focus(cx).focus(window);
                            cx.notify();
                        }),
                    ),
            )
            .when(dirty, |bar| {
                bar.child(
                    control_button("plugin-page-url-save", "保存", false, theme)
                        .debug_selector(|| "plugin-page-url-save".into())
                        .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                            let draft = root.plugins.page_url_draft.clone();
                            root.last_error = root.save_plugin_url(&save_id, &draft).err();
                            cx.notify();
                        })),
                )
            })
            .when_some(status_chip, |bar, (message, is_error)| {
                bar.child(
                    div()
                        .id("plugin-page-status")
                        .debug_selector(|| "plugin-page-status".into())
                        .max_w(px(260.))
                        .h(crate::theme::CONTROL_SM_H)
                        .px_2()
                        .flex()
                        .items_center()
                        .rounded(crate::theme::R_SM)
                        .border_1()
                        .border_color(rgb(if is_error { theme.danger } else { theme.line }))
                        .bg(rgb(theme.bg[2]))
                        .text_size(crate::theme::TEXT_XS)
                        .text_color(rgb(if is_error { theme.danger } else { theme.fg[1] }))
                        .cursor_pointer()
                        .tooltip(crate::theme::tooltip(message.clone()))
                        .child(single_line(message))
                        .on_click(cx.listener(|root, _: &ClickEvent, _, cx| {
                            root.last_error = None;
                            root.fill.status = None;
                            cx.notify();
                        })),
                )
            })
            .when_some(recording.as_ref(), |bar, elapsed| {
                bar.child(
                    div()
                        .text_size(crate::theme::TEXT_XS)
                        .text_color(rgb(theme.danger))
                        .flex_shrink_0()
                        .child(format!("{elapsed}秒")),
                )
            })
            .when(cfg!(any(target_os = "macos", windows)), |bar| bar.child(
                icon_button(
                    "plugin-record",
                    Icon::Video,
                    if recording.is_some() { "録画を止めて添付" } else { "操作を録画" },
                    if recording.is_some() { ButtonVariant::Danger } else { ButtonVariant::Ghost },
                    recording.is_some(),
                    true,
                    theme,
                )
                .debug_selector(|| "plugin-record".into())
                .on_click(cx.listener(|root, _: &ClickEvent, window, cx| {
                    root.toggle_plugin_recording(window, cx);
                    cx.notify();
                })),
            ))
            .child(
                icon_button(
                    "plugin-bookmarks-toggle",
                    Icon::Bookmark,
                    "ブックマーク",
                    ButtonVariant::Ghost,
                    self.plugins.bookmarks_open,
                    true,
                    theme,
                )
                .debug_selector(|| "plugin-bookmarks-toggle".into())
                .on_click(cx.listener(|root, _: &ClickEvent, _, cx| {
                    root.last_error = root.dispatch("plugin.toggleBookmarks").err();
                    cx.notify();
                })),
            )
            .child(
                icon_button(
                    "plugin-page-open",
                    Icon::ExternalLink,
                    "外部ブラウザで開く",
                    ButtonVariant::Ghost,
                    false,
                    true,
                    theme,
                )
                .debug_selector(|| "plugin-page-open".into())
                .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                    root.last_error = root.open_plugin_current_url(&open_id).err();
                    cx.notify();
                })),
            )
            .child(self.render_right_panel_toggle(cx))
            .child(
                icon_button(
                    "plugin-page-settings",
                    Icon::Settings,
                    "プラグイン設定",
                    ButtonVariant::Ghost,
                    false,
                    true,
                    theme,
                )
                .debug_selector(|| "plugin-page-settings".into())
                .on_click(cx.listener(|root, _: &ClickEvent, _, cx| {
                    root.last_error = root.dispatch("plugins.openSettings").err();
                    cx.notify();
                })),
            )
            .into_any_element()
    }

    pub(super) fn render_web_plugin_body(&self, menu_right: Option<gpui::Pixels>, cx: &mut Context<Self>) -> AnyElement {
        let theme = Theme::current();
        let Some(id) = self.plugins.selected.clone() else {
            return div().into_any_element();
        };
        let Some(desc) = self.plugins.descriptor(&id) else {
            return div().into_any_element();
        };
        let target_url = sidebar_plugins::validate_web_url(&self.plugins.page_url_draft)
            .ok()
            .or_else(|| self.plugin_url(&id))
            .unwrap_or_default();
        let webview_error = self.plugins.webview.borrow().error(&id);
        let obstructed = self.web_plugin_obstructed();

        let embedded = crate::webview::WebViewHost::supports_embedded();
        let fallback = if let Some(err) = webview_error.filter(|_| embedded) {
            let err_open_id = id.clone();
            div()
                .flex()
                .flex_col()
                .items_center()
                .gap_3()
                .p_4()
                .rounded(crate::theme::R_MD)
                .border_1()
                .border_color(rgb(theme.line))
                .bg(rgb(theme.card))
                .child(div().text_color(rgb(theme.danger)).child(err))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .child(
                            control_button("plugin-webview-retry", "再読み込み", false, theme)
                                .on_click(cx.listener(|root, _: &ClickEvent, _, cx| {
                                    root.last_error = root.dispatch("plugin.reload").err();
                                    cx.notify();
                                })),
                        )
                        .child(
                            control_button(
                                "plugin-webview-open-fallback",
                                "ブラウザで開く",
                                true,
                                theme,
                            )
                            .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                                root.last_error = root.open_plugin_current_url(&err_open_id).err();
                                cx.notify();
                            })),
                        ),
                )
                .into_any_element()
        } else if !embedded {
            let linux_browser_id = id.clone();
            let actions = div().flex().items_center().gap_2();
            #[cfg(all(target_os = "linux", not(test)))]
            let actions = {
                let linux_app_id = id.clone();
                actions.child(
                    control_button("plugin-linux-open-app", "専用ウィンドウで開く", true, theme)
                        .debug_selector(|| "plugin-linux-open-app".into())
                        .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                            root.last_error = root.open_plugin_web_app(&linux_app_id).err();
                            cx.notify();
                        })),
                )
            };
            div()
                .flex()
                .flex_col()
                .items_center()
                .gap_3()
                .p_5()
                .max_w(px(420.))
                .rounded(crate::theme::R_MD)
                .border_1()
                .border_color(rgb(theme.line))
                .bg(rgb(theme.card))
                .child(
                    div()
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .child(desc.name.clone()),
                )
                .when_some(webview_error, |card, error| card.child(hint(error, theme)))
                .child(actions.child(
                    control_button("plugin-linux-open-browser", "ブラウザで開く", false, theme)
                        .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                            root.last_error = root.open_plugin_current_url(&linux_browser_id).err();
                            cx.notify();
                        })),
                ))
                .into_any_element()
        } else {
            hint("読み込み中…", theme).into_any_element()
        };

        let drop_id = id.clone();
        let mut inner = div()
            .flex_1()
            .w_full()
            .h_full()
            .min_h_0()
            .relative()
            .when(menu_right.is_none() || obstructed || webview_error.is_some(), |inner| inner.child(
                div()
                    .absolute()
                    .inset_0()
                    .flex()
                    .items_center()
                    .justify_center()
                    .p_4()
                    .child(fallback),
            ));

        if (embedded || cfg!(test))
            && !obstructed
            && webview_error.is_none()
            && !target_url.is_empty()
        {
            let webview = Rc::clone(&self.plugins.webview);
            let root = cx.weak_entity();
            let canvas_id = id.clone();
            let canvas_url = target_url;
            let bg = theme.bg[1];
            inner = inner.child(
                div()
                    .id("plugin-webview-canvas")
                    .debug_selector(|| "plugin-webview-canvas".into())
                    .absolute()
                    .inset_0()
                    .child(
                        gpui::canvas(
                            move |bounds, window, cx| {
                                // Native webviews sit above GPUI menus. Leave the menu area
                                // uncovered while keeping the same page visible next to it.
                                let mut bounds = bounds;
                                if let Some(right) = menu_right {
                                    let inset = (right - bounds.left()).clamp(px(0.), bounds.size.width);
                                    bounds.origin.x += inset;
                                    bounds.size.width -= inset;
                                }
                                webview
                                    .borrow_mut()
                                    .place(&canvas_id, &canvas_url, bounds, window.viewport_size(), bg);
                                crate::webview::WebViewHost::schedule(&webview, root, window, cx);
                            },
                            |_, (), _, _| {},
                        )
                        .size_full(),
                    ),
            );
        }

        let mut body = div()
            .id("plugin-page-body")
            .debug_selector(|| "plugin-page-body".into())
            .flex()
            .flex_col()
            .flex_1()
            .w_full()
            .h_full()
            .min_h_0()
            .relative()
            .border_2()
            .border_color(rgb(theme.bg[1]))
            .bg(rgb(theme.bg[1]))
            .drag_over::<crate::root::DragLink>(move |style, _, _, _| {
                style.border_color(rgb(theme.accent))
            })
            .can_drop(|value, _, _| value.downcast_ref::<crate::root::DragLink>().is_some())
            .on_drop(cx.listener(move |root, link: &crate::root::DragLink, window, cx| {
                root.insert_link_to_web_plugin(&drop_id, &link.text, Some(window.mouse_position()), cx);
            }))
            .child(inner);

        if self.plugins.bookmarks_open {
            body = body.child(self.render_plugin_bookmarks_popover(&id, theme, cx));
        }

        body.into_any_element()
    }

    fn render_plugin_bookmarks_popover(
        &self,
        id: &str,
        theme: Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let bookmarks = self
            .plugins
            .config
            .state(id)
            .map_or(&[][..], |state| state.bookmarks.as_slice());
        let plugin_id = id.to_owned();
        let list = if bookmarks.is_empty() {
            div().into_any_element()
        } else {
            div()
                .id("plugin-popover-list")
                .flex()
                .flex_col()
                .gap_1()
                .max_h(px(220.))
                .overflow_y_scroll()
                .children(bookmarks.iter().enumerate().map(|(index, item)| {
                    let open_id = plugin_id.clone();
                    let open_url = item.url.clone();
                    let del_id = plugin_id.clone();
                    div()
                        .id(("plugin-popover-bookmark", index))
                        .flex()
                        .items_center()
                        .gap_2()
                        .px_2()
                        .py_1()
                        .rounded(crate::theme::R_SM)
                        .bg(rgb(theme.bg[1]))
                        .cursor_pointer()
                        .hover(|style| style.bg(rgb(theme.bg[2])))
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
                        .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                            root.last_error = root
                                .select_plugin_with_url(&open_id, Some(&open_url))
                                .err();
                            cx.notify();
                        }))
                        .child(
                            icon_close_button(("plugin-bm-del", index), "削除", theme)
                                .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                                    cx.stop_propagation();
                                    root.last_error =
                                        root.remove_plugin_bookmark(&del_id, index).err();
                                    cx.notify();
                                })),
                        )
                }))
                .into_any_element()
        };

        div()
            .id("plugin-bookmarks-backdrop")
            .absolute()
            .inset_0()
            .occlude()
            .on_click(cx.listener(|root, _: &ClickEvent, _, cx| {
                root.plugins.bookmarks_open = false;
                root.plugins.page_editing = None;
                cx.notify();
            }))
            .child(
                div()
                    .id("plugin-bookmarks-popover")
                    .debug_selector(|| "plugin-bookmarks-popover".into())
                    .absolute()
                    .top_2()
                    .right_3()
                    .w(px(380.))
                    .max_w_full()
                    .p_3()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .rounded(crate::theme::R_MD)
                    .border_1()
                    .border_color(rgb(theme.line_strong))
                    .bg(rgb(theme.card))
                    .on_mouse_down(
                        gpui::MouseButton::Left,
                        cx.listener(|_, _, _, cx| cx.stop_propagation()),
                    )
                    .on_click(cx.listener(|_, _: &ClickEvent, _, cx| cx.stop_propagation()))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .child(
                                div()
                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                    .child("ブックマーク"),
                            )
                            .child(
                                icon_close_button("plugin-bookmarks-close", "閉じる", theme).on_click(
                                    cx.listener(|root, _: &ClickEvent, _, cx| {
                                        root.plugins.bookmarks_open = false;
                                        root.plugins.page_editing = None;
                                        cx.notify();
                                    }),
                                ),
                            ),
                    )
                    .child(list)
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_1()
                            .pt_1()
                            .border_t_1()
                            .border_color(rgb(theme.line))
                            .child(
                                div()
                                    .id("plugin-bookmark-title")
                                    .w(px(110.))
                                    .h(crate::theme::CONTROL_SM_H)
                                    .px_2()
                                    .flex()
                                    .items_center()
                                    .rounded(crate::theme::R_SM)
                                    .border_1()
                                    .bg(rgb(theme.bg[1]))
                                    .cursor_text()
                                    .border_color(rgb(
                                        if self.plugins.page_editing
                                            == Some(InputField::PluginBookmarkTitle)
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
                                        "名前",
                                        cx,
                                    ))
                                    .on_mouse_down(
                                        gpui::MouseButton::Left,
                                        cx.listener(|root, _, window, cx| {
                                            cx.stop_propagation();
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
                                    .h(crate::theme::CONTROL_SM_H)
                                    .px_2()
                                    .flex()
                                    .items_center()
                                    .rounded(crate::theme::R_SM)
                                    .border_1()
                                    .bg(rgb(theme.bg[1]))
                                    .cursor_text()
                                    .border_color(rgb(
                                        if self.plugins.page_editing
                                            == Some(InputField::PluginBookmarkUrl)
                                        {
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
                                            cx.stop_propagation();
                                            root.plugins.page_editing =
                                                Some(InputField::PluginBookmarkUrl);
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
                    ),
            )
            .into_any_element()
    }

    pub(crate) fn render_plugins_visibility_settings(
        &self,
        hisyocode_core::settings_catalog::Row(id, label, description): hisyocode_core::settings_catalog::Row,
        theme: Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let visible = !self.plugins.config.hidden;
        div()
            .id(id)
            .debug_selector(|| "settings-row-plugins-visibility".into())
            .flex()
            .flex_col()
            .w_full()
            .min_w_0()
            .child(setting_row(
                label,
                description,
                toggle_switch("plugins-visibility-toggle", label, visible, theme)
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
        hisyocode_core::settings_catalog::Row(id, label, description): hisyocode_core::settings_catalog::Row,
        theme: Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let pos = self.plugins.config.position;
        let choices = crate::ui::segment_control("plugin-position", theme);
        let control = choices.row(
            [
                (
                    SidebarPosition::Top,
                    "plugins-pos-top",
                    "plugins.position.top",
                ),
                (
                    SidebarPosition::Bottom,
                    "plugins-pos-bottom",
                    "plugins.position.bottom",
                ),
            ]
            .map(|(position, id, command)| {
                choices
                    .item(id, position.label(), pos == position, true)
                    .debug_selector(move || id.into())
                    .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                        root.last_error = root.dispatch(command).err();
                        cx.notify();
                    }))
            }),
        );
        div()
            .id(id)
            .debug_selector(|| "settings-row-plugins-position".into())
            .flex()
            .flex_col()
            .w_full()
            .min_w_0()
            .child(setting_row(
                label,
                description,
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
        let dot = id == sidebar_plugins::DOT_ID;
        let draft_url = self.plugins.url_draft(id);
        let dirty = draft_url.trim() != saved_url.trim();
        let editing = self.plugins.settings_editing.as_ref()
            == Some(&(InputField::PluginSettingsUrl, Some(desc.id.clone())));

        let toggle_id = desc.id.clone();
        let edit_id = desc.id.clone();
        let save_id = desc.id.clone();
        let reset_id = desc.id.clone();
        let open_id = desc.id.clone();
        let hide_id = desc.id.clone();
        let mcp_id = desc.id.clone();
        let del_id = desc.id.clone();
        let custom_saved = desc
            .default_url
            .as_deref()
            .is_some_and(|default| default != saved_url);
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

        let status = if enabled { "有効" } else { "" };
        let title = div()
            .flex()
            .items_center()
            .gap(crate::theme::SP_1_5)
            .child(logo)
            .child(desc.name.clone());
        let controls = div()
            .flex()
            .items_center()
            .gap(crate::theme::SP_2)
            .when(desc.mcp_client.is_some(), |row| {
                row.child(
                    control_button(
                        format!("plugin-mcp-{}", desc.id),
                        "外部アプリ連携を開く",
                        false,
                        theme,
                    )
                    .on_click(cx.listener(
                        move |root, _: &ClickEvent, _, cx| {
                            root.last_error = root.open_plugin_mcp(&mcp_id).err();
                            cx.notify();
                        },
                    )),
                )
            })
            .when(!desc.builtin, |row| {
                row.child(
                    control_button(format!("plugin-remove-{}", desc.id), "削除", false, theme)
                        .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                            root.last_error = root.remove_custom_plugin(&del_id).err();
                            cx.notify();
                        })),
                )
            })
            .child(
                toggle_switch(switch_id, &desc.name, enabled, theme).on_click(cx.listener(
                    move |root, _: &ClickEvent, _, cx| {
                        root.last_error = root.toggle_plugin_enabled(&toggle_id).err();
                        cx.notify();
                    },
                )),
            );
        div()
            .id(SharedString::from(row_id))
            .debug_selector(move || row_selector.clone())
            .flex()
            .flex_col()
            .child(setting_row(title, status, controls, theme))
            .when(enabled, |plugin| {
                let url = div()
                    .flex()
                    .w_full()
                    .items_center()
                    .gap(crate::theme::SP_2)
                    .child(
                        crate::ui::input_shell(
                            SharedString::from(url_box_id),
                            editing,
                            true,
                            theme,
                        )
                        .debug_selector(move || url_box_selector.clone())
                        .flex_1()
                        .min_w_0()
                        .h(crate::theme::CONTROL_H)
                        .flex()
                        .items_center()
                        .px(crate::theme::SP_2)
                        .child(div().flex_1().min_w_0().child(plugin_url_field(
                            &self.text_input,
                            &desc.id,
                            draft_url,
                            "URL",
                            cx,
                        )))
                        .on_mouse_down(
                            gpui::MouseButton::Left,
                            cx.listener(move |root, _, window, cx| {
                                root.focus_plugin_settings_input(
                                    InputField::PluginSettingsUrl,
                                    Some(&edit_id),
                                );
                                root.ensure_focus(cx).focus(window);
                                cx.notify();
                            }),
                        ),
                    )
                    .when(dirty, |row| {
                        row.child(
                            control_button(format!("plugin-save-{}", desc.id), "保存", true, theme)
                                .h(crate::theme::CONTROL_H)
                                .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                                    let draft = root.plugins.url_draft(&save_id).to_owned();
                                    root.last_error = root.save_plugin_url(&save_id, &draft).err();
                                    cx.notify();
                                })),
                        )
                    })
                    .when(custom_saved, |row| {
                        row.child(
                            control_button(
                                format!("plugin-reset-{}", desc.id),
                                "既定に戻す",
                                false,
                                theme,
                            )
                            .h(crate::theme::CONTROL_H)
                            .on_click(cx.listener(
                                move |root, _: &ClickEvent, _, cx| {
                                    root.last_error = root.reset_plugin_url(&reset_id).err();
                                    cx.notify();
                                },
                            )),
                        )
                    })
                    .when(dot, |row| {
                        row.child(Self::dot_open_button("plugin-settings-open-dot-chatgpt", theme, cx))
                    })
                    .when(!dot || custom_saved, |row| {
                        row.child(
                            control_button(
                                format!("plugin-settings-open-{}", desc.id),
                                "開く",
                                false,
                                theme,
                            )
                            .h(crate::theme::CONTROL_H)
                            .on_click(cx.listener(
                                move |root, _: &ClickEvent, _, cx| {
                                    root.last_error = root.open_plugin_default_url(&open_id).err();
                                    cx.notify();
                                },
                            )),
                        )
                    });
                let details = div().pl(crate::theme::SP_6).flex().flex_col().child(url).child(setting_row(
                    "サイドバーに表示",
                    "",
                    toggle_switch(
                        format!("plugin-hide-{}", desc.id),
                        "サイドバーに表示",
                        !hidden,
                        theme,
                    )
                    .on_click(cx.listener(
                        move |root, _: &ClickEvent, _, cx| {
                            root.last_error = root.toggle_plugin_hidden(&hide_id).err();
                            cx.notify();
                        },
                    )),
                    theme,
                ));
                plugin.child(crate::ui::surface_motion(
                    SharedString::from(format!("plugin-details-{}", desc.id)),
                    details,
                    crate::theme::MOTION_BASE,
                    gpui::Pixels::ZERO,
                ))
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
            .items_center()
            .gap(crate::theme::SP_2)
            .children(
                [
                    (
                        "custom-plugin-name",
                        InputField::CustomPluginName,
                        self.plugins.custom_name.as_str(),
                        "名前",
                        editing_name,
                    ),
                    (
                        "custom-plugin-url",
                        InputField::CustomPluginUrl,
                        self.plugins.custom_url.as_str(),
                        "URL",
                        editing_url,
                    ),
                ]
                .map(|(id, field, value, label, editing)| {
                    crate::ui::input_shell(id, editing, true, theme)
                        .debug_selector(move || id.into())
                        .flex_1()
                        .min_w_0()
                        .h(crate::theme::CONTROL_H)
                        .flex()
                        .items_center()
                        .px(crate::theme::SP_2)
                        .child(div().flex_1().min_w_0().child(input_field(
                            &self.text_input,
                            field,
                            value,
                            label,
                            cx,
                        )))
                        .on_mouse_down(
                            gpui::MouseButton::Left,
                            cx.listener(move |root, _, window, cx| {
                                root.focus_plugin_settings_input(field, None);
                                root.ensure_focus(cx).focus(window);
                                cx.notify();
                            }),
                        )
                }),
            )
            .child(
                crate::ui::button_shell(
                    "custom-plugin-add",
                    crate::ui::ButtonVariant::Primary,
                    false,
                    true,
                    theme,
                )
                .debug_selector(|| "custom-plugin-add".into())
                .child("追加")
                .on_click(cx.listener(|root, _: &ClickEvent, window, cx| {
                    root.activate_from_button("plugin.addCustom", window, cx);
                })),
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
    use crate::webview::{WebInsertDispatch, WebInsertOutcome};

    #[gpui::test]
    fn web_plugin_reports_insert_only_after_confirmation(cx: &mut gpui::TestAppContext) {
        let (_home, view, cx) = setup_root(cx, Vec::new());
        const LINK: &str = "https://example.com/docs";

        for reply in [
            Some(WebInsertOutcome::Inserted),
            Some(WebInsertOutcome::NoInput),
            Some(WebInsertOutcome::TimedOut),
            Some(WebInsertOutcome::Failed),
        ] {
            let (tx, rx) = std::sync::mpsc::channel();
            if let Some(outcome) = reply {
                tx.send(outcome).unwrap();
            }
            view.update(cx, |root, cx| {
                cx.write_to_clipboard(gpui::ClipboardItem::new_string("previous".into()));
                root.fill.status = None;
                root.finish_web_insert("muse", LINK, WebInsertDispatch::Pending(rx), cx);
                assert!(root.fill.status.is_none());
            });
            cx.run_until_parked();
            drop(tx);

            let (status, clipboard) = match reply {
                Some(WebInsertOutcome::Inserted) => ("Muse の入力欄に追加しました", "previous"),
                Some(WebInsertOutcome::NoInput) => ("入力欄が見つからないためコピーしました", LINK),
                Some(WebInsertOutcome::TimedOut | WebInsertOutcome::Failed) | None => {
                    ("リンクをコピーしました", LINK)
                }
            };
            view.read_with(cx, |root, _| {
                assert_eq!(root.fill.status.as_deref(), Some(status));
            });
            cx.update(|_, cx| {
                assert_eq!(
                    cx.read_from_clipboard().and_then(|item| item.text()).as_deref(),
                    Some(clipboard)
                );
            });
        }
    }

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

    fn draw_webview_frame(cx: &mut gpui::VisualTestContext) {
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        cx.run_until_parked();
    }

    #[gpui::test]
    fn dot_actions_capture_the_public_url_and_fit_settings_viewports(
        cx: &mut gpui::TestAppContext,
    ) {
        let (_home, view, cx) = setup_root(cx, Vec::new());
        cx.simulate_resize(gpui::size(px(960.), px(720.)));
        let custom_url = "https://example.com/custom-dot";
        view.update(cx, |root, cx| {
            root.toggle_plugin_enabled("dot").unwrap();
            root.save_plugin_url("dot", custom_url).unwrap();
            cx.notify();
        });
        draw_webview_frame(cx);
        assert!(cx.debug_bounds("plugin-row-dot").is_some());
        let sidebar_open = cx.debug_bounds("plugin-open-dot-chatgpt").unwrap();
        assert!(sidebar_open.left() >= px(0.) && sidebar_open.right() <= px(960.));
        cx.update(|_, app| app.open_url("https://example.invalid/test-reset"));
        cx.simulate_click(sidebar_open.center(), gpui::Modifiers::default());
        assert_eq!(cx.opened_url().as_deref(), Some(sidebar_plugins::DOT_URL));
        view.read_with(cx, |root, _| {
            assert_eq!(root.plugin_url("dot").as_deref(), Some(custom_url));
            assert!(root.is_plugin_enabled("dot"));
            assert!(!root.displaying_web_plugin());
            assert!(!root.plugins.webview.borrow().is_visible());
        });

        view.update(cx, |root, cx| {
            root.settings.open = true;
            root.settings.select_page(Page::Plugins);
            cx.notify();
        });
        for (width, height) in [(960., 720.), (720., 480.)] {
            cx.simulate_resize(gpui::size(px(width), px(height)));
            draw_webview_frame(cx);
            let card = cx.debug_bounds("settings-row-plugin-dot").unwrap();
            let viewport = cx.debug_bounds("settings-scroll").unwrap();
            view.update(cx, |root, _| {
                let scroll = root.settings.scroll();
                let y = scroll.offset().y + viewport.top() - card.top() + px(8.);
                scroll.set_offset(gpui::point(px(0.), y));
            });
            draw_webview_frame(cx);
            let card = cx.debug_bounds("settings-row-plugin-dot").unwrap();
            let toggle = cx.debug_bounds("plugin-toggle-dot").unwrap();
            let open = cx.debug_bounds("plugin-settings-open-dot-chatgpt").unwrap();
            assert!(card.left() >= px(0.) && card.right() <= px(width));
            assert!(
                card.top() >= px(0.) && card.bottom() <= px(height),
                "size={width}x{height}, card={card:?}"
            );
            assert!(
                toggle.bottom() <= open.top(),
                "size={width}x{height}, toggle={toggle:?}, open={open:?}"
            );
            assert!(open.left() >= px(0.) && open.right() <= px(width));
            cx.update(|_, app| app.open_url("https://example.invalid/test-reset"));
            cx.simulate_click(open.center(), gpui::Modifiers::default());
            assert_eq!(cx.opened_url().as_deref(), Some(sidebar_plugins::DOT_URL));
        }
        view.update(cx, |root, cx| {
            root.settings.open = false;
            root.dispatch("sidebar.toggle").unwrap();
            cx.notify();
        });
        draw_webview_frame(cx);
        let rail_open = cx.debug_bounds("plugin-rail-dot").unwrap();
        assert!(rail_open.left() >= px(0.) && rail_open.right() <= px(720.));
        assert!(rail_open.top() >= px(0.) && rail_open.bottom() <= px(480.));
        cx.update(|_, app| app.open_url("https://example.invalid/test-reset"));
        cx.simulate_click(rail_open.center(), gpui::Modifiers {
            control: !cfg!(target_os = "macos"),
            platform: cfg!(target_os = "macos"),
            ..Default::default()
        });
        assert_eq!(cx.opened_url().as_deref(), Some(sidebar_plugins::DOT_URL));
        cx.simulate_click(rail_open.center(), gpui::Modifiers::default());
        view.read_with(cx, |root, _| {
            assert!(root.displaying_web_plugin());
            assert_eq!(root.plugins.selected.as_deref(), Some("dot"));
            assert_eq!(root.plugins.page_url_draft, custom_url);
        });
        view.update(cx, |root, cx| {
            root.dispatch("sidebar.toggle").unwrap();
            cx.notify();
        });
        draw_webview_frame(cx);
        let sidebar_open = cx.debug_bounds("plugin-open-dot-chatgpt").unwrap();
        assert!(sidebar_open.left() >= px(0.) && sidebar_open.right() <= px(720.));
        cx.update(|_, app| app.open_url("https://example.invalid/test-reset"));
        cx.simulate_click(sidebar_open.center(), gpui::Modifiers::default());
        assert_eq!(cx.opened_url().as_deref(), Some(sidebar_plugins::DOT_URL));
    }

    #[gpui::test]
    fn webview_returns_focus_after_gpui_mouse_down_hide_and_composer_focus(cx: &mut gpui::TestAppContext) {
        use crate::webview::FocusReason;

        let (_home, view, cx) = setup_root(cx, Vec::new());
        view.update(cx, |root, cx| {
            root.dispatch("plugin.toggle:muse").unwrap();
            root.dispatch("plugin.select:muse").unwrap();
            cx.notify();
        });
        draw_webview_frame(cx);
        assert!(view.read_with(cx, |root, _| root.plugins.webview.borrow().is_visible()));
        cx.simulate_mouse_down(gpui::point(px(5.), px(120.)), gpui::MouseButton::Middle, gpui::Modifiers::default());
        cx.run_until_parked();
        assert!(view.read_with(cx, |root, _| {
            let host = root.plugins.webview.borrow();
            host.is_visible() && host.last_focus_reason() == Some(FocusReason::MouseDown)
        }));

        view.update(cx, |root, cx| {
            root.handle_key("ctrl-n").unwrap();
            assert_eq!(root.plugins.webview.borrow().pending_focus_reason(), Some(FocusReason::Hidden));
            cx.notify();
        });
        draw_webview_frame(cx);
        assert!(view.read_with(cx, |root, _| {
            let host = root.plugins.webview.borrow();
            root.new_thread.open && host.has_view("muse") && !host.is_visible()
                && host.last_focus_reason() == Some(FocusReason::Hidden)
        }));

        cx.update(|window, cx| {
            view.update(cx, |root, cx| {
                window.blur();
                root.sync_text_input(window, cx);
                root.ensure_focus(cx).focus(window);
                root.sync_text_input(window, cx);
                let host = root.plugins.webview.borrow();
                assert_eq!(host.pending_focus_reason(), Some(FocusReason::TextInput));
                assert_eq!(host.last_focus_reason(), Some(FocusReason::Hidden));
            });
        });
        cx.run_until_parked();
        assert_eq!(view.read_with(cx, |root, _| root.plugins.webview.borrow().last_focus_reason()),
            Some(FocusReason::TextInput));
    }

    #[gpui::test]
    fn webview_applies_only_after_layout_and_reuses_the_view(cx: &mut gpui::TestAppContext) {
        let (_home, view, cx) = setup_root(cx, Vec::new());
        let draw = |cx: &mut gpui::VisualTestContext| {
            cx.update(crate::ui_diagnostics::draw_for_bounds);
        };
        view.update(cx, |root, cx| {
            root.dispatch("plugin.toggle:muse").unwrap();
            root.dispatch("plugin.select:muse").unwrap();
            cx.notify();
        });
        draw(cx);
        assert!(cx.debug_bounds("plugin-webview-canvas").is_some());
        assert!(!view.read_with(cx, |root, _| root.plugins.webview.borrow().has_view("muse")));

        // A change before the posted task runs must cancel the queued show.
        view.update(cx, |root, cx| {
            root.dispatch("palette.open").unwrap();
            cx.notify();
        });
        cx.run_until_parked();
        assert!(!view.read_with(cx, |root, _| root.plugins.webview.borrow().has_view("muse")));

        cx.simulate_keystrokes("escape");
        draw_webview_frame(cx);
        let first_bounds = view.read_with(cx, |root, _| {
            root.plugins.webview.borrow().last_bounds("muse").unwrap()
        });
        view.update(cx, |root, cx| {
            root.select_plugin_with_url("muse", Some("https://muse.ai/board")).unwrap();
            cx.notify();
        });
        draw_webview_frame(cx);

        cx.simulate_resize(gpui::size(px(1250.), px(950.)));
        draw(cx);
        assert_eq!(view.read_with(cx, |root, _| {
            root.plugins.webview.borrow().last_bounds("muse")
        }), Some(first_bounds));
        cx.run_until_parked();
        view.read_with(cx, |root, _| {
            let webview = root.plugins.webview.borrow();
            assert!(webview.is_visible());
            assert_ne!(webview.last_bounds("muse"), Some(first_bounds));
        });

        // A replacement view would have lost the original page in its history.
        view.update(cx, |root, cx| {
            root.dispatch("plugin.back").unwrap();
            cx.notify();
        });
        draw_webview_frame(cx);
        assert_eq!(view.read_with(cx, |root, _| {
            root.plugins.webview.borrow().current_url("muse").map(str::to_owned)
        }).as_deref(), Some("https://muse.ai"));
    }

    #[gpui::test]
    fn background_muse_title_shows_three_unread_and_opening_clears_it(cx: &mut gpui::TestAppContext) {
        let session = super::super::tests::session(
            "unread", "Unread", hisyocode_core::session::TurnStatus::Completed,
        );
        let key = ThreadKey::of(&session);
        let (_home, view, cx) = setup_root(cx, vec![session]);
        cx.update(|window, _| window.activate_window());
        view.update(cx, |root, cx| {
            root.refresh.frame.features.notify = false;
            root.dispatch("plugin.toggle:muse").unwrap();
            root.select_plugin("muse").unwrap();
            cx.notify();
        });
        draw_webview_frame(cx);
        view.update(cx, |root, cx| {
            root.select_key(&key);
            cx.notify();
        });
        draw_webview_frame(cx);
        view.update(cx, |root, cx| {
            root.plugins.webview.borrow().report_unread("muse",
                r#"{"type":"hisyocode.metadata","title":"(3) Muse","initial":true,"title_changed":false,"icon_changed":false}"#,
            );
            assert!(root.sync_web_unread(cx));
            assert_eq!(root.unread.web_count("muse"), 3);
            cx.notify();
        });
        draw_webview_frame(cx);
        assert!(cx.debug_bounds("unread-count-3").is_some());
        view.update(cx, |root, cx| {
            root.select_plugin("muse").unwrap();
            cx.notify();
        });
        draw_webview_frame(cx);
        view.read_with(cx, |root, _| assert_eq!(root.unread.web_count("muse"), 0));
    }

    #[gpui::test]
    fn webview_reports_invalid_saved_url_and_recovers(cx: &mut gpui::TestAppContext) {
        let (_home, view, cx) = setup_root(cx, Vec::new());
        const LINK: &str = "https://example.com/docs";
        view.update(cx, |root, cx| {
            root.dispatch("plugin.toggle:muse").unwrap();
            root.plugins.config.state_mut("muse").url = Some("https://[".into());
            root.dispatch("plugin.select:muse").unwrap();
            cx.notify();
        });
        draw_webview_frame(cx);
        view.read_with(cx, |root, _| {
            let webview = root.plugins.webview.borrow();
            assert_eq!(webview.error("muse"), Some("URL が正しくありません"));
            assert!(!webview.has_view("muse"));
        });

        view.update(cx, |root, cx| root.insert_link_to_web_plugin("muse", LINK, None, cx));
        draw_webview_frame(cx);
        cx.update(|_, cx| {
            assert_eq!(
                cx.read_from_clipboard().and_then(|item| item.text()).as_deref(),
                Some(LINK)
            );
        });

        view.update(cx, |root, cx| {
            root.select_plugin_with_url("muse", Some("https://muse.ai")).unwrap();
            cx.notify();
        });
        draw_webview_frame(cx);
        view.read_with(cx, |root, _| {
            let webview = root.plugins.webview.borrow();
            assert!(webview.is_visible());
            assert!(webview.error("muse").is_none());
        });
    }

    #[gpui::test]
    fn disconnected_plugins_stay_hidden_and_connected_appear_in_sidebar(
        cx: &mut gpui::TestAppContext,
    ) {
        let (_home, view, cx) = setup_root(cx, Vec::new());
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        assert!(cx.debug_bounds("plugins-group").is_none());

        view.update(cx, |root, cx| {
            root.dispatch("plugin.toggle:muse").unwrap();
            root.dispatch("plugin.toggle:grok-bot").unwrap();
            cx.notify();
        });
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        assert!(cx.debug_bounds("plugins-group").is_some());
        assert!(cx.debug_bounds("plugin-row-muse").is_some());
        assert!(cx.debug_bounds("plugin-row-grok-bot").is_some());
    }

    #[gpui::test]
    fn sidebar_builtin_plugins_follow_default_order(cx: &mut gpui::TestAppContext) {
        let (_home, view, cx) = setup_root(cx, Vec::new());
        view.update(cx, |root, _| {
            for id in &sidebar_plugins::BUILTIN_PLUGIN_ORDER[..6] {
                root.plugins.config.state_mut(id).enabled = true;
            }
        });
        view.read_with(cx, |root, _| {
            let ids: Vec<_> = root
                .visible_sidebar_plugins()
                .iter()
                .map(|desc| desc.id.as_str())
                .collect();
            assert_eq!(ids, sidebar_plugins::BUILTIN_PLUGIN_ORDER[..6]);
        });
    }

    #[gpui::test]
    fn sidebar_plugins_collapse_and_persist(cx: &mut gpui::TestAppContext) {
        let (home, view, cx) = setup_root(cx, Vec::new());
        view.update(cx, |root, cx| {
            root.dispatch("plugin.toggle:muse").unwrap();
            cx.notify();
        });
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        assert!(cx.debug_bounds("plugin-row-muse").is_some());
        let expanded_h = cx.debug_bounds("plugins-group").unwrap().size.height;

        let toggle = cx.debug_bounds("plugins-group-toggle").unwrap().center();
        cx.simulate_click(toggle, gpui::Modifiers::default());
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        let collapsed_h = cx.debug_bounds("plugins-group").unwrap().size.height;
        assert!(collapsed_h < expanded_h);
        assert!(view.read_with(cx, |root, _| root.plugins.config.collapsed));
        assert!(sidebar_plugins::load_config(&home.0).collapsed);

        let toggle = cx.debug_bounds("plugins-group-toggle").unwrap().center();
        cx.simulate_click(toggle, gpui::Modifiers::default());
        cx.update(crate::ui_diagnostics::draw_for_bounds);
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
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        let plugins_before = cx.debug_bounds("plugins-group").unwrap();
        let ws_before = cx.debug_bounds("workspace-heading").unwrap();
        assert!(plugins_before.top() < ws_before.top());

        let hide = cx.debug_bounds("plugins-hide").unwrap().center();
        cx.simulate_click(hide, gpui::Modifiers::default());
        cx.update(crate::ui_diagnostics::draw_for_bounds);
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
        cx.update(crate::ui_diagnostics::draw_for_bounds);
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
        cx.update(crate::ui_diagnostics::draw_for_bounds);

        let plugins = cx.debug_bounds("plugins-group").unwrap();
        let workspace = cx.debug_bounds("workspace-heading").unwrap();
        assert!(plugins.top() < workspace.top());

        let move_btn = cx.debug_bounds("plugins-position-toggle").unwrap().center();
        cx.simulate_click(move_btn, gpui::Modifiers::default());
        cx.update(crate::ui_diagnostics::draw_for_bounds);

        let plugins = cx.debug_bounds("plugins-group").unwrap();
        let workspace = cx.debug_bounds("workspace-heading").unwrap();
        assert!(plugins.top() > workspace.top());

        let move_btn = cx.debug_bounds("plugins-position-toggle").unwrap().center();
        cx.simulate_click(move_btn, gpui::Modifiers::default());
        cx.update(crate::ui_diagnostics::draw_for_bounds);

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
        cx.update(crate::ui_diagnostics::draw_for_bounds);

        let row = cx.debug_bounds("plugin-row-muse").unwrap().center();
        cx.simulate_click(row, gpui::Modifiers::default());
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        assert!(cx.debug_bounds("plugin-page-header").is_some());
        assert!(cx.debug_bounds("plugin-page-body").is_some());
        assert!(cx.debug_bounds("detail-header").is_none());
        assert!(view.read_with(cx, |root, _| root.displaying_web_plugin()));

        view.update(cx, |root, cx| {
            root.select_key(&key);
            cx.notify();
        });
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        assert!(cx.debug_bounds("detail-header").is_some());
        assert!(view.read_with(cx, |root, _| {
            !root.displaying_web_plugin() && root.displayed_key() == Some(key.clone())
        }));
    }

    #[gpui::test]
    fn muse_webview_reopens_with_file_tabs_and_after_context_menu(cx: &mut gpui::TestAppContext) {
        let session = crate::root::tests::session("s-muse", "thread one", TurnStatus::Completed);
        let key = ThreadKey::of(&session);
        let (home, view, cx) = setup_root(cx, vec![session]);
        let file = home.0.join("notes.txt");
        fs::write(&file, "notes").unwrap();
        view.update(cx, |root, cx| {
            root.dispatch("plugin.toggle:muse").unwrap();
            cx.notify();
        });
        draw_webview_frame(cx);

        let click = |cx: &mut gpui::VisualTestContext, selector| {
            let position = cx.debug_bounds(selector).unwrap().center();
            cx.simulate_click(position, gpui::Modifiers::default());
            draw_webview_frame(cx);
        };
        let assert_muse_visible = |cx: &mut gpui::VisualTestContext| {
            assert!(cx.debug_bounds("plugin-page-body").is_some());
            assert!(cx.debug_bounds("plugin-webview-canvas").is_some());
            view.read_with(cx, |root, _| {
                assert!(root.file_view().is_none(), "Muse still has a file selected");
                let webview = root.plugins.webview.borrow();
                assert_eq!(webview.active_id(), Some("muse"));
                assert!(webview.is_visible());
                let bounds = webview.last_bounds("muse").unwrap();
                assert!(bounds.width > 1.0 && bounds.height > 1.0);
            });
        };
        let select_thread = |cx: &mut gpui::VisualTestContext| {
            view.update(cx, |root, cx| {
                root.select_key(&key);
                cx.notify();
            });
            draw_webview_frame(cx);
        };
        let open_file = |cx: &mut gpui::VisualTestContext| {
            view.update(cx, |root, cx| {
                root.load_file_view(&file).unwrap();
                cx.notify();
            });
            draw_webview_frame(cx);
            assert!(cx.debug_bounds("file-view").is_some());
            view.read_with(cx, |root, _| {
                assert_eq!(root.file_view().map(|open| &open.path), Some(&file));
                assert!(!root.plugins.webview.borrow().is_visible());
            });
        };

        click(cx, "plugin-row-muse");
        assert_muse_visible(cx);

        select_thread(cx);
        open_file(cx);
        click(cx, "plugin-row-muse");
        assert_muse_visible(cx);
        select_thread(cx);
        view.read_with(cx, |root, _| {
            assert_eq!(root.file_view().map(|open| &open.path), Some(&file));
        });

        click(cx, "plugin-row-muse");
        open_file(cx);
        click(cx, "plugin-row-muse");
        assert_muse_visible(cx);
        assert!(cx.debug_bounds("file-tab-0").is_some());
        click(cx, "file-tab-0");
        assert!(view.read_with(cx, |root, _| !root.plugins.webview.borrow().is_visible()));
        click(cx, "conversation-tab");
        assert_muse_visible(cx);

        click(cx, "plugin-page-url");
        let url = cx.debug_bounds("plugin-page-url").unwrap().center();
        cx.simulate_mouse_down(url, gpui::MouseButton::Right, gpui::Modifiers::default());
        cx.simulate_mouse_up(url, gpui::MouseButton::Right, gpui::Modifiers::default());
        draw_webview_frame(cx);
        assert!(cx.debug_bounds("text-context-menu").is_some());
        assert!(cx.debug_bounds("plugin-page-body").is_some());
        view.read_with(cx, |root, _| {
            assert!(root.context_menu.is_some());
            assert!(!root.plugins.webview.borrow().is_visible());
        });

        cx.simulate_keystrokes("escape");
        draw_webview_frame(cx);
        assert!(view.read_with(cx, |root, _| root.context_menu.is_none()));
        assert_muse_visible(cx);
    }

    #[gpui::test]
    fn sidebar_thread_copy_keeps_embedded_plugins_visible(cx: &mut gpui::TestAppContext) {
        let session = crate::root::tests::session("plugin-copy", "thread to copy", TurnStatus::Completed);
        let key = ThreadKey::of(&session);
        let (_home, view, cx) = setup_root(cx, vec![session]);
        view.update(cx, |root, cx| {
            root.sidebar.collapsed = false;
            root.fill.sidebar.width = 280;
            root.fill.prefs.right_panel.open = false;
            cx.notify();
        });
        for plugin in ["muse", "gemini"] {
            view.update(cx, |root, cx| {
                root.toggle_plugin_enabled(plugin).unwrap();
                root.select_plugin(plugin).unwrap();
                cx.notify();
            });
            draw_webview_frame(cx);
            let normal_bounds = view.read_with(cx, |root, _| {
                let webview = root.plugins.webview.borrow();
                assert_eq!(webview.active_id(), Some(plugin));
                assert!(webview.is_visible());
                webview.last_bounds(plugin).unwrap()
            });
            let position = cx.debug_bounds("thread-codex/plugin-copy").unwrap().center();
            cx.simulate_mouse_down(position, gpui::MouseButton::Right, gpui::Modifiers::default());
            cx.simulate_mouse_up(position, gpui::MouseButton::Right, gpui::Modifiers::default());
            draw_webview_frame(cx);
            let menu = cx.debug_bounds("sidebar-thread-menu").unwrap();
            assert!(normal_bounds.x >= f64::from(f32::from(menu.right())));
            assert!(view.read_with(cx, |root, _| root.plugins.webview.borrow().is_visible()));

            let copy = cx.debug_bounds("thread-menu-copy").unwrap().center();
            cx.simulate_mouse_move(copy, None, gpui::Modifiers::default());
            draw_webview_frame(cx);
            let submenu = cx.debug_bounds("thread-submenu").unwrap();
            view.read_with(cx, |root, _| {
                let webview = root.plugins.webview.borrow();
                assert!(webview.is_visible());
                assert!(webview.last_bounds(plugin).unwrap().x >= f64::from(f32::from(submenu.right())));
            });
            let reference = cx.debug_bounds("copy.ref").unwrap().center();
            cx.simulate_click(reference, gpui::Modifiers::default());
            draw_webview_frame(cx);
            view.read_with(cx, |root, _| {
                assert!(root.sidebar_context.is_none());
                assert_eq!(root.last_copied.as_ref(), Some(&key.0));
                let webview = root.plugins.webview.borrow();
                assert_eq!(webview.active_id(), Some(plugin));
                assert!(webview.is_visible());
                assert_eq!(webview.last_bounds(plugin), Some(normal_bounds));
            });
        }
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
        cx.update(crate::ui_diagnostics::draw_for_bounds);

        for selector in [
            "settings-row-hermes",
            "settings-row-notion",
            "settings-row-plugin-muse",
            "settings-row-plugin-grok-bot",
            "settings-row-plugin-chatgpt",
            "settings-row-plugin-dot",
            "settings-row-plugin-claude",
            "settings-row-plugin-gemini",
            "settings-row-plugins-custom",
        ] {
            assert!(cx.debug_bounds(selector).is_some(), "missing {selector}");
        }

        view.update(cx, |root, cx| {
            root.settings.select_page(Page::General);
            cx.notify();
        });
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        for selector in [
            "settings-row-plugins-visibility",
            "settings-row-plugins-position",
        ] {
            assert!(cx.debug_bounds(selector).is_some(), "missing {selector} in General");
        }

        view.update(cx, |root, cx| {
            root.plugins.custom_name = "My Docs".into();
            root.plugins.custom_url = "example.com/docs".into();
            root.dispatch("plugin.addCustom").unwrap();
            root.dispatch("settings.close").unwrap();
            cx.notify();
        });
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        assert!(cx.debug_bounds("plugin-row-my-docs").is_some());
    }

    #[gpui::test]
    fn web_plugin_browser_nav_bookmarks_and_visibility(cx: &mut gpui::TestAppContext) {
        let session = crate::root::tests::session("s-web", "thread one", TurnStatus::Completed);
        let key = ThreadKey::of(&session);
        let (_home, view, cx) = setup_root(cx, vec![session]);
        view.update(cx, |root, cx| {
            root.dispatch("plugin.toggle:muse").unwrap();
            cx.notify();
        });
        draw_webview_frame(cx);

        let row = cx.debug_bounds("plugin-row-muse").unwrap().center();
        cx.simulate_click(row, gpui::Modifiers::default());
        draw_webview_frame(cx);

        for selector in [
            "plugin-page-header",
            "plugin-page-url",
            "plugin-webview-canvas",
            "plugin-nav-back",
            "plugin-nav-forward",
            "plugin-nav-reload",
            "plugin-nav-home",
            "plugin-bookmarks-toggle",
            "plugin-page-open",
            "plugin-page-settings",
        ] {
            assert!(cx.debug_bounds(selector).is_some(), "missing {selector}");
        }
        for old_selector in ["plugin-page-probe", "plugin-bookmark-add", "plugin-page-mcp"] {
            assert!(cx.debug_bounds(old_selector).is_none(), "unexpected {old_selector}");
        }

        view.read_with(cx, |root, _| {
            let wv = root.plugins.webview.borrow();
            assert_eq!(wv.active_id(), Some("muse"));
            assert!(wv.is_visible());
            assert!(wv.has_view("muse"));
            assert_eq!(wv.current_url("muse"), Some("https://muse.ai"));
            assert!(wv.data_dir().ends_with(".hisyocode/webview"));
            let bounds = wv.last_bounds("muse").expect("muse bounds");
            assert!(bounds.width > 0.0 && bounds.height > 0.0);
        });

        let url_box = cx.debug_bounds("plugin-page-url").unwrap().center();
        cx.simulate_click(url_box, gpui::Modifiers::default());
        draw_webview_frame(cx);
        #[cfg(target_os = "macos")]
        cx.simulate_keystrokes("cmd-a");
        #[cfg(not(target_os = "macos"))]
        cx.simulate_keystrokes("ctrl-a");
        cx.simulate_input("https://muse.ai/board/1");
        cx.simulate_keystrokes("enter");
        draw_webview_frame(cx);

        view.read_with(cx, |root, _| {
            let wv = root.plugins.webview.borrow();
            assert_eq!(wv.current_url("muse"), Some("https://muse.ai/board/1"));
        });

        view.update(cx, |root, cx| {
            root.dispatch("plugin.back").unwrap();
            cx.notify();
        });
        draw_webview_frame(cx);
        view.read_with(cx, |root, _| {
            assert_eq!(root.plugins.webview.borrow().current_url("muse"), Some("https://muse.ai"));
        });

        view.update(cx, |root, cx| {
            root.dispatch("plugin.forward").unwrap();
            cx.notify();
        });
        draw_webview_frame(cx);
        view.read_with(cx, |root, _| {
            assert_eq!(
                root.plugins.webview.borrow().current_url("muse"),
                Some("https://muse.ai/board/1")
            );
        });

        view.update(cx, |root, cx| {
            root.dispatch("plugin.reload").unwrap();
            cx.notify();
        });
        draw_webview_frame(cx);
        view.read_with(cx, |root, _| {
            assert_eq!(
                root.plugins.webview.borrow().current_url("muse"),
                Some("https://muse.ai/board/1")
            );
        });

        view.update(cx, |root, cx| {
            root.dispatch("plugin.home").unwrap();
            cx.notify();
        });
        draw_webview_frame(cx);
        view.read_with(cx, |root, _| {
            assert_eq!(root.plugins.webview.borrow().current_url("muse"), Some("https://muse.ai"));
            assert!(root.plugins.webview.borrow().is_visible());
        });

        view.update(cx, |root, cx| {
            root.dispatch("plugin.toggleBookmarks").unwrap();
            cx.notify();
        });
        draw_webview_frame(cx);
        assert!(cx.debug_bounds("plugin-bookmarks-popover").is_some());
        view.read_with(cx, |root, _| {
            assert!(root.plugins.bookmarks_open);
            assert!(!root.plugins.webview.borrow().is_visible());
        });

        view.update(cx, |root, cx| {
            root.select_plugin_with_url("muse", "https://muse.ai/saved".into())
                .unwrap();
            cx.notify();
        });
        draw_webview_frame(cx);
        view.read_with(cx, |root, _| {
            assert!(!root.plugins.bookmarks_open);
            let wv = root.plugins.webview.borrow();
            assert!(wv.is_visible());
            assert_eq!(wv.current_url("muse"), Some("https://muse.ai/saved"));
        });

        view.update(cx, |root, cx| {
            root.dispatch("settings.open").unwrap();
            cx.notify();
        });
        draw_webview_frame(cx);
        view.read_with(cx, |root, _| {
            assert!(!root.plugins.webview.borrow().is_visible());
        });

        view.update(cx, |root, cx| {
            root.dispatch("settings.close").unwrap();
            cx.notify();
        });
        draw_webview_frame(cx);
        view.read_with(cx, |root, _| {
            assert!(root.plugins.webview.borrow().is_visible());
        });

        view.update(cx, |root, cx| {
            root.dispatch("palette.open").unwrap();
            cx.notify();
        });
        draw_webview_frame(cx);
        view.read_with(cx, |root, _| {
            assert!(!root.plugins.webview.borrow().is_visible());
        });

        cx.simulate_keystrokes("escape");
        draw_webview_frame(cx);
        view.read_with(cx, |root, _| {
            assert!(root.plugins.webview.borrow().is_visible());
        });

        view.update(cx, |root, cx| {
            root.select_key(&key);
            cx.notify();
        });
        draw_webview_frame(cx);
        view.read_with(cx, |root, _| {
            assert!(!root.plugins.webview.borrow().is_visible());
        });

        view.update(cx, |root, cx| {
            root.dispatch("plugin.select:muse").unwrap();
            cx.notify();
        });
        draw_webview_frame(cx);
        view.read_with(cx, |root, _| {
            let wv = root.plugins.webview.borrow();
            assert!(wv.is_visible());
            assert_eq!(wv.current_url("muse"), Some("https://muse.ai/saved"));
        });
    }

    #[gpui::test]
    fn pending_web_insert_is_copied_if_selection_changes(cx: &mut gpui::TestAppContext) {
        let (_home, view, cx) = setup_root(cx, Vec::new());
        const LINK: &str = "https://example.com/docs";
        view.update(cx, |root, cx| {
            root.dispatch("plugin.toggle:muse").unwrap();
            root.dispatch("plugin.select:muse").unwrap();
            cx.notify();
        });
        draw_webview_frame(cx);
        view.update(cx, |root, cx| {
            root.insert_link_to_web_plugin("muse", LINK, None, cx);
            root.leave_plugin();
            cx.notify();
        });
        draw_webview_frame(cx);
        view.read_with(cx, |root, _| {
            assert!(root.plugins.webview.borrow().last_inserted("muse").is_none());
        });
        cx.update(|_, cx| {
            assert_eq!(cx.read_from_clipboard().and_then(|item| item.text()).as_deref(), Some(LINK));
        });
    }

    #[gpui::test]
    fn web_plugin_accepts_link_drag_drop_and_right_click_insert(cx: &mut gpui::TestAppContext) {
        use crate::root::right_panel::PanelTab;
        use gpui::{MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent};
        use hisyocode_core::session::TurnItem;

        let home = TmpHome::new("drop");
        let work_dir = home.0.clone();
        let mut session = crate::root::tests::session("s-drop", "drop test", TurnStatus::Completed);
        session.cwd = Some(work_dir);
        let mut detail = session.clone();
        detail.turns[0].items.push(TurnItem::AssistantMessage {
            text: "参考 [公式](https://example.com/docs)".into(),
        });

        let (view, cx) = cx.add_window_view(|_, _| {
            let mut root = RootView::with_sessions(vec![session]);
            root.term_base = Some(home.0.clone());
            root.start_plugins(&home.0);
            root
        });
        cx.simulate_resize(gpui::size(px(1200.), px(880.)));
        let draw = |cx: &mut gpui::VisualTestContext| {
            draw_webview_frame(cx);
            cx.update(crate::ui_diagnostics::draw_for_bounds);
        };

        view.update(cx, |root, cx| {
            root.list.select(0);
            root.list.set_detail(detail);
            root.seed_test_issue(
                "github.com/acme/demo",
                hisyocode_core::github::Issue {
                    number: 42,
                    title: "リンク挿入".into(),
                    labels: Vec::new(),
                    author: Some(hisyocode_core::github::User {
                        login: "alice".into(),
                    }),
                    updated_at: "2026-11-29T10:00:00Z".into(),
                    url: "https://github.com/acme/demo/issues/42".into(),
                    state: "OPEN".into(),
                },
                cx.background_executor().now(),
            );
            root.dispatch("plugin.toggle:muse").unwrap();
            cx.notify();
        });
        draw(cx);

        let row = cx.debug_bounds("plugin-row-muse").unwrap().center();
        cx.simulate_click(row, gpui::Modifiers::default());
        draw(cx);

        assert!(cx.debug_bounds("github-issue-42").is_some());
        view.read_with(cx, |root, _| {
            assert!(root.displaying_web_plugin());
            let wv = root.plugins.webview.borrow();
            assert!(wv.is_visible());
            assert!(wv.last_bounds("muse").is_some());
        });

        let drag_to_plugin = |cx: &mut gpui::VisualTestContext, selector: &'static str| {
            let link_bounds = cx.debug_bounds(selector).expect(selector);
            let start = link_bounds.center();
            let mid = gpui::point(start.x - px(6.), start.y);
            let end = cx.debug_bounds("plugin-page-body").unwrap().center();
            cx.simulate_event(MouseDownEvent {
                position: start,
                button: MouseButton::Left,
                click_count: 1,
                ..Default::default()
            });
            cx.simulate_event(MouseMoveEvent {
                position: mid,
                pressed_button: Some(MouseButton::Left),
                ..Default::default()
            });
            draw(cx);
            let drag_active = cx.update(|_, app| app.has_active_drag());
            let (webview_visible, webview_active, webview_bounds) = view.read_with(cx, |root, _| {
                let webview = root.plugins.webview.borrow();
                (
                    webview.is_visible(),
                    webview.active_id().map(str::to_owned),
                    webview.last_bounds("muse"),
                )
            });
            assert!(
                !webview_visible,
                "link drag did not hide webview: selector={selector}, bounds={link_bounds:?}, \
                 start={start:?}, mid={mid:?}, active_drag={drag_active}, \
                 webview_visible={webview_visible}, active_id={webview_active:?}, \
                 webview_bounds={webview_bounds:?}"
            );
            cx.simulate_event(MouseMoveEvent {
                position: end,
                pressed_button: Some(MouseButton::Left),
                ..Default::default()
            });
            draw(cx);
            cx.simulate_event(MouseUpEvent {
                position: end,
                button: MouseButton::Left,
                click_count: 1,
                ..Default::default()
            });
            draw(cx);
        };

        drag_to_plugin(cx, "github-issue-42");
        assert!(cx.debug_bounds("plugin-page-status").is_some());
        view.read_with(cx, |root, _| {
            assert!(root.displaying_web_plugin());
            let wv = root.plugins.webview.borrow();
            assert_eq!(
                wv.last_inserted("muse"),
                Some("https://github.com/acme/demo/issues/42")
            );
            assert!(wv.last_drop_pos("muse").is_some());
            assert_eq!(root.fill.status.as_deref(), Some("Muse の入力欄に追加しました"));
        });

        let issue_bounds = cx.debug_bounds("github-issue-42").unwrap();
        let issue_pos = issue_bounds.center();
        let menu_open_before = view.read_with(cx, |root, _| root.context_menu.is_some());
        cx.simulate_event(MouseDownEvent {
            position: issue_pos,
            button: MouseButton::Right,
            click_count: 1,
            ..Default::default()
        });
        cx.simulate_event(MouseUpEvent {
            position: issue_pos,
            button: MouseButton::Right,
            click_count: 1,
            ..Default::default()
        });
        draw(cx);

        let menu_bounds = cx.debug_bounds("text-context-menu");
        let (menu_open_after, webview_visible) = view.read_with(cx, |root, _| {
            (root.context_menu.is_some(), root.plugins.webview.borrow().is_visible())
        });
        assert!(
            menu_bounds.is_some(),
            "right-click context menu missing: issue_bounds={issue_bounds:?}, \
             issue_pos={issue_pos:?}, menu_open_before={menu_open_before}, \
             menu_open_after={menu_open_after}, webview_visible={webview_visible}"
        );
        view.read_with(cx, |root, _| {
            assert!(!root.plugins.webview.borrow().is_visible());
        });

        let insert_btn = cx.debug_bounds("link-menu-insert").unwrap().center();
        cx.simulate_click(insert_btn, gpui::Modifiers::default());
        draw(cx);

        view.read_with(cx, |root, _| {
            assert!(root.displaying_web_plugin());
            assert!(root.context_menu.is_none());
            let wv = root.plugins.webview.borrow();
            assert!(wv.is_visible());
            assert_eq!(
                wv.last_inserted("muse"),
                Some("https://github.com/acme/demo/issues/42")
            );
            assert!(wv.last_drop_pos("muse").is_none());
            assert_eq!(root.fill.status.as_deref(), Some("Muse の入力欄に追加しました"));
        });

        view.update(cx, |root, cx| {
            root.show_panel_tab(PanelTab::Browser);
            cx.notify();
        });
        draw(cx);
        assert!(cx.debug_bounds("browser-thread-url-0").is_some());

        drag_to_plugin(cx, "browser-thread-url-0");
        view.read_with(cx, |root, _| {
            assert_eq!(
                root.plugins.webview.borrow().last_inserted("muse"),
                Some("https://example.com/docs")
            );
        });

        view.update(cx, |root, _| {
            root.plugins.webview.borrow_mut().set_stub_no_input("muse", true);
        });
        drag_to_plugin(cx, "browser-thread-url-0");
        view.read_with(cx, |root, _| {
            assert_eq!(
                root.fill.status.as_deref(),
                Some("入力欄が見つからないためコピーしました")
            );
        });
        cx.update(|_, cx| {
            assert_eq!(
                cx.read_from_clipboard().and_then(|item| item.text()).as_deref(),
                Some("https://example.com/docs")
            );
        });
    }
}

