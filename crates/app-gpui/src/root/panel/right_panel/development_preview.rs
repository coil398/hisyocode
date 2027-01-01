use gpui::prelude::*;
use gpui::{AnyElement, ClickEvent, Context, div};
use hisyocode_core::{desktop::browser_automation as browser, project::project_actions, threads::ThreadKey};

use crate::webview::preview_protocol::{self as protocol, Message, Observation, Script};
use crate::ui::{self, ButtonVariant};
use crate::webview::WebViewHost;

use super::{InputField, PanelTab, RootView, Theme, theme};

#[derive(Clone, Copy, Debug, Hash, PartialEq, Eq)]
pub enum PreviewField {
    Comment,
    Css,
}

#[derive(PartialEq, Eq)]
struct Conversation {
    key: Option<ThreadKey>,
    revision: u64,
}

#[derive(Default)]
pub(in crate::root) struct DevelopmentPreview {
    page: Option<(Conversation, String)>,
    token: u64,
    picking: bool,
    target: Option<(String, Observation)>,
    comment: String,
    css: String,
    trial: u64,
    pending_trial: Option<u64>,
    style_changes: protocol::StyleChanges,
    css_error: bool,
    browser_revision: u64,
    history_open: bool,
}

impl DevelopmentPreview {
    pub(in crate::root) fn text(&self, field: PreviewField) -> &str {
        match field {
            PreviewField::Comment => &self.comment,
            PreviewField::Css => &self.css,
        }
    }

    pub(in crate::root) fn has_field(&self, field: PreviewField) -> bool {
        match field {
            PreviewField::Comment => self.target.is_some(),
            PreviewField::Css => matches!(self.target, Some((_, Observation::Element { .. }))),
        }
    }

    pub(in crate::root) fn set_text(&mut self, field: PreviewField, text: String) {
        match field {
            PreviewField::Comment => self.comment = text,
            PreviewField::Css => self.css = text,
        }
    }

    pub(in crate::root) fn current_page_url(&self) -> Option<&str> {
        self.page.as_ref().map(|(_, url)| url.as_str())
    }

    pub(in crate::root) fn clear_selection(&mut self) {
        self.token += 1;
        self.picking = false;
        self.target = None;
        self.comment.clear();
        self.css.clear();
        self.style_changes.clear();
        self.pending_trial = None;
        self.css_error = false;
    }

    fn receive(&mut self, message: Message) -> bool {
        match message {
            Message::Selected { token, url, target } if self.picking && token == self.token => {
                self.picking = false;
                self.target = Some((url, target));
            }
            Message::Cancelled { token } if self.picking && token == self.token => {
                self.clear_selection();
            }
            Message::Trial {
                token,
                request,
                changes,
            } if token == self.token && self.pending_trial == Some(request) => {
                self.pending_trial = None;
                self.css_error = changes.is_none();
                if let Some(changes) = changes {
                    self.style_changes = changes;
                }
            }
            _ => return false,
        }
        true
    }
}

impl RootView {
    fn preview_conversation(&self) -> Conversation {
        Conversation {
            key: (!self.new_thread.open
                && !self.displaying_web_plugin()
                && !self.displaying_hermes())
            .then(|| self.displayed_key())
            .flatten(),
            revision: self.selection_revision,
        }
    }

    pub(in crate::root) fn preview_visible(&self) -> bool {
        self.panel_tab() == Some(PanelTab::Browser)
            && !self.displaying_web_plugin()
            && self.preview_owned_by_current_conversation()
    }

    fn preview_owned_by_current_conversation(&self) -> bool {
        self.right_panel
            .preview
            .page
            .as_ref()
            .is_some_and(|(owner, _)| *owner == self.preview_conversation())
    }

