//! 右下のサイドセッション。好きな AI で本物のスレッドを立て、小窓のまま話す。

use hisyocode_core::agent::{Availability, StartParams};
use std::path::PathBuf;

use gpui::Pixels;
use hisyocode_core::session::PermissionMode;

use super::*;

const PANEL_W: f32 = 420.;
const PANEL_MAX_H: f32 = 600.;
const LAUNCHER: f32 = 44.;

#[derive(Default)]
pub(crate) struct SideSession {
    pub(crate) open: bool,
    pub(crate) provider: Option<ProviderId>,
    pub(crate) draft: String,
    thread: Option<ThreadId>,
    key: Option<ThreadKey>,
    meta: Option<hisyocode_core::event_replay::ThreadMeta>,
    session: Option<Session>,
    events: usize,
    starting: bool,
    error: Option<String>,
    scroll: gpui::ScrollHandle,
}

impl SideSession {
    pub(crate) fn key(&self) -> Option<ThreadKey> {
        self.key.clone()
    }

    fn busy(&self) -> bool {
        self.starting || self.session.as_ref().and_then(|session| session.turns.last())
            .is_some_and(|turn| turn.status == TurnStatus::Running)
    }

    fn waiting_approval(&self) -> bool {
        self.session.as_ref().and_then(|session| session.turns.last())
            .is_some_and(|turn| turn.status == TurnStatus::WaitingApproval)
    }

    fn reset(&mut self) {
        self.thread = None;
        self.key = None;
        self.meta = None;
        self.session = None;
        self.events = 0;
        self.starting = false;
        self.error = None;
    }
}

fn quoted(text: &str) -> String {
    text.lines().map(|line| format!("> {line}")).collect::<Vec<_>>().join("\n")
}

impl RootView {
    pub(crate) fn side_providers(&self) -> Vec<ProviderId> {
        self.live.providers.iter()
            .filter(|provider| matches!(provider.availability, Availability::Ready { .. }))
            .map(|provider| provider.id.clone())
            .collect()
    }

    fn side_default_provider(&self) -> Option<ProviderId> {
        let providers = self.side_providers();
        let main = self.thread_provider_location().map(|(provider, _)| provider);
        // 別の AI に聞くための窓なので、今のスレッドと違う AI を先に選ぶ。
        providers.iter().find(|id| Some(*id) != main.as_ref()).or(providers.first()).cloned()
    }

    pub(crate) fn open_side_session(&mut self) {
        self.side.open = true;
        if self.side.provider.as_ref().is_none_or(|id| !self.side_providers().contains(id)) {
            self.side.provider = self.side_default_provider();
        }
        self.focus = Focus::Side;
    }

    pub(crate) fn close_side_session(&mut self) {
        self.side.open = false;
        if self.focus == Focus::Side {
            self.focus_composer();
        }
    }

    pub(crate) fn toggle_side_session(&mut self) {
        if self.side.open { self.close_side_session() } else { self.open_side_session() }
    }

    pub(crate) fn choose_side_provider(&mut self, provider: ProviderId) {
        if self.side.provider.as_ref() != Some(&provider) {
            self.side.provider = Some(provider);
            self.side.reset();
        }
        self.focus = Focus::Side;
    }

    pub(crate) fn new_side_session(&mut self) {
        self.side.reset();
        self.focus = Focus::Side;
    }

    /// メインの発言をサイドセッションの入力欄へ引用で渡す。
    pub(crate) fn pass_to_side_session(&mut self, text: &str) {
        self.open_side_session();
        let quote = quoted(&hisyocode_core::scan::decode_message_entities(text));
        if quote.is_empty() { return; }
        let draft = &mut self.side.draft;
        if !draft.is_empty() && !draft.ends_with('\n') { draft.push('\n'); }
        draft.push_str(&quote);
        draft.push_str("\n\n");
    }

    /// メインの入力欄の文をサイドセッションで送る。
    pub(crate) fn send_draft_to_side_session(&mut self) -> Result<(), String> {
        let text = self.composer.prompt_text();
        if text.trim().is_empty() {
            self.open_side_session();
            return Ok(());
        }
        self.open_side_session();
        self.side.draft = text;
        self.send_side_session()?;
        self.composer.set_draft("");
        self.composer.attachments.clear();
        Ok(())
    }

    pub(crate) fn maximize_side_session(&mut self) -> Result<(), String> {
        let key = self.side.key().ok_or("まだ始まっていない")?;
        self.refresh_provisional_owned();
        self.side.open = false;
        self.select_key(&key);
        self.focus_composer();
        Ok(())
    }

