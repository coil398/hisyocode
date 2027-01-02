use super::*;

impl RootView {
    pub(crate) fn focus_plugin_settings_input(&mut self, field: InputField, filter: Option<&str>) {
        self.focus = Focus::Settings;
        self.settings.search_focused = false;
        self.settings.focused_filter = None;
        self.hermes.editing = None;
        self.settings.agent_mcp.focused = None;
        self.plugins.settings_editing = Some((field, filter.map(str::to_owned)));
    }

    pub(super) fn press_text_field(
        &mut self,
        field: InputField,
        filter: Option<&str>,
        (displayed, layout): (&str, &TextLayout),
        event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.pending_confirm.is_some() {
            return;
        }
        let current_filter = match field {
            InputField::SettingsFilter => self.settings.focused_filter.as_deref(),
            InputField::PluginSettingsUrl => self.plugins.settings_url_filter(),
            _ => None,
        };
        let same_field = self.input_target() == Some(field)
            && (filter.is_none() || current_filter == filter);
        match field {
            InputField::Composer => {
                self.clear_child_input_list_focus();
                self.yield_window_picker_keys();
                self.focus_composer();
            }
            InputField::ChildFollowUp => self.focus = Focus::ChildFollowUp,
            InputField::ChildApprovalAnswer => {
                self.sync_child_answer_target();
                self.focus = Focus::ChildApprovalAnswer;
            }
            InputField::Find => self.focus = Focus::Find,
            InputField::FileFilter => self.focus_file_filter(),
            InputField::DiffSearch => self.focus = Focus::DiffSearch,
            InputField::CommitMessage => self.focus = Focus::CommitMessage,
            InputField::PlanEditor => self.focus = Focus::PlanEditor,
            InputField::FileEditor | InputField::FileRevision => self.focus = Focus::FileDocument,
            InputField::IssueSearch => self.focus = Focus::IssueSearch,
            InputField::GithubDraft(key) => self.focus_github_draft(key),
            InputField::SidebarFilter => self.focus = Focus::SidebarFilter,
            InputField::ThreadRename => self.focus = Focus::ThreadRename,
            InputField::Schedule(field) => self.focus_schedule_field(field),
            InputField::ProviderConfig(field) => self.focus_provider_config_field(field),
            InputField::Automation(field) => self.focus_automation_field(field),
            InputField::Delegate(field) => {
                if let Some(dialog) = &mut self.delegate_dialog { dialog.field = field; }
            }
            InputField::WorkSplit(field) => {
                if let Some(editor) = &mut self.work_splits.editor { editor.field = field; }
            }
            InputField::Transfer(field) => {
                if let Some(dialog) = self.transfer_dialog.as_mut() { dialog.field = field; }
            }
            InputField::AgentProject(field) => {
                if let Some(editor) = &mut self.project_editor {
                    editor.field = field;
                    editor.confirm_tasks_focused = false;
                    editor.assignments_focused = false;
                }
            }
            InputField::ProjectRoleName(index) => {
                if let Some(dialog) = &mut self.project_assignments { dialog.focus_name(index); }
            }
            InputField::ProjectRoleModelQuery => {
                if let Some(dialog) = &mut self.project_assignments { dialog.focus_model_query(); }
            }
            InputField::ProjectThreadQuery => {
                if let Some(dialog) = &mut self.project_thread_picker { dialog.focus_query(); }
            }
            InputField::SessionGroupQuery => {
                if let Some(dialog) = &mut self.session_group_picker { dialog.focus_query(); }
            }
            InputField::ProjectMemory(field) => {
                if let Some(dialog) = &mut self.project_memory { dialog.focus_field(field); }
            }
            InputField::ForkBranch => self.focus = Focus::ForkBranch,
            InputField::TerminalSearch => self.focus = Focus::TerminalSearch,
            InputField::Side => self.focus = Focus::Side,
            InputField::BrowserAddress => self.focus = Focus::BrowserAddress,
            InputField::Preview(field) => self.focus = Focus::PreviewField(field),
            InputField::DeviceText => self.focus = Focus::DeviceText,
            InputField::Model => self.focus_model_search(),
            InputField::PluginPageUrl | InputField::PluginBookmarkTitle | InputField::PluginBookmarkUrl => {
                self.focus_composer();
                self.plugins.page_editing = Some(field);
            }
            InputField::AgentMcp(field) => {
                self.focus = Focus::Settings;
                self.settings.search_focused = false;
                self.settings.focused_filter = None;
                self.plugins.settings_editing = None;
                self.hermes.editing = None;
                self.settings.agent_mcp.focused = Some(field);
            }
            InputField::ProviderAccountName => {
                self.focus = Focus::Settings;
                self.settings.search_focused = false;
                self.settings.focused_filter = None;
            }
            InputField::SettingsSearch | InputField::SettingsFilter => {
                self.focus = Focus::Settings;
                self.settings.search_focused = field == InputField::SettingsSearch;
                self.settings.focused_filter = filter.map(str::to_owned);
                self.hermes.editing = None;
                self.plugins.settings_editing = None;
            }
            InputField::HermesHost | InputField::HermesProfile => {
                self.focus = if self.settings.open {
                    Focus::Settings
                } else {
                    Focus::HermesPanel
                };
                self.settings.search_focused = false;
                self.settings.focused_filter = None;
                self.hermes.editing = Some(field);
                self.plugins.settings_editing = None;
            }
            InputField::PluginSettingsUrl
            | InputField::BundleSource
            | InputField::FinishArchiveKey
            | InputField::NativePlugin(..)
            | InputField::CustomPluginName
            | InputField::CustomPluginUrl => self.focus_plugin_settings_input(field, filter),
            _ => {}
        }
        if self.input_target() != Some(field) {
            return;
        }
        self.ensure_focus_for_window(window, cx).focus(window);
        if !same_field {
            self.text_input.composition_ended = None;
            self.text_input.selection = None;
            self.text_input.end_composition(CompositionEndKind::Cancel, "field_changed");
        }
        let (text, previous, marked) = self.current_input(field);
        let extend = same_field && event.modifiers.shift && event.button == MouseButton::Left;
        let count = if event.button == MouseButton::Right { 1 } else { event.click_count };
        let closest = count < 2 || extend;
        let mut hit = if self.text_input.display(field, text) == displayed {
            TextRows::from_layout(displayed, layout).hit(event.position, closest)
        } else {
            // A native IME edit can arrive between painting and dispatching this click.
            self.text_input.painted.as_ref().filter(|value| value.field == field)
                .and_then(|painted| painted.shape_rows(text, &self.text_input, window))
                .map_or(previous.head, |rows| rows.hit(event.position, closest))
        };
        hit.byte = text.floor_char_boundary(hit.byte);
        let (drag, selection) = SelectionDrag::start(text, previous, hit, count, extend);
        let select = if event.button == MouseButton::Right
            && !previous.range().is_empty() && (previous.range().contains(&hit.byte) || hit.byte == previous.range().end)
        {
            previous
        } else {
            selection
        };
        if marked.is_some() {
            let text = text.to_owned();
            self.text_input.end_composition(CompositionEndKind::Commit, "click_commit");
            self.commit_input(field, text, select.head.byte);
        }
        self.set_input_selection(field, select, None);
        self.clear_readonly_selection();
        if event.button == MouseButton::Right {
            self.open_context_menu(MenuTarget::Input(field), event.position);
            self.text_input.drag = None;
        } else {
            self.context_menu = None;
            self.text_input.drag = Some((field, drag));
        }
        cx.stop_propagation();
        cx.notify();
    }

