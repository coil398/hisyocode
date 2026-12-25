use super::root_regions::WindowWidths;
use super::*;

const SPLIT_LABEL: &str = "会話を横に並べて見る";
const FULL_LABEL: &str = "全幅に戻す";
const WINDOW_LABEL: &str = "別ウィンドウで開く";
const SWAP_LABEL: &str = "左右の会話を入れ替える";
const RETURN_LABEL: &str = "元のウィンドウへ戻す";
const NOT_FOUND: &str = "指定された会話が見つかりませんでした";
const DIVIDER: f32 = 6.;
const MIN_PANE_WIDTH: f32 = 180.;

#[derive(Default)]
pub(super) struct ConversationWindows {
    split: Option<gpui::Entity<RootView>>,
    width: std::cell::Cell<gpui::Pixels>,
    split_key: Option<ThreadKey>,
    companion_active: bool,
    primary_on_right: bool,
    ratio: Option<f32>,
    drag: Option<(gpui::Pixels, f32, f32)>,
    picking: bool,
    main_window: Option<gpui::AnyWindowHandle>,
    requests: Vec<(String, Option<ThreadKey>)>,
    palette_input: Option<PaletteConversationAction>,
    detached: Vec<(ThreadKey, gpui::WindowHandle<RootView>)>,
}

struct PaletteConversationAction {
    key: ThreadKey,
    command: String,
    queue_send_action: Option<QueueSendAction>,
    argument: Option<String>,
}

pub(super) struct Companion {
    owner: gpui::WeakEntity<RootView>,
    key: ThreadKey,
    detached: bool,
    draft: PromptStash,
    history_request: Option<HistoryVersion>,
    main_closed: Option<gpui::Subscription>,
    local_plan: Option<session_list::TranscriptPlan>,
    approval_key: Option<(ThreadKey, String, usize)>,
    supervisor: Option<hisyocode_core::agent::Supervisor>,
    queue_waiting: bool,
    inputs: Vec<ConversationInput>,
}

impl ConversationWindows {
    pub(super) fn reset_active(&mut self) {
        self.companion_active = false;
    }

    pub(super) fn cancel_pick(&mut self) {
        self.picking = false;
    }

    fn left_width(&self, available: f32) -> f32 {
        let min_width = MIN_PANE_WIDTH.min(available * 0.5);
        (available * self.ratio.unwrap_or(0.5)).clamp(min_width, available - min_width)
    }
}

impl RootView {
    pub(super) fn conversation_split_shown(&self) -> bool {
        self.conversations.split.is_some()
            && self.displayed_key().is_some()
            && !self.file_preview_visible()
            && !self.settings.open
            && !self.usage_page.open
            && !self.fullscreen_terminal()
    }

    pub(super) fn companion_owns_focus(&self) -> bool {
        self.conversation_split_shown()
            && self.conversations.companion_active
            && !self.palette.open
            && self.pending_confirm.is_none()
            && self.focus == Focus::Composer
    }

    pub(super) fn restore_companion_focus(&self, window: &mut Window, cx: &Context<Self>) {
        if !self.companion_owns_focus()
            || !self
                .focus_handle
                .as_ref()
                .is_some_and(|focus| focus.is_focused(window))
        {
            return;
        }
        if let Some(focus) = self
            .conversations
            .split
            .as_ref()
            .and_then(|pane| pane.read(cx).focus_handle.clone())
        {
            focus.focus(window);
        }
    }

    pub(super) fn capture_conversation_shortcut(
        &mut self,
        stroke: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if !self.conversation_split_shown() || self.palette.open {
            return false;
        }
        if self.composer_menu == Some(ComposerMenu::Approval)
            && self.companion_owns_focus()
            && self.composer_menu_key(stroke)
        {
            cx.notify();
            return true;
        }
        let Some(command) = self.lookup_key(stroke) else {
            return false;
        };
        if command == "conversation.focus" {
            self.conversations.main_window = Some(window.window_handle());
            self.focus_conversation(!self.conversations.companion_active, cx);
        } else if command == "palette.open" && self.companion_owns_focus() {
            let _ = self.dispatch(&command);
            self.ensure_focus(cx).focus(window);
        } else {
            return false;
        }
        cx.notify();
        true
    }

    fn split_widths(&self, widths: &WindowWidths) -> (f32, f32) {
        let available = (widths.conversation - DIVIDER).max(0.);
        let left = self.conversations.left_width(available);
        (left, available - left)
    }

    pub(super) fn conversation_content_width(&self, widths: &WindowWidths) -> f32 {
        if !self.conversation_split_shown() {
            return widths.content;
        }
        let (left, right) = self.split_widths(widths);
        let width = if self.conversations.primary_on_right {
            right
        } else {
            left
        };
        (width - f32::from(crate::theme::SP_4 * 2.) - 2.).clamp(0., widths.content)
    }

    pub(super) fn drag_conversation_divider(&mut self, event: &gpui::MouseMoveEvent) -> bool {
        let Some((start, ratio, width)) = self.conversations.drag else {
            return false;
        };
        self.conversations.ratio =
            Some((ratio + f32::from(event.position.x - start) / width).clamp(0.25, 0.75));
        true
    }

    pub(super) fn finish_conversation_drag(&mut self) {
        self.conversations.drag = None;
    }

    pub(super) fn render_conversation_pair(
        &self,
        primary: gpui::Div,
        widths: &WindowWidths,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let Some(pane) = self
            .conversations
            .split
            .as_ref()
            .filter(|_| self.conversation_split_shown())
        else {
            return primary.into_any_element();
        };
        let (left, right) = self.split_widths(widths);
        let secondary_width = if self.conversations.primary_on_right {
            left
        } else {
            right
        };
        self.conversations.width.set(px(secondary_width));
        let theme = Theme::current();
        let active = self.conversations.companion_active;
        let primary = primary
            .id("conversation-primary")
            .debug_selector(|| "conversation-primary".into())
            .overflow_hidden()
            .border_1()
            .border_color(rgb(if active { theme.line } else { theme.ring }))
            .capture_any_mouse_down(cx.listener(|root, _, window, cx| {
                if root.conversations.companion_active {
                    root.conversations.companion_active = false;
                    root.ensure_focus(cx).focus(window);
                    cx.notify();
                }
            }));
        let secondary = div()
            .id("conversation-secondary")
            .debug_selector(|| "conversation-secondary".into())
            .w(px(secondary_width))
            .min_w_0()
            .h_full()
            .flex_shrink_0()
            .overflow_hidden()
            .border_1()
            .border_color(rgb(if active { theme.ring } else { theme.line }))
            .child(pane.clone());
        let available = (left + right).max(1.);
        let divider = div()
            .id("conversation-divider")
            .debug_selector(|| "conversation-divider".into())
            .w(px(DIVIDER))
            .h_full()
            .flex_shrink_0()
            .flex()
            .justify_center()
            .cursor(gpui::CursorStyle::ResizeLeftRight)
            .tooltip(crate::theme::tooltip(self.label("会話の幅を調整")))
            .child(div().w(px(1.)).h_full().bg(rgb(theme.line)))
            .on_mouse_down(
                gpui::MouseButton::Left,
                cx.listener(move |root, event: &gpui::MouseDownEvent, _, cx| {
                    let ratio = root.conversations.left_width(available) / available;
                    root.conversations.drag = Some((event.position.x, ratio, available));
                    cx.stop_propagation();
                }),
            );
        let row = div().flex().flex_1().h_full().min_w_0();
        if self.conversations.primary_on_right {
            row.child(secondary).child(divider).child(primary)
        } else {
            row.child(primary).child(divider).child(secondary)
        }
        .into_any_element()
    }