    fn side_start_params(&self) -> Result<(ProviderId, StartParams), String> {
        let provider = self.side.provider.clone().ok_or("使える AI がない")?;
        let selected = self.list.selected_session().filter(|_| self.remote_selected.is_none());
        let (cwd, location) = match selected.and_then(|session| Some((session.cwd.clone()?, self.live.session_location(session)))) {
            Some(place) => place,
            None => match self.fill.prefs.last_folder.as_ref().filter(|last| last.remote.is_none() && !last.cwd.trim().is_empty()) {
                Some(last) => (PathBuf::from(&last.cwd), last.location.clone()),
                None => (hisyocode_core::sys::home_dir(), Location::Native),
            },
        };
        let defaults = self.frame_data().defaults.provider(provider.as_str(), &self.models);
        let permission = if self.list.selected_session().is_some() {
            self.current_permission()
        } else {
            self.frame_data().default_permission.clone().unwrap_or(PermissionMode::Supervised)
        };
        let params = StartParams {
            account_profile: defaults.account.filter(|account| {
                !account.is_empty() && location == Location::Native
                    && hisyocode_core::account_profiles::supported(provider.as_str())
            }),
            cwd,
            additional_folders: Vec::new(),
            model: defaults.model.filter(|model| !model.is_empty()),
            permission_mode: permission,
            initial_prompt: None,
            resume_native_id: None,
            fork_from_native_id: None,
            effort: defaults.effort.filter(|effort| !effort.is_empty()),
            location,
        };
        Ok((provider, params))
    }

    pub(crate) fn send_side_session(&mut self) -> Result<(), String> {
        let text = self.side.draft.trim().to_string();
        if text.is_empty() {
            return Ok(());
        }
        let client = self.live.client();
        if let Some(thread) = self.side.thread.clone() {
            self.side.draft.clear();
            self.side.error = None;
            let job = move || -> Result<RemoteCompletion, String> {
                let sent = LivePanel::send_input(client.as_ref(), &thread, &text, &[]);
                Ok(Box::new(move |root| {
                    if let Err(error) = sent {
                        if root.side.draft.is_empty() { root.side.draft = text; }
                        root.side.error = Some(error);
                    }
                    Ok(())
                }))
            };
            return self.run_side_job(job);
        }
        let (provider, params) = self.side_start_params()?;
        self.side.draft.clear();
        self.side.error = None;
        self.side.starting = true;
        let pending = text.clone();
        let job = move || -> Result<RemoteCompletion, String> {
            let started = client.start(&provider, params.clone()).and_then(|thread| {
                LivePanel::send_input(client.as_ref(), &thread, &text, &[]).map(|()| thread)
            });
            Ok(Box::new(move |root| {
                root.side.starting = false;
                match started {
                    Ok(thread) => {
                        let meta = Self::fresh_thread_meta(&thread, &provider, &params);
                        let preview = hisyocode_core::event_replay::session_from_events(&thread.0, Some(&meta), &[]);
                        let key = ThreadKey::of(&preview);
                        root.save_thread_permission(key.clone(), params.permission_mode);
                        root.side.key = Some(key);
                        root.provisional_owned.insert(thread.0.clone(), meta.clone());
                        root.side.meta = Some(meta);
                        root.side.thread = Some(thread);
                        root.drive_side_session();
                        root.refresh_provisional_owned();
                    }
                    Err(error) => {
                        if root.side.draft.is_empty() { root.side.draft = pending; }
                        root.side.error = Some(error);
                    }
                }
                Ok(())
            }))
        };
        self.run_side_job(job)
    }

    fn run_side_job(&mut self, job: impl FnOnce() -> Result<RemoteCompletion, String> + Send + 'static) -> Result<(), String> {
        if self.desktop_services {
            self.local_jobs.push(("side.send", Box::new(job)));
            Ok(())
        } else {
            job()?(self)
        }
    }

    /// サイドのスレッドのイベントを読み直す。増えたときだけ true。
    pub(crate) fn drive_side_session(&mut self) -> bool {
        let (Some(thread), Some(meta)) = (self.side.thread.clone(), self.side.meta.clone()) else { return false };
        let Ok(window) = self.live.events_since(&thread, 0) else { return false };
        if window.events.len() == self.side.events && self.side.session.is_some() {
            return false;
        }
        self.side.events = window.events.len();
        let mut session = hisyocode_core::event_replay::session_from_events(&thread.0, Some(&meta), &window.events);
        session.id.0 = thread.0.clone();
        self.side.session = Some(session);
        self.side.scroll.scroll_to_bottom();
        true
    }