    pub(super) fn focus_readonly(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.focus = Focus::List;
        self.readonly_focus(cx).focus(window);
    }

    pub(in crate::root) fn readonly_focus(&mut self, cx: &mut Context<Self>) -> FocusHandle {
        self.text_input.readonly_focus.get_or_insert_with(|| cx.focus_handle()).clone()
    }

    pub(in crate::root) fn clear_readonly_selection(&mut self) -> bool {
        self.text_input.readonly.take().is_some()
    }

    pub(in crate::root) fn request_reveal_caret(&mut self) {
        self.text_input.reveal_caret = true;
    }

    #[cfg(test)]
    pub(in crate::root) fn has_transcript_selection(&self) -> bool {
        self.text_input.readonly.as_ref().is_some_and(|state| matches!(state.region, TextRegion::Message(..)))
    }

    pub(super) fn readonly_selection(&self, region: &TextRegion, text: &str) -> Option<Selection> {
        self.text_input.readonly.as_ref()
            .filter(|state| &state.region == region && state.layout.borrow().text.as_ref() == text)
            .map(|state| state.selection)
    }

    pub(in crate::root) fn has_input_selection(&self, field: InputField) -> bool {
        !self.current_input(field).1.range().is_empty()
    }

    pub(in crate::root) fn has_readonly_selection(&self) -> bool {
        self.text_input.readonly.as_ref().is_some_and(|state| !state.selection.range().is_empty())
    }

