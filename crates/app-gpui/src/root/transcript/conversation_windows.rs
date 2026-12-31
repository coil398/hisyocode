use super::root_regions::WindowWidths;
use super::*;

mod companion;

const SPLIT_LABEL: &str = "会話を横に並べて見る";
const FULL_LABEL: &str = "全幅に戻す";
const WINDOW_LABEL: &str = "別ウィンドウで開く";
const SWAP_LABEL: &str = "左右の会話を入れ替える";
const RETURN_LABEL: &str = "元のウィンドウへ戻す";
const NOT_FOUND: &str = "指定された会話が見つかりませんでした";
const DIVIDER: f32 = 6.;
const MIN_PANE_WIDTH: f32 = 180.;

#[derive(Default)]
pub(in crate::root) struct ConversationWindows {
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

pub(in crate::root) struct Companion {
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
    queue_send_when_ready: bool,
    inputs: Vec<ConversationInput>,
}

impl ConversationWindows {
    pub(in crate::root) fn reset_active(&mut self) {
        self.companion_active = false;
    }

    pub(in crate::root) fn cancel_pick(&mut self) {
        self.picking = false;
    }

    fn left_width(&self, available: f32) -> f32 {
        let min_width = MIN_PANE_WIDTH.min(available * 0.5);
        (available * self.ratio.unwrap_or(0.5)).clamp(min_width, available - min_width)
    }
}

impl RootView {
    pub(in crate::root) fn conversation_split_shown(&self) -> bool {
        self.conversations.split.is_some()
            && self.displayed_key().is_some()
            && !self.file_preview_visible()
            && !self.settings.open
            && !self.usage_page.open
            && !self.fullscreen_terminal()
    }

    pub(in crate::root) fn companion_owns_focus(&self) -> bool {
        self.conversation_split_shown()
            && self.conversations.companion_active
            && !self.palette.open
            && self.pending_confirm.is_none()
            && self.focus == Focus::Composer
    }

    pub(in crate::root) fn restore_companion_focus(&self, window: &mut Window, cx: &Context<Self>) {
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

    pub(in crate::root) fn capture_conversation_shortcut(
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

    pub(in crate::root) fn conversation_content_width(&self, widths: &WindowWidths) -> f32 {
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

    pub(in crate::root) fn drag_conversation_divider(&mut self, event: &gpui::MouseMoveEvent) -> bool {
        let Some((start, ratio, width)) = self.conversations.drag else {
            return false;
        };
        self.conversations.ratio =
            Some((ratio + f32::from(event.position.x - start) / width).clamp(0.25, 0.75));
        true
    }

    pub(in crate::root) fn finish_conversation_drag(&mut self) {
        self.conversations.drag = None;
    }

    pub(in crate::root) fn render_conversation_pair(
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

    pub(in crate::root) fn conversation_buttons(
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

    pub(in crate::root) fn remote_conversation(&self, key: &ThreadKey) -> Option<(&RemotePanel, &ThreadId)> {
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

    pub(in crate::root) fn request_conversation(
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

    pub(in crate::root) fn select_conversation_in_sidebar(&mut self, key: &ThreadKey) -> bool {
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

    pub(in crate::root) fn select_sidebar_conversation(&mut self, key: &ThreadKey) {
        if !self.select_conversation_in_sidebar(key) {
            self.select_key(key);
            self.focus = Focus::List;
        }
    }

    pub(in crate::root) fn pick_split_conversation(&mut self, key: &ThreadKey) -> bool {
        if !std::mem::take(&mut self.conversations.picking) {
            return false;
        }
        self.conversations
            .requests
            .push(("conversation.split".into(), Some(key.clone())));
        true
    }

    pub(in crate::root) fn dispatch_palette_conversation(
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

    pub(in crate::root) fn palette_conversation_pending(&self) -> bool {
        self.conversations.palette_input.is_some()
    }

    pub(in crate::root) fn conversation_queue_action(&self, cx: &App) -> QueueSendAction {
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

    pub(in crate::root) fn run_conversation_requests(&mut self, window: &Window, cx: &mut Context<Self>) {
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

    pub(in crate::root) fn active_conversation_key(&self) -> Option<ThreadKey> {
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
                queue_send_when_ready: false,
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

    pub(in crate::root) fn flush_conversation_drafts(&mut self, cx: &App) -> super::thread_drafts::DraftFlush {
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

    pub(in crate::root) fn open_conversations_changed(&self, previous: &SessionList, changed: &BTreeSet<ThreadKey>) -> bool {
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

    pub(in crate::root) fn conversation_supervisor(&self) -> Option<hisyocode_core::agent::Supervisor> {
        self.companion.as_ref().map_or_else(|| self.live.supervisor_handle(), |pane| pane.supervisor.as_ref().map(hisyocode_core::agent::Supervisor::handle))
    }

    pub(in crate::root) fn conversation_queue_waiting(&self, key: &ThreadKey) -> bool {
        self.companion.as_ref().map_or_else(
            || self.thread_send_pending(key) || self.refresh.reconnecting.contains_key(key)
                || self.fresh_launch_waiting(key),
            |pane| pane.queue_waiting,
        )
    }

    pub(in crate::root) fn conversation_queue_send_when_ready(&self, key: &ThreadKey) -> bool {
        self.companion.as_ref().map_or_else(
            || !self.project_git.switching && self.pending_provider_switch_for(key).is_none()
                && (self.fresh_codex_starting(key) || self.local_reconnecting(key)),
            |pane| pane.queue_send_when_ready,
        )
    }

}

#[derive(Clone, PartialEq, Eq)]
struct HistoryVersion(u64, Option<hisyocode_core::providers::provider_switch::SwitchChain>, bool);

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
pub(in crate::root) struct ApprovalTarget {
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
mod tests;