    pub(super) fn side_session_key(&mut self, key: &str) -> Option<Result<(), String>> {
        if !self.side.open || self.focus != Focus::Side || self.palette.open || self.pending_confirm.is_some() {
            return None;
        }
        match key {
            "enter" | "cmd-enter" | "ctrl-enter" => Some(self.send_side_session()),
            "shift-enter" => {
                self.type_text("\n");
                Some(Ok(()))
            }
            "escape" => {
                self.close_side_session();
                Some(Ok(()))
            }
            _ => None,
        }
    }

    pub(super) fn render_side_session(&self, viewport: gpui::Size<Pixels>, cx: &mut Context<Self>) -> Vec<gpui::AnyElement> {
        let theme = Theme::current();
        if self.settings.open || self.usage_page.open {
            return Vec::new();
        }
        let launcher = crate::ui::floating_surface(div()).id("side-session-launcher")
            .debug_selector(|| "side-session-launcher".into())
            .absolute().right(crate::theme::SP_4).bottom(crate::theme::SP_4)
            .size(px(LAUNCHER)).rounded_full().occlude().cursor_pointer()
            .flex().items_center().justify_center()
            .bg(rgb(theme.accent))
            .hover(move |style| style.opacity(0.9))
            .tooltip(crate::theme::tooltip(if self.side.open { "サイドセッションをしまう" } else { "サイドセッション" }))
            .child(icon(if self.side.open { Icon::X } else { Icon::MessageCircle }, px(20.), theme.on_accent))
            .on_click(cx.listener(|root, _: &ClickEvent, window, cx| {
                root.toggle_side_session();
                root.ensure_focus(cx).focus(window);
                cx.notify();
            }));
        let mut layers = Vec::new();
        if self.side.open {
            let height = (viewport.height - px(LAUNCHER + 48.)).min(px(PANEL_MAX_H)).max(px(240.));
            let width = (viewport.width - px(32.)).min(px(PANEL_W));
            layers.push(div().absolute().right(crate::theme::SP_4).bottom(px(LAUNCHER + 24.))
                .child(crate::ui::surface_motion("side-session-motion",
                    self.render_side_panel(width, height, theme, cx), crate::theme::MOTION_BASE, crate::theme::MOTION_SHIFT))
                .into_any_element());
        }
        layers.push(launcher.into_any_element());
        layers
    }