    pub(in crate::root) fn selected_readonly_text(&self) -> Option<String> {
        let state = self.text_input.readonly.as_ref()?;
        let range = state.selection.range();
        (!range.is_empty()).then(|| state.layout.borrow().text[range].to_owned())
    }

    pub(in crate::root) fn select_all_readonly(&mut self) {
        if let Some(state) = &mut self.text_input.readonly {
            state.selection = Selection::all(&state.layout.borrow().text);
        }
    }

    pub(in crate::root) fn message_markdown(&self) -> Option<Arc<str>> {
        self.text_input.readonly.as_ref()?.layout.borrow().markdown.clone()
    }

    fn drag_readonly(&mut self, point: Point<Pixels>) -> bool {
        let Some(state) = &mut self.text_input.readonly else { return false };
        let Some(drag) = &state.drag else { return false };
        let layout = state.layout.borrow();
        let Some(hit) = layout.hit(point, matches!(drag.unit, SelectionUnit::Character)) else { return false };
        let selection = drag.selection(&layout.text, hit);
        if selection == state.selection {
            return false;
        }
        state.selection = selection;
        true
    }

    pub(in crate::root) fn text_mouse_capture(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let entity = cx.entity();
        canvas(|_, _, _| (), move |_, (), window, _| {
            if crate::webview::WebViewHost::supports_embedded() || cfg!(test) {
                let root = entity.downgrade();
                window.on_mouse_event(move |_: &MouseDownEvent, phase, window, cx| {
                    if phase == DispatchPhase::Capture {
                        let _ = root.update(cx, |root, cx| {
                            root.focus_webview_parent(FocusReason::MouseDown, window, cx);
                        });
                    }
                });
            }
            let moving = entity.clone();
            window.on_mouse_event(move |event: &MouseMoveEvent, phase, _, cx| {
                if phase == DispatchPhase::Capture
                    && event.pressed_button == Some(MouseButton::Left)
                    && !cx.has_active_drag()
                {
                    moving.update(cx, |root, cx| {
                        if root.drag_text_field(event.position) || root.drag_readonly(event.position) {
                            cx.notify();
                        }
                    });
                }
            });
            window.on_mouse_event(move |event: &MouseUpEvent, phase, _, cx| {
                if phase == DispatchPhase::Capture && event.button == MouseButton::Left {
                    entity.update(cx, |root, _| {
                        root.text_input.drag = None;
                        if let Some(state) = &mut root.text_input.readonly {
                            state.drag = None;
                        }
                    });
                }
            });
        }).absolute().inset_0()
    }

    fn drag_text_field(&mut self, point: Point<Pixels>) -> bool {
        let Some((field, drag)) = &self.text_input.drag else { return false };
        let (text, previous, _) = self.current_input(*field);
        let displayed = self.text_input.display(*field, text);
        let Some(painted) = self.text_input.painted.as_ref()
            .filter(|painted| painted.field == *field && painted.text.as_ref() == displayed) else { return false };
        let mut hit = painted.rows.hit(point, matches!(drag.unit, SelectionUnit::Character));
        hit.byte = text.floor_char_boundary(hit.byte);
        let next = drag.selection(text, hit);
        if next == previous {
            return false;
        }
        self.set_input_selection(*field, next, None);
        true
    }