    fn development_preview_obstructed(&self) -> bool {
        self.settings.open
            || self.usage_page.open
            || self.palette.open
            || self.pending_confirm.is_some()
            || self.folder_editor_open()
            || self.sidebar_context.is_some()
            || self.sidebar_menu.is_some()
            || self.context_menu.is_some()
            || self.thread_actions_open
            || self.thread_info_open
            || self.composer_menu.is_some()
            || self.project_git.picker
            || self.plugins.bookmarks_open
            || self.right_panel.overflow_open
            || self.fork_dialog.is_some()
            || self.rollback_dialog.is_some()
            || self.provider_switch.dialog.is_some()
            || self.transfer_dialog.is_some()
            || self.delegate_dialog.is_some()
            || self.work_splits.editor.is_some()
            || self.fanout_modal_open()
            || self.schedule_ui.dialog.is_some()
            || self.automation_open()
            || self.provider_config.is_some()
            || self.guest.dialog.is_some()
            || self.terminal_history.is_some()
            || self.terminal_menu_open()
            || self.settings.mcp.pending.is_some()
            || self.lightbox.is_some()
            || self.annotation.is_some()
    }

    pub(crate) fn can_show_development_preview(&self) -> bool {
        self.preview_visible() && !self.fullscreen_terminal() && !self.development_preview_obstructed()
    }

    pub(in crate::root) fn preview_field_key(&mut self, stroke: &str) -> Option<Result<(), String>> {
        let super::Focus::PreviewField(field) = self.focus else {
            return None;
        };
        if self.palette.open || self.settings.open || self.pending_confirm.is_some() {
            return None;
        }
        match stroke {
            "enter" if field == PreviewField::Css => self.trial_preview_style(false),
            "enter" | "shift-enter" | "up" | "down" | "backspace" | "shift-up" | "shift-down" => {}
            "escape" => self.focus_composer(),
            _ => return None,
        }
        Some(Ok(()))
    }

    pub(in crate::root) fn open_development_preview(&mut self, raw: &str) -> Result<(), String> {
        let url = if self.is_open_html_url(raw) { raw.to_owned() } else { protocol::url(raw)? };
        self.browser_session().manual_navigation();
        self.open_preview_surface(url, true)?;
        if self.focus == super::Focus::BrowserAddress {
            self.focus_composer();
        }
        Ok(())
    }

    pub(in crate::root) fn open_html_preview(&mut self, url: String) -> Result<(), String> {
        self.browser_session().manual_navigation();
        self.open_preview_surface(url, true)?;
        self.show_panel_tab(PanelTab::Browser);
        Ok(())
    }

    pub(super) fn is_open_html_url(&self, url: &str) -> bool {
        url.starts_with("file://")
            && self.preview_visible()
            && self.right_panel.preview.page.as_ref().is_some_and(|(_, opened)| opened == url)
    }

    fn open_preview_surface(&mut self, url: String, activate: bool) -> Result<(), String> {
        if self.displaying_web_plugin()
            || !(WebViewHost::supports_embedded() || cfg!(any(target_os = "linux", test)))
        {
            return Err("アプリ内でプレビューを開けませんでした".into());
        }
        self.plugins
            .webview
            .borrow_mut()
            .open_preview(&url, self.label("開発プレビュー"), activate);
        let owner = self.preview_conversation();
        self.right_panel.preview.clear_selection();
        self.right_panel.address.clone_from(&url);
        self.browser_session().set_page(Some(&url));
        self.right_panel.preview.page = Some((owner, url));
        Ok(())
    }

    fn close_development_preview(&mut self) {
        let browser = self.browser_session();
        browser.manual_navigation();
        browser.set_page(None);
        self.plugins.webview.borrow_mut().remove(protocol::ID);
        self.right_panel.preview.page = None;
        self.right_panel.preview.clear_selection();
        if matches!(self.focus, super::Focus::PreviewField(_)) {
            self.focus_composer();
        }
    }