    fn render_side_panel(&self, width: Pixels, height: Pixels, theme: Theme, cx: &mut Context<Self>) -> gpui::Stateful<gpui::Div> {
        let has_thread = self.side.thread.is_some();
        let header = div().flex().items_center().gap(crate::theme::SP_1).px(crate::theme::SP_3).py(crate::theme::SP_2)
            .border_b_1().border_color(rgb(theme.line))
            .child(crate::theme::single_line("サイドセッション").flex_1().min_w_0()
                .text_size(crate::theme::TEXT_SM).font_weight(gpui::FontWeight::MEDIUM))
            .child(icon_button("side-session-new", Icon::Plus, "新しく始める", ButtonVariant::Ghost, false, has_thread, theme)
                .on_click(cx.listener(|root, _: &ClickEvent, window, cx| {
                    root.new_side_session();
                    root.ensure_focus(cx).focus(window);
                    cx.notify();
                })))
            .child(icon_button("side-session-maximize", Icon::Maximize2, "最大化", ButtonVariant::Ghost, false, has_thread, theme)
                .debug_selector(|| "side-session-maximize".into())
                .on_click(cx.listener(|root, _: &ClickEvent, window, cx| {
                    root.last_error = root.maximize_side_session().err();
                    root.ensure_focus(cx).focus(window);
                    cx.notify();
                })))
            .child(icon_button("side-session-close", Icon::Minus, "しまう", ButtonVariant::Ghost, false, true, theme)
                .on_click(cx.listener(|root, _: &ClickEvent, window, cx| {
                    root.close_side_session();
                    root.ensure_focus(cx).focus(window);
                    cx.notify();
                })));
        let providers = self.side_providers();
        let chips = div().id("side-session-providers").flex().flex_wrap().gap(crate::theme::SP_1)
            .px(crate::theme::SP_3).py(crate::theme::SP_2)
            .when(providers.is_empty(), |row| row.child(div().text_size(crate::theme::TEXT_XS)
                .text_color(rgb(theme.fg[1])).child("使える AI がない")))
            .children(providers.into_iter().map(|provider| {
                let selected = self.side.provider.as_ref() == Some(&provider);
                let id = provider.0.clone();
                crate::ui::button_shell(SharedString::from(format!("side-provider-{id}")), ButtonVariant::Secondary, selected, true, theme)
                    .h(crate::theme::CONTROL_SM_H).px(crate::theme::SP_2).text_size(crate::theme::TEXT_XS)
                    .children(crate::ui::provider_logo(&id, px(14.)))
                    .child(crate::theme::single_line(crate::live::provider_label(&id).to_owned()).text_size(crate::theme::TEXT_XS))
                    .on_click(cx.listener(move |root, _: &ClickEvent, window, cx| {
                        root.choose_side_provider(provider.clone());
                        root.ensure_focus(cx).focus(window);
                        cx.notify();
                    }))
            }));
        let focused = self.focus == Focus::Side;
        let input = div().p(crate::theme::SP_2).border_t_1().border_color(rgb(theme.line)).child(
            crate::ui::input_shell("side-session-field", focused, false, theme)
                .flex().items_end().gap(crate::theme::SP_1).px(crate::theme::SP_2).py(crate::theme::SP_1_5)
                .child(div().flex_1().min_w_0().max_h(px(120.)).overflow_hidden()
                    .child(input_field(&self.text_input, InputField::Side,
                        &self.side.draft, "別の AI に頼む", cx)))
                .child(icon_button("side-session-send", Icon::Send, "送信", ButtonVariant::Primary, false,
                    !self.side.draft.trim().is_empty() && self.side.provider.is_some(), theme)
                    .on_click(cx.listener(|root, _: &ClickEvent, window, cx| {
                        root.last_error = root.send_side_session().err();
                        root.ensure_focus(cx).focus(window);
                        cx.notify();
                    })))
                .on_mouse_down(gpui::MouseButton::Left, cx.listener(|root, _: &gpui::MouseDownEvent, window, cx| {
                    root.focus = Focus::Side;
                    root.ensure_focus(cx).focus(window);
                    cx.notify();
                })),
        );
        crate::ui::popover_surface(theme).w(width).h(height).flex().flex_col().overflow_hidden()
            .id("side-session-panel").debug_selector(|| "side-session-panel".into())
            .child(header)
            .child(chips)
            .child(div().id("side-session-body").flex_1().min_h_0().overflow_y_scroll().track_scroll(&self.side.scroll)
                .px(crate::theme::SP_3).py(crate::theme::SP_2)
                .child(self.render_side_transcript(theme, cx)))
            .child(input)
    }

