use gpui::prelude::*;
use gpui::{AnyElement, ClickEvent, Context, div};
use hisyocode_core::{browser_automation as browser, project_actions, threads::ThreadKey};

use crate::preview_protocol::{self as protocol, Message, Observation, Script};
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

    fn clear_selection(&mut self) {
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
                        cx.notify();
                    })),
            )
            .child(
                preview_button("browser-history", self.label("AI の操作履歴"), true, theme)
                    .debug_selector(|| "browser-history".into())
                    .on_click(cx.listener(|root, _: &ClickEvent, _, cx| {
                        root.right_panel.preview.history_open ^= true;
                        cx.notify();
                    })),
            );
        if let Some(origin) = page_origin {
            toolbar = toolbar.child(
                preview_button("browser-allow-site", self.label(if allowed { "許可を取り消す" } else { "このサイトを AI に許可" }), true, theme)
                    .debug_selector(|| "browser-allow-site".into())
                    .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                        root.last_error = root.update_browser_origin(&origin, Some(!allowed)).err();
                        cx.notify();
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
                            root.last_error = hisyocode_core::sys::open_path(&path).err()
                                .map(|_| "スクリーンショットを開けませんでした".into());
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
                        } else {
                            root.insert_diff_prompt(text.clone(), root.label("検証結果を下書きに追加しました"));
                            root.ensure_focus(cx).focus(window);
                            root.focus_webview_parent(crate::webview::FocusReason::TextInput, window, cx);
                        }
                        cx.notify();
                    })),
            ));
        }
        div().flex().flex_col().gap(theme::SP_1)
            .child(rows)
            .child(
                preview_button("browser-clear-history", self.label("ブラウザ履歴を消す"), true, theme)
                    .on_click(cx.listener(|root, _: &ClickEvent, _, cx| {
                        root.browser_session().clear_history();
                        cx.notify();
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
                            cx.notify();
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
                                cx.notify();
                            }
                        })),
                )
                .child(
                    preview_button("preview-close", self.label("閉じる"), true, theme).on_click(
                        cx.listener(|root, _: &ClickEvent, _, cx| {
                            root.close_development_preview();
                            cx.notify();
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
                                        cx.notify();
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
                                        cx.notify();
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
                            root.ensure_focus(cx).focus(window);
                            root.focus_webview_parent(
                                crate::webview::FocusReason::TextInput,
                                window,
                                cx,
                            );
                        }
                        cx.notify();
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
                                webview.borrow_mut().place(
                                    protocol::ID,
                                    &url,
                                    bounds,
                                    window.viewport_size(),
                                    bg,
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
mod tests {
    use super::*;
    use crate::root::{Focus, tests::session};
    use hisyocode_core::session::TurnStatus;

    fn select_range(root: &mut RootView) {
        root.pick_preview_target(Theme::current());
        let state = &mut root.right_panel.preview;
        let report = serde_json::json!({
            "event": "selected", "token": state.token, "url": "http://localhost:8989",
            "target": { "kind": "range", "rect": { "x": 2, "y": 3, "width": 11, "height": 20 } }
        });
        assert!(state.receive(protocol::parse(&report.to_string()).unwrap()));
        state.set_text(PreviewField::Comment, "余白を確認".into());
    }

    fn open_preview(root: &mut RootView) {
        root.show_panel_tab(PanelTab::Browser);
        root.open_development_preview("http://localhost:8989").unwrap();
    }

    fn draw(cx: &mut gpui::VisualTestContext) {
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        cx.run_until_parked();
    }

    #[gpui::test]
    fn preview_field_keys_keep_the_conversation_and_only_enter_in_css_runs_a_trial(
        cx: &mut gpui::TestAppContext,
    ) {
        let (view, cx) = cx.add_window_view(|_, _| {
            let mut root = RootView::with_sessions(vec![
                session("previous", "previous", TurnStatus::Completed),
                session("preview-keys", "preview", TurnStatus::Completed),
                session("next", "next", TurnStatus::Completed),
            ]);
            root.list.select(1);
            open_preview(&mut root);
            root.composer.set_draft("送信前の下書き");
            root.pick_preview_target(Theme::current());
            let state = &mut root.right_panel.preview;
            let report = serde_json::json!({
                "event": "selected", "token": state.token, "url": "http://localhost:8989",
                "target": { "kind": "element", "selector": "#target", "tag": "p", "text": "",
                    "rect": { "x": 2, "y": 3, "width": 11, "height": 20 }, "computed": {} }
            });
            assert!(state.receive(protocol::parse(&report.to_string()).unwrap()));
            state.set_text(PreviewField::Css, "color: red".into());
            root
        });
        cx.simulate_resize(gpui::size(gpui::px(1200.), gpui::px(880.)));
        let owner = view.read_with(cx, |root, _| root.displayed_key());
        for (field, selector, expected_trial) in [
            (PreviewField::Comment, "preview-comment", None),
            (PreviewField::Css, "preview-css", Some(1)),
        ] {
            draw(cx);
            let input = cx.debug_bounds(selector).unwrap().center();
            cx.simulate_click(input, gpui::Modifiers::default());
            for stroke in ["enter", "up", "down"] {
                cx.simulate_keystrokes(stroke);
                view.read_with(cx, |root, _| {
                    assert_eq!(root.focus, Focus::PreviewField(field));
                    assert_eq!(root.displayed_key(), owner);
                    assert_eq!(root.composer.draft, "送信前の下書き");
                    assert_eq!(root.right_panel.preview.pending_trial, expected_trial);
                });
            }
            cx.simulate_keystrokes("escape");
            assert_eq!(view.read_with(cx, |root, _| root.focus), Focus::Composer);
        }
    }

    #[gpui::test]
    fn cleared_preview_comment_does_not_edit_or_switch_the_conversation(
        cx: &mut gpui::TestAppContext,
    ) {
        let (view, cx) = cx.add_window_view(|_, _| {
            let mut root = RootView::with_sessions(vec![
                session("previous", "previous", TurnStatus::Completed),
                session("preview-keys", "preview", TurnStatus::Completed),
                session("next", "next", TurnStatus::Completed),
            ]);
            root.list.select(1);
            open_preview(&mut root);
            select_range(&mut root);
            root.composer.set_draft("送信前の下書き");
            root
        });
        cx.simulate_resize(gpui::size(gpui::px(1200.), gpui::px(880.)));
        draw(cx);
        let input = cx.debug_bounds("preview-comment").unwrap().center();
        cx.simulate_click(input, gpui::Modifiers::default());
        let owner = view.update(cx, |root, cx| {
            assert_eq!(root.focus, Focus::PreviewField(PreviewField::Comment));
            assert_eq!(
                root.input_target(),
                Some(InputField::Preview(PreviewField::Comment))
            );
            root.right_panel.preview.clear_selection();
            assert!(root.input_target().is_none());
            cx.notify();
            root.displayed_key().unwrap()
        });
        for stroke in ["backspace", "shift-up", "shift-down"] {
            cx.simulate_keystrokes(stroke);
            view.read_with(cx, |root, _| {
                assert_eq!(root.focus, Focus::PreviewField(PreviewField::Comment));
                assert_eq!(root.displayed_key().as_ref(), Some(&owner));
                assert_eq!(root.composer.draft, "送信前の下書き");
                assert!(root.marked.is_empty());
            });
        }
    }

    #[gpui::test]
    fn folded_or_covered_preview_hides_and_restores_with_its_inputs(
        cx: &mut gpui::TestAppContext,
    ) {
        let folder = tempfile::tempdir().unwrap();
        let file = folder.path().join("notes.txt");
        std::fs::write(&file, "Local file").unwrap();
        let (view, cx) = cx.add_window_view(|_, _| {
            let mut root = RootView::with_sessions(vec![
                session("preview-visibility", "preview", TurnStatus::Completed),
                session("other", "other", TurnStatus::Completed),
            ]);
            root.list.select(0);
            open_preview(&mut root);
            select_range(&mut root);
            root.right_panel.preview.set_text(PreviewField::Css, "color: blue".into());
            root
        });
        cx.simulate_resize(gpui::size(gpui::px(900.), gpui::px(880.)));
        let visible = |cx: &mut gpui::VisualTestContext| {
            draw(cx);
            view.read_with(cx, |root, _| root.plugins.webview.borrow().is_visible())
        };
        assert!(visible(cx));
        view.update(cx, |root, cx| {
            root.right_panel.overflow_open = true;
            cx.notify();
        });
        assert!(!visible(cx));
        view.update(cx, |root, cx| {
            root.right_panel.overflow_open = false;
            root.load_file_view(&file).unwrap();
            cx.notify();
        });
        assert!(visible(cx));
        assert!(view.read_with(cx, |root, _| root.file_view().is_some()));
        view.update(cx, |root, cx| {
            root.show_conversation();
            cx.notify();
        });
        let side_shortcut = if cfg!(target_os = "macos") { "cmd-j" } else { "ctrl-j" };
        cx.simulate_keystrokes(side_shortcut);
        assert!(!visible(cx));
        let widths = cx.update(|window, cx| view.read(cx).window_widths(window));
        assert!(widths.side > 0.);
        assert_eq!(widths.panel, 0.);
        cx.simulate_keystrokes(side_shortcut);
        assert!(visible(cx));

        for change_tab in [true, false] {
            view.update(cx, |root, cx| {
                if change_tab {
                    root.show_panel_tab(PanelTab::Files);
                } else {
                    root.toggle_right_panel();
                }
                cx.notify();
            });
            assert!(!visible(cx));
            view.update(cx, |root, cx| {
                root.show_panel_tab(PanelTab::Browser);
                cx.notify();
            });
            assert!(visible(cx));
            view.read_with(cx, |root, _| {
                let state = &root.right_panel.preview;
                assert_eq!(state.text(PreviewField::Comment), "余白を確認");
                assert_eq!(state.text(PreviewField::Css), "color: blue");
            });
        }

        view.update(cx, |root, cx| {
            root.list.select(1);
            cx.notify();
        });
        assert!(!visible(cx));
        view.read_with(cx, |root, _| {
            assert!(root.right_panel.preview.page.is_none());
            assert!(root.right_panel.preview.text(PreviewField::Comment).is_empty());
            assert!(root.right_panel.preview.text(PreviewField::Css).is_empty());
        });
    }

    #[test]
    fn preview_yields_to_app_dialogs_and_backdrops() {
        use crate::root::{ComposerMenu, PendingConfirm, ProviderId, SidebarContext, SidebarMenu};
        use crate::root::link_menu::{LinkItem, MenuTarget};
        use hisyocode_core::session::TurnItem;
        use hisyocode_server::mcp_auth::{PendingApproval, Scope};

        let folder = tempfile::tempdir().unwrap();
        let cases: &[(&str, fn(&mut RootView))] = &[
            ("settings", |root| root.settings.open = true),
            ("usage", |root| root.usage_page.open = true),
            ("palette", |root| root.palette.open = true),
            ("confirmation", |root| root.pending_confirm = Some(PendingConfirm {
                command: "test".into(),
                title: String::new(),
                detail: String::new(),
                thread_keys: Vec::new(),
            })),
            ("workspace editor", |root| root.edit_workspace(None)),
            ("sidebar menu", |root| root.sidebar_menu = Some(SidebarMenu::Filter)),
            ("sidebar context", |root| root.show_sidebar_context(
                SidebarContext::Thread(root.displayed_key().unwrap()), gpui::Point::default(),
            )),
            ("context menu", |root| root.open_context_menu(
                MenuTarget::Link(LinkItem::web("page", "http://localhost")), gpui::Point::default(),
            )),
            ("thread actions", |root| root.thread_actions_open = true),
            ("thread info", |root| root.thread_info_open = true),
            ("composer menu", |root| root.composer_menu = Some(ComposerMenu::Model)),
            ("branch picker", |root| root.project_git.picker = true),
            ("bookmarks", |root| root.plugins.bookmarks_open = true),
            ("fork", |root| root.open_fork_dialog().unwrap()),
            ("rollback", |root| root.open_rollback_dialog().unwrap()),
            ("switch AI", |root| root.open_provider_switch_dialog(
                ProviderId("claude".into()), "sonnet".into(), None,
            ).unwrap()),
            ("transfer", |root| root.open_transfer_dialog().unwrap()),
            ("delegate", |root| root.open_delegate_dialog().unwrap()),
            ("work split", |root| root.open_work_split(None).unwrap()),
            ("fanout", |root| root.open_fanout_dialog()),
            ("schedule", |root| root.open_schedule_dialog().unwrap()),
            ("automation", |root| root.open_automation().unwrap()),
            ("provider config", |root| root.open_provider_config(false).unwrap()),
            ("guest sharing", |root| root.open_guest_share(&root.displayed_key().unwrap()).unwrap()),
            ("terminal history", |root| root.open_terminal_history()),
            ("MCP approval", |root| root.settings.mcp.pending = Some(PendingApproval {
                id: "preview-test".into(),
                client_name: "Test client".into(),
                redirect_uri: "http://localhost/callback".into(),
                scope: Scope::Read,
            })),
        ];
        for (name, open) in cases {
            let mut row = session("preview-dialog", "preview", TurnStatus::Completed);
            row.cwd = Some(folder.path().to_owned());
            row.turns[0].items.push(TurnItem::UserMessage { text: "Preview this page".into() });
            let mut root = RootView::with_sessions(vec![row]);
            root.term_base = Some(folder.path().to_owned());
            root.list.select(0);
            open_preview(&mut root);
            assert!(root.can_show_development_preview(), "{name}");
            open(&mut root);
            assert!(root.preview_visible(), "{name}");
            assert!(!root.can_show_development_preview(), "{name}");
        }
    }

    #[gpui::test]
    fn preview_hides_when_an_image_is_opened_or_annotated(cx: &mut gpui::TestAppContext) {
        use hisyocode_core::{conversation_image::ConversationImage, session::TurnItem};

        let folder = tempfile::tempdir().unwrap();
        let image = folder.path().join("image.png");
        image::RgbaImage::new(16, 16).save(&image).unwrap();
        let (view, cx) = cx.add_window_view(|_, _| {
            let mut row = session("preview-image", "preview", TurnStatus::Completed);
            row.turns[0].items = vec![
                TurnItem::OtherTool { name: "Read".into() },
                TurnItem::OutputImages {
                    images: vec![ConversationImage::reference(image.to_str().unwrap(), "")],
                    tool: true,
                },
            ];
            let mut root = RootView::with_sessions(vec![row]);
            root.list.select(0);
            open_preview(&mut root);
            root
        });
        cx.simulate_resize(gpui::size(gpui::px(1200.), gpui::px(880.)));
        let visible = |cx: &mut gpui::VisualTestContext| {
            draw(cx);
            view.read_with(cx, |root, _| root.plugins.webview.borrow().is_visible())
        };
        assert!(visible(cx));
        let thumbnail = cx.debug_bounds("transcript-image-thumbnail").unwrap().center();
        cx.simulate_click(thumbnail, gpui::Modifiers::default());
        assert!(!visible(cx));
        assert!(view.read_with(cx, |root, _| root.lightbox.is_some()));
        cx.simulate_keystrokes("escape");
        assert!(visible(cx));

        cx.update(|window, cx| view.update(cx, |root, cx| root.open_annotation(&image, window, cx)));
        assert!(!visible(cx));
        assert!(view.read_with(cx, |root, _| root.annotation.is_some()));
        cx.simulate_keystrokes("escape");
        assert!(visible(cx));
    }

    #[test]
    fn new_thread_accepts_preview_annotations_only_for_its_current_draft() {
        let mut root = RootView::new();
        root.open_new_thread().unwrap();
        open_preview(&mut root);
        root.composer.set_draft("新しいスレッドの下書き");
        select_range(&mut root);
        root.append_preview_annotation().unwrap();
        assert!(root.new_thread.open);
        assert!(root.composer.draft.starts_with("新しいスレッドの下書き\n\n"));
        assert!(root.composer.draft.ends_with("余白を確認"));

        select_range(&mut root);
        root.close_new_thread();
        root.open_new_thread().unwrap();
        root.composer.set_draft("次の下書き");
        assert!(root.append_preview_annotation().is_err());
        assert_eq!(root.composer.draft, "次の下書き");
    }

    #[test]
    fn new_thread_accepts_preview_annotation_from_a_read_only_thread() {
        let mut root = RootView::new();
        let external = root.list.open_external(session(
            "external-preview",
            "external",
            TurnStatus::Completed,
        ));
        root.list.select(root.list.index_of(&external).unwrap());
        assert!(root.showing_external_thread());

        root.open_new_thread().unwrap();
        assert!(root.new_thread.open);
        assert!(root.showing_external_thread());
        open_preview(&mut root);
        select_range(&mut root);
        root.append_preview_annotation().unwrap();
        assert!(root.composer.draft.ends_with("余白を確認"));
    }

    #[test]
    fn empty_composer_accepts_preview_annotation_without_a_selected_thread() {
        let mut root = RootView::new();
        assert!(root.empty_composer());
        open_preview(&mut root);
        select_range(&mut root);
        root.append_preview_annotation().unwrap();
        assert!(root.empty_composer());
        assert!(root.composer.draft.ends_with("余白を確認"));
    }

    #[test]
    fn adds_the_annotation_to_the_active_draft_and_rejects_a_switched_thread() {
        let mut root = RootView::with_sessions(vec![
            session("preview-a", "first", TurnStatus::Completed),
            session("preview-b", "second", TurnStatus::Completed),
        ]);
        root.list.select(0);
        root.show_panel_tab(PanelTab::Browser);
        root.composer.set_draft("既存の下書き");
        root.open_development_preview("http://localhost:8989")
            .unwrap();
        select_range(&mut root);
        root.append_preview_annotation().unwrap();
        assert!(root.composer.draft.starts_with("既存の下書き\n\n### "));
        assert!(root.composer.draft.contains("http://localhost:8989"));
        assert!(root.composer.draft.contains("x=2, y=3, 11 × 20 px"));
        assert!(root.composer.draft.ends_with("余白を確認"));

        select_range(&mut root);
        let first = root.displayed_key();
        root.list.select(1);
        assert_ne!(root.displayed_key(), first);
        root.composer.set_draft("切替先の下書き");
        assert!(root.append_preview_annotation().is_err());
        assert_eq!(root.composer.draft, "切替先の下書き");
        assert!(root.right_panel.preview.page.is_none());
    }

    #[gpui::test]
    fn browser_page_leaves_the_panel_resize_handle_draggable(cx: &mut gpui::TestAppContext) {
        let (view, cx) = cx.add_window_view(|_, _| {
            let mut root = RootView::with_sessions(vec![session("preview-resize", "preview", TurnStatus::Completed)]);
            root.list.select(0);
            open_preview(&mut root);
            root
        });
        cx.simulate_resize(gpui::size(gpui::px(1400.), gpui::px(880.)));
        draw(cx);
        let handle = cx.debug_bounds("right-panel-resize").unwrap();
        let page = view.read_with(cx, |root, _| root.plugins.webview.borrow().last_bounds(protocol::ID).unwrap());
        assert!(page.x >= f64::from(f32::from(handle.right())), "{page:?} overlaps {handle:?}");
        let start = gpui::point(handle.center().x, gpui::px((page.y + page.height / 2.) as f32));
        let end = gpui::point(start.x + gpui::px(40.), start.y);
        cx.simulate_event(gpui::MouseDownEvent { position: start, click_count: 1, ..Default::default() });
        cx.simulate_event(gpui::MouseMoveEvent {
            position: end, pressed_button: Some(gpui::MouseButton::Left), ..Default::default()
        });
        cx.simulate_event(gpui::MouseUpEvent { position: end, click_count: 1, ..Default::default() });
        draw(cx);
        let moved = view.read_with(cx, |root, _| root.plugins.webview.borrow().last_bounds(protocol::ID).unwrap());
        assert_eq!(moved.x, page.x + 40.);
        assert_eq!(moved.width, page.width - 40.);
    }

    #[gpui::test]
    fn browser_address_places_a_preview_and_comment_input_appends_a_draft(
        cx: &mut gpui::TestAppContext,
    ) {
        let (view, cx) = cx.add_window_view(|_, _| {
            let mut root = RootView::with_sessions(vec![session(
                "preview-ui",
                "preview",
                TurnStatus::Completed,
            )]);
            root.list.select(0);
            root.show_panel_tab(PanelTab::Browser);
            root.right_panel.address = "http://localhost:5173".into();
            root.focus = super::super::Focus::BrowserAddress;
            root
        });
        cx.simulate_resize(gpui::size(gpui::px(1100.), gpui::px(880.)));
        cx.simulate_keystrokes("enter");
        let draw = |cx: &mut gpui::VisualTestContext| {
            cx.update(crate::ui_diagnostics::draw_for_bounds);
            cx.run_until_parked();
        };
        draw(cx);
        assert!(cx.debug_bounds("development-preview").is_some());
        view.update(cx, |root, cx| {
            assert!(root.plugins.webview.borrow().is_visible());
            assert_eq!(
                root.plugins.webview.borrow().active_id(),
                Some(protocol::ID)
            );
            select_range(root);
            root.right_panel
                .preview
                .set_text(PreviewField::Comment, String::new());
            cx.notify();
        });
        draw(cx);
        let input = cx.debug_bounds("preview-comment").unwrap().center();
        cx.simulate_click(input, gpui::Modifiers::default());
        draw(cx);
        cx.simulate_input("ここを確認");
        view.update(cx, |root, _| {
            assert_eq!(
                root.right_panel.preview.text(PreviewField::Comment),
                "ここを確認"
            );
            root.append_preview_annotation().unwrap();
            assert!(root.composer.draft.ends_with("ここを確認"));
        });
    }

    #[gpui::test]
    fn ai_browser_open_preserves_terminal_focus(cx: &mut gpui::TestAppContext) {
        const SITE: &str = "http://localhost:8989";
        let (view, cx) = cx.add_window_view(|_, _| {
            let mut root = RootView::with_sessions(vec![session("browser-ai", "Browser", TurnStatus::Completed)]);
            root.list.select(0);
            root.focus = Focus::Terminal;
            root.browser_session().set_sites(browser::Sites::from([(SITE.into(), true)]));
            root
        });
        let browser = view.read_with(cx, |root, _| root.browser_session());
        std::thread::scope(|scope| {
            let result = scope.spawn(|| browser.submit(browser::Action::Navigate { url: SITE.into() }, || true));
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
            while !browser.state().busy {
                assert!(std::time::Instant::now() < deadline);
                std::thread::yield_now();
            }
            view.update(cx, |root, _| {
                root.sync_browser_automation();
                assert_eq!(root.panel_tab(), Some(PanelTab::Browser));
                assert!(root.preview_owned_by_current_conversation());
                assert_eq!(root.focus, Focus::Terminal);
            });
            browser.manual_navigation();
            assert_eq!(result.join().unwrap().err(), Some(browser::INTERRUPTED));
        });
    }

    #[gpui::test]
    fn browser_toolbar_and_palette_share_takeover_permission_and_history(cx: &mut gpui::TestAppContext) {
        const SITE: &str = "http://localhost:8989";
        let home = tempfile::tempdir().unwrap();
        let (view, cx) = cx.add_window_view(|_, _| {
            let mut root = RootView::with_sessions(vec![session("browser-ai", "Browser", TurnStatus::Completed)]);
            root.list.select(0);
            root.set_worktree_test_home(home.path());
            open_preview(&mut root);
            root
        });
        cx.simulate_resize(gpui::size(gpui::px(1200.), gpui::px(900.)));
        draw(cx);
        let click = |cx: &mut gpui::VisualTestContext, selector| {
            let center = cx.debug_bounds(selector).unwrap().center();
            cx.simulate_click(center, gpui::Modifiers::default());
            draw(cx);
        };

        click(cx, "browser-allow-site");
        assert_eq!(browser::load_sites(home.path()).get(SITE), Some(&true));
        click(cx, "browser-allow-site");
        assert_eq!(browser::load_sites(home.path()).get(SITE), Some(&false));
        click(cx, "browser-allow-site");

        let browser = view.read_with(cx, |root, _| root.browser_session());
        click(cx, "browser-takeover");
        assert!(browser.state().takeover);
        click(cx, "browser-takeover");
        assert!(!browser.state().takeover);

        view.update(cx, |root, cx| {
            root.fill.prefs.language = hisyocode_core::ui_prefs::UiLanguage::En;
            let labels = crate::palette::commands();
            let english = |id| root.label(labels.iter().find(|(command, _)| *command == id).unwrap().1);
            assert_eq!(english("browser.takeover"), "Take browser control");
            assert_eq!(root.label("AI の操作履歴"), "AI browser history");
            assert_eq!(root.label(browser::TAKEN_OVER), "You have browser control");
            root.dispatch("palette.open").unwrap();
            root.palette.edit_query("Take browser control".into());
            root.palette.refresh_pane_commands(root.fill.prefs.language, |_| true);
            root.submit_palette().unwrap();
            assert!(browser.state().takeover);
            root.dispatch("palette.open").unwrap();
            root.palette.edit_query("Resume AI browser control".into());
            root.palette.refresh_pane_commands(root.fill.prefs.language, |_| true);
            root.submit_palette().unwrap();
            assert!(!browser.state().takeover);
            cx.notify();
        });

        struct Console;
        impl browser::Driver for Console {
            fn execute(&mut self, request: browser::Request) {
                request.authorize(SITE).unwrap();
                request.finish(Ok((browser::Observation {
                    url: SITE.into(),
                    console: vec![browser::ConsoleEntry { level: "error".into(), message: "preview error".into() }],
                    ..browser::Observation::default()
                }, None)));
            }
        }
        std::thread::scope(|scope| {
            let result = scope.spawn(|| browser.submit(browser::Action::Observe, || true));
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
            while !browser.state().busy {
                assert!(std::time::Instant::now() < deadline);
                std::thread::yield_now();
            }
            browser.dispatch(&mut Console);
            assert!(result.join().unwrap().is_ok());
        });
        draw(cx);
        click(cx, "browser-history");
        assert!(cx.debug_bounds("browser-history-row-0").is_some());
        view.read_with(cx, |root, _| {
            let rows = root.browser_session().history();
            assert_eq!(rows[0].console_errors, 1);
            assert!(root.browser_history_text(&rows[0]).contains("preview error"));
            assert!(root.browser_history_text(&rows[0]).contains("Observe page"));
        });
        click(cx, "browser-draft-0");
        view.read_with(cx, |root, _| {
            assert!(root.composer.draft.contains("error · preview error"));
        });
    }

    #[test]
    fn stale_selection_and_trial_reports_do_not_change_the_current_selection() {
        let mut state = DevelopmentPreview {
            token: 7,
            picking: true,
            ..Default::default()
        };
        let cancelled = Message::Cancelled { token: 6 };
        assert!(!state.receive(cancelled));
        assert!(state.picking);
        state.pending_trial = Some(3);
        assert!(!state.receive(Message::Trial {
            token: 7,
            request: 2,
            changes: None
        }));
        assert!(!state.receive(Message::Trial {
            token: 6,
            request: 3,
            changes: None
        }));
        assert_eq!(state.pending_trial, Some(3));
        assert!(state.receive(Message::Trial {
            token: 7,
            request: 3,
            changes: None
        }));
        assert!(state.css_error);
    }

    #[cfg(unix)]
    #[test]
    fn preview_launch_button_uses_folder_confirmation_before_a_command_runs() {
        let home = tempfile::tempdir().unwrap();
        let cwd = home.path().join("project");
        std::fs::create_dir_all(&cwd).unwrap();
        let mut row = session("preview-project", "launch", TurnStatus::Completed);
        row.cwd = Some(cwd.clone());
        let mut root = RootView::with_sessions(vec![row]);
        root.term_base = Some(home.path().to_owned());
        root.list.select(0);
        root.show_panel_tab(PanelTab::Browser);
        let project = root.terminal_project().unwrap();
        root.right_panel.port_project = Some(super::super::PanelSource::Local(project.clone()));
        let action = project_actions::add(&cwd, "start", "sleep", vec!["60".into()]).unwrap();
        root.toggle_preview_action(action.id.clone()).unwrap();
        assert!(root.running_actions.is_empty());
        assert_eq!(project_actions::permission(home.path(), &project), Ok(None));
        root.confirm_pending().unwrap();
        assert_eq!(
            project_actions::permission(home.path(), &project),
            Ok(Some(true))
        );
        assert_eq!(root.running_actions.len(), 1);
        let key = root.running_actions.keys().next().unwrap().clone();
        let pid = root.running_actions[&key].id();
        root.desktop_services = true;
        root.stop_resident_action(key.clone(), |_| Err(std::io::Error::other("stop failed")))
            .unwrap();
        root.selection_revision += 1;
        let (_, run) = root.manual_jobs.pop_front().unwrap();
        run().unwrap()(&mut root).unwrap();
        assert_eq!(root.running_actions[&key].id(), pid);
        root.desktop_services = false;
        assert!(root.stop_resident_action(key.clone(), |_| Err(std::io::Error::other("stop failed")))
            .is_err());
        assert_eq!(root.running_actions[&key].id(), pid);
        root.toggle_preview_action(action.id).unwrap();
        assert!(root.running_actions.is_empty());
    }
}