    pub(crate) fn sync_development_preview(&mut self) -> bool {
        let inbox = self.plugins.webview.borrow().take_preview_inbox();
        if self.right_panel.preview.page.is_none() {
            return false;
        }
        if inbox.closed || !self.preview_owned_by_current_conversation() {
            self.close_development_preview();
            return true;
        }
        if !self.preview_visible() {
            self.plugins.webview.borrow_mut().hide_all();
        }
        let state = &mut self.right_panel.preview;
        if inbox.page_changed {
            state.clear_selection();
        }
        inbox
            .messages
            .into_iter()
            .fold(inbox.page_changed, |changed, message| {
                state.receive(message) | changed
            })
    }

    pub(in crate::root) fn browser_session(&self) -> browser::Browser {
        self.plugins.webview.borrow().browser_session()
    }

    pub(in crate::root) fn start_browser_automation(&self, home: &std::path::Path) {
        let browser = self.browser_session();
        browser.set_sites(browser::load_sites(home));
        browser.connect(home);
    }

    pub(in crate::root) fn sync_browser_automation(&mut self) -> bool {
        let browser = self.browser_session();
        browser.dispatch(self);
        self.plugins.webview.borrow_mut().poll_browser_work();
        let revision = browser.revision();
        let previous = std::mem::replace(&mut self.right_panel.preview.browser_revision, revision);
        previous != revision
    }

    pub(in crate::root) fn set_browser_page(&self, url: &str) {
        self.browser_session().set_page(Some(url));
    }

    pub(in crate::root) fn allow_browser_origin(&self, raw: &str) -> Result<(), String> {
        self.update_browser_origin(raw, Some(true))
    }

    fn update_browser_origin(&self, raw: &str, enabled: Option<bool>) -> Result<(), String> {
        let origin = browser::origin(raw)?;
        let browser = self.browser_session();
        let mut sites = browser.state().sites;
        match enabled {
            Some(enabled) => { sites.insert(origin, enabled); }
            None => { sites.remove(&origin); }
        }
        browser::save_sites(&self.worktree_home(), &sites)?;
        browser.set_sites(sites);
        Ok(())
    }