    fn render_side_transcript(&self, theme: Theme, cx: &mut Context<Self>) -> gpui::Div {
        let column = div().flex().flex_col().gap(crate::theme::SP_2).text_size(crate::theme::TEXT_SM);
        let note = |text: String| div().text_size(crate::theme::TEXT_XS).text_color(rgb(theme.fg[1])).child(text);
        let Some(session) = &self.side.session else {
            let mut column = column;
            if self.side.starting {
                column = column.child(note("起動中…".into()));
            } else {
                let place = self.side_start_params().ok().map(|(_, params)| params.cwd.display().to_string());
                column = column.child(note("別の AI にさっと聞く・頼む。".into()))
                    .children(place.map(|cwd| note(format!("フォルダ: {cwd}"))));
            }
            return column.children(self.side.error.clone().map(|error| div().text_size(crate::theme::TEXT_XS)
                .text_color(rgb(theme.danger)).child(error)));
        };
        let mut column = column;
        for turn in &session.turns {
            let mut tools = 0;
            for item in &turn.items {
                match item {
                    TurnItem::UserMessage { text } => {
                        column = column.child(div().flex().justify_end().child(
                            div().max_w(px(PANEL_W * 0.8)).px(crate::theme::SP_2_5).py(crate::theme::SP_1_5)
                                .rounded(crate::theme::R_MD).bg(rgb(theme.bg[2])).child(text.clone())));
                    }
                    TurnItem::AssistantMessage { text } => {
                        if tools > 0 {
                            column = column.child(note(format!("ツール {tools} 件")));
                            tools = 0;
                        }
                        column = column.child(div().child(text.clone()));
                    }
                    TurnItem::Error { message, .. } => {
                        column = column.child(div().text_size(crate::theme::TEXT_XS).text_color(rgb(theme.danger)).child(message.clone()));
                    }
                    TurnItem::Command { .. } | TurnItem::FileChange { .. } | TurnItem::McpCall { .. }
                    | TurnItem::OtherTool { .. } => tools += 1,
                    _ => {}
                }
            }
            if tools > 0 {
                column = column.child(note(format!("ツール {tools} 件")));
            }
        }
        if self.side.waiting_approval() {
            column = column.child(div().flex().items_center().gap(crate::theme::SP_2)
                .child(note("許可を待っている".into()))
                .child(crate::ui::compact_button("side-session-approve", "最大化して答える", ButtonVariant::Secondary, false, true, theme)
                    .on_click(cx.listener(|root, _: &ClickEvent, window, cx| {
                        root.last_error = root.maximize_side_session().err();
                        root.ensure_focus(cx).focus(window);
                        cx.notify();
                    }))));
        } else if self.side.busy() {
            column = column.child(note("考え中…".into()));
        }
        column.children(self.side.error.clone().map(|error| div().text_size(crate::theme::TEXT_XS)
            .text_color(rgb(theme.danger)).child(error)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fake_root() -> RootView {
        let mut root = RootView::new();
        root.live = LivePanel::fake(hisyocode_core::agent::FakeScript::new("side-native"));
        root.live.refresh();
        root
    }

    #[test]
    fn side_session_starts_a_real_thread_and_maximizes_into_it() {
        let mut root = fake_root();
        root.dispatch("side.toggle").unwrap();
        assert!(root.side.open);
        assert_eq!(root.focus, Focus::Side);
        assert_eq!(root.input_target(), Some(InputField::Side));
        assert!(root.side.provider.is_some());

        root.type_text("調べて");
        assert_eq!(root.side.draft, "調べて");
        root.handle_key("enter").unwrap();
        assert!(root.side.draft.is_empty());
        let key = root.side.key().expect("thread started");

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        while !root.side.session.as_ref().is_some_and(|session| session.turns.iter()
            .flat_map(|turn| &turn.items)
            .any(|item| matches!(item, TurnItem::UserMessage { text } if text == "調べて")))
        {
            assert!(std::time::Instant::now() < deadline, "side transcript never showed the prompt");
            std::thread::sleep(std::time::Duration::from_millis(20));
            root.drive_side_session();
        }

        root.maximize_side_session().unwrap();
        assert!(!root.side.open);
        assert_eq!(root.selected_key(), Some(key));
    }

    #[test]
    fn main_messages_and_drafts_flow_into_the_side_session() {
        let mut root = fake_root();
        root.pass_to_side_session("ここを設定してください\n手順は2つ");
        assert!(root.side.open);
        assert_eq!(root.side.draft, "> ここを設定してください\n> 手順は2つ\n\n");

        root.close_side_session();
        root.composer.set_draft("別の AI でやって");
        root.dispatch("side.sendDraft").unwrap();
        assert!(root.side.open);
        assert!(root.composer.draft.is_empty());
        assert!(root.side.key().is_some());
    }

    #[test]
    fn escape_closes_the_side_session_and_returns_to_the_composer() {
        let mut root = fake_root();
        root.open_side_session();
        root.handle_key("escape").unwrap();
        assert!(!root.side.open);
        assert_eq!(root.focus, Focus::Composer);
    }

    #[test]
    fn escape_in_the_side_session_keeps_the_new_thread_open() {
        let mut root = fake_root();
        root.open_new_thread().unwrap();
        root.open_side_session();
        root.handle_key("escape").unwrap();
        assert!(!root.side.open);
        assert!(root.new_thread.open);
    }

    #[gpui::test]
    fn launcher_opens_the_floating_panel(cx: &mut gpui::TestAppContext) {
        let (view, cx) = cx.add_window_view(|_, _| fake_root());
        cx.simulate_resize(gpui::size(px(1200.), px(800.)));
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        let launcher = cx.debug_bounds("side-session-launcher").expect("launcher drawn");
        assert!(launcher.origin.x > px(1100.) && launcher.origin.y > px(700.), "{launcher:?}");
        assert!(cx.debug_bounds("side-session-panel").is_none());
        cx.simulate_click(launcher.center(), gpui::Modifiers::none());
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        assert!(view.read_with(cx, |root, _| root.side.open));
        let panel = cx.debug_bounds("side-session-panel").expect("panel drawn");
        assert!(panel.right() <= px(1200.) && panel.bottom() < launcher.top(), "{panel:?}");
    }
}