    pub(super) fn conversation_buttons(
        &self,
        key: Option<&ThreadKey>,
        split: bool,
        theme: Theme,
        cx: &mut Context<Self>,
    ) -> Vec<gpui::Stateful<gpui::Div>> {
        let Some(key) = key.filter(|key| !key.0.starts_with("hermes:")) else {
            return Vec::new();
        };
        let mut commands = vec![("conversation.window", WINDOW_LABEL, Icon::ExternalLink)];
        if split {
            commands.push(("conversation.full", FULL_LABEL, Icon::Maximize2));
            commands.push(("conversation.swap", SWAP_LABEL, Icon::ArrowUpDown));
        } else {
            commands.push(("conversation.split", SPLIT_LABEL, Icon::Columns2));
        }
        commands
            .into_iter()
            .map(|(command, label, icon)| {
                let companion = self.companion.as_ref().map(|pane| pane.owner.clone());
                let explicit = matches!(command, "conversation.window" | "conversation.full")
                    .then(|| key.clone());
                crate::ui::icon_button(
                    command,
                    icon,
                    self.label(label),
                    ButtonVariant::Ghost,
                    false,
                    true,
                    theme,
                )
                .debug_selector(move || format!("header-{command}").into())
                .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                    if let Some(owner) = companion.clone() {
                        let key = explicit.clone();
                        cx.defer(move |cx| {
                            let _ = owner.update(cx, |root, cx| {
                                root.last_error = root.change_conversation(command, key, cx).err();
                                cx.notify();
                            });
                        });
                    } else {
                        root.last_error =
                            root.request_conversation(command, explicit.clone()).err();
                        cx.notify();
                    }
                }))
            })
            .collect()
    }

    fn conversation_exists(&self, key: &ThreadKey) -> bool {
        !hisyocode_core::threads::is_deleted(self.sidebar.store.threads.get(key))
            && (self.list.index_of(key).is_some() || self.remote_conversation(key).is_some())
    }

    pub(super) fn remote_conversation(&self, key: &ThreadKey) -> Option<(&RemotePanel, &ThreadId)> {
        self.remotes.iter().find_map(|remote| {
            let id = key
                .0
                .strip_prefix('@')?
                .strip_prefix(&remote.remote.id)?
                .strip_prefix(':')?;
            let thread = remote.panel.thread_info(id)?;
            (remote.key(&thread.thread_id) == *key).then_some((remote, &thread.thread_id))
        })
    }

    pub(super) fn request_conversation(
        &mut self,
        command: &str,
        key: Option<ThreadKey>,
    ) -> Result<(), String> {
        if command == "conversation.split" && key.is_none() {
            let selected = self.displayed_key().ok_or(NOT_FOUND)?;
            if !self.conversation_exists(&selected) {
                return Err(NOT_FOUND.into());
            }
            self.dispatch_inner("palette.searchThreads")?;
            self.conversations.picking = true;
        } else {
            self.conversations.requests.push((command.into(), key));
        }
        Ok(())
    }

    pub(super) fn select_conversation_in_sidebar(&mut self, key: &ThreadKey) -> bool {
        if self.conversation_split_shown() && self.conversations.split_key.as_ref() == Some(key) {
            self.conversations
                .requests
                .push(("conversation.activate".into(), None));
            true
        } else {
            self.conversations.companion_active = false;
            false
        }
    }

    pub(super) fn select_sidebar_conversation(&mut self, key: &ThreadKey) {
        if !self.select_conversation_in_sidebar(key) {
            self.select_key(key);
            self.focus = Focus::List;
        }
    }

    pub(super) fn pick_split_conversation(&mut self, key: &ThreadKey) -> bool {
        if !std::mem::take(&mut self.conversations.picking) {
            return false;
        }
        self.conversations
            .requests
            .push(("conversation.split".into(), Some(key.clone())));
        true
    }

    pub(super) fn dispatch_palette_conversation(
        &mut self,
        key: Option<ThreadKey>,
        command: &str,
        shown: Option<QueueSendAction>,
        argument: Option<String>,
    ) -> Result<(), String> {
        if let Some(key) = key.filter(|_| is_conversation_command(command)) {
            if command.starts_with("conversation.") && command != "conversation.split" {
                return self.request_conversation(command, Some(key));
            }
            if self.displayed_key().as_ref() != Some(&key) {
                if command == "thread.delete" {
                    return self.delete_keys(&[key]);
                }
                self.conversations.palette_input = Some(PaletteConversationAction {
                    key,
                    command: command.into(),
                    queue_send_action: shown,
                    argument,
                });
                return Ok(());
            }
        }
        self.dispatch_with_queue_action(command, shown)
    }

    pub(super) fn palette_conversation_pending(&self) -> bool {
        self.conversations.palette_input.is_some()
    }

    pub(super) fn conversation_queue_action(&self, cx: &App) -> QueueSendAction {
        let pane = self
            .conversations
            .split
            .as_ref()
            .filter(|_| self.palette.conversation.as_ref() == self.conversations.split_key.as_ref())
            .map_or(self, |pane| pane.read(cx));
        pane.selected_queue_item()
            .ok()
            .and_then(|item| pane.queue_send_plan(item).ok())
            .map_or(QueueSendAction::Send, |(action, _)| action)
    }

    fn apply_palette_conversation(
        &mut self,
        action: PaletteConversationAction,
        cx: &mut Context<Self>,
    ) -> Result<(), String> {
        let key = &action.key;
        let command = action.command.as_str();
        let shown = action.queue_send_action;
        if !self.conversation_exists(key) {
            return Err(NOT_FOUND.into());
        }
        if self.conversations.split_key.as_ref() == Some(key) {
            let pane = self
                .conversations
                .split
                .clone()
                .expect("split conversation");
            if is_pane_command(command) || command == window_capture_ui::COMMAND {
                pane.update(cx, |pane, cx| {
                    let _ = pane.dispatch_with_queue_action(command, shown);
                    cx.notify();
                });
                return Ok(());
            }

            // Dialogs and view-wide commands operate on the primary view.
            let pane_state = pane.read(cx);
            let composer_state = (command.starts_with("composer.") || command == "diff.insertComments").then(|| {
                (
                    pane_state.conversation_prompt(),
                    pane_state.composer.reply.clone(),
                    pane_state.queue_selected.clone(),
                    pane_state.queue_editing.clone(),
                )
            });
            if let Some(draft) = pane_state.unshared_conversation_draft() {
                self.save_conversation_draft(key, draft);
            }
            let previous = self.displayed_key();
            self.select_key(key);
            if let Some((draft, reply, queue_selected, queue_editing)) = composer_state {
                self.composer.swap_draft(draft);
                self.composer.reply = reply;
                self.queue_selected = queue_selected;
                self.queue_editing = queue_editing;
                self.reset_composer_input();
            }
            self.conversations.split = previous
                .as_ref()
                .map(|key| self.new_companion(key.clone(), false, cx));
            self.conversations.split_key = previous;
            self.conversations.primary_on_right = !self.conversations.primary_on_right;
        } else {
            self.select_key(key);
        }
        self.marked.clear();
        if let Some(argument) = action.argument {
            let generation = self.palette.generation;
            let previous = std::mem::replace(&mut self.palette.query, argument);
            let result = self.dispatch_with_queue_action(command, shown);
            if self.palette.generation == generation {
                self.palette.query = previous;
            }
            result?;
        } else {
            self.dispatch_with_queue_action(command, shown)?;
        }
        if matches!(command, "thread.copyRef" | "thread.copyLink") {
            self.write_thread_copy_to_clipboard(cx);
        }
        Ok(())
    }

    pub(super) fn run_conversation_requests(&mut self, window: &Window, cx: &mut Context<Self>) {
        self.conversations.main_window = Some(window.window_handle());
        if let Some(action) = self.conversations.palette_input.take() {
            self.last_error = self.apply_palette_conversation(action, cx).err();
        }
        self.drop_missing_conversations(cx);
        if self.conversations.requests.is_empty() {
            return;
        }
        let handle = window.window_handle();
        let owner = cx.weak_entity();
        let requests = std::mem::take(&mut self.conversations.requests);
        cx.defer(move |cx| {
            let _ = owner.update(cx, |root, cx| {
                root.conversations.main_window = Some(handle);
                for (command, key) in requests {
                    root.last_error = root.change_conversation(&command, key, cx).err();
                }
                cx.notify();
            });
        });
    }

    pub(super) fn active_conversation_key(&self) -> Option<ThreadKey> {
        if self.conversation_split_shown() && self.conversations.companion_active {
            self.conversations
                .split_key
                .clone()
                .or_else(|| self.displayed_key())
        } else {
            self.displayed_key()
        }
    }

    fn change_conversation(
        &mut self,
        command: &str,
        key: Option<ThreadKey>,
        cx: &mut Context<Self>,
    ) -> Result<(), String> {
        let selected = key.or_else(|| self.active_conversation_key());
        match command {
            "conversation.split" => {
                let key = selected
                    .filter(|key| self.conversation_exists(key))
                    .ok_or(NOT_FOUND)?;
                if self.displayed_key().is_none() {
                    self.select_key(&key);
                    self.show_conversation();
                    return self.request_conversation(command, None);
                }
                if self.displayed_key().as_ref() == Some(&key) {
                    return self.request_conversation(command, None);
                }
                self.show_conversation();
                if self.conversations.split_key.as_ref() != Some(&key) {
                    if let Some(pane) = self.conversations.split.clone() {
                        self.save_unshared_pane_draft(&pane, cx);
                    }
                    self.conversations.split = Some(self.new_companion(key.clone(), false, cx));
                    self.conversations.split_key = Some(key);
                }
                self.focus_conversation(true, cx);
            }
            "conversation.full" => {
                if let Some(pane) = self.conversations.split.clone() {
                    self.save_unshared_pane_draft(&pane, cx);
                }
                self.close_conversation_split();
                if let Some(key) = selected {
                    self.select_key(&key);
                }
                self.show_conversation();
                self.focus_conversation(false, cx);
            }
            "conversation.swap" => {
                if self.conversations.split.is_some() {
                    self.conversations.primary_on_right = !self.conversations.primary_on_right;
                }
            }
            "conversation.activate" => self.focus_conversation(true, cx),
            "conversation.focus" => {
                if self.conversations.split.is_some() {
                    self.focus_conversation(!self.conversations.companion_active, cx);
                }
            }
            "conversation.window" => {
                let key = selected
                    .filter(|key| self.conversation_exists(key))
                    .ok_or(NOT_FOUND)?;
                if let Some(pane) = self.conversations.split.clone() {
                    self.save_unshared_pane_draft(&pane, cx);
                }
                self.open_conversation_window(key.clone(), cx)?;
                if self.conversation_split_shown() {
                    let split = self.conversations.split_key.clone();
                    if split.as_ref() == Some(&key) {
                        self.close_conversation_split();
                        self.focus_conversation(false, cx);
                    } else if self.displayed_key().as_ref() == Some(&key) {
                        self.close_conversation_split();
                        if let Some(other) = split {
                            self.select_key(&other);
                        }
                        self.focus_conversation(false, cx);
                    }
                }
            }
            _ => unreachable!("conversation command"),
        }
        Ok(())
    }

    fn close_conversation_split(&mut self) {
        self.conversations.split = None;
        self.conversations.split_key = None;
        self.conversations.companion_active = false;
        self.conversations.primary_on_right = false;
        self.conversations.drag = None;
    }

    fn focus_conversation(&mut self, companion: bool, cx: &mut Context<Self>) {
        self.conversations.companion_active = companion;
        self.focus_composer();
        let focus = if companion {
            self.conversations.split.as_ref().map(|pane| {
                pane.update(cx, |pane, cx| {
                    pane.focus_composer();
                    cx.notify();
                    pane.ensure_focus(cx)
                })
            })
        } else {
            Some(self.ensure_focus(cx))
        };
        if let (Some(window), Some(focus)) = (self.conversations.main_window, focus) {
            cx.defer(move |cx| {
                let _ = window.update(cx, |_, window, _| focus.focus(window));
            });
        }
    }

    fn new_companion(
        &self,
        key: ThreadKey,
        detached: bool,
        cx: &mut Context<Self>,
    ) -> gpui::Entity<Self> {
        let owner = cx.entity();
        cx.new(|cx| {
            let mut fill = crate::fill::FillState::default();
            fill.prefs = self.fill.prefs.clone();
            let theme = if self.settings.light {
                crate::settings::ThemeMode::Light
            } else {
                crate::settings::ThemeMode::Dark
            };
            let settings = Settings::from_startup(
                crate::settings::default_pairing_file(),
                (theme, self.settings.theme_preset),
                Vec::new(),
                Default::default(),
            );
            let mut pane = Self::with_startup(Vec::new(), fill, settings);
            pane.companion = Some(Companion {
                owner: owner.downgrade(),
                key,
                detached,
                draft: PromptStash::default(),
                history_request: None,
                main_closed: None,
                local_plan: None,
                approval_key: None,
                supervisor: None,
                queue_waiting: false,
                inputs: Vec::new(),
            });
            let request = pane.sync_conversation(self);
            pane.load_conversation_history(request, cx);
            cx.observe(&owner, |pane, owner, cx| {
                let request = pane.sync_conversation(owner.read(cx));
                pane.load_conversation_history(request, cx);
                cx.notify();
            })
            .detach();
            pane
        })
    }

    fn open_conversation_window(
        &mut self,
        key: ThreadKey,
        cx: &mut Context<Self>,
    ) -> Result<(), String> {
        let pane = self.new_companion(key.clone(), true, cx);
        let owner = cx.entity();
        let main = self.conversations.main_window;
        let options = WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(Bounds::centered(
                None,
                size(px(760.), px(640.)),
                cx,
            ))),
            window_min_size: Some(size(px(320.), px(320.))),
            titlebar: Some(TitlebarOptions {
                title: Some(hisyocode_core::app_name().into()),
                ..Default::default()
            }),
            ..Default::default()
        };
        let window_key = key.clone();
        let handle = cx
            .open_window(options, {
                let pane = pane.clone();
                let owner = owner.downgrade();
                move |window, cx| {
                    let view = pane.downgrade();
                    window.on_window_should_close(cx, move |_, cx| {
                        Self::save_and_return_conversation(
                            &view,
                            owner.clone(),
                            main,
                            key.clone(),
                            cx,
                        );
                        true
                    });
                    pane
                }
            })
            .map_err(|error| format!("別ウィンドウを開けませんでした: {error}"))?;
        self.conversations.detached.push((window_key, handle));
        if let Some(main) = main {
            // Keep the owner alive until the close event can save the detached drafts.
            let subscription = cx.on_window_closed(move |cx| {
                if !cx.windows().contains(&main) {
                    let owner = owner.clone();
                    cx.defer(move |cx| {
                        owner.update(cx, |root, cx| root.close_conversation_windows(cx))
                    });
                }
            });
            pane.update(cx, |pane, _| {
                pane.companion.as_mut().unwrap().main_closed = Some(subscription)
            });
        }
        Ok(())
    }

    fn collect_conversation_drafts(&mut self, cx: &App) {
        if let Some(pane) = self.conversations.split.clone() {
            self.save_unshared_pane_draft(&pane, cx);
        }
        for (_, handle) in self.conversations.detached.clone() {
            if let Ok(pane) = handle.read(cx) {
                if let Some(draft) = pane.unshared_conversation_draft() {
                    self.save_conversation_draft(&pane.companion.as_ref().unwrap().key, draft);
                }
            }
        }
    }

    pub(super) fn flush_conversation_drafts(&mut self, cx: &App) -> super::thread_drafts::DraftFlush {
        self.collect_conversation_drafts(cx);
        self.take_draft_flush()
    }

    fn close_conversation_windows(&mut self, cx: &mut Context<Self>) {
        self.collect_conversation_drafts(cx);
        for (_, handle) in std::mem::take(&mut self.conversations.detached) {
            let _ = handle.update(cx, |_, window, cx| {
                window.remove_window();
                cx.notify();
            });
        }
        self.persist_thread_drafts();
        self.close_conversation_split();
    }

    pub(super) fn open_conversations_changed(&self, previous: &SessionList, changed: &BTreeSet<ThreadKey>) -> bool {
        self.conversations.split_key.iter()
            .chain(self.conversations.detached.iter().map(|(key, _)| key))
            .any(|key| {
                [key, self.active_switch_key(key)].into_iter().any(|key| {
                    changed.contains(key)
                        || (previous.index_of(key).is_some() && self.list.index_of(key).is_none())
                })
            })
    }

    fn drop_missing_conversations(&mut self, cx: &mut Context<Self>) {
        if self
            .conversations
            .split_key
            .as_ref()
            .is_some_and(|key| !self.conversation_exists(key))
        {
            if let Some(pane) = self.conversations.split.clone() {
                self.save_unshared_pane_draft(&pane, cx);
            }
            self.close_conversation_split();
        }
        let windows = cx.windows();
        for (key, handle) in std::mem::take(&mut self.conversations.detached) {
            if !windows.contains(&handle.into()) {
                continue;
            }
            if self.conversation_exists(&key) {
                self.conversations.detached.push((key, handle));
            } else {
                if let Ok(Some(draft)) =
                    handle.read_with(cx, |pane, _| pane.unshared_conversation_draft())
                {
                    self.save_conversation_draft(&key, draft);
                }
                // 別窓の破棄は現在の描画を抜けてから実行する。
                cx.defer(move |cx| {
                    let _ = handle.update(cx, |_, window, _| window.remove_window());
                });
            }
        }
    }

    fn save_unshared_pane_draft(&mut self, pane: &gpui::Entity<Self>, cx: &App) {
        let pane = pane.read(cx);
        if let Some(draft) = pane.unshared_conversation_draft() {
            self.save_conversation_draft(&pane.companion.as_ref().unwrap().key, draft);
        }
    }

    fn save_and_return_conversation(
        pane: &gpui::WeakEntity<Self>,
        owner: gpui::WeakEntity<Self>,
        main: Option<gpui::AnyWindowHandle>,
        key: ThreadKey,
        cx: &mut App,
    ) {
        if let Some(draft) = pane
            .upgrade()
            .and_then(|pane| pane.read(cx).unshared_conversation_draft())
        {
            let draft_key = key.clone();
            let owner = owner.clone();
            cx.defer(move |cx| {
                let _ = owner.update(cx, |root, _| {
                    root.save_conversation_draft(&draft_key, draft);
                    root.persist_thread_drafts();
                });
            });
        }
        Self::return_conversation(owner, main, key, cx);
    }

    fn return_conversation(
        owner: gpui::WeakEntity<Self>,
        main: Option<gpui::AnyWindowHandle>,
        key: ThreadKey,
        cx: &mut App,
    ) {
        cx.defer(move |cx| {
            let _ = owner.update(cx, |root, cx| {
                if root.conversation_exists(&key) {
                    root.last_error = root
                        .change_conversation("conversation.full", Some(key), cx)
                        .err();
                }
                cx.notify();
            });
            if let Some(main) = main {
                let _ = main.update(cx, |_, window, _| window.activate_window());
            }
        });
    }

    pub(super) fn conversation_supervisor(&self) -> Option<hisyocode_core::agent::Supervisor> {
        self.companion.as_ref().map_or_else(|| self.live.supervisor_handle(), |pane| pane.supervisor.as_ref().map(hisyocode_core::agent::Supervisor::handle))
    }

    pub(super) fn conversation_queue_waiting(&self, key: &ThreadKey) -> bool {
        self.companion.as_ref().map_or_else(
            || self.thread_send_pending(key) || self.refresh.reconnecting.contains_key(key)
                || self.fresh_launch_waiting(key),
            |pane| pane.queue_waiting,
        )
    }

    fn sync_conversation(&mut self, owner: &Self) -> Option<ConversationHistory> {
        let mut request = None;
        let was_secret = self.composer_secret() || self.text_input.composer_secret.get();
        let pane = self.companion.as_mut().unwrap();
        let key = pane.key.clone();
        pane.supervisor = owner.conversation_supervisor();
        pane.queue_waiting = owner.conversation_queue_waiting(&key);
        self.fill.prefs = owner.fill.prefs.clone();
        self.app_control.controller = owner.app_control.controller.clone();
        self.thread_errors = owner
            .thread_errors
            .get(&key)
            .map(|error| (key.clone(), error.clone()))
            .into_iter()
            .collect();
        self.queue = owner.queue.clone();
        self.approval_answers = owner.approval_answers.clone();
        self.input_answers = owner.input_answers.clone();
        self.input_choices = owner.input_choices.clone();
        self.live.providers = owner.live.providers.clone();
        self.live.threads = owner.live.threads.clone();
        self.live.pending = owner.live.pending.clone();
        if let Some((remote, thread)) = owner.remote_conversation(&key) {
            self.remote_selected = Some((remote.remote.id.clone(), thread.clone()));
            if self.remotes.is_empty() {
                self.remotes.push(RemotePanel::new(remote.remote.clone()));
            }
            self.remotes[0].sync_conversation(remote, thread);
        } else if let Some(session) = owner
            .list
            .selected_session()
            .filter(|session| ThreadKey::of(session) == key)
            .or_else(|| owner.sidebar_session(&key))
        {
            self.remote_selected = None;
            let active = owner.active_switch_key(&key).clone();
            let chain = owner.provider_switch.store.chains.get(&key);
            let previous = self.provider_switch.store.chains.remove(&key);
            if let Some(chain) = chain {
                self.provider_switch
                    .store
                    .chains
                    .insert(key.clone(), chain.clone());
            }
            let switched = chain.filter(|chain| chain.segments.len() > 1);
            let load = owner.owned_history_target(session);
            let version = HistoryVersion(owner.refresh.revision, switched.cloned(), load.is_some());
            let active_session = (active != key).then(|| owner.sidebar_session(&active)).flatten();
            let memory_changed = load.is_none() && (self.list.selected_session() != Some(session)
                || self.sidebar_session(&active).filter(|_| active != key) != active_session);
            let reload = self.companion.as_ref().unwrap().history_request.as_ref() != Some(&version);
            let update = self.list.selected.is_none()
                || memory_changed
                || (switched.is_some() && reload)
                || previous.as_ref() != chain;
            let snapshots = if switched.is_some() && (update || (load.is_some() && reload)) {
                owner.provider_switch_snapshots(switched.unwrap())
            } else {
                Vec::new()
            };
            if update {
                self.list = if owner.list.is_opened_external(&key) {
                    let mut list = SessionList::new(Vec::new());
                    list.open_external(session.clone());
                    list
                } else {
                    let mut rows = vec![session.clone()];
                    rows.extend(active_session.cloned());
                    SessionList::new(rows)
                };
                self.list.select(self.list.index_of(&key).unwrap());
                if let Some(chain) = switched {
                    let (composed, attributions) = provider_switch_ui::compose_switch_history(
                        session,
                        Some(chain),
                        &snapshots,
                        |_| None,
                    );
                    self.set_companion_switch_history(
                        chain.clone(),
                        version.0,
                        composed,
                        attributions,
                    );
                } else {
                    self.clear_companion_switch_history();
                }
                self.local_conversation_plan(session_list::TranscriptPlan::prepare(
                    self.transcript_session().unwrap(),
                    None,
                ));
            }
            if reload {
                self.companion.as_mut().unwrap().history_request = Some(version.clone());
                if let Some(home) = load {
                    request = Some(ConversationHistory {
                        version,
                        home: home.to_path_buf(),
                        anchor: session.clone(),
                        snapshots,
                        supervisor: owner.live.supervisor_handle(),
                    });
                }
            }
        }
        let approval = self
            .current_input_position()
            .map(|(key, id, index, _)| (key, id, index));
        let secret = self.composer_secret();
        let pane = self.companion.as_mut().unwrap();
        if pane.approval_key != approval && (was_secret || secret) {
            self.clear_secret_input();
            self.reset_composer_input();
            self.companion.as_mut().unwrap().draft = PromptStash::default();
        }
        let pane = self.companion.as_mut().unwrap();
        self.text_input.composer_secret.set(secret);
        pane.approval_key = approval;
        if let Some(edit) = &mut self.queue_editing {
            if !edit.previous_was_secret {
                edit.previous = owner.conversation_draft(&key);
            }
        } else if !secret {
            let incoming = owner.conversation_draft(&key);
            let tracked = &self.companion.as_ref().unwrap().draft;
            if self.composer.draft == tracked.draft
                && self.composer.attachments == tracked.attachments
                && (self.composer.draft != incoming.draft
                    || self.composer.attachments != incoming.attachments)
            {
                self.composer.swap_draft(incoming);
                self.composer.reply = owner.conversation_reply(&key).cloned();
                self.reset_composer_input();
                self.companion.as_mut().unwrap().draft = self.conversation_prompt();
            }
        }
        request
    }

    fn local_conversation_plan(&mut self, plan: session_list::TranscriptPlan) {
        self.companion.as_mut().unwrap().local_plan = Some(plan);
    }

    pub(super) fn companion_transcript_plan(&self) -> Option<&session_list::TranscriptPlan> {
        self.companion.as_ref()?.local_plan.as_ref()
    }

    fn load_conversation_history(
        &self,
        request: Option<ConversationHistory>,
        cx: &mut Context<Self>,
    ) {
        let Some(ConversationHistory {
            version,
            home,
            anchor,
            snapshots,
            supervisor,
        }) = request
        else {
            return;
        };
        cx.spawn(async move |this, cx| {
            let chain = version.1.clone();
            let detail = cx
                .background_executor()
                .spawn(async move {
                    let (session, attributions) = if let Some(chain) = chain.as_ref() {
                        provider_switch_ui::compose_switch_history(
                            &anchor,
                            Some(chain),
                            &snapshots,
                            |key| {
                                provider_switch_ui::load_switch_segment(
                                    &home,
                                    supervisor.as_ref(),
                                    key,
                                )
                            },
                        )
                    } else {
                        (
                            session_list::load_thread(&home, &anchor.id.0, supervisor.as_ref())?,
                            Vec::new(),
                        )
                    };
                    let plan = session_list::TranscriptPlan::prepare(&session, None);
                    Some((session, plan, chain, attributions))
                })
                .await;
            let _ = this.update(cx, |pane, cx| {
                if pane.companion.as_ref().unwrap().history_request.as_ref() == Some(&version) {
                    if let Some((session, plan, chain, attributions)) = detail {
                        if let Some(chain) = chain {
                            pane.set_companion_switch_history(
                                chain,
                                version.0,
                                session,
                                attributions,
                            );
                        } else {
                            pane.list.set_detail(session);
                        }
                        pane.local_conversation_plan(plan);
                    }
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// Borrow the operation target for the duration of a synchronous dispatch.
    /// Background jobs keep the ThreadKey or provider thread ID they receive here.
    fn dispatch_to_conversation(
        &mut self,
        key: &ThreadKey,
        composer: Composer,
        queue_selected: Option<String>,
        mut queue_editing: Option<QueueEdit>,
        action: ConversationInput,
    ) -> (
        Composer,
        Option<String>,
        Option<QueueEdit>,
        Result<(), String>,
    ) {
        if !self.conversation_exists(key) {
            return (
                composer,
                queue_selected,
                queue_editing,
                Err(NOT_FOUND.into()),
            );
        }
        if let Some(edit) = queue_editing.as_mut().filter(|edit| !edit.previous_was_secret) {
            edit.previous = self.conversation_draft(key);
        }
        self.claim_thread_draft();
        let remote = self
            .remote_conversation(key)
            .map(|(remote, thread)| (remote.remote.id.clone(), thread.clone()));
        let local = self.list.index_of(key);
        let remote_before = std::mem::replace(&mut self.remote_selected, remote);
        let local_before = std::mem::replace(&mut self.list.selected, local);
        let live_before = self.live.selected_thread;
        let hermes = self.hermes.selected.take();
        let plugin = self.plugins.selected.take();
        let fresh = std::mem::take(&mut self.new_thread.open);
        let composer_before = std::mem::replace(&mut self.composer, composer);
        let queue_before = std::mem::replace(&mut self.queue_selected, queue_selected);
        let edit_before = std::mem::replace(&mut self.queue_editing, queue_editing);
        let text_input = std::mem::take(&mut self.text_input);
        let secret_before = self.secret_question.clone();
        let focus_before = self.focus;
        self.focus = Focus::Composer;
        if !self.desktop_services
            && self.remote_selected.is_none()
            && matches!(
                action,
                ConversationInput::Approval(..) | ConversationInput::Send(..)
            )
        {
            self.live.refresh();
        }
        let secret = self.composer_secret();
        let stale = match &action {
            ConversationInput::Approval(_, target) => {
                target.is_none() || *target != self.conversation_approval_target()
            }
            ConversationInput::Send(target) => *target != self.conversation_approval_target(),
            _ => false,
        };
        use hisyocode_core::agent::prompt::{AppSlash, AppSlashRoute};
        let reopen_new = fresh && matches!(action, ConversationInput::Send(_)) && matches!(
            self.app_slash_route(), Some(AppSlashRoute::App(AppSlash::New, _))
        );
        let mut result = match action {
            _ if stale => Err("質問または承認の要求が変わりました".into()),
            ConversationInput::Send(_) if reopen_new => {
                self.composer.take_sent().map(|_| ())
            }
            ConversationInput::Send(_) => self.send_composer_prompt(true),
            ConversationInput::Approval(command, _) => {
                self.dispatch_with_queue_action(&command, None)
            }
            ConversationInput::Command(command, _)
                if matches!(command.as_str(), "thread.interrupt" | "thread.stop") =>
            {
                self.control_thread_only(command == "thread.stop")
            }
            ConversationInput::Queue(command, shown, selected) => {
                if selected
                    .as_ref()
                    .is_some_and(|id| !self.queue_items().iter().any(|item| &item.id == id))
                    && !matches!(
                        command.as_str(),
                        "queue.hold" | "queue.resume" | "queue.applyEdit"
                    )
                {
                    Err("キューに項目がありません".into())
                } else {
                    self.queue_selected = selected;
                    self.dispatch_with_queue_action(&command, shown)
                }
            }
            ConversationInput::Command(command, shown) => {
                self.dispatch_with_queue_action(&command, shown)
            }
            ConversationInput::Option(id, question, option) => {
                self.choose_input_option(&id, question, option)
            }
            ConversationInput::Enqueue => self.enqueue_conversation_draft(),
        };
        let opened_new = result.is_ok() && self.new_thread.open;
        let mut composer = std::mem::replace(&mut self.composer, composer_before);
        let queue_selected = std::mem::replace(&mut self.queue_selected, queue_before);
        self.text_input = text_input;
        let queue_editing = std::mem::replace(&mut self.queue_editing, edit_before);
        self.secret_question = secret_before;
        self.focus = focus_before;
        self.new_thread.open = fresh;
        self.plugins.selected = plugin;
        self.hermes.selected = hermes;
        self.live.selected_thread = live_before;
        self.list.selected = local_before;
        self.remote_selected = remote_before;
        if opened_new {
            let previous = self.displayed_key().map(|key| {
                let draft = self.conversation_draft(&key);
                (key, draft)
            });
            self.cancel_queue_edit();
            self.new_thread.open = true;
            composer.set_prompt_stashes(self.composer.take_prompt_stashes());
            let pane_composer = self.new_thread.previous_composer.take().unwrap_or_else(Composer::new);
            self.new_thread.previous_composer = Some(std::mem::replace(&mut self.composer, composer));
            composer = pane_composer;
            if let Some((key, draft)) = previous {
                self.save_conversation_draft(&key, draft);
            }
            self.focus_composer();
            self.reset_composer_input();
        } else if reopen_new && result.is_ok() {
            result = self.open_new_thread();
        }
        if !secret && !stale && queue_editing.is_none() {
            self.save_conversation_draft(key, PromptStash {
                draft: composer.draft.clone(),
                attachments: composer.attachments.clone(),
            });
            self.persist_thread_drafts();
        }
        (composer, queue_selected, queue_editing, result)
    }

    pub(super) fn enqueue_conversation_draft(&mut self) -> Result<(), String> {
        if !self.composer_has_prompt() || self.composer_answers_question() {
            return Ok(());
        }
        let text = self.composer.prompt_text();
        let images = self.composer_images()?;
        self.enqueue_draft(&text, images).map(|_| ())
    }

    pub(crate) fn new_thread_from_transcript(&mut self, text: &str, cx: &mut Context<Self>) -> Result<(), String> {
        let Some(pane) = &self.companion else {
            return self.open_new_thread_from_message(text);
        };
        let owner = pane.owner.clone();
        let key = pane.key.clone();
        let detached = pane.detached;
        let open = self.new_thread_from_message(text)?;
        cx.defer(move |cx| {
            let main = owner.update(cx, |root, cx| {
                root.last_error = if root.conversation_exists(&key) {
                    open(root).err()
                } else {
                    Some(NOT_FOUND.into())
                };
                cx.notify();
                root.conversations.main_window.filter(|_| detached && root.last_error.is_none())
            });
            if let Ok(Some(main)) = main {
                let _ = main.update(cx, |_, window, _| window.activate_window());
            }
        });
        Ok(())
    }

    fn submit_companion_input(&mut self, action: ConversationInput, cx: &mut Context<Self>) {
        let pane = self.companion.as_ref().unwrap();
        let owner = pane.owner.clone();
        let key = pane.key.clone();
        let entity = cx.weak_entity();
        cx.defer(move |cx| {
            let Some(entity) = entity.upgrade() else {
                return;
            };
            let pane = entity.read(cx);
            let mut composer = pane.composer.clone();
            let unchanged = pane.unshared_conversation_draft().is_none();
            let queue_selected = pane.queue_selected.clone();
            let queue_editing = pane.queue_editing.clone();
            let result = owner.update(cx, |root, cx| {
                if matches!(action, ConversationInput::Send(None)) && unchanged && queue_editing.is_none()
                    && root.remote_conversation(&key).is_some()
                {
                    let shared = root.conversation_draft(&key);
                    if shared.draft != composer.draft || shared.attachments != composer.attachments {
                        composer.swap_draft(shared);
                        composer.reply = root.conversation_reply(&key).cloned();
                        return (composer, queue_selected, queue_editing, Ok(()));
                    }
                }
                let result = root.dispatch_to_conversation(
                    &key,
                    composer,
                    queue_selected,
                    queue_editing,
                    action,
                );
                cx.notify();
                result
            });
            entity.update(cx, |pane, cx| {
                match result {
                    Ok((composer, queue_selected, queue_editing, result)) => {
                        pane.composer = composer;
                        if queue_editing.is_none() && !pane.composer_secret() {
                            pane.companion.as_mut().unwrap().draft = pane.conversation_prompt();
                        }
                        pane.queue_selected = queue_selected;
                        pane.queue_editing = queue_editing;
                        pane.last_error = result.err();
                        pane.reset_composer_input();
                    }
                    Err(_) => pane.last_error = Some(NOT_FOUND.into()),
                }
                cx.notify();
            });
        });
    }

    pub(super) fn conversation_approval_target(&self) -> Option<ApprovalTarget> {
        let (owner, request) = if let Some((remote, thread)) = self.selected_remote() {
            (remote.key(thread), self.remote_approvals().next()?)
        } else {
            let (owner, request) = self.local_approvals().next()?;
            (ThreadKey(owner.0.clone()), request)
        };
        let question = self
            .current_input_position()
            .map(|(_, _, question, _)| question);
        Some(ApprovalTarget {
            owner,
            call_id: request.id.clone(),
            question,
        })
    }

    pub(super) fn dispatch_companion_approval(
        &mut self,
        command: &str,
        target: Option<ApprovalTarget>,
    ) -> bool {
        if let Some(pane) = &mut self.companion {
            pane.inputs
                .push(ConversationInput::Approval(command.into(), target));
            return true;
        }
        false
    }

    pub(super) fn queue_companion_send(&mut self, target: Option<ApprovalTarget>) {
        self.companion.as_mut().unwrap().inputs.push(ConversationInput::Send(target));
    }

    fn send_companion_when_ready(&mut self, target: Option<ApprovalTarget>) {
        self.window_picker = None;
        if !self.defer_send_for_attachments_to("composer.send", target.clone()) {
            self.queue_companion_send(target);
        }
    }

    pub(super) fn dispatch_companion(
        &mut self,
        command: &str,
        shown: Option<QueueSendAction>,
    ) -> bool {
        if self.companion.is_none() || !is_pane_command(command) {
            return false;
        }
        if command.starts_with("approval.") {
            return self.dispatch_companion_approval(command, self.conversation_approval_target());
        }
        if command == "composer.send" {
            let target = self.conversation_approval_target();
            self.send_companion_when_ready(target);
            return true;
        }
        let action = if command.starts_with("queue.") {
            ConversationInput::Queue(command.into(), shown, self.queue_selected.clone())
        } else {
            ConversationInput::Command(command.into(), shown)
        };
        self.companion.as_mut().unwrap().inputs.push(action);
        true
    }

    pub(super) fn choose_companion_option(
        &mut self,
        id: &str,
        question: usize,
        option: usize,
    ) -> bool {
        if let Some(pane) = &mut self.companion {
            pane.inputs
                .push(ConversationInput::Option(id.to_owned(), question, option));
            true
        } else {
            false
        }
    }

    fn conversation_prompt(&self) -> PromptStash {
        PromptStash {
            draft: self.composer.draft.clone(),
            attachments: self.composer.attachments.clone(),
        }
    }

    fn unshared_conversation_draft(&self) -> Option<PromptStash> {
        let tracked = &self.companion.as_ref()?.draft;
        if self.composer_secret()
            || self.text_input.composer_secret.get()
            || self.queue_editing.is_some()
        {
            return None;
        }
        let draft = self.conversation_prompt();
        (&draft != tracked).then_some(draft)
    }

    fn persist_companion_input(&mut self, cx: &mut Context<Self>) {
        let draft = self.unshared_conversation_draft();
        let pane = self.companion.as_mut().unwrap();
        if let Some(draft) = draft {
            pane.draft = draft.clone();
            let key = pane.key.clone();
            let owner = pane.owner.clone();
            cx.defer(move |cx| {
                let _ = owner.update(cx, |root, cx| {
                    root.save_conversation_draft(&key, draft);
                    root.persist_thread_drafts();
                    cx.notify();
                });
            });
        }
        for action in std::mem::take(&mut pane.inputs) {
            self.submit_companion_input(action, cx);
        }
    }

    pub(super) fn render_companion(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        self.persist_companion_input(cx);
        self.drive_window_picker(cx);
        let pane = self.companion.as_ref().unwrap();
        let detached = pane.detached;
        let owner = pane.owner.clone();
        let key = pane.key.clone();
        let theme = Theme::current();
        if detached {
            self.palette.refresh_pane_commands(self.fill.prefs.language, |command| {
                is_pane_command(command) || matches!(command, window_capture_ui::COMMAND | app_control_ui::TAKE)
            });
        }
        let focus = self.ensure_focus(cx);
        if detached && window.focused(cx).is_none() {
            focus.focus(window);
        }
        self.sync_text_input(window, cx);
        if detached {
            window.set_rem_size(crate::theme::text_rem_size(self.fill.prefs.text_size));
        }
        let width = if detached {
            window.viewport_size().width
        } else {
            owner.upgrade().map_or(px(0.), |owner| {
                owner.read(cx).conversations.width.get() - px(2.)
            })
        };
        let width = (width - crate::theme::SP_4 * 2.).max(px(0.));
        let (title, status) = self.window_title_parts();
        if detached {
            self.set_window_title(window, title.as_deref(), status);
        }
        self.text_input.composer_secret.set(self.composer_secret());
        let shown_approval = self.conversation_approval_target();
        let controls = div()
            .flex()
            .flex_wrap()
            .items_center()
            .justify_end()
            .gap_1()
            .when(!self.composer_secret(), |bar| bar.child(self.window_capture_button(cx)))
            .when(detached, |bar| bar.children(self.app_control_toggle(theme, cx)))
            .child(
                crate::ui::compact_button(
                    "companion-interrupt",
                    self.label("中断"),
                    ButtonVariant::Ghost,
                    false,
                    true,
                    theme,
                )
                .debug_selector(|| "companion-interrupt".into())
                .on_click(cx.listener(|root, _: &ClickEvent, _, cx| {
                    root.submit_companion_input(
                        ConversationInput::Command("thread.interrupt".into(), None),
                        cx,
                    );
                })),
            )
            .when(!self.composer_answers_question(), |bar| {
                bar.child(
                    crate::ui::compact_button(
                        "companion-enqueue",
                        self.label("キューに追加"),
                        ButtonVariant::Ghost,
                        false,
                        true,
                        theme,
                    )
                    .debug_selector(|| "companion-enqueue".into())
                    .on_click(cx.listener(|root, _: &ClickEvent, _, cx| {
                        root.submit_companion_input(ConversationInput::Enqueue, cx);
                    })),
                )
            })
            .child(
                crate::ui::compact_button(
                    "companion-send",
                    self.label("送信"),
                    ButtonVariant::Primary,
                    false,
                    true,
                    theme,
                )
                .debug_selector(|| "companion-send".into())
                .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                    root.send_companion_when_ready(shown_approval.clone());
                    cx.notify();
                })),
            );
        let editor = self.composer.element(
            &self.text_input,
            controls.into_any_element(),
            self.render_window_picker(cx),
            width,
            focus.is_focused(window) && window.is_window_active(),
            self.label(if self.composer_answers_question() {
                "ほかの答えを入力"
            } else {
                "指示を入力"
            }),
            self.fill.prefs.composer_wysiwyg,
            self.fill.prefs.language,
            window,
            cx,
        );
        let header = div()
            .flex()
            .items_center()
            .gap_1()
            .px(crate::theme::SP_3)
            .child(
                crate::theme::single_line(title.unwrap_or_else(|| key.0.clone()))
                    .flex_1()
                    .min_w_0(),
            )
            .when_some(status, |header, status| {
                header.child(session_list::status_badge_label(
                    status,
                    self.label(status.label()),
                    theme,
                ))
            })
            .when(detached, |header| {
                header.child(
                    crate::ui::icon_button(
                        "conversation-return",
                        Icon::Minimize2,
                        self.label(RETURN_LABEL),
                        ButtonVariant::Ghost,
                        false,
                        true,
                        theme,
                    )
                    .debug_selector(|| "conversation-return".into())
                    .on_click({
                        let key = key.clone();
                        let owner = owner.clone();
                        let view = cx.weak_entity();
                        move |_, window, cx| {
                            let main = owner
                                .upgrade()
                                .and_then(|owner| owner.read(cx).conversations.main_window);
                            Self::save_and_return_conversation(
                                &view,
                                owner.clone(),
                                main,
                                key.clone(),
                                cx,
                            );
                            window.remove_window();
                        }
                    }),
                )
            })
            .when(!detached, |header| {
                header.children(self.conversation_buttons(Some(&key), true, theme, cx))
            });
        let detail = self.render_detail(width, cx);
        div()
            .id("conversation-companion")
            .debug_selector(|| "conversation-companion".into())
            .track_focus(&focus)
            .key_context("hisyocode")
            .size_full()
            .min_w_0()
            .min_h_0()
            .flex()
            .flex_col()
            .text_size(crate::theme::TEXT_SM)
            .text_color(rgb(theme.fg[0]))
            .bg(rgb(theme.bg[1]))
            .capture_any_mouse_down(cx.listener(
                move |pane, event: &gpui::MouseDownEvent, window, cx| {
                    if event.button != gpui::MouseButton::Left {
                        return;
                    }
                    if !detached {
                        let owner = owner.clone();
                        cx.defer(move |cx| {
                            let _ = owner.update(cx, |root, cx| {
                                root.conversations.companion_active = true;
                                root.focus_composer();
                                cx.notify();
                            });
                        });
                    }
                    pane.ensure_focus(cx).focus(window);
                    cx.notify();
                },
            ))
            .on_key_up(cx.listener(|pane, event: &gpui::KeyUpEvent, _, _| {
                if matches!(event.keystroke.key.as_str(), "enter" | "escape") {
                    pane.ime_cancel_key_up();
                }
            }))
            .on_key_down(cx.listener(move |pane, event: &KeyDownEvent, window, cx| {
                let stroke = keystroke_label(&event.keystroke);
                if pane.take_app_control_key(&stroke) {
                    cx.stop_propagation();
                    cx.notify();
                    return;
                }
                let printable = event
                    .keystroke
                    .key_char
                    .as_deref()
                    .is_some_and(|text| !text.chars().any(char::is_control));
                pane.reset_text_caret();
                let handled = if pane.ime_commit_key(&event.keystroke.key, cx) {
                    true
                } else if pane.is_composing() {
                    !printable
                } else if pane.window_picker_key(&stroke, cx) || pane.on_text_edit_key(&stroke, window, cx) {
                    true
                } else if pane.palette.open
                    && matches!(stroke.as_str(), "up" | "down" | "enter" | "escape" | "backspace")
                {
                    pane.handle_key(&stroke).is_ok()
                } else if !pane.palette.open && pane.composer_menu_key(&stroke) {
                    true
                } else {
                    match stroke.as_str() {
                        "enter" | "shift-enter"
                            if !pane.palette.open
                                && (stroke == "shift-enter") == pane.fill.prefs.shift_enter_sends =>
                        {
                            if !event.is_held {
                                let _ = pane.dispatch("composer.send");
                            }
                            true
                        }
                        "enter" | "shift-enter" if !pane.palette.open => {
                            pane.type_text("\n");
                            true
                        }
                        "escape" if !pane.palette.open && pane.queue_editing.is_some() => {
                            pane.cancel_queue_edit();
                            true
                        }
                        _ => pane
                            .lookup_key(&stroke)
                            .is_some_and(|command| {
                                if command == window_capture_ui::COMMAND || detached && command == "palette.open" {
                                    let _ = pane.dispatch(&command);
                                    true
                                } else {
                                    pane.dispatch_companion(&command, None)
                                }
                            }),
                    }
                };
                if handled || !printable {
                    cx.stop_propagation();
                }
                cx.notify();
            }))
            .child(header)
            .child(detail)
            .when(!self.showing_external_thread(), |pane| {
                pane.child(
                    div()
                        .flex()
                        .flex_col()
                        .flex_shrink_0()
                        .min_h_0()
                        .w(width)
                        .mx_auto()
                        .pb(crate::theme::SP_4)
                        .child(
                            div()
                                .id("companion-dock")
                                .min_h_0()
                                .max_h(window.viewport_size().height * 0.35)
                                .overflow_y_scroll()
                                .child(self.render_queue(cx))
                                .child(self.render_composer_notices(width, cx))
                                .child(self.render_approval_dock(cx)),
                        )
                        .child(editor),
                )
            })
            .child(self.text_mouse_capture(cx))
            .children(self.render_context_menu(cx))
            .when(detached && self.palette.open, |pane| pane.child(self.render_palette_layer(window, cx)))
            .into_any_element()
    }
}

#[derive(Clone, PartialEq, Eq)]
struct HistoryVersion(u64, Option<hisyocode_core::provider_switch::SwitchChain>, bool);

struct ConversationHistory {
    version: HistoryVersion,
    home: std::path::PathBuf,
    anchor: Session,
    snapshots: Vec<Option<Session>>,
    supervisor: Option<hisyocode_core::agent::Supervisor>,
}

fn is_conversation_command(command: &str) -> bool {
    let family = command.split_once('.').map(|(family, _)| family);
    matches!(
        family,
        Some(
            "conversation"
                | "composer"
                | "approval"
                | "queue"
                | "detail"
                | "find"
                | "side"
                | "thread"
                | "plan"
        )
    ) && !matches!(
        command,
        "thread.new"
            | "thread.importTerminal"
            | "thread.prev"
            | "thread.next"
            | "thread.nextAttention"
            | "thread.markAllRead"
            | "thread.back"
            | "thread.forward"
            | "thread.undo"
    ) || matches!(
        command,
        "prompt.use"
            | "diff.sendComments"
            | "diff.insertComments"
            | "diff.clearComments"
            | "worktree.archive"
            | "worktree.showArchivedDiff"
            | "worktree.restore"
            | "worktree.openSetupError"
    )
}

fn is_pane_command(command: &str) -> bool {
    matches!(
        command,
        "composer.send"
            | "thread.interrupt"
            | "thread.stop"
            | "approval.answer"
            | "approval.allow"
            | "approval.always"
            | "approval.deny"
            | "queue.hold"
            | "queue.resume"
            | "queue.sendNow"
            | "queue.applyEdit"
            | "queue.edit"
            | "queue.remove"
            | "queue.moveUp"
            | "queue.moveDown"
    )
}

#[derive(Clone, PartialEq, Eq)]
pub(super) struct ApprovalTarget {
    owner: ThreadKey,
    call_id: String,
    question: Option<usize>,
}

enum ConversationInput {
    Command(String, Option<QueueSendAction>),
    Queue(String, Option<QueueSendAction>, Option<String>),
    Send(Option<ApprovalTarget>),
    Approval(String, Option<ApprovalTarget>),
    Option(String, usize, usize),
    Enqueue,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::root::tests::session;
    use gpui::{Modifiers, MouseButton, TestAppContext, VisualTestContext, point};
    use hisyocode_core::agent::{AgentEvent, FakeRule, FakeScript};
    use hisyocode_core::session::PermissionMode;

    fn draw(cx: &mut VisualTestContext) {
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        cx.run_until_parked();
        cx.update(crate::ui_diagnostics::draw_for_bounds);
    }

    fn click(cx: &mut VisualTestContext, selector: &'static str) {
        let bounds = cx
            .debug_bounds(selector)
            .unwrap_or_else(|| panic!("missing {selector}"));
        cx.simulate_click(bounds.center(), Modifiers::default());
        draw(cx);
    }

    #[gpui::test]
    fn split_layout_focus_swap_resize_and_restore(cx: &mut TestAppContext) {
        let (view, cx) = cx.add_window_view(|_, _| {
            let mut root = RootView::with_sessions(vec![
                session("first", "First", TurnStatus::Completed),
                session("second", "Second", TurnStatus::Completed),
            ]);
            root.list.select(0);
            root
        });
        cx.simulate_resize(size(px(1280.), px(800.)));
        draw(cx);
        let sidebar = cx.debug_bounds("thread-codex/first").unwrap();
        let composer = cx.debug_bounds("composer").unwrap();
        let second = ThreadKey("codex/second".into());
        let row = cx.debug_bounds("thread-codex/second").unwrap().center();
        cx.simulate_mouse_down(row, MouseButton::Right, Modifiers::default());
        cx.simulate_mouse_up(row, MouseButton::Right, Modifiers::default());
        draw(cx);
        click(cx, "conversation.split");
        let primary = cx.debug_bounds("conversation-primary").unwrap();
        let companion = cx.debug_bounds("conversation-secondary").unwrap();
        let divider = cx.debug_bounds("conversation-divider").unwrap();
        assert!(primary.right() <= divider.left() && divider.right() <= companion.left());
        assert_eq!(cx.debug_bounds("thread-codex/first"), Some(sidebar));
        assert!(view.read_with(cx, |root, _| root.conversations.companion_active));
        cx.simulate_keystrokes("f6");
        draw(cx);
        assert!(!view.read_with(cx, |root, _| root.conversations.companion_active));
        click(cx, "conversation-companion");
        assert!(view.read_with(cx, |root, _| root.conversations.companion_active));
        let start = divider.center();
        let end = point(start.x + px(100.), start.y);
        cx.simulate_mouse_down(start, MouseButton::Left, Modifiers::default());
        cx.simulate_mouse_move(end, MouseButton::Left, Modifiers::default());
        cx.simulate_mouse_up(end, MouseButton::Left, Modifiers::default());
        draw(cx);
        let expanded = cx.debug_bounds("conversation-primary").unwrap();
        assert!(expanded.size.width > primary.size.width + px(90.));
        view.update(cx, |root, cx| {
            root.dispatch("conversation.swap").unwrap();
            cx.notify();
        });
        draw(cx);
        assert!(
            cx.debug_bounds("conversation-secondary").unwrap().right()
                < cx.debug_bounds("conversation-primary").unwrap().left()
        );
        view.update(cx, |root, cx| {
            root.dispatch("conversation.full").unwrap();
            cx.notify();
        });
        draw(cx);
        assert_eq!(
            view.read_with(cx, |root, _| root.displayed_key()),
            Some(second)
        );
        assert!(view.read_with(cx, |root, _| root.conversations.split.is_none()));
        assert_eq!(cx.debug_bounds("composer"), Some(composer));
    }

    #[gpui::test]
    fn split_and_detached_windows_send_and_approve_their_own_threads(cx: &mut TestAppContext) {
        let mut script = FakeScript::new("conversation");
        for (prompt, id) in [
            ("first prompt", "first-approval"),
            ("second prompt", "second-approval"),
            ("window prompt", "window-approval"),
        ] {
            script.rules.push(FakeRule {
                text: prompt.into(),
                events: vec![
                    AgentEvent::Approval {
                        request: ApprovalRequest {
                            id: id.into(),
                            turn_id: "turn".into(),
                            item_id: None,
                            kind: ApprovalKind::Other { summary: id.into() },
                            detail: None,
                            reason: None,
                            diff: None,
                        },
                    },
                    AgentEvent::ApprovalResolved {
                        approval_id: id.into(),
                        decision: None,
                    },
                ],
            });
        }
        let mut live = LivePanel::fake(script);
        live.cwd = "/tmp/example".into();
        let left = live.start().unwrap();
        let right = live.start().unwrap();
        let sessions = vec![
            session(&left.0, "Left", TurnStatus::Completed),
            session(&right.0, "Right", TurnStatus::Completed),
        ];
        let left_key = ThreadKey::of(&sessions[0]);
        let right_key = ThreadKey::of(&sessions[1]);
        let main = cx.add_window(|_, _| {
            let mut root = RootView::with_sessions(sessions);
            root.live = live;
            root.list.select(0);
            root
        });
        let view = main.root(cx).unwrap();
        let main_cx = VisualTestContext::from_window(*main, cx).into_mut();
        view.update(main_cx, |root, cx| {
            root.request_conversation("conversation.split", Some(right_key.clone()))
                .unwrap();
            cx.notify();
        });
        draw(main_cx);
        let companion =
            view.read_with(main_cx, |root, _| root.conversations.split.clone().unwrap());
        main_cx.simulate_input("second prompt");
        draw(main_cx);
        assert_eq!(
            companion.read_with(main_cx, |pane, _| pane.composer.draft.clone()),
            "second prompt"
        );
        click(main_cx, "companion-send");
        click(main_cx, "conversation-primary");
        main_cx.simulate_input("first prompt");
        draw(main_cx);
        assert_eq!(
            view.read_with(main_cx, |root, _| root.displayed_key()),
            Some(left_key)
        );
        click(main_cx, "composer-send");
        wait_for_approvals(
            &view,
            main_cx,
            &[(&left, "first-approval"), (&right, "second-approval")],
        );
        assert_eq!(
            companion.read_with(main_cx, |pane, _| pane
                .local_approvals()
                .next()
                .unwrap()
                .0
                .clone()),
            right
        );
        click(main_cx, "conversation-companion");
        main_cx.simulate_keystrokes("ctrl-k");
        view.update(main_cx, |root, cx| {
            assert!(root.palette.open);
            root.palette.items =
                crate::palette::collect_with("今回だけ許可", &[], 0, None, |_| None);
            assert_eq!(root.palette.selected_item().unwrap().id, "approval.allow");
            root.handle_key("enter").unwrap();
            cx.notify();
        });
        draw(main_cx);
        wait_for_approvals(&view, main_cx, &[(&left, "first-approval")]);
        view.update(main_cx, |root, cx| {
            root.dispatch("approval.allow").unwrap();
            cx.notify();
        });
        wait_for_approvals(&view, main_cx, &[]);
        view.update(main_cx, |root, cx| {
            root.request_conversation("conversation.window", Some(right_key.clone()))
                .unwrap();
            cx.notify();
        });
        draw(main_cx);
        let detached = cx
            .windows()
            .into_iter()
            .find(|window| window != &*main)
            .unwrap();
        let detached_view = detached.downcast::<RootView>().unwrap().root(cx).unwrap();
        let detached_cx = VisualTestContext::from_window(detached, cx).into_mut();
        draw(detached_cx);
        assert!(detached_cx.debug_bounds("conversation-companion").is_some());
        assert_eq!(
            detached_view.read_with(detached_cx, |pane, _| pane.displayed_key()),
            Some(right_key.clone())
        );
        view.update(main_cx, |root, cx| {
            root.list.sessions[1].turns[0]
                .items
                .push(TurnItem::AssistantMessage {
                    text: "live update".into(),
                });
            cx.notify();
        });
        assert!(detached_view.read_with(detached_cx, |pane, _| {
            pane.transcript_session().unwrap().turns[0]
                .items
                .iter()
                .any(|item| matches!(item, TurnItem::AssistantMessage { text } if text == "live update"))
        }));
        detached_view.update(detached_cx, |pane, cx| {
            pane.composer.set_draft("window prompt");
            cx.notify();
        });
        draw(detached_cx);
        click(detached_cx, "companion-send");
        wait_for_approvals(&view, main_cx, &[(&right, "window-approval")]);
        draw(detached_cx);
        click(detached_cx, "approval-allow");
        wait_for_approvals(&view, main_cx, &[]);
        let back = detached_cx
            .debug_bounds("conversation-return")
            .unwrap()
            .center();
        detached_cx.simulate_click(back, Modifiers::default());
        draw(main_cx);
        assert!(cx.windows() == vec![*main]);
        assert_eq!(
            view.read_with(main_cx, |root, _| root.displayed_key()),
            Some(right_key)
        );
    }

    fn wait_for_approvals(
        root: &gpui::Entity<RootView>,
        cx: &mut VisualTestContext,
        expected: &[(&ThreadId, &str)],
    ) {
        let stop = Instant::now() + Duration::from_secs(3);
        loop {
            let matched = root.update(cx, |root, cx| {
                root.live.refresh();
                cx.notify();
                root.live.pending.len() == expected.len()
                    && expected.iter().all(|(id, approval)| {
                        root.live
                            .pending
                            .iter()
                            .any(|(owner, request)| owner == *id && request.id == *approval)
                    })
            });
            if matched {
                return;
            }
            assert!(
                Instant::now() < stop,
                "approvals did not match the selected conversations"
            );
            cx.run_until_parked();
            std::thread::yield_now();
        }
    }

    fn remote_rpc_fixture(errors: Vec<Option<&'static str>>) -> (
        String, mpsc::Receiver<hisyocode_server::RpcRequest>, std::thread::JoinHandle<()>,
    ) {
        use std::io::{BufRead, BufReader, Read, Write};
        use std::net::TcpListener;

        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let (requests, received) = mpsc::channel();
        let server = std::thread::spawn(move || {
            listener.set_nonblocking(true).unwrap();
            let deadline = Instant::now() + Duration::from_secs(30);
            for error in errors {
                let mut stream = loop {
                    match listener.accept() {
                        Ok((stream, _)) => {
                            stream.set_nonblocking(false).unwrap();
                            break stream;
                        }
                        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                            assert!(Instant::now() < deadline, "remote RPC did not arrive");
                            std::thread::yield_now();
                        }
                        Err(error) => panic!("{error}"),
                    }
                };
                stream
                    .set_read_timeout(Some(Duration::from_secs(2)))
                    .unwrap();
                let mut reader = BufReader::new(&mut stream);
                let mut length = 0;
                loop {
                    let mut line = String::new();
                    assert!(reader.read_line(&mut line).unwrap() > 0);
                    if line.trim_end().is_empty() {
                        break;
                    }
                    if let Some(value) = line.strip_prefix("Content-Length: ") {
                        length = value.trim().parse::<usize>().unwrap();
                    }
                }
                let mut body = vec![0; length];
                reader.read_exact(&mut body).unwrap();
                let request: hisyocode_server::RpcRequest = serde_json::from_slice(&body).unwrap();
                let response = serde_json::json!({"id": request.id, "body": {}, "error": error}).to_string();
                write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{response}",
                    response.len()
                )
                .unwrap();
                requests.send(request).unwrap();
            }
        });
        (origin, received, server)
    }

    #[gpui::test]
    fn split_remote_question_interrupt_and_queue_use_the_remote_thread(cx: &mut TestAppContext) {
        use hisyocode_core::agent::{InputOption, InputQuestion};
        let (origin, received, server) = remote_rpc_fixture(vec![None; 3]);
        let remote_id = ThreadId("remote-conversation".into());
        let target = ThreadKey("@test:remote-conversation".into());
        let (view, cx) = cx.add_window_view(|_, _| {
            let mut root =
                RootView::with_sessions(vec![session("local", "Local", TurnStatus::Completed)]);
            root.list.select(0);
            let mut remote = RemotePanel::new(Remote {
                id: "test".into(),
                name: "PC".into(),
                origin,
                token: "test".into(),
                routes: Vec::new(),
            });
            remote.state = crate::remote::RemoteState::Connected;
            remote.panel.threads.push(ThreadInfo {
                thread_id: remote_id.clone(),
                parent: None,
                delegated: false,
                provider: ProviderId("claude".into()),
                account_profile: None,
                native_session_id: None,
                status: SessionStatus::WaitingApproval,
                pending_approvals_count: 1,
                started_at_ms: 0,
                location: Location::Native,
                supports_images: false,
                prompt_title: Some("Remote".into()),
                available_commands: None,
                sidebar: None,
            });
            remote.panel.pending.push((
                remote_id.clone(),
                ApprovalRequest {
                    id: "remote-question".into(),
                    turn_id: "turn".into(),
                    item_id: None,
                    kind: ApprovalKind::UserInput {
                        prompt: "Pick one".into(),
                        questions: vec![InputQuestion {
                            id: "answer".into(),
                            header: "Choice".into(),
                            question: "Pick one".into(),
                            options: vec![InputOption {
                                label: "Yes".into(),
                                description: "Confirm".into(),
                            }],
                            is_secret: false,
                            is_other: false,
                            multi_select: false,
                        }],
                    },
                    reason: None,
                    diff: None,
                    detail: None,
                },
            ));
            root.remotes.push(remote);
            root.request_conversation("conversation.split", Some(target.clone()))
                .unwrap();
            root
        });
        draw(cx);
        click(cx, "question-option-0");
        view.update(cx, |root, cx| {
            assert_eq!(root.local_jobs.len(), 1);
            root.drive_local_jobs(cx);
        });
        cx.run_until_parked();
        let answer = received.recv_timeout(Duration::from_secs(3)).unwrap();
        assert_eq!(answer.method, "agent.answerInput");
        assert_eq!(answer.body["threadId"], remote_id.0);
        assert_eq!(answer.body["answers"]["answer"], serde_json::json!(["Yes"]));
        cx.run_until_parked();
        click(cx, "companion-interrupt");
        let interrupt = received.recv_timeout(Duration::from_secs(3)).unwrap();
        assert_eq!(interrupt.method, "agent.interrupt");
        assert_eq!(interrupt.body["threadId"], remote_id.0);
        let pane = view.update(cx, |root, cx| {
            root.remotes[0].panel.pending.clear();
            root.remotes[0].panel.threads[0].status = SessionStatus::Idle;
            cx.notify();
            root.conversations.split.clone().unwrap()
        });
        pane.update(cx, |pane, cx| {
            pane.composer.set_draft("remote queued prompt");
            cx.notify();
        });
        draw(cx);
        click(cx, "companion-enqueue");
        view.update(cx, |root, _| {
            assert_eq!(root.displayed_key(), Some(ThreadKey("codex/local".into())));
            assert_eq!(
                root.queue.threads[&target].items[0].text,
                "remote queued prompt"
            );
            assert!(root.flush_remote_child_queue());
        });
        let send = received.recv_timeout(Duration::from_secs(3)).unwrap();
        assert_eq!(send.method, "agent.sendPrompt");
        assert_eq!(send.body["threadId"], remote_id.0);
        assert_eq!(send.body["parts"][0]["text"], "remote queued prompt");
        server.join().unwrap();
    }

    fn palette_command(root: &mut RootView, command: &str) {
        root.palette.items = crate::palette::collect_with(command, &[], 0, None, |_| None);
        assert_eq!(root.palette.selected_item().unwrap().id, command);
        root.dispatch("confirm").unwrap();
    }

    #[gpui::test]
    fn palette_uses_the_conversation_focused_at_open_for_send_and_delete(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let mut script = FakeScript::new("palette");
        for (text, id) in [("keep left", "left-send"), ("send right", "right-send")] {
            script.rules.push(FakeRule {
                text: text.into(),
                events: vec![AgentEvent::Approval {
                    request: question_request(id, false),
                }],
            });
        }
        let mut live = LivePanel::fake(script);
        live.cwd = dir.path().display().to_string();
        let left = live.start().unwrap();
        let right = live.start().unwrap();
        let rows = [
            session(&left.0, "Left", TurnStatus::Completed),
            session(&right.0, "Right", TurnStatus::Completed),
        ];
        let [a, b] = rows.each_ref().map(ThreadKey::of);
        let (view, cx) = cx.add_window_view(|_, cx| {
            let mut root = RootView::with_sessions(rows.to_vec());
            root.live = live;
            root.select_key(&a);
            root.composer.set_draft("keep left");
            root.change_conversation("conversation.split", Some(b.clone()), cx)
                .unwrap();
            root
        });
        draw(cx);
        view.update(cx, |root, cx| {
            let pane = root.conversations.split.clone().unwrap();
            pane.update(cx, |pane, _| pane.composer.set_draft("send right"));
            root.dispatch("palette.open").unwrap();
            assert_eq!(root.palette.conversation.as_ref(), Some(&b));
            root.conversations.companion_active = false;
            palette_command(root, "composer.sendAndNew");
            let action = root.conversations.palette_input.take().unwrap();
            root.apply_palette_conversation(action, cx).unwrap();
            assert_eq!(root.conversation_draft(&a).draft, "keep left");
            assert!(root.new_thread.open);
        });
        wait_for_approvals(&view, cx, &[(&right, "right-send")]);
        view.update(cx, |root, cx| {
            assert!(
                !root
                    .live
                    .events_since(&left, 0)
                    .unwrap()
                    .events
                    .iter()
                    .any(|event| matches!(
                        event.event,
                        AgentEvent::Item {
                            kind: hisyocode_core::agent::ItemKind::UserMessage,
                            ..
                        }
                    ))
            );
            root.close_new_thread();
            root.close_conversation_split();
            root.select_key(&a);
            root.change_conversation("conversation.split", Some(b.clone()), cx)
                .unwrap();
            root.dispatch("palette.open").unwrap();
            palette_command(root, "thread.rename");
            root.palette.edit_query("Renamed right".into());
            root.conversations.companion_active = false;
            root.dispatch("confirm").unwrap();
            let action = root.conversations.palette_input.take().unwrap();
            root.apply_palette_conversation(action, cx).unwrap();
            assert_eq!(
                root.sidebar.store.threads[&b].title.as_deref(),
                Some("Renamed right")
            );
            assert!(
                root.sidebar
                    .store
                    .threads
                    .get(&a)
                    .is_none_or(|meta| meta.title.is_none())
            );
            root.close_conversation_split();
            root.select_key(&a);
            root.change_conversation("conversation.split", Some(b.clone()), cx)
                .unwrap();
            root.dispatch("palette.open").unwrap();
            root.conversations.companion_active = false;
            palette_command(root, "thread.delete");
            assert!(root.conversation_exists(&a));
            assert!(!root.conversation_exists(&b));
        });
    }

    fn question_request(id: &str, secret: bool) -> ApprovalRequest {
        use hisyocode_core::agent::InputQuestion;
        ApprovalRequest {
            id: id.into(),
            turn_id: "turn".into(),
            item_id: None,
            kind: ApprovalKind::UserInput {
                prompt: "Two questions".into(),
                questions: ["first", "second"]
                    .map(|id| InputQuestion {
                        id: id.into(),
                        header: id.into(),
                        question: "What is the answer?".into(),
                        options: Vec::new(),
                        is_secret: secret,
                        is_other: false,
                        multi_select: false,
                    })
                    .into(),
            },
            reason: None,
            diff: None,
            detail: None,
        }
    }

    fn remote_fixture() -> (RemotePanel, ThreadId, ThreadKey) {
        remote_fixture_at("http://127.0.0.1:9".into())
    }

    fn remote_fixture_at(origin: String) -> (RemotePanel, ThreadId, ThreadKey) {
        let mut remote = RemotePanel::new(Remote {
            id: "remote".into(),
            name: "Other PC".into(),
            origin,
            token: "test".into(),
            routes: Vec::new(),
        });
        remote.state = crate::remote::RemoteState::Connected;
        let id = ThreadId("remote-thread".into());
        remote.panel.threads.push(ThreadInfo {
            thread_id: id.clone(),
            parent: None,
            delegated: false,
            provider: ProviderId("codex".into()),
            account_profile: None,
            native_session_id: None,
            status: SessionStatus::Idle,
            pending_approvals_count: 0,
            started_at_ms: 0,
            location: Location::Native,
            supports_images: false,
            prompt_title: Some("Remote conversation".into()),
            available_commands: None,
            sidebar: None,
        });
        let key = remote.key(&id);
        (remote, id, key)
    }

    #[gpui::test]
    fn delayed_approval_and_typed_answer_require_the_rendered_request_and_question(
        cx: &mut TestAppContext,
    ) {
        let (mut remote, id, key) = remote_fixture();
        remote
            .panel
            .pending
            .push((id.clone(), question_request("shown", false)));
        let root = cx.new(|_| {
            let mut root =
                RootView::with_sessions(vec![session("local", "Local", TurnStatus::Completed)]);
            root.list.select(0);
            root.remotes.push(remote);
            root
        });
        root.update(cx, |root, cx| {
            for detached in [false, true] {
                let pane = root.new_companion(key.clone(), detached, cx);
                let shown = pane.read(cx).conversation_approval_target();
                let draft = || {
                    let mut composer = Composer::new();
                    composer.set_draft("typed answer");
                    composer
                };
                let answer = |root: &mut RootView, action| {
                    root.dispatch_to_conversation(&key, draft(), None, None, action)
                        .3
                };
                root.remotes[0].panel.pending[0].1 = question_request("next", false);
                for action in [
                    ConversationInput::Approval("approval.deny".into(), shown.clone()),
                    ConversationInput::Approval("approval.allow".into(), shown.clone()),
                    ConversationInput::Approval("approval.always".into(), shown.clone()),
                    ConversationInput::Approval("approval.answer".into(), shown.clone()),
                    ConversationInput::Send(shown.clone()),
                ] {
                    assert!(answer(root, action).is_err());
                }
                root.remotes[0].panel.pending[0].1 = question_request("shown", false);
                let answers = (key.clone(), "shown".into());
                root.input_answers
                    .entry(answers.clone())
                    .or_default()
                    .insert("first".into(), vec!["accepted answer".into()]);
                assert!(answer(root, ConversationInput::Send(shown)).is_err());
                assert!(root.local_jobs.is_empty());
                assert_eq!(root.input_answers.remove(&answers).unwrap().len(), 1);
            }
        });
    }

    #[gpui::test]
    fn secret_answer_in_queue_edit_is_excluded_from_saved_drafts(cx: &mut TestAppContext) {
        let home = tempfile::tempdir().unwrap();
        let (mut remote, id, key) = remote_fixture();
        remote.panel.pending.push((id, question_request("secret", true)));
        let root = cx.new(|_| RootView::with_sessions(Vec::new()));
        root.update(cx, |root, _| {
            root.remotes.push(remote);
            root.select_key(&key);
            root.start_draft_store(home.path());
            root.save_conversation_draft(&key, PromptStash {
                draft: "ordinary draft".into(), attachments: vec![],
            });
            root.composer.set_draft("private answer");
            root.queue.enqueue(key.clone(), "queued item", 1).unwrap();
            root.queue_edit().unwrap();
            assert_eq!(root.queue_editing.as_ref().unwrap().previous.draft, "private answer");
            assert_eq!(root.conversation_draft(&key).draft, "ordinary draft");
            drop(root.take_draft_flush());
            let saved = std::fs::read_to_string(home.path().join(".hisyocode/drafts.json")).unwrap();
            assert!(saved.contains("ordinary draft"));
            assert!(!saved.contains("private answer"));
            root.cancel_queue_edit();
            assert_eq!(root.composer.draft, "private answer");
        });
    }

    #[gpui::test]
    fn palette_diff_comments_use_the_opening_conversation(cx: &mut TestAppContext) {
        let home = tempfile::tempdir().unwrap();
        let mut live = LivePanel::fake(FakeScript::new("diff-palette"));
        live.cwd = home.path().display().to_string();
        let left = live.start().unwrap();
        let right = live.start().unwrap();
        let rows = [(&left, "left"), (&right, "right")].map(|(id, name)| {
            let mut row = session(&id.0, name, TurnStatus::Completed);
            let cwd = home.path().join(name);
            std::fs::create_dir(&cwd).unwrap();
            hisyocode_core::diff_comments::add_range(home.path(), &cwd, "file.rs", 1, None, None, None, name).unwrap();
            row.cwd = Some(cwd);
            row
        });
        let [a, b] = rows.each_ref().map(ThreadKey::of);
        let supervisor = live.supervisor_handle().unwrap();
        let (sent, received) = mpsc::channel();
        let subscription = supervisor.subscribe(Arc::new(move |event| {
            if let AgentEvent::Item { kind: hisyocode_core::agent::ItemKind::UserMessage, text, .. } = &event.event {
                sent.send((event.thread_id.clone(), text.clone())).unwrap();
            }
        }));
        let root = cx.new(|_| {
            let mut root = RootView::with_sessions(rows.to_vec());
            root.live = live;
            root.term_base = Some(home.path().to_path_buf());
            root
        });
        root.update(cx, |root, cx| {
            for command in ["diff.insertComments", "diff.sendComments"] {
                root.close_conversation_split();
                root.select_key(&a);
                root.composer.set_draft("main draft");
                root.change_conversation("conversation.split", Some(b.clone()), cx).unwrap();
                root.dispatch("palette.open").unwrap();
                root.conversations.companion_active = false;
                palette_command(root, command);
                let action = root.conversations.palette_input.take().unwrap();
                root.apply_palette_conversation(action, cx).unwrap();
                assert_eq!(root.displayed_key().as_ref(), Some(&b));
                assert_eq!(root.conversation_draft(&a).draft, "main draft");
                assert!(root.composer.draft.contains("right"));
                assert!(!root.composer.draft.contains("left"));
            }
        });
        let (thread, text) = received.recv_timeout(Duration::from_secs(3)).unwrap();
        assert_eq!(thread, right);
        assert!(text.contains("right"));
        assert!(!text.contains("left"));
        assert!(received.try_recv().is_err());
        supervisor.unsubscribe(subscription);
    }

    #[gpui::test]
    fn palette_clears_comments_only_in_the_opening_conversation_folder(cx: &mut TestAppContext) {
        let home = tempfile::tempdir().unwrap();
        let rows = ["left", "right"].map(|name| {
            let mut row = session(name, name, TurnStatus::Completed);
            let cwd = home.path().join(name);
            std::fs::create_dir(&cwd).unwrap();
            hisyocode_core::diff_comments::add_range(home.path(), &cwd, "file.rs", 1, None, None, None, name).unwrap();
            row.cwd = Some(cwd);
            row
        });
        let [left, right] = rows.each_ref().map(ThreadKey::of);
        let view = cx.new(|_| RootView::with_sessions(rows.to_vec()));
        view.update(cx, |root, cx| {
            root.term_base = Some(home.path().to_path_buf());
            root.select_key(&left);
            root.change_conversation("conversation.split", Some(right.clone()), cx).unwrap();
            root.dispatch("palette.open").unwrap();
            root.conversations.companion_active = false;
            palette_command(root, "diff.clearComments");
            let action = root.conversations.palette_input.take().unwrap();
            root.apply_palette_conversation(action, cx).unwrap();
        });
        assert_eq!(hisyocode_core::diff_comments::list(home.path(), &home.path().join("left")).len(), 1);
        assert!(hisyocode_core::diff_comments::list(home.path(), &home.path().join("right")).is_empty());
    }

    #[gpui::test]
    fn slash_permissions_from_a_companion_apply_to_the_opening_conversation(cx: &mut TestAppContext) {
        let (origin, requests, server) = remote_rpc_fixture(vec![None]);
        let (remote, id, key) = remote_fixture_at(origin);
        let (view, cx) = cx.add_window_view(|_, cx| {
            let mut local = session("local", "Local", TurnStatus::Completed);
            local.agent = AgentKind::Claude;
            let mut root = RootView::with_sessions(vec![local]);
            root.list.select(0);
            root.remotes.push(remote);
            root.change_conversation("conversation.split", Some(key.clone()), cx).unwrap();
            root
        });
        cx.simulate_resize(size(px(1280.), px(800.)));
        draw(cx);
        let primary = view.read_with(cx, |root, _| root.displayed_key().unwrap());
        cx.simulate_input("/permissions");
        draw(cx);
        click(cx, "companion-send");
        assert!(cx.debug_bounds("permission-option-2").is_some());
        cx.simulate_keystrokes("down down enter");
        view.update(cx, |root, _| {
            assert!(root.composer_menu.is_none());
            assert_eq!(root.displayed_key().as_ref(), Some(&primary));
            assert_eq!(root.saved_thread_permission(&primary), None);
            assert_eq!(root.saved_thread_permission(&key), Some(PermissionMode::AutoReview));
            root.take_remote_job().unwrap()().unwrap()(root).unwrap();
        });
        let request = requests.recv_timeout(Duration::from_secs(3)).unwrap();
        assert_eq!(request.method, "agent.setPermissionMode");
        assert_eq!(request.body["threadId"], id.0);
        assert_eq!(request.body["mode"], serde_json::json!(PermissionMode::AutoReview));
        server.join().unwrap();
    }

    #[gpui::test]
    fn transcript_new_thread_uses_the_parent_composer_for_split_and_detached_views(cx: &mut TestAppContext) {
        for detached in [false, true] {
            let main = cx.add_window(|_, cx| {
                let mut source = session("quoted", "Quoted", TurnStatus::Completed);
                source.agent = AgentKind::Claude;
                source.cwd = Some("/tmp/quoted-project".into());
                source.turns[0].items.push(hisyocode_core::session::TurnItem::AssistantMessage {
                    text: "Quoted response".into(),
                });
                let key = ThreadKey::of(&source);
                let mut root = RootView::with_sessions(vec![session("main", "Main", TurnStatus::Completed), source]);
                root.list.select(0);
                root.composer.set_draft("main draft");
                if detached {
                    root.request_conversation("conversation.window", Some(key)).unwrap();
                } else {
                    root.change_conversation("conversation.split", Some(key), cx).unwrap();
                }
                root
            });
            let view = main.root(cx).unwrap();
            let main_cx = VisualTestContext::from_window(*main, cx).into_mut();
            main_cx.simulate_resize(size(px(1280.), px(800.)));
            draw(main_cx);
            let pane = view.read_with(main_cx, |root, _| {
                if detached { None } else { root.conversations.split.clone() }
            });
            let click_quote = |cx: &mut VisualTestContext| {
                draw(cx);
                let message = cx.debug_bounds("assistant-message").unwrap();
                cx.simulate_mouse_move(message.center(), None, Modifiers::default());
                draw(cx);
                click(cx, "transcript-new-thread");
            };
            let pane = if let Some(pane) = pane {
                click_quote(main_cx);
                pane
            } else {
                let handle = view.read_with(main_cx, |root, _| root.conversations.detached[0].1);
                let pane = handle.root(cx).unwrap();
                click_quote(VisualTestContext::from_window(*handle, cx).into_mut());
                pane
            };
            draw(main_cx);
            view.update(main_cx, |root, _| {
                assert!(root.new_thread.open);
                assert_eq!(root.new_thread.cwd, "/tmp/quoted-project");
                assert_eq!(root.new_thread.provider.as_ref().unwrap().as_str(), "claude");
                assert_eq!(root.composer.draft, "> Quoted response\n\n");
                root.close_new_thread();
                assert_eq!(root.composer.draft, "main draft");
            });
            pane.read_with(main_cx, |pane, _| {
                assert!(!pane.new_thread.open);
                assert!(pane.composer.draft.is_empty());
            });
        }
    }

    #[gpui::test]
    fn detached_conversation_takes_over_app_control_from_shortcut_and_palette(
        cx: &mut TestAppContext,
    ) {
        let home = tempfile::tempdir().unwrap();
        let (controller, target) = app_control_ui::tests::app_control_fixture(home.path());
        controller.allow(&target).unwrap();
        let conversation = session("detached-takeover", "Detached", TurnStatus::Completed);
        let key = ThreadKey::of(&conversation);
        let owner = cx.new(|_| {
            let mut root = RootView::with_sessions(vec![conversation]);
            root.app_control.controller = Some(controller.clone());
            root
        });
        owner.update(cx, |root, cx| {
            root.open_conversation_window(key, cx).unwrap()
        });
        let window = cx.windows()[0];
        let pane = window.downcast::<RootView>().unwrap().root(cx).unwrap();
        let cx = VisualTestContext::from_window(window, cx).into_mut();
        draw(cx);
        cx.update(|window, cx| assert!(window.focused(cx).is_some()));

        cx.simulate_keystrokes("ctrl-alt-shift-i");
        assert!(controller.preferences().paused);

        controller.set_paused(false).unwrap();
        cx.simulate_keystrokes("ctrl-k");
        draw(cx);
        cx.simulate_input(app_control_ui::TAKE);
        draw(cx);
        pane.read_with(cx, |pane, _| {
            assert_eq!(
                pane.palette.selected_item().unwrap().id,
                app_control_ui::TAKE
            );
        });
        cx.simulate_keystrokes("enter");
        assert!(controller.preferences().paused);
        pane.read_with(cx, |pane, _| assert!(!pane.palette.open));
    }

    #[gpui::test]
    fn detached_palette_blocks_global_shortcuts_and_keeps_search_and_navigation(cx: &mut TestAppContext) {
        let target = session("detached-palette", "Detached", TurnStatus::Completed);
        let key = ThreadKey::of(&target);
        let owner = cx.new(|_| RootView::with_sessions(vec![target]));
        owner.update(cx, |root, cx| root.open_conversation_window(key, cx).unwrap());
        let window = cx.windows()[0];
        let pane = window.downcast::<RootView>().unwrap().root(cx).unwrap();
        let cx = VisualTestContext::from_window(window, cx).into_mut();
        draw(cx);
        cx.simulate_input("keep this draft");
        cx.simulate_keystrokes("ctrl-k");
        draw(cx);
        pane.read_with(cx, |pane, _| {
            assert!(pane.palette.open);
            assert_eq!(pane.composer.draft, "keep this draft");
            assert!(pane.palette.items.len() > 1);
        });

        cx.simulate_keystrokes("ctrl-n ctrl-s ctrl-, down");
        pane.read_with(cx, |pane, _| {
            assert!(pane.palette.open);
            assert_eq!(pane.palette.selected, 1);
            assert_eq!(pane.composer.draft, "keep this draft");
            assert!(!pane.new_thread.open && !pane.settings.open);
            assert!(pane.companion.as_ref().unwrap().inputs.is_empty());
        });
        cx.simulate_keystrokes("up");
        pane.read_with(cx, |pane, _| assert_eq!(pane.palette.selected, 0));
        cx.simulate_input("composer.attachWindow");
        draw(cx);
        pane.read_with(cx, |pane, _| {
            assert_eq!(pane.palette.query, "composer.attachWindow");
            assert_eq!(pane.palette.selected_item().unwrap().id, window_capture_ui::COMMAND);
        });
        cx.simulate_keystrokes("escape");
        pane.read_with(cx, |pane, _| {
            assert!(pane.palette.open);
            assert!(pane.palette.query.is_empty());
        });
        cx.simulate_keystrokes("escape");
        pane.read_with(cx, |pane, _| assert!(!pane.palette.open));

        cx.simulate_keystrokes("ctrl-k");
        draw(cx);
        cx.simulate_input("composer.attachWindow");
        draw(cx);
        cx.simulate_keystrokes("enter");
        pane.read_with(cx, |pane, _| {
            assert!(!pane.palette.open);
            assert!(pane.window_picker.is_some());
            assert_eq!(pane.composer.draft, "keep this draft");
        });
    }

    #[gpui::test]
    fn window_capture_palette_keeps_split_and_detached_drafts_in_their_own_conversations(cx: &mut TestAppContext) {
        let main = session("main-capture", "Main", TurnStatus::Completed);
        let target = session("window-capture", "Other", TurnStatus::Completed);
        let key = ThreadKey::of(&target);
        let owner = cx.new(|_| {
            let mut root = RootView::with_sessions(vec![main, target]);
            root.list.select(0);
            root.composer.set_draft("main draft");
            root
        });
        let split = owner.update(cx, |root, cx| {
            root.change_conversation("conversation.split", Some(key.clone()), cx).unwrap();
            root.dispatch_palette_conversation(Some(key.clone()), window_capture_ui::COMMAND, None, None).unwrap();
            let action = root.conversations.palette_input.take().unwrap();
            root.apply_palette_conversation(action, cx).unwrap();
            assert!(root.window_picker.is_none());
            root.conversations.split.clone().unwrap()
        });
        split.update(cx, |pane, cx| {
            let finish = pane.hold_test_window_capture("split capture");
            finish(pane);
            assert_eq!(pane.composer.draft, "split capture");
            assert!(pane.companion.as_ref().unwrap().inputs.is_empty());
            pane.persist_companion_input(cx);
        });
        cx.run_until_parked();
        let detached = owner.update(cx, |root, cx| {
            assert_eq!(root.composer.draft, "main draft");
            assert_eq!(root.conversation_draft(&key).draft, "split capture");
            root.new_companion(key.clone(), true, cx)
        });
        detached.update(cx, |pane, cx| {
            pane.dispatch("palette.open").unwrap();
            pane.palette.edit_query("composer.attachWindow".into());
            pane.palette.refresh_pane_commands(UiLanguage::En, |command| command == window_capture_ui::COMMAND);
            pane.dispatch("confirm").unwrap();
            let finish = pane.hold_test_window_capture("detached capture");
            finish(pane);
            assert_eq!(pane.composer.draft, "split capture\n\ndetached capture");
            assert!(pane.companion.as_ref().unwrap().inputs.is_empty());
            pane.persist_companion_input(cx);
        });
        cx.run_until_parked();
        owner.read_with(cx, |root, _| {
            assert_eq!(root.composer.draft, "main draft");
            assert_eq!(root.conversation_draft(&key).draft, "split capture\n\ndetached capture");
        });
    }

    #[gpui::test]
    fn companion_attachment_wait_keeps_the_original_question(cx: &mut TestAppContext) {
        let home = tempfile::tempdir().unwrap();
        let path = home.path().join("answer.txt");
        std::fs::write(&path, "attachment").unwrap();
        let (mut remote, id, key) = remote_fixture();
        remote.panel.pending.push((id.clone(), question_request("shown", false)));
        let root = cx.new(|_| {
            let mut root = RootView::with_sessions(Vec::new());
            root.remotes.push(remote);
            root
        });
        for next_call in [false, true] {
            let pane = root.update(cx, |root, cx| {
                root.remotes[0].panel.pending[0].1 = question_request("shown", false);
                root.input_answers.clear();
                root.new_companion(key.clone(), false, cx)
            });
            pane.update(cx, |pane, cx| {
                pane.composer.set_draft("answer to the original question");
                pane.attach_dropped_paths(std::slice::from_ref(&path), cx);
                pane.dispatch("composer.send").unwrap();
                assert!(pane.companion.as_ref().unwrap().inputs.is_empty());
            });
            root.update(cx, |root, cx| {
                if next_call {
                    root.remotes[0].panel.pending[0].1 = question_request("next", false);
                } else {
                    root.input_answers.entry((key.clone(), "shown".into())).or_default()
                        .insert("first".into(), vec!["previous answer".into()]);
                }
                cx.notify();
            });
            cx.run_until_parked();
            pane.update(cx, |pane, cx| {
                assert_eq!(pane.composer.attachments.len(), 1);
                pane.persist_companion_input(cx);
            });
            cx.run_until_parked();
            assert_eq!(pane.read_with(cx, |pane, _| pane.last_error.clone()).as_deref(),
                Some("質問または承認の要求が変わりました"));
            root.read_with(cx, |root, _| assert!(root.local_jobs.is_empty()));
        }
    }

    #[gpui::test]
    fn companion_question_send_button_waits_for_attachments_and_keeps_the_shown_question(cx: &mut TestAppContext) {
        let home = tempfile::tempdir().unwrap();
        let path = home.path().join("answer.txt");
        std::fs::write(&path, "attachment").unwrap();
        let (mut remote, id, key) = remote_fixture();
        remote.panel.pending.push((id, question_request("shown", false)));
        let (view, cx) = cx.add_window_view(|_, cx| {
            let mut root = RootView::with_sessions(vec![session("local", "Local", TurnStatus::Completed)]);
            root.list.select(0);
            root.remotes.push(remote);
            root.change_conversation("conversation.split", Some(key.clone()), cx).unwrap();
            root
        });
        cx.simulate_resize(size(px(1280.), px(800.)));
        draw(cx);
        let pane = view.read_with(cx, |root, _| root.conversations.split.clone().unwrap());
        let send = cx.debug_bounds("companion-send").unwrap().center();
        cx.simulate_mouse_down(send, MouseButton::Left, Modifiers::default());
        let finish_attachment = pane.update(cx, |pane, _| {
            pane.composer.set_draft("answer to the first question");
            pane.hold_test_attachment(Attachment::read(&path, false).unwrap())
        });
        cx.simulate_mouse_up(send, MouseButton::Left, Modifiers::default());
        view.update(cx, |root, _| {
            assert!(root.input_answers.is_empty());
            root.input_answers.entry((key, "shown".into())).or_default()
                .insert("first".into(), vec!["previous answer".into()]);
        });
        cx.run_until_parked();
        pane.update(cx, |pane, cx| {
            assert!(pane.composer.attachments.is_empty());
            finish_attachment(pane);
            assert_eq!(pane.composer.attachments.len(), 1);
            pane.persist_companion_input(cx);
        });
        cx.run_until_parked();
        pane.read_with(cx, |pane, _| {
            assert_eq!(pane.last_error.as_deref(), Some("質問または承認の要求が変わりました"));
            assert_eq!(pane.composer.draft, "answer to the first question");
        });
        view.read_with(cx, |root, _| assert!(root.local_jobs.is_empty()));
    }

    #[gpui::test]
    fn main_remote_send_consumes_the_draft_before_a_detached_send(cx: &mut TestAppContext) {
        let (remote, _, key) = remote_fixture();
        let root = cx.new(|_| {
            let mut root = RootView::with_sessions(Vec::new());
            root.remotes.push(remote);
            root.select_key(&key);
            root.composer.set_draft("one shared draft");
            root
        });
        let pane = root.update(cx, |root, cx| root.new_companion(key.clone(), true, cx));
        root.update(cx, |root, _| {
            root.dispatch("composer.send").unwrap();
            assert_eq!(root.conversation_draft(&key), PromptStash::default());
        });
        pane.update(cx, |pane, cx| {
            assert_eq!(pane.composer.draft, "one shared draft");
            pane.submit_companion_input(ConversationInput::Send(None), cx);
        });
        cx.run_until_parked();
        root.update(cx, |root, _| {
            assert!(root.local_jobs.is_empty());
            assert_eq!(root.conversation_draft(&key), PromptStash::default());
            root.take_remote_job().unwrap()().unwrap()(root).unwrap();
            assert_eq!(root.conversation_draft(&key).draft, "one shared draft");

            root.remote_busy = false;
            root.dispatch("composer.send").unwrap();
            root.composer.set_draft("new input");
            root.take_remote_job().unwrap()().unwrap()(root).unwrap();
            assert_eq!(root.conversation_draft(&key).draft, "new input");
        });
    }

    #[gpui::test]
    fn split_and_detached_slash_commands_run_on_the_first_enter(cx: &mut TestAppContext) {
        for (detached, command) in [
            (false, "/new"),
            (false, "/resume"),
            (true, "/new"),
            (true, "/resume"),
        ] {
            let target = session("right", "Right", TurnStatus::Completed);
            let key = ThreadKey::of(&target);
            let main = cx.add_window(|_, _| {
                let mut root = RootView::with_sessions(vec![
                    session("left", "Left", TurnStatus::Completed),
                    target,
                ]);
                root.list.select(0);
                root.request_conversation(
                    if detached { "conversation.window" } else { "conversation.split" },
                    Some(key.clone()),
                )
                .unwrap();
                root
            });
            let owner = main.root(cx).unwrap();
            let main_cx = VisualTestContext::from_window(*main, cx);
            main_cx.simulate_resize(size(px(1280.), px(800.)));
            draw(main_cx.into_mut());
            let (pane, mut pane_cx) = if detached {
                let handle = owner.read_with(cx, |root, _| root.conversations.detached[0].1);
                (handle.root(cx).unwrap(), VisualTestContext::from_window(*handle, cx))
            } else {
                let pane = owner.read_with(cx, |root, _| root.conversations.split.clone().unwrap());
                (pane, VisualTestContext::from_window(*main, cx))
            };
            let pane_cx = &mut pane_cx;
            draw(pane_cx);
            pane_cx.simulate_input(command);
            pane.update(pane_cx, |pane, cx| {
                assert_eq!(pane.composer.draft, command);
                assert!(!pane.completion_items().is_empty(), "{command}");
                pane.open_window_picker().unwrap();
                assert!(pane.window_picker_key("escape", cx));
            });
            pane_cx.simulate_keystrokes("enter");
            draw(pane_cx);
            owner.read_with(pane_cx, |root, _| {
                assert!(root.conversation_draft(&key).draft.is_empty(), "{command}");
                if command == "/new" {
                    assert!(root.new_thread.open);
                } else {
                    assert!(root.palette.open && root.palette.threads_only);
                }
            });
        }
    }

    #[gpui::test]
    fn companion_new_slash_opens_fresh_view_and_preserves_main_draft(cx: &mut TestAppContext) {
        let a = ThreadKey("codex/left".into());
        let b = ThreadKey("codex/right".into());
        let root = cx.new(|_| RootView::with_sessions(vec![
            session("left", "Left", TurnStatus::Completed),
            session("right", "Right", TurnStatus::Completed),
        ]));
        let pane = root.update(cx, |root, cx| {
            root.select_key(&a);
            root.open_new_thread().unwrap();
            root.composer.set_draft("existing fresh draft");
            root.close_new_thread();
            root.composer.set_draft("main draft");
            root.change_conversation("conversation.split", Some(b.clone()), cx).unwrap();
            root.conversations.split.clone().unwrap()
        });
        pane.update(cx, |pane, cx| {
            pane.composer.set_draft("/new");
            pane.dispatch("composer.send").unwrap();
            pane.persist_companion_input(cx);
        });
        cx.run_until_parked();
        root.update(cx, |root, _| {
            assert!(root.new_thread.open);
            assert_eq!(root.composer.draft, "existing fresh draft");
            assert_eq!(root.conversation_draft(&b), PromptStash::default());
            root.close_new_thread();
            assert_eq!(root.displayed_key(), Some(a));
            assert_eq!(root.composer.draft, "main draft");
        });
    }

    #[gpui::test]
    fn app_quit_flushes_unrendered_split_and_detached_drafts(cx: &mut TestAppContext) {
        let home = tempfile::tempdir().unwrap();
        let [a, b, c] = ["main", "split", "detached"].map(|id| ThreadKey(format!("codex/{id}")));
        let main = cx.add_window(|_, cx| {
            let rows = ["main", "split", "detached"].map(|id| session(id, id, TurnStatus::Completed));
            let mut root = RootView::with_sessions(rows.to_vec());
            root.select_key(&a);
            root.start_draft_store(home.path());
            cx.on_app_quit(|root: &mut RootView, cx| {
                let drafts = root.flush_conversation_drafts(cx);
                async move { drop(drafts) }
            }).detach();
            root
        });
        main.update(cx, |root, window, cx| {
            root.conversations.main_window = Some(window.window_handle());
            root.change_conversation("conversation.split", Some(b.clone()), cx).unwrap();
            root.conversations.split.as_ref().unwrap().update(cx, |pane, _| {
                pane.composer.set_draft("unrendered split draft");
            });
            root.open_conversation_window(c.clone(), cx).unwrap();
            root.conversations.detached[0].1.update(cx, |pane, _, _| {
                pane.composer.set_draft("unrendered detached draft");
            }).unwrap();
        }).unwrap();
        cx.quit();
        let mut restored = RootView::with_sessions(Vec::new());
        restored.start_draft_store(home.path());
        assert_eq!(restored.conversation_draft(&b).draft, "unrendered split draft");
        assert_eq!(restored.conversation_draft(&c).draft, "unrendered detached draft");
    }

    #[gpui::test]
    fn companion_remote_goal_consumes_and_restores_its_own_draft(cx: &mut TestAppContext) {
        let (origin, requests, server) = remote_rpc_fixture(vec![None, Some("goal rejected")]);
        let (mut remote, id, key) = remote_fixture_at(origin);
        let mut script = FakeScript::new("goal");
        script.provider_id = Some("codex".into());
        script.capabilities.goal_pause = true;
        remote.panel.providers = LivePanel::fake(script).providers.clone();
        let root = cx.new(|_| {
            let mut root = RootView::with_sessions(vec![session("local", "Local", TurnStatus::Completed)]);
            root.list.select(0);
            root.remotes.push(remote);
            root.composer.set_draft("main draft");
            root
        });
        let pane = root.update(cx, |root, cx| {
            root.change_conversation("conversation.split", Some(key.clone()), cx).unwrap();
            root.conversations.split.clone().unwrap()
        });
        for expected in ["", "/goal resume"] {
            pane.update(cx, |pane, cx| {
                pane.composer.set_draft("/goal resume");
                pane.dispatch("composer.send").unwrap();
                pane.persist_companion_input(cx);
            });
            cx.run_until_parked();
            root.update(cx, |root, cx| {
                assert_eq!(root.conversation_draft(&key), PromptStash::default());
                root.take_remote_job().unwrap()().unwrap()(root).unwrap();
                root.remote_busy = false;
                assert_eq!(root.composer.draft, "main draft");
                assert_eq!(root.conversation_draft(&key).draft, expected);
                cx.notify();
            });
            cx.run_until_parked();
            assert_eq!(pane.read_with(cx, |pane, _| pane.composer.draft.clone()), expected);
            let request = requests.recv_timeout(Duration::from_secs(3)).unwrap();
            assert_eq!(request.method, "agent.resumeGoal");
            assert_eq!(request.body["threadId"], id.0);
        }
        server.join().unwrap();
    }

    #[gpui::test]
    fn local_companion_goal_completion_clears_only_the_submitted_draft(cx: &mut TestAppContext) {
        let home = tempfile::tempdir().unwrap();
        let mut script = FakeScript::new("local-goal");
        script.provider_id = Some("codex".into());
        script.capabilities.goal_pause = true;
        let mut live = LivePanel::fake(script);
        live.cwd = home.path().display().to_string();
        let id = live.start().unwrap();
        live.client().set_goal(&id, "finish the task").unwrap();
        let source = session(&id.0, "Goal", TurnStatus::Completed);
        let key = ThreadKey::of(&source);
        let view = cx.new(|_| {
            let mut root = RootView::with_sessions(vec![session("local", "Main", TurnStatus::Completed), source]);
            root.list.select(0);
            root.live = live;
            root.desktop_services = true;
            root.composer.set_draft("main draft");
            root
        });
        let pane = view.update(cx, |root, cx| {
            root.change_conversation("conversation.split", Some(key.clone()), cx).unwrap();
            root.conversations.split.clone().unwrap()
        });
        for changed in [false, true] {
            pane.update(cx, |pane, cx| {
                pane.composer.set_draft("/goal pause");
                pane.dispatch("composer.send").unwrap();
                pane.persist_companion_input(cx);
            });
            cx.run_until_parked();
            view.update(cx, |root, cx| {
                assert_eq!(root.conversation_draft(&key).draft, "/goal pause");
                let (command, job) = root.manual_jobs.pop_front().unwrap();
                assert_eq!(command, "thread.goalPause");
                if changed {
                    root.save_conversation_draft(&key, PromptStash { draft: "new draft".into(), attachments: vec![] });
                }
                job().unwrap()(root).unwrap();
                assert_eq!(root.conversation_draft(&key).draft, if changed { "new draft" } else { "" });
                assert_eq!(root.composer.draft, "main draft");
                assert!(!root.thread_errors.contains_key(&key));
                cx.notify();
            });
            cx.run_until_parked();
            pane.read_with(cx, |pane, _| {
                assert_eq!(pane.composer.draft, if changed { "new draft" } else { "" });
            });
        }
    }

    #[gpui::test]
    fn companion_queue_actions_match_the_owners_running_thread(cx: &mut TestAppContext) {
        for (steer, label) in [(true, "作業中に送る"), (false, "中断して送る")] {
            let mut script = FakeScript::new("queue-capabilities");
            script.capabilities.steer = steer;
            script.rules.push(FakeRule {
                text: "working".into(),
                events: vec![AgentEvent::TurnStarted { turn_id: "turn".into() }],
            });
            let mut live = LivePanel::fake(script);
            live.cwd = "/tmp".into();
            let id = live.start().unwrap();
            let supervisor = live.supervisor_handle().unwrap();
            let (events, received) = mpsc::channel();
            let subscription = supervisor.subscribe(Arc::new(move |event| {
                events.send(event.event.clone()).unwrap();
            }));
            supervisor.send(&id, "working").unwrap();
            while !matches!(received.recv_timeout(Duration::from_secs(3)).unwrap(), AgentEvent::TurnStarted { .. }) {}
            supervisor.unsubscribe(subscription);
            let row = session(&id.0, "Busy", TurnStatus::Running);
            let key = ThreadKey::of(&row);
            let root = cx.new(|_| {
                let mut root = RootView::with_sessions(vec![row]);
                root.live = live;
                root.select_key(&key);
                root.queue.enqueue(key.clone(), "queued message", 1).unwrap();
                root
            });
            root.update(cx, |root, cx| {
                let item = &root.queue_items()[0];
                assert_eq!(root.queue_send_plan(item).unwrap().0.label(), label);
                for detached in [false, true] {
                    let pane = root.new_companion(key.clone(), detached, cx);
                    let pane = pane.read(cx);
                    assert_eq!(pane.queue_send_plan(&pane.queue_items()[0]).unwrap().0.label(), label);
                }
            });
        }
    }

    #[gpui::test]
    fn owned_update_refreshes_a_split_while_the_main_selection_stays_the_same(cx: &mut TestAppContext) {
        let main = session("main", "Main", TurnStatus::Completed);
        let mut secondary = session("secondary", "Secondary", TurnStatus::Completed);
        let main_key = ThreadKey::of(&main);
        let secondary_key = ThreadKey::of(&secondary);
        let root = cx.new(|_| {
            let mut root = RootView::with_sessions(vec![main.clone(), secondary.clone()]);
            root.list.select(0);
            root.refresh.revision = 1;
            root.show_panel_tab(PanelTab::Diff);
            root
        });
        let pane = root.update(cx, |root, cx| {
            root.init_window_regions(cx);
            root.change_conversation("conversation.split", Some(secondary_key.clone()), cx).unwrap();
            root.conversations.split.clone().unwrap()
        });
        pane.read_with(cx, |pane, _| assert_eq!(pane.transcript_session(), Some(&secondary)));

        secondary.turns[0].items.push(TurnItem::AssistantMessage { text: "new reply".into() });
        root.update(cx, |root, cx| {
            root.apply_owned_list(
                SessionList::new(vec![main, secondary.clone()]),
                BTreeSet::from([secondary_key]),
                cx,
            );
        });
        cx.run_until_parked();
        root.read_with(cx, |root, _| assert_eq!(root.selected_key(), Some(main_key)));
        pane.read_with(cx, |pane, _| assert_eq!(pane.transcript_session(), Some(&secondary)));
    }

    #[gpui::test]
    fn companions_refresh_provisional_desktop_history_without_a_file(cx: &mut TestAppContext) {
        let row = session("provisional", "Provisional", TurnStatus::Running);
        let key = ThreadKey::of(&row);
        let root = cx.new(|_| {
            let mut root = RootView::with_sessions(vec![row.clone()]);
            root.desktop_services = true;
            root
        });
        let panes = root.update(cx, |root, cx| [false, true].map(|detached|
            root.new_companion(key.clone(), detached, cx)));
        let mut updated = row;
        updated.turns[0].items.push(TurnItem::AssistantMessage { text: "streamed".into() });
        for text in ["streamed", "streamed update"] {
            updated.turns[0].items[0] = TurnItem::AssistantMessage { text: text.into() };
            updated.updated_at = Some(1);
            root.update(cx, |root, cx| {
                assert!(root.list.upsert_provisional(&key, updated.clone()));
                assert!(root.owned_history_target(&updated).is_none());
                cx.notify();
            });
            cx.run_until_parked();
            for pane in &panes {
                pane.read_with(cx, |pane, _| {
                    assert_eq!(pane.transcript_session(), Some(&updated));
                    assert!(pane.companion_transcript_plan().is_some());
                });
            }
        }
    }

    #[gpui::test]
    fn opening_and_editing_a_shared_draft_preserves_an_in_progress_queue_edit(
        cx: &mut TestAppContext,
    ) {
        let home = tempfile::tempdir().unwrap();
        let row = session("queued", "Queued", TurnStatus::Completed);
        let key = ThreadKey::of(&row);
        let root = cx.new(|_| RootView::with_sessions(vec![row]));
        root.update(cx, |root, cx| {
            root.select_key(&key);
            root.start_draft_store(home.path());
            root.composer.set_draft("normal draft");
            root.queue.enqueue(key.clone(), "queued item", 1).unwrap();
            root.queue_edit().unwrap();
            root.composer.set_draft("editing queued item");
            let detached = root.new_companion(key.clone(), true, cx);
            detached.update(cx, |pane, _| {
                assert_eq!(pane.composer.draft, "normal draft");
                pane.composer.set_draft("new normal draft");
            });
            root.save_unshared_pane_draft(&detached, cx);
            assert_eq!(root.composer.draft, "editing queued item");
            assert_eq!(root.queue_items()[0].text, "queued item");
            drop(root.take_draft_flush());
            assert!(
                std::fs::read_to_string(home.path().join(".hisyocode/drafts.json"))
                    .unwrap()
                    .contains("new normal draft")
            );
            root.cancel_queue_edit();
            assert_eq!(root.composer.draft, "new normal draft");
        });
    }

    #[gpui::test]
    fn switched_companions_use_the_active_history_and_secret_question(cx: &mut TestAppContext) {
        use hisyocode_core::provider_switch::{SwitchChain, SwitchSegment};
        let mut live = LivePanel::fake(FakeScript::new("switch"));
        live.cwd = "/tmp/example".into();
        let anchor_id = live.start().unwrap();
        let active_id = live.start().unwrap();
        let anchor = session(&anchor_id.0, "Anchor", TurnStatus::Completed);
        let mut active = session(&active_id.0, "New AI", TurnStatus::Completed);
        active.agent = hisyocode_core::session::AgentKind::Claude;
        active.turns[0].items.push(TurnItem::AssistantMessage {
            text: "active segment history".into(),
        });
        let key = ThreadKey::of(&anchor);
        let active_key = ThreadKey::of(&active);
        let root = cx.new(|_| {
            let mut root = RootView::with_sessions(vec![anchor, active]);
            root.live = live;
            root
        });
        root.update(cx, |root, cx| {
            let panes = [root.new_companion(key.clone(), false, cx), root.new_companion(key.clone(), true, cx)];
            root.provider_switch.store.chains.insert(key.clone(), SwitchChain {
                anchor: key.clone(),
                segments: [(key.clone(), "codex"), (active_key, "claude")].map(|(key, provider)| SwitchSegment {
                    key, provider: provider.into(), model: None, started_at: None,
                }).into(),
                pending: None,
            });
            root.live.pending.push((anchor_id, question_request("old", false)));
            root.live.pending.push((active_id.clone(), question_request("active", true)));
            for pane in panes {
                pane.update(cx, |pane, _| {
                    pane.sync_conversation(root);
                    assert_eq!(pane.displayed_key(), Some(key.clone()));
                    assert!(pane.transcript_session().unwrap().turns.iter().flat_map(|turn| &turn.items)
                        .any(|item| matches!(item, TurnItem::AssistantMessage { text } if text == "active segment history")));
                    assert_eq!(pane.local_approval_thread(), Some(active_id.clone()));
                    assert_eq!(pane.conversation_approval_target().unwrap().call_id, "active");
                    assert!(pane.composer_secret());
                    pane.composer.set_draft("secret token");
                    assert!(pane.unshared_conversation_draft().is_none());
                    root.live.pending.retain(|(_, request)| request.id != "active");
                    pane.sync_conversation(root);
                    assert!(pane.composer.draft.is_empty());
                    root.live.pending.push((active_id.clone(), question_request("active", true)));
                });
            }
            assert_eq!(root.conversation_draft(&key), PromptStash::default());
        });
    }

    #[gpui::test]
    fn closing_main_closes_its_detached_window_and_flushes_the_unrendered_draft(
        cx: &mut TestAppContext,
    ) {
        let home = tempfile::tempdir().unwrap();
        let row = session("detached", "Detached", TurnStatus::Completed);
        let key = ThreadKey::of(&row);
        let main = cx.add_window(|_, _| {
            let mut root = RootView::with_sessions(vec![row]);
            root.start_draft_store(home.path());
            root
        });
        main.update(cx, |root, window, cx| {
            root.conversations.main_window = Some(window.window_handle());
            root.open_conversation_window(key.clone(), cx).unwrap();
        })
        .unwrap();
        let popup = cx
            .windows()
            .into_iter()
            .find(|window| window != &*main)
            .unwrap();
        popup
            .downcast::<RootView>()
            .unwrap()
            .update(cx, |pane, _, _| {
                pane.composer.set_draft("unrendered draft");
            })
            .unwrap();
        main.update(cx, |_, window, _| window.remove_window())
            .unwrap();
        cx.run_until_parked();
        assert!(cx.windows().is_empty());
        let mut restored = RootView::with_sessions(Vec::new());
        restored.start_draft_store(home.path());
        assert_eq!(restored.conversation_draft(&key).draft, "unrendered draft");
    }

    #[gpui::test]
    fn companion_remote_send_consumes_once_and_restores_only_a_failed_draft(
        cx: &mut TestAppContext,
    ) {
        let (remote, _, key) = remote_fixture();
        let (mut second, _, _) = remote_fixture();
        second.remote.id = "second".into();
        let other = second.key(&second.panel.threads[0].thread_id);
        let root = cx.new(|_| {
            let mut root = RootView::with_sessions(Vec::new());
            root.remotes = vec![remote, second];
            root
        });
        let (first, second) = root.update(cx, |root, cx| {
            (
                root.new_companion(key.clone(), false, cx),
                root.new_companion(other.clone(), true, cx),
            )
        });
        first.update(cx, |pane, cx| {
            pane.composer.set_draft("first remote draft");
            pane.submit_companion_input(ConversationInput::Send(None), cx);
            pane.submit_companion_input(ConversationInput::Send(None), cx);
        });
        second.update(cx, |pane, cx| {
            pane.composer.set_draft("second remote draft");
            pane.submit_companion_input(ConversationInput::Send(None), cx);
        });
        cx.run_until_parked();
        root.update(cx, |root, _| {
            let jobs = std::mem::take(&mut root.local_jobs);
            assert_eq!(jobs.len(), 2);
            assert_eq!(root.conversation_draft(&key), PromptStash::default());
            assert_eq!(root.conversation_draft(&other), PromptStash::default());
            let mut jobs = jobs.into_iter();
            (jobs.next().unwrap().1)().unwrap()(root).unwrap();
            assert_eq!(root.conversation_draft(&key).draft, "first remote draft");
            root.save_conversation_draft(
                &other,
                PromptStash {
                    draft: "new draft".into(),
                    attachments: vec![],
                },
            );
            (jobs.next().unwrap().1)().unwrap()(root).unwrap();
            assert_eq!(root.conversation_draft(&other).draft, "new draft");
        });
    }

    #[gpui::test]
    fn failed_companion_remote_send_restores_text_attachments_and_reply(cx: &mut TestAppContext) {
        let (origin, requests, server) = remote_rpc_fixture(vec![Some("send rejected")]);
        let (remote, _, key) = remote_fixture_at(origin);
        let home = tempfile::tempdir().unwrap();
        let path = home.path().join("note.txt");
        std::fs::write(&path, "attachment").unwrap();
        let view = cx.new(|_| {
            let mut root = RootView::with_sessions(vec![session("local", "Main", TurnStatus::Completed)]);
            root.list.select(0);
            root.composer.set_draft("main draft");
            root.remotes.push(remote);
            root
        });
        let pane = view.update(cx, |root, cx| {
            root.change_conversation("conversation.split", Some(key.clone()), cx).unwrap();
            root.conversations.split.clone().unwrap()
        });
        pane.update(cx, |pane, cx| {
            pane.composer.set_draft("remote reply");
            pane.composer.reply = Some("original excerpt".into());
            pane.composer.attach(&path).unwrap();
            pane.dispatch("composer.send").unwrap();
            pane.persist_companion_input(cx);
        });
        cx.run_until_parked();
        view.update(cx, |root, cx| {
            assert_eq!(root.conversation_draft(&key), PromptStash::default());
            let (_, job) = root.local_jobs.pop().unwrap();
            job().unwrap()(root).unwrap();
            assert_eq!(root.composer.draft, "main draft");
            assert!(root.composer.reply.is_none());
            cx.notify();
        });
        cx.run_until_parked();
        pane.read_with(cx, |pane, _| {
            assert_eq!(pane.composer.draft, "remote reply");
            assert_eq!(pane.composer.attachments[0].path, path);
            assert_eq!(pane.composer.reply.as_deref(), Some("original excerpt"));
        });
        assert_eq!(requests.recv_timeout(Duration::from_secs(3)).unwrap().method, "agent.sendPrompt");
        server.join().unwrap();
    }

    #[gpui::test]
    fn side_slash_from_a_companion_never_sends_to_its_source_thread(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let mut live = LivePanel::fake(FakeScript::new("side"));
        live.cwd = dir.path().display().to_string();
        let id = live.start().unwrap();
        let row = session(&id.0, "Source", TurnStatus::Completed);
        let key = ThreadKey::of(&row);
        let root = cx.new(|_| {
            let mut root = RootView::with_sessions(vec![row]);
            root.live = live;
            root.side.provider = Some(ProviderId("fake".into()));
            root
        });
        for detached in [false, true] {
            let pane = root.update(cx, |root, cx| root.new_companion(key.clone(), detached, cx));
            pane.update(cx, |pane, cx| {
                pane.composer.set_draft("/side companion question");
                pane.submit_companion_input(ConversationInput::Send(None), cx);
            });
            cx.run_until_parked();
            let deadline = Instant::now() + Duration::from_secs(3);
            loop {
                let found = root.read_with(cx, |root, _| {
                    let side = root.side.thread.as_ref().expect("side thread");
                    root.live.events_since(side, 0).unwrap().events.iter().any(|event| {
                        format!("{event:?}").contains("companion question")
                    })
                });
                if found {
                    break;
                }
                assert!(Instant::now() < deadline, "companion event was not recorded");
                std::thread::sleep(Duration::from_millis(5));
            }
            root.read_with(cx, |root, _| {
                assert!(root.side.open);
                let side = root.side.thread.as_ref().expect("side thread");
                assert_ne!(side, &id);
                let side_events = root.live.events_since(side, 0).unwrap();
                assert!(format!("{:?}", side_events.events).contains("companion question"));
                let events = root.live.events_since(&id, 0).unwrap();
                assert!(!format!("{:?}", events.events).contains("/side companion question"));
            });
            assert!(pane.read_with(cx, |pane, _| pane.composer.draft.is_empty()));
        }
    }

    #[gpui::test]
    fn collapsed_sidebar_focus_and_remote_removal_keep_the_split_consistent(
        cx: &mut TestAppContext,
    ) {
        let (remote, _, remote_key) = remote_fixture();
        let a = ThreadKey("codex/left".into());
        let b = ThreadKey("codex/right".into());
        let (view, cx) = cx.add_window_view(|_, cx| {
            let mut root = RootView::with_sessions(vec![
                session("left", "Left", TurnStatus::Completed),
                session("right", "Right", TurnStatus::Completed),
            ]);
            root.remotes.push(remote);
            root.select_key(&a);
            root.change_conversation("conversation.split", Some(b.clone()), cx)
                .unwrap();
            root
        });
        cx.simulate_resize(size(px(1280.), px(800.)));
        draw(cx);
        view.update(cx, |root, cx| {
            root.dispatch("sidebar.toggle").unwrap();
            cx.notify();
        });
        draw(cx);
        click(cx, "rail-codex/right");
        view.update(cx, |root, cx| {
            assert_eq!(root.displayed_key().as_ref(), Some(&a));
            assert_eq!(root.active_conversation_key().as_ref(), Some(&b));
            root.open_conversation_window(remote_key.clone(), cx)
                .unwrap();
            root.change_conversation("conversation.split", Some(remote_key.clone()), cx)
                .unwrap();
            root.set_remotes(Vec::new());
            cx.notify();
        });
        draw(cx);
        view.read_with(cx, |root, _| {
            assert!(!root.conversation_split_shown());
            assert!(root.conversations.split_key.is_none());
            assert_eq!(root.displayed_key().as_ref(), Some(&a));
        });
        assert_eq!(cx.windows().len(), 1);
    }

    #[gpui::test]
    fn split_picker_searches_other_pcs_and_sidebar_offers_split_actions(cx: &mut TestAppContext) {
        let (remote, _, key) = remote_fixture();
        let a = ThreadKey("codex/left".into());
        let (view, cx) = cx.add_window_view(|_, _| {
            let mut root =
                RootView::with_sessions(vec![session("left", "Left", TurnStatus::Completed)]);
            root.remotes.push(remote);
            root.select_key(&a);
            root
        });
        cx.simulate_resize(size(px(1280.), px(800.)));
        draw(cx);
        click(cx, "header-conversation.split");
        view.update(cx, |root, cx| {
            assert!(root.palette.threads_only);
            root.palette.edit_query("other pc".into());
            root.refresh_palette_history(cx);
            cx.notify();
        });
        cx.run_until_parked();
        cx.executor().advance_clock(Duration::from_millis(40));
        cx.run_until_parked();
        view.update(cx, |root, cx| {
            assert!(root.palette.search_complete);
            assert_eq!(
                root.palette.selected_item().unwrap().thread_key.as_ref(),
                Some(&key)
            );
            root.dispatch("confirm").unwrap();
            cx.notify();
        });
        draw(cx);
        assert!(cx.debug_bounds("conversation-secondary").is_some());
        let row = cx.debug_bounds("thread-codex/left").unwrap().center();
        cx.simulate_mouse_down(row, MouseButton::Right, Modifiers::default());
        cx.simulate_mouse_up(row, MouseButton::Right, Modifiers::default());
        draw(cx);
        assert!(cx.debug_bounds("conversation.swap").is_some());
        assert!(cx.debug_bounds("conversation.full").is_some());
        let full = cx.debug_bounds("conversation.full").unwrap();
        let menu = cx.debug_bounds("thread-menu").unwrap();
        assert!(menu.contains(&full.center()), "{menu:?} {full:?}");
        cx.simulate_mouse_move(full.center(), None, Modifiers::default());
        click(cx, "conversation.full");
        assert!(
            view.read_with(cx, |root, _| root.conversations.split.is_none()),
            "Full width action did not close the split"
        );
    }

    #[test]
    fn language_translates_companion_queue_and_approval_controls() {
        let en = UiLanguage::En;
        for (ja, expected) in [
            ("キュー", "Queue"),
            ("反映", "Apply"),
            ("保留", "Pause"),
            ("再開", "Resume"),
            ("送信中", "Sending…"),
            ("コピー", "Copy"),
            ("編集", "Edit"),
            ("上へ", "Move up"),
            ("下へ", "Move down"),
            ("削除", "Delete"),
            ("今すぐ送る", "Send now"),
            ("送信を予約", "Queue message"),
            ("作業中に送る", "Send while working"),
            ("中断して送る", "Interrupt and send"),
            ("実行コマンド", "Command"),
            ("ファイル", "Files"),
            ("権限", "Permissions"),
            ("入力", "Input"),
            ("質問", "Question"),
            ("承認", "Approval"),
            ("スキップ", "Skip"),
            ("送信", "Send"),
        ] {
            assert_eq!(i18n::ui_label(en, ja), expected, "{ja}");
        }
        let mut pane = RootView::with_sessions(Vec::new());
        pane.fill.prefs.language = en;
        for (label, expected) in [
            (keys::approval_deny_label(), "Deny"),
            (keys::approval_allow_label(), "Allow once"),
            (keys::approval_always_label(), "Allow for this session"),
        ] {
            let actual = pane.localized_approval_button_label(&label);
            assert_eq!(split_button_shortcut(&actual).0, expected);
            assert_eq!(
                split_button_shortcut(&actual).1,
                split_button_shortcut(&label).1
            );
        }
        assert_eq!(i18n::queue_item_count(en, 1), "1 item");
        assert_eq!(i18n::queue_item_count(en, 2), "2 items");
        assert_eq!(i18n::queue_image_count(en, 2), "2 images");
        assert_eq!(i18n::approval_remaining(en, 2), "Approval · 2 more");
    }

    #[test]
    fn language_translates_conversation_commands_and_tooltips() {
        let en = UiLanguage::En;
        for (id, label) in crate::palette::commands()
            .iter()
            .filter(|(id, _)| id.starts_with("conversation."))
        {
            assert_ne!(i18n::ui_label(en, label), *label, "{id}");
        }
        for label in [
            RETURN_LABEL,
            "横に並べて開く",
            "会話の幅を調整",
            "キューに追加",
        ] {
            assert_ne!(i18n::ui_label(en, label), label);
        }
        assert_eq!(
            i18n::format_error(en, "別ウィンドウを開けませんでした: test"),
            "Could not open a separate window: test"
        );
    }

    #[gpui::test]
    fn remote_sends_allow_concurrent_threads_and_same_thread_followup_with_optimistic_pending(
        cx: &mut TestAppContext,
    ) {
        use std::io::{BufRead, BufReader, Read, Write};
        use std::net::TcpListener;

        fn accept_http(listener: &TcpListener) -> (std::net::TcpStream, hisyocode_server::RpcRequest) {
            listener.set_nonblocking(true).unwrap();
            let deadline = Instant::now() + Duration::from_secs(5);
            let mut stream = loop {
                match listener.accept() {
                    Ok((stream, _)) => {
                        stream.set_nonblocking(false).unwrap();
                        break stream;
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        assert!(Instant::now() < deadline, "remote RPC did not arrive");
                        std::thread::yield_now();
                    }
                    Err(error) => panic!("{error}"),
                }
            };
            stream.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
            let mut reader = BufReader::new(&mut stream);
            let mut length = 0;
            loop {
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                if line == "\r\n" || line.is_empty() {
                    break;
                }
                if let Some((name, value)) = line.split_once(':') {
                    if name.eq_ignore_ascii_case("content-length") {
                        length = value.trim().parse().unwrap();
                    }
                }
            }
            let mut body = vec![0; length];
            reader.read_exact(&mut body).unwrap();
            let request: hisyocode_server::RpcRequest = serde_json::from_slice(&body).unwrap();
            (stream, request)
        }

        let listener1 = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let origin1 = format!("http://{}", listener1.local_addr().unwrap());
        let (pc1_entered_tx, pc1_entered_rx) = mpsc::channel();
        let (pc1_release_tx, pc1_release_rx) = mpsc::channel();
        let (pc1_req_tx, pc1_req_rx) = mpsc::channel();
        let server1 = std::thread::spawn(move || {
            let mut gated = false;
            let mut send_prompts = 0usize;
            while send_prompts < 2 {
                let (mut stream, req) = accept_http(&listener1);
                let id = req.id.clone();
                if req.method == "agent.sendPrompt" {
                    send_prompts += 1;
                    pc1_req_tx.send(req).unwrap();
                    if !gated {
                        gated = true;
                        pc1_entered_tx.send(()).unwrap();
                        pc1_release_rx.recv_timeout(Duration::from_secs(5)).unwrap();
                    }
                }
                let resp = serde_json::json!({"id": id, "body": {}, "error": null}).to_string();
                write!(stream, "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{resp}", resp.len()).unwrap();
                stream.flush().unwrap();
            }
        });

        let (origin2, pc2_req_rx, server2) = remote_rpc_fixture(vec![Some("送信エラー")]);

        let mut r1 = RemotePanel::new(Remote {
            id: "pc1".into(), name: "PC 1".into(), origin: origin1, token: "t1".into(), routes: Vec::new(),
        });
        r1.state = crate::remote::RemoteState::Connected;
        let id1 = ThreadId("t1".into());
        r1.panel.threads.push(ThreadInfo {
            thread_id: id1.clone(), parent: None, delegated: false, provider: ProviderId("codex".into()),
            account_profile: None, native_session_id: None, status: SessionStatus::Idle,
            pending_approvals_count: 0, started_at_ms: 0, location: Location::Native,
            supports_images: false, prompt_title: Some("Remote 1".into()), available_commands: None, sidebar: None,
        });
        let key1 = r1.key(&id1);
        r1.insert_test_session(id1.clone(), session(&key1.0, "Remote 1", TurnStatus::Completed));

        let mut r2 = RemotePanel::new(Remote {
            id: "pc2".into(), name: "PC 2".into(), origin: origin2, token: "t2".into(), routes: Vec::new(),
        });
        r2.state = crate::remote::RemoteState::Connected;
        let id2 = ThreadId("t2".into());
        r2.panel.threads.push(ThreadInfo {
            thread_id: id2.clone(), parent: None, delegated: false, provider: ProviderId("codex".into()),
            account_profile: None, native_session_id: None, status: SessionStatus::Idle,
            pending_approvals_count: 0, started_at_ms: 0, location: Location::Native,
            supports_images: false, prompt_title: Some("Remote 2".into()), available_commands: None, sidebar: None,
        });
        let key2 = r2.key(&id2);
        r2.insert_test_session(id2.clone(), session(&key2.0, "Remote 2", TurnStatus::Completed));

        let (view, cx) = cx.add_window_view(|_, _| {
            let mut root = RootView::with_sessions(Vec::new());
            root.fill.prefs.thread_info.visible = false;
            root.remotes = vec![r1, r2];
            root.select_key(&key1);
            root
        });
        cx.simulate_resize(size(px(1200.), px(800.)));
        draw(cx);

        // 1. Send first message on remote 1; verify optimistic pending bubble & draft cleared.
        view.update(cx, |root, cx| {
            root.composer.set_draft("first-1");
            root.dispatch("composer.send").unwrap();
            assert!(root.composer.draft.is_empty());
            assert_eq!(root.pending_prompts[&key1].len(), 1);
            cx.notify();
        });
        draw(cx);
        assert!(cx.debug_bounds("pending-user-message").is_some());
        pc1_entered_rx.recv_timeout(Duration::from_secs(3)).unwrap();
        let req1 = pc1_req_rx.recv_timeout(Duration::from_secs(3)).unwrap();
        assert_eq!(req1.body["parts"][0]["text"], "first-1");

        // 2. While first-1 is blocked on PC 1, send a follow-up to the SAME remote thread AND send to PC 2!
        view.update(cx, |root, _| {
            assert_eq!(root.pending_prompts[&key1].len(), 1);
            root.composer.set_draft("first-2");
            root.dispatch("composer.send").unwrap();
            assert!(root.composer.draft.is_empty());
            assert_eq!(root.pending_prompts[&key1].len(), 2);

            root.select_key(&key2);
            root.composer.set_draft("second-1");
            root.dispatch("composer.send").unwrap();
            assert!(root.composer.draft.is_empty());
            assert_eq!(root.pending_prompts[&key2].len(), 1);
        });
        cx.run_until_parked();
        let req2 = pc2_req_rx.recv_timeout(Duration::from_secs(3)).unwrap();
        assert_eq!(req2.body["parts"][0]["text"], "second-1");
        // first-2 must still wait for first-1 (per-thread FIFO).
        assert!(pc1_req_rx.try_recv().is_err());

        // PC 2 fails: removes its pending prompt and restores its conversation draft.
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            cx.run_until_parked();
            let done = view.read_with(cx, |root, _| !root.pending_prompts.contains_key(&key2));
            if done {
                break;
            }
            assert!(Instant::now() < deadline, "pc2 failure did not clear pending prompt");
            std::thread::sleep(Duration::from_millis(2));
        }
        view.read_with(cx, |root, _| {
            assert_eq!(root.composer.draft, "second-1");
            assert!(root.thread_errors.contains_key(&key2));
        });

        // Release PC 1 so first-1 completes and first-2 dispatches automatically in FIFO order.
        pc1_release_tx.send(()).unwrap();
        let deadline = Instant::now() + Duration::from_secs(3);
        let req1_followup = loop {
            cx.run_until_parked();
            match pc1_req_rx.try_recv() {
                Ok(req) => break req,
                Err(mpsc::TryRecvError::Empty) => {
                    assert!(Instant::now() < deadline, "pc1 followup did not dispatch");
                    std::thread::sleep(Duration::from_millis(2));
                }
                Err(error) => panic!("{error}"),
            }
        };
        assert_eq!(req1_followup.body["parts"][0]["text"], "first-2");
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            cx.run_until_parked();
            let settled = view.read_with(cx, |root, _| !root.has_pending_remote_job() && root.remote_sending.is_empty());
            if settled {
                break;
            }
            assert!(Instant::now() < deadline, "pc1 followup did not settle");
            std::thread::sleep(Duration::from_millis(2));
        }
        view.read_with(cx, |root, _| {
            assert!(!root.thread_errors.contains_key(&key1));
        });
        server1.join().unwrap();
        server2.join().unwrap();
    }
}