    pub(crate) fn render_browser_settings(
        &self, theme: Theme, cx: &mut Context<Self>,
    ) -> gpui::Div {
        let state = self.browser_session().state();
        let mut settings = div().flex().flex_col().gap(theme::SP_2)
            .child(self.label("AI に許可したサイト"))
            .child(
                preview_button("browser-add-site", self.label("許可するサイトを追加"), true, theme)
                    .debug_selector(|| "browser-add-site".into())
                    .on_click(cx.listener(|root, _: &ClickEvent, _, cx| {
                        root.last_error = root.dispatch("browser.allowOrigin").err();
                        cx.notify();
                    })),
            );
        if state.sites.is_empty() {
            settings = settings.child(self.label("許可したサイトはありません"));
        }
        settings.children(state.sites.into_iter().enumerate().map(|(index, (origin, enabled))| {
            let for_toggle = origin.clone();
            div().flex().flex_wrap().items_center().gap(theme::SP_2)
                .child(theme::single_line(origin.clone()).min_w_0().flex_1())
                .child(
                    preview_button(("browser-site-toggle", index), self.label(if enabled { "許可を取り消す" } else { "AI に許可" }), true, theme)
                        .debug_selector(move || format!("browser-site-toggle-{index}"))
                        .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                            root.last_error = root.update_browser_origin(&for_toggle, Some(!enabled)).err();
                            cx.notify();
                        })),
                )
                .child(
                    preview_button(("browser-site-delete", index), self.label("削除"), true, theme)
                        .debug_selector(move || format!("browser-site-delete-{index}"))
                        .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                            root.last_error = root.update_browser_origin(&origin, None).err();
                            cx.notify();
                        })),
                )
        }))
    }

    pub(super) fn render_browser_controls(&self, theme: Theme, cx: &mut Context<Self>) -> gpui::Div {
        let browser = self.browser_session();
        let state = browser.state();
        let page_origin = self.preview_visible().then(|| {
            self.plugins.webview.borrow().current_url(protocol::ID).and_then(|url| browser::origin(url).ok())
        }).flatten();
        let allowed = page_origin.as_ref().is_some_and(|origin| state.sites.get(origin) == Some(&true));
        let status = if state.takeover {
            browser::TAKEN_OVER
        } else if state.busy {
            browser::BUSY
        } else if allowed {
            "このサイトで AI 操作が有効です"
        } else {
            "AI 操作の許可がありません"
        };
        let mut toolbar = div().flex().flex_wrap().items_center().gap(theme::SP_1)
            .child(self.label(status))
            .child(
                preview_button("browser-takeover", self.label(if state.takeover { "ブラウザの AI 操作を再開" } else { "ブラウザ操作を引き取る" }), true, theme)
                    .debug_selector(|| "browser-takeover".into())
                    .on_click(cx.listener(|root, _: &ClickEvent, _, cx| {
                        let browser = root.browser_session();
                        browser.set_takeover(!browser.state().takeover);
                        root.notify_right_panel(cx);
                    })),
            )
            .child(
                preview_button("browser-history", self.label("AI の操作履歴"), true, theme)
                    .debug_selector(|| "browser-history".into())
                    .on_click(cx.listener(|root, _: &ClickEvent, _, cx| {
                        root.right_panel.preview.history_open ^= true;
                        root.notify_right_panel(cx);
                    })),
            );
        if let Some(origin) = page_origin {
            toolbar = toolbar.child(
                preview_button("browser-allow-site", self.label(if allowed { "許可を取り消す" } else { "このサイトを AI に許可" }), true, theme)
                    .debug_selector(|| "browser-allow-site".into())
                    .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                        root.last_error = root.update_browser_origin(&origin, Some(!allowed)).err();
                        root.notify_right_panel(cx);
                    })),
            );
        }
        let mut block = div().flex().flex_col().gap(theme::SP_1).px(theme::SP_3).pb(theme::SP_2).flex_shrink_0().child(toolbar);
        if self.right_panel.preview.history_open {
            block = block.child(self.render_browser_history(theme, cx));
        }
        block
    }

    fn render_browser_history(&self, theme: Theme, cx: &mut Context<Self>) -> gpui::Div {
        let history = self.browser_session().history();
        let mut rows = div().id("browser-history-list").debug_selector(|| "browser-history-list".into())
            .max_h(theme::CONTROL_H * 5.).overflow_y_scroll().flex().flex_col().gap(theme::SP_1);
        if history.is_empty() {
            rows = rows.child(self.label("AI の操作履歴はありません"));
        }
        for (index, item) in history.into_iter().enumerate() {
            let text = self.browser_history_text(&item);
            let mut row = div().debug_selector(|| format!("browser-history-row-{index}"))
                .flex().flex_col()
                .child(format!("{} · {} · {}", item.timestamp(), self.label(browser_operation(item.action)), self.label(item.error.unwrap_or("成功"))))
                .children(item.url)
                .when(item.console_errors > 0, |row| {
                    row.child(format!("{} · {}", self.label("コンソールエラー"), item.console_errors))
                })
                .children(item.console.into_iter().map(|entry| format!("{} · {}", entry.level, entry.message)));
            if let Some(path) = item.screenshot {
                row = row.child(
                    preview_button(("browser-screenshot", index), self.label("スクリーンショットを開く"), true, theme)
                        .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                            let path = path.clone();
                            root.open_external("sys.open_path", move || {
                                hisyocode_core::sys::open_path(&path)
                                    .map_err(|_| "スクリーンショットを開けませんでした".into())
                            });
                            cx.notify();
                        })),
                );
            }
            rows = rows.child(row.child(
                preview_button(("browser-draft", index), self.label("下書きに追加"), true, theme)
                    .debug_selector(move || format!("browser-draft-{index}"))
                    .on_click(cx.listener(move |root, _: &ClickEvent, window, cx| {
                        if root.preview_draft_unavailable() {
                            root.last_error = Some("この会話の下書きに追加できませんでした".into());
                            root.notify_right_panel(cx);
                        } else {
                            root.insert_diff_prompt(text.clone(), root.label("検証結果を下書きに追加しました"));
                            root.ensure_focus_for_window(window, cx).focus(window);
                            root.focus_webview_parent(crate::webview::FocusReason::TextInput, window, cx);
                            root.notify_composer(cx);
                            root.notify_right_panel(cx);
                        }
                    })),
            ));
        }
        div().flex().flex_col().gap(theme::SP_1)
            .child(rows)
            .child(
                preview_button("browser-clear-history", self.label("ブラウザ履歴を消す"), true, theme)
                    .on_click(cx.listener(|root, _: &ClickEvent, _, cx| {
                        root.browser_session().clear_history();
                        root.notify_right_panel(cx);
                    })),
            )
    }

    fn browser_history_text(&self, item: &browser::Record) -> String {
        let mut lines = vec![format!("{} · {} · {}", item.timestamp(), self.label(browser_operation(item.action)), self.label(item.error.unwrap_or("成功")))];
        lines.extend(item.url.iter().cloned());
        lines.extend(item.console.iter().map(|entry| format!("{} · {}", entry.level, entry.message)));
        if let Some(path) = &item.screenshot {
            lines.push(path.display().to_string());
        }
        lines.join("\n")
    }

    fn preview_draft_unavailable(&self) -> bool {
        self.displaying_web_plugin()
            || self.displaying_hermes()
            || (!self.new_composer() && self.preview_conversation().key.is_none())
            || (!self.new_thread.open
                && (self.showing_external_thread() || self.composer_answers_question()))
            || self.composer_secret()
            || self.queue_editing.is_some()
    }

    fn pick_preview_target(&mut self, theme: Theme) {
        if !self.preview_visible() {
            return;
        }
        let state = &mut self.right_panel.preview;
        let picking = !state.picking;
        state.clear_selection();
        state.picking = picking;
        let command = if picking {
            Script::Pick {
                token: state.token,
                accent: theme.accent,
            }
        } else {
            Script::Cancel
        };
        self.plugins.webview.borrow_mut().preview_script(command);
    }

    fn trial_preview_style(&mut self, reset: bool) {
        if !self.preview_visible() {
            return;
        }
        let state = &mut self.right_panel.preview;
        if !matches!(state.target, Some((_, Observation::Element { .. }))) {
            return;
        }
        let css = if reset {
            state.css.clear();
            protocol::Css::new()
        } else {
            let Some(css) = protocol::declarations(&state.css) else {
                state.css_error = true;
                return;
            };
            css
        };
        state.css_error = false;
        state.trial += 1;
        state.pending_trial = Some(state.trial);
        self.plugins
            .webview
            .borrow_mut()
            .preview_script(Script::Trial {
                token: state.token,
                request: state.trial,
                css: &css,
            });
    }

    pub(in crate::root) fn append_preview_annotation(&mut self) -> Result<(), String> {
        // Drain navigation and selection updates before committing to the current draft.
        self.sync_development_preview();
        let state = &self.right_panel.preview;
        if !self.preview_visible() || self.preview_draft_unavailable() {
            return Err("この会話の下書きに追加できませんでした".into());
        }
        let (url, target) = state.target.as_ref().ok_or("選んだ場所がありません")?;
        if state.pending_trial.is_some() {
            return Err("CSS を反映中です".into());
        }
        let block =
            protocol::draft_block(url, target, &state.comment, &state.style_changes, |label| {
                self.label(label)
            });
        self.insert_diff_prompt(
            block,
            self.label("プレビューのコメントを下書きに追加しました"),
        );
        Ok(())
    }

    pub(super) fn toggle_preview_action(&mut self, action_id: String) -> Result<(), String> {
        let Some(super::PanelSource::Local(project)) = self
            .right_panel
            .port_project
            .as_ref()
            .filter(|_| !self.displaying_web_plugin())
        else {
            return Err("この PC のフォルダを選んでください".into());
        };
        if self.terminal_project().ok().as_ref() != Some(project) {
            return Err("フォルダを選んでください".into());
        }
        let project = project.clone();
        let config = project_actions::config_root(&project)?;
        let key = (Some(config), action_id.clone());
        if self.running_actions.contains_key(&key) {
            self.stop_resident_action(key, project_actions::stop)
        } else {
            self.request_resident_action(project, action_id)
        }
    }

    pub(super) fn render_development_preview(
        &self,
        theme: Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let state = &self.right_panel.preview;
        let (_, url) = state.page.as_ref().expect("visible preview has a page");
        let webview = &self.plugins.webview;
        let native_error = webview.borrow().error(protocol::ID);
        let mut tools = div()
            .flex()
            .flex_col()
            .gap(theme::SP_1)
            .p(theme::SP_2)
            .flex_shrink_0();
        tools = tools.child(
            div()
                .flex()
                .flex_wrap()
                .gap(theme::SP_1)
                .child(
                    preview_button(
                        "preview-pick",
                        self.label(if state.picking {
                            "選択をやめる"
                        } else {
                            "要素・範囲を選ぶ"
                        }),
                        native_error.is_none(),
                        theme,
                    )
                    .on_click(cx.listener(
                        move |root, _: &ClickEvent, _, cx| {
                            root.pick_preview_target(theme);
                            root.notify_right_panel(cx);
                        },
                    )),
                )
                .child(
                    preview_button("preview-reload", self.label("再読み込み"), true, theme)
                        .on_click(cx.listener(|root, _: &ClickEvent, _, cx| {
                            let address = root
                                .plugins
                                .webview
                                .borrow()
                                .current_url(protocol::ID)
                                .map(str::to_owned);
                            if let Some(address) = address.or_else(|| {
                                root.right_panel
                                    .preview
                                    .page
                                    .as_ref()
                                    .map(|(_, url)| url.clone())
                            }) {
                                root.last_error = root.open_development_preview(&address).err();
                                root.notify_right_panel(cx);
                            }
                        })),
                )
                .child(
                    preview_button("preview-close", self.label("閉じる"), true, theme).on_click(
                        cx.listener(|root, _: &ClickEvent, _, cx| {
                            root.close_development_preview();
                            root.notify_right_panel(cx);
                        }),
                    ),
                ),
        );
        if let Some((_, target)) = &state.target {
            let selected = match target {
                Observation::Element { selector, rect, .. } => format!("{selector} · {rect}"),
                Observation::Range { rect } => format!("{} · {rect}", self.label("範囲")),
            };
            tools = tools
                .child(theme::single_line(selected))
                .child(self.preview_input(
                    PreviewField::Comment,
                    "preview-comment",
                    self.label("コメント"),
                    theme,
                    cx,
                ));
            if matches!(target, Observation::Element { .. }) {
                tools = tools
                    .child(self.preview_input(
                        PreviewField::Css,
                        "preview-css",
                        "color: #4466ff; margin: 8px",
                        theme,
                        cx,
                    ))
                    .child(
                        div()
                            .flex()
                            .flex_wrap()
                            .gap(theme::SP_1)
                            .child(
                                preview_button(
                                    "preview-apply",
                                    self.label("CSS を試す"),
                                    true,
                                    theme,
                                )
                                .on_click(cx.listener(
                                    |root, _: &ClickEvent, _, cx| {
                                        root.trial_preview_style(false);
                                        root.notify_right_panel(cx);
                                    },
                                )),
                            )
                            .child(
                                preview_button(
                                    "preview-reset",
                                    self.label("CSS を戻す"),
                                    true,
                                    theme,
                                )
                                .on_click(cx.listener(
                                    |root, _: &ClickEvent, _, cx| {
                                        root.trial_preview_style(true);
                                        root.notify_right_panel(cx);
                                    },
                                )),
                            ),
                    );
                if state.css_error {
                    tools = tools
                        .child(ui::error_banner_shell(theme).child(self.label(protocol::BAD_CSS)));
                }
            }
            tools = tools.child(
                preview_button("preview-append", self.label("下書きに追加"), true, theme).on_click(
                    cx.listener(|root, _: &ClickEvent, window, cx| {
                        root.last_error = root.append_preview_annotation().err();
                        if root.last_error.is_none() {
                            root.ensure_focus_for_window(window, cx).focus(window);
                            root.focus_webview_parent(
                                crate::webview::FocusReason::TextInput,
                                window,
                                cx,
                            );
                            root.notify_composer(cx);
                        }
                        root.notify_right_panel(cx);
                    }),
                ),
            );
        }
        if let Some(error) = native_error {
            tools = tools.child(ui::error_banner_shell(theme).child(self.label(error)));
        }
        let mut body = div()
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .min_w_0()
            .child(tools);
        if (WebViewHost::supports_embedded() || cfg!(test))
            && native_error.is_none()
            && self.can_show_development_preview()
        {
            let webview = webview.clone();
            let root = cx.weak_entity();
            let url = url.clone();
            let bg = theme.bg[1];
            body = body.child(
                div()
                    .id("development-preview")
                    .debug_selector(|| "development-preview".into())
                    // ネイティブの WebView が右パネルの幅変更用の端を覆わないようにする。
                    .ml(theme::SP_1)
                    .flex_1()
                    .min_h_0()
                    .relative()
                    .child(
                        gpui::canvas(
                            move |bounds, window, cx| {
                                webview.borrow_mut().place_in_window(
                                    protocol::ID,
                                    &url,
                                    bounds,
                                    window.viewport_size(),
                                    bg,
                                    window.window_handle(),
                                );
                                WebViewHost::schedule(&webview, root, window, cx);
                            },
                            |_, (), _, _| {},
                        )
                        .absolute()
                        .size_full(),
                    ),
            );
        }
        body.into_any_element()
    }

    fn preview_input(
        &self,
        field: PreviewField,
        id: &'static str,
        placeholder: &'static str,
        theme: Theme,
        cx: &mut Context<Self>,
    ) -> gpui::Stateful<gpui::Div> {
        ui::input_shell(
            id,
            self.focus == super::Focus::PreviewField(field),
            false,
            theme,
        )
        .debug_selector(move || id.into())
        .h(theme::CONTROL_H)
        .px(theme::SP_2)
        .flex()
        .items_center()
        .child(super::input_field(
            &self.text_input,
            InputField::Preview(field),
            self.right_panel.preview.text(field),
            placeholder,
            cx,
        ))
    }
}