    pub(in crate::root) fn on_text_edit_key(&mut self, stroke: &str, window: &Window, cx: &mut Context<Self>) -> bool {
        if matches!(stroke, "up" | "down")
            && self.platform_input_target(window) == Some(InputField::Composer)
            && self.move_slash_highlight(if stroke == "up" { -1 } else { 1 })
        {
            cx.notify();
            return true;
        }
        let context_key = matches!(stroke, "shift-f10" | "menu");
        if self.text_input.readonly_focus.as_ref().is_some_and(|focus| focus.is_focused(window)) {
            match stroke {
                "ctrl-c" | "cmd-c" => {
                    if let Some(text) = self.selected_readonly_text() {
                        cx.write_to_clipboard(ClipboardItem::new_string(text));
                        return true;
                    }
                }
                "ctrl-a" | "cmd-a" if self.text_input.readonly.is_some() => {
                    self.select_all_readonly();
                    return true;
                }
                _ if context_key => {
                    let menu = self.text_input.readonly.as_ref().and_then(|state| {
                        state.layout.borrow().menu_at(state.selection)
                    });
                    if let Some((target, position)) = menu {
                        self.open_context_menu(target, position);
                        return true;
                    }
                }
                _ => {}
            }
        }
        let Some(field) = self.platform_input_target(window).filter(|field| {
            self.pending_confirm.is_none() && *field != InputField::Terminal
                && (*field != InputField::Composer || self.focus == Focus::Composer
                    || matches!(stroke, "ctrl-v" | "cmd-v"))
        }) else { return false };
        if let Some(result) = self.child_input_key(stroke) {
            self.last_error = result.err();
            cx.notify();
            return true;
        }
        if field == InputField::FileEditor && matches!(stroke, "cmd-s" | "ctrl-s") {
            self.last_error = self.save_file_edit().err();
            cx.notify();
            return true;
        }
        if field == InputField::PlanEditor && matches!(stroke, "cmd-s" | "ctrl-s") {
            self.last_error = self.save_plan_draft().err();
            cx.notify();
            return true;
        }
        if (matches!(field, InputField::ProviderConfig(field) if field.multiline())
            || matches!(field, InputField::WorkSplit(field) if field.multiline())
            || matches!(field, InputField::AgentProject(super::super::projects::Field::Instructions) | InputField::ProjectMemory(super::super::project_memory::Field::Body) | InputField::CommitMessage | InputField::PlanEditor | InputField::FileEditor | InputField::FileRevision | InputField::Automation(super::super::automation_ui::Field::Prompt(_))))
            && matches!(stroke, "enter" | "shift-enter")
        {
            self.insert_input(field, "\n");
            return true;
        }
        if field == InputField::Composer && stroke == "right" && self.apply_next_suggestion() {
            cx.notify();
            return true;
        }
        if context_key {
            let (text, selection, _) = self.current_input(field);
            if let Some(input) = self.text_input.painted.as_ref().filter(|input| input.field == field && input.text.as_ref() == text) {
                if let Some(position) = input.rows.position(selection.head) {
                    self.open_context_menu(MenuTarget::Input(field), position + point(px(0.), input.rows.height));
                    return true;
                }
            }
            return false;
        }
        let action = match stroke {
            "ctrl-c" | "cmd-c" => Some(EditMenuAction::Copy),
            "ctrl-x" | "cmd-x" => Some(EditMenuAction::Cut),
            "ctrl-v" | "cmd-v" => Some(EditMenuAction::Paste),
            "ctrl-shift-v" | "cmd-shift-v" if field == InputField::Composer => Some(EditMenuAction::PasteText),
            "ctrl-a" | "cmd-a" => Some(EditMenuAction::SelectAll),
            _ => None,
        };
        if let Some(action) = action {
            self.context_menu = None;
            self.text_edit_action(field, action, cx);
            return true;
        }
        if matches!(stroke, "ctrl-z" | "cmd-z") {
            if self.apply_text_history(field, false) {
                self.context_menu = None;
                return true;
            }
            return false;
        }
        if matches!(stroke, "ctrl-shift-z" | "cmd-shift-z") {
            if self.apply_text_history(field, true) {
                self.context_menu = None;
            }
            return true;
        }
        let (text, selection, _) = self.current_input(field);
        let range = selection.range();
        if field == InputField::Folder && text.is_empty() && matches!(stroke, "left" | "right" | "backspace") {
            return false;
        }
        if matches!(stroke, "backspace" | "delete") {
            let range = if range.is_empty() {
                let at = selection.head.byte;
                match stroke {
                    "backspace" => previous_char(text, at)..at,
                    _ => at..next_char(text, at),
                }
            } else {
                range
            };
            if !range.is_empty() {
                let (value, at) = replace_range(text, range, "");
                self.commit_input(field, value, at);
            }
            return true;
        }
        let extend = stroke.split('-').any(|part| part == "shift");
        let (key, by_word) = match stroke {
            "left" | "shift-left" | "right" | "shift-right" => (stroke.rsplit('-').next().unwrap(), false),
            "ctrl-left" | "ctrl-shift-left" | "ctrl-right" | "ctrl-shift-right" => (stroke.rsplit('-').next().unwrap(), true),
            #[cfg(target_os = "macos")]
            "alt-left" | "alt-shift-left" | "alt-right" | "alt-shift-right" => (stroke.rsplit('-').next().unwrap(), true),
            "up" | "shift-up" | "down" | "shift-down" if matches!(field, InputField::ProviderConfig(field) if field.multiline()) || matches!(field, InputField::WorkSplit(field) if field.multiline()) || matches!(field, InputField::Composer | InputField::AgentProject(super::super::projects::Field::Instructions) | InputField::ProjectMemory(super::super::project_memory::Field::Body) | InputField::CommitMessage | InputField::PlanEditor | InputField::FileEditor | InputField::FileRevision | InputField::ChildFollowUp | InputField::ChildApprovalAnswer | InputField::Schedule(super::super::schedule_ui::ScheduleField::Prompt) | InputField::Automation(super::super::automation_ui::Field::Prompt(_)) | InputField::Delegate(super::super::delegate_ui::DelegateField::Task)) => (stroke.rsplit('-').next().unwrap(), false),
            #[cfg(target_os = "macos")]
            "cmd-left" | "cmd-shift-left" => ("home", false),
            #[cfg(target_os = "macos")]
            "cmd-right" | "cmd-shift-right" => ("end", false),
            "shift-up" => ("home", false),
            "shift-down" => ("end", false),
            "home" | "shift-home" | "end" | "shift-end" | "ctrl-home" | "ctrl-shift-home" | "ctrl-end" | "ctrl-shift-end" => (stroke.rsplit('-').next().unwrap(), false),
            _ => return false,
        };
        let at = selection.head.byte;
        let painted = self.text_input.painted.as_ref().filter(|value| value.field == field);
        let displayed = self.text_input.display(field, text);
        let updated_rows = painted.filter(|value| value.text.as_ref() != displayed)
            .and_then(|value| value.shape_rows(text, &self.text_input, window));
        let rows = updated_rows.as_ref().or_else(|| painted.filter(|value| value.text.as_ref() == displayed)
            .map(|value| &value.rows));
        let row_index = rows.and_then(|rows| rows.row_at(selection.head));
        let mut vertical_x = None;
        let caret = match key {
            "left" if !extend && !range.is_empty() => range.start.into(),
            "right" if !extend && !range.is_empty() => range.end.into(),
            "left" => if by_word { word_left(text, at) } else { previous_char(text, at) }.into(),
            "right" => {
                let byte = if by_word { word_right(text, at) } else { next_char(text, at) };
                let upstream = byte == at && selection.head.upstream || rows.zip(row_index)
                    .is_some_and(|(rows, index)| rows.rows[index].soft_end && rows.rows[index].range.end == byte);
                Caret { byte, upstream }
            }
            "home" if stroke.starts_with("ctrl-") => 0.into(),
            "end" if stroke.starts_with("ctrl-") => text.len().into(),
            "home" => rows.zip(row_index).map_or_else(
                || paragraph_at(text, at).start.into(),
                |(rows, index)| rows.rows[index].range.start.into()),
            "end" => rows.zip(row_index).map_or_else(
                || (at + text[at..].find('\n').unwrap_or(text.len() - at)).into(),
                |(rows, index)| {
                    let row = &rows.rows[index];
                    Caret { byte: row.range.end, upstream: row.soft_end }
                }),
            _ => {
                let Some((rows, index)) = rows.zip(row_index) else { return true };
                let up = key == "up";
                let adjacent = if up { index.checked_sub(1) } else { Some(index + 1) };
                let adjacent = adjacent.and_then(|index| rows.rows.get(index));
                if let Some(row) = adjacent {
                    let current = &rows.rows[index];
                    let x = self.text_input.selection.as_ref().and_then(|state| state.vertical_x)
                        .unwrap_or_else(|| current.x(at) - current.origin.x);
                    vertical_x = Some(x);
                    row.hit(row.origin.x + x, true)
                } else {
                    let boundary = if up { 0 } else { text.len() };
                    if field == InputField::Composer && !extend && range.is_empty() {
                        let recalled = if up { self.composer.recall_previous() } else { self.composer.recall_next() };
                        if recalled {
                            let end = self.composer.draft.len();
                            self.set_input_selection(field, Selection::at(end.into()), None);
                            return true;
                        }
                    }
                    boundary.into()
                }
            }
        };
        self.set_input_selection(field, selection.to(caret, extend), vertical_x);
        true
    }