impl browser::Driver for RootView {
    fn execute(&mut self, request: browser::Request) {
        if !request.current() {
            return;
        }
        if matches!(request.action, browser::Action::Navigate { .. }) {
            self.show_panel_tab_without_focus(PanelTab::Browser);
            if !self.preview_owned_by_current_conversation()
                && self.open_preview_surface("about:blank".into(), false).is_err()
            {
                request.finish(Err(browser::UNAVAILABLE));
                return;
            }
        } else if !self.preview_visible() {
            request.finish(Err(browser::NO_PAGE));
            return;
        }
        self.plugins.webview.borrow_mut().browser_work(request);
    }
}

fn browser_operation(action: &str) -> &'static str {
    match action {
        "navigate" => "ページを開く",
        "click" => "クリック",
        "fill" => "文字入力",
        "press" => "キー入力",
        "scroll" => "スクロール",
        "observe" => "ページを確認",
        _ => "要素の状態を確認",
    }
}

pub(super) fn preview_button(
    id: impl Into<gpui::ElementId>,
    label: &'static str,
    enabled: bool,
    theme: Theme,
) -> gpui::Stateful<gpui::Div> {
    ui::compact_button(id, label, ButtonVariant::Secondary, false, enabled, theme)
}

#[cfg(test)]
mod tests;