    #[cfg(windows)]
    pub(in crate::root) fn paste_composer_text(&mut self, text: &str) {
        self.insert_input(InputField::Composer, &text.replace("\r\n", "\n").replace('\r', "\n"));
    }

    pub(in crate::root) fn text_edit_action(&mut self, field: InputField, action: EditMenuAction, cx: &mut Context<Self>) {
        if !self.input_editable(field) {
            return;
        }
        match action {
            EditMenuAction::SelectAll => self.set_input_selection(field, Selection::all(self.committed_input(field)), None),
            EditMenuAction::Copy | EditMenuAction::Cut => {
                if self.private_input(field) || (field == InputField::Composer && self.composer_secret())
                    || (field == InputField::ChildApprovalAnswer && self.child_answer_secret())
                    || field == InputField::Automation(super::super::automation_ui::Field::Secret)
                {
                    return;
                }
                let (text, selection, _) = self.current_input(field);
                let range = selection.range();
                if !range.is_empty() {
                    cx.write_to_clipboard(ClipboardItem::new_string(text[range.clone()].to_owned()));
                    if matches!(action, EditMenuAction::Cut) {
                        let (value, at) = replace_range(text, range, "");
                        self.commit_input(field, value, at);
                    }
                }
            }
            EditMenuAction::Paste | EditMenuAction::PasteText => {
                #[cfg(windows)]
                if field == InputField::Composer {
                    if let Some(image) = crate::windows_clipboard::capture_image() {
                        let fallback = matches!(&image, crate::windows_clipboard::RawImage::Dib(_))
                            .then(|| cx.read_from_clipboard().and_then(|item| item.text()))
                            .flatten();
                        self.attach_windows_clipboard_image(image, fallback, cx);
                        return;
                    }
                }
                let Some(item) = cx.read_from_clipboard() else { return };
                let text = item.text();
                if field == InputField::Composer && (self.composer_supports_images() || text.is_none()) {
                    if let Some(image) = item.into_entries().find_map(|entry| match entry {
                        gpui::ClipboardEntry::Image(image) => Some(image),
                        _ => None,
                    }) {
                        self.attach_clipboard_image(image, cx);
                        return;
                    }
                }
                if let Some(text) = text {
                    let text = text.replace("\r\n", "\n").replace('\r', "\n");
                    if field == InputField::Composer {
                        let secret = self.composer_secret();
                        let local = self.composer_remote().is_none() && !self.displaying_hermes() && !self.displaying_web_plugin();
                        if matches!(action, EditMenuAction::Paste) && local && !secret
                            && hisyocode_core::git::github::parse_link(text.trim()).is_some()
                        {
                            self.attach_link(text.trim().to_owned(), cx);
                            return;
                        }
                        if matches!(action, EditMenuAction::Paste) && local && !secret && crate::composer::is_long_paste(&text) {
                            self.attach_pasted_text(text, cx);
                            return;
                        }
                        self.insert_input(field, &text);
                    } else if matches!(field, InputField::ProviderConfig(field) if field.multiline()) || matches!(field, InputField::WorkSplit(field) if field.multiline()) || matches!(field, InputField::AgentProject(super::super::projects::Field::Instructions) | InputField::ProjectMemory(super::super::project_memory::Field::Body) | InputField::CommitMessage | InputField::PlanEditor | InputField::FileEditor | InputField::FileRevision | InputField::ChildFollowUp | InputField::ChildApprovalAnswer | InputField::Schedule(super::super::schedule_ui::ScheduleField::Prompt) | InputField::Automation(super::super::automation_ui::Field::Prompt(_)) | InputField::Delegate(super::super::delegate_ui::DelegateField::Task)) {
                        self.insert_input(field, &text);
                    } else {
                        self.insert_input(field, &text.replace('\n', " "));
                    }
                }
            }
        }
    }
}
