use super::*;

impl RootView {
    pub(crate) fn input_target(&self) -> Option<InputField> {
        if self.terminal_history.is_some() {
            Some(InputField::TerminalHistory)
        } else if self.automation_open() && self.pending_confirm.is_none() {
            self.automation_ui.field.map(InputField::Automation)
        } else if self.provider_config.is_some() {
            self.provider_config_field().map(InputField::ProviderConfig)
        } else if self.schedule_ui.dialog.is_some() {
            self.schedule_ui.field.map(InputField::Schedule)
        } else if let Some(editor) = &self.work_splits.editor {
            Some(InputField::WorkSplit(editor.field))
        } else if let Some(dialog) = &self.delegate_dialog {
            Some(InputField::Delegate(dialog.field))
        } else if let Some(dialog) = &self.transfer_dialog {
            Some(InputField::Transfer(dialog.field))
        } else if self.rollback_dialog.is_some() {
            None
        } else if self.fork_dialog.as_ref().is_some_and(|dialog| dialog.use_worktree) {
            Some(InputField::ForkBranch)
        } else if self.fork_dialog.is_some() {
            None
        } else if self.palette.open {
            Some(InputField::Palette)
        } else if self.settings.open {
            if self.focus == Focus::LoginTerminal && self.login_terminal_visible() && self.active_login_terminal_ref().is_some() {
                Some(InputField::Terminal)
            } else if self.settings.focused_filter.is_some() {
                Some(InputField::SettingsFilter)
            } else if self.settings.search_focused {
                Some(InputField::SettingsSearch)
            } else if let Some(field) = self.settings.agent_mcp.focused
                .filter(|_| self.settings.page() == crate::settings::Page::Mcp)
            {
                Some(InputField::AgentMcp(field))
            } else if self.settings.account_form.is_some() {
                Some(InputField::ProviderAccountName)
            } else if let Some((field, _)) = self.plugins.settings_editing {
                Some(field)
            } else {
                self.hermes.editing
            }
        } else if self.session_group_editor.is_some() {
            Some(InputField::SessionGroupName)
        } else if let Some(dialog) = &self.session_group_picker {
            dialog.input_target()
        } else if let Some(dialog) = &self.project_thread_picker {
            dialog.input_target()
        } else if self.project_board.is_some() {
            None
        } else if let Some(dialog) = &self.project_assignments {
            dialog.field()
        } else if let Some(dialog) = &self.project_memory {
            dialog.field().filter(|_| self.pending_confirm.is_none()).map(InputField::ProjectMemory)
        } else if self.usage_page.open {
            None
        } else if self.composer_menu.is_some() {
            self.picker_input_field()
        } else if let Some(editor) = &self.project_editor {
            (self.pending_confirm.is_none() && !editor.confirm_tasks_focused && !editor.assignments_focused).then_some(InputField::AgentProject(editor.field))
        } else if self.workspace_editor.is_some() {
            Some(InputField::WorkspaceName)
        } else if self.side.open && self.focus == Focus::Side {
            Some(InputField::Side)
        } else if self.find.open && self.focus == Focus::Find && !self.new_thread.open {
            Some(InputField::Find)
        } else if self.focus == Focus::ChildFollowUp {
            self.child_followup_open().then_some(InputField::ChildFollowUp)
        } else if self.focus == Focus::ChildApprovalAnswer {
            self.child_answer_open().then_some(InputField::ChildApprovalAnswer)
        } else if self.focus == Focus::SidebarFilter {
            Some(InputField::SidebarFilter)
        } else if self.focus == Focus::ThreadRename && self.thread_rename.is_some() {
            Some(InputField::ThreadRename)
        } else if self.focus == Focus::TerminalSearch && self.project_terminals.search.is_some() && self.project_terminal_open() {
            Some(InputField::TerminalSearch)
        } else if self.focus == Focus::IssueSearch && self.panel_tab() == Some(super::super::PanelTab::Issue) {
            Some(InputField::IssueSearch)
        } else if self.focus == Focus::DeviceText && self.panel_tab() == Some(super::super::PanelTab::Devices) {
            Some(InputField::DeviceText)
        } else if self.focus == Focus::GithubDraft && self.github.editing.is_some() {
            self.github.editing.map(InputField::GithubDraft)
        } else if let Focus::PreviewField(field) = self.focus {
            (self.preview_visible() && self.right_panel.preview.has_field(field)).then_some(InputField::Preview(field))
        } else if self.focus == Focus::BrowserAddress {
            Some(InputField::BrowserAddress)
        } else if self.focus == Focus::DiffSearch {
            self.diff_search_open().then_some(InputField::DiffSearch)
        } else if self.focus == Focus::FileDocument {
            self.file_document_input()
        } else if self.focus == Focus::PlanEditor {
            (self.panel_tab() == Some(super::super::PanelTab::Plan) && !self.plan.preview && self.plan.key.is_some())
                .then_some(InputField::PlanEditor)
        } else if self.focus == Focus::CommitMessage {
            self.commit_message_open().then_some(InputField::CommitMessage)
        } else if self.focus == Focus::FileFilter {
            Some(InputField::FileFilter)
        } else if self.focus == Focus::Files || self.child_input_returned_to_list() {
            None
        } else if self.focus == Focus::HermesPanel && self.panel_tab() == Some(super::super::PanelTab::Hermes) {
            self.hermes.editing
        } else if self.focus == Focus::Terminal && self.project_terminal_open() {
            Some(InputField::Terminal)
        } else if self.displaying_web_plugin() {
            self.plugins.page_editing
        } else if self.displaying_hermes() && !self.hermes.can_compose() {
            None
        } else {
            Some(InputField::Composer)
        }
    }

    pub(in crate::root) fn platform_input_target(&self, window: &Window) -> Option<InputField> {
        let _ = self.focused_input_handle(window)?;
        self.input_target().filter(|&field| self.input_editable(field))
    }

    pub(in crate::root) fn sync_text_input(&mut self, window: &Window, cx: &mut Context<Self>) {
        let active = window.is_window_active();
        if !active && self.popout_is_active(cx) {
            return;
        }
        let target = self.platform_input_target(window);
        #[cfg(windows)]
        self.sync_windows_ime(window, target);
        let filter = match target {
            Some(InputField::SettingsFilter) => self.settings.focused_filter.as_deref(),
            Some(InputField::PluginSettingsUrl) => self.plugins.settings_url_filter(),
            _ => None,
        };
        let filter_changed = self.text_input.filter.as_deref() != filter;
        if target.is_some() && (self.text_input.target != target || filter_changed) {
            self.focus_webview_parent(FocusReason::TextInput, window, cx);
        }
        if self.text_input.composition_ended.is_some_and(|end| {
            !active || Some(end.field) != target || end.focus != self.focus || filter_changed
        }) {
            self.text_input.composition_ended = None;
        }
        if self.text_input.target != target || filter_changed {
            let composer_popup = target == Some(InputField::Palette)
                || self.composer_menu == Some(ComposerMenu::Actions);
            self.text_input.target = target;
            self.text_input.filter = filter.map(str::to_owned);
            self.text_input.single_scroll.set_offset(Point::default());
            if self.text_input.selection.as_ref().is_some_and(|state| Some(state.field) != target) {
                let previous = self.text_input.selection.take();
                if composer_popup && previous.as_ref().is_some_and(|state| state.field == InputField::Composer) {
                    self.text_input.composer_popup_selection = previous;
                }
            }
            if !composer_popup {
                self.text_input.composer_popup_selection = None;
            }
            if self.context_menu.as_ref().is_some_and(|menu| {
                matches!(menu.target, MenuTarget::Input(field) if Some(field) != target)
            }) {
                self.context_menu = None;
            }
        }
        if self
            .text_input
            .composition
            .as_ref()
            .is_some_and(|value| Some(value.field) != target)
        {
            self.text_input.end_composition(CompositionEndKind::Cancel, "field_changed");
        }
        if self
            .text_input
            .painted
            .as_ref()
            .is_some_and(|value| Some(value.field) != target)
        {
            self.text_input.painted = None;
        }
        let caret_target = target.filter(|field| match field {
            InputField::Composer => self.focus == Focus::Composer && self.pending_confirm.is_none(),
            InputField::Terminal => self.composition_for(target).is_some(),
            _ => true,
        });
        let input = &mut self.text_input;
        if input.caret.sync(caret_target, active) {
            input.caret_timer = None;
        }
        if input.caret.field.is_some() && input.caret_timer.is_none() {
            input.caret_timer = Some(cx.spawn(async move |view, cx| {
                cx.background_executor().timer(CARET_INTERVAL).await;
                let _ = view.update(cx, |root, cx| {
                    root.text_input.caret_timer = None;
                    root.text_input.caret.tick();
                    root.notify_text_input(root.text_input.caret.field, cx);
                });
            }));
        }
    }

    pub(super) fn committed_input(&self, field: InputField) -> &str {
        match field {
            InputField::Composer => &self.composer.draft,
            InputField::ChildFollowUp => &self.child_controls.followup_draft,
            InputField::ChildApprovalAnswer => &self.child_controls.answer_draft,
            InputField::Palette => &self.palette.query,
            InputField::TerminalHistory => self.terminal_history.as_ref().map_or("", |dialog| &dialog.query),
            InputField::SettingsSearch => &self.settings.query,
            InputField::SettingsFilter => self.settings.filter_text(),
            InputField::FinishArchiveKey => &self.settings.finish_archive_key,
            InputField::AgentMcp(field) => self.settings.agent_mcp.text(field),
            InputField::ProviderAccountName => self.settings.account_form.as_ref().map_or("", |form| &form.name),
            InputField::HermesHost => &self.hermes.host,
            InputField::HermesProfile => &self.hermes.profile,
            InputField::PluginSettingsUrl => self.plugins.editing_url_text(),
            InputField::BundleSource => &self.settings.bundles.text,
            InputField::NativePlugin(id, key) => super::super::plugin_host::native_plugin(id)
                .map_or("", |plugin| plugin.field_text(self, key)),
            InputField::CustomPluginName => &self.plugins.custom_name,
            InputField::CustomPluginUrl => &self.plugins.custom_url,
            InputField::PluginPageUrl => &self.plugins.page_url_draft,
            InputField::PluginBookmarkTitle => &self.plugins.bookmark_title,
            InputField::PluginBookmarkUrl => &self.plugins.bookmark_url,
            InputField::Find => &self.find.query,
            InputField::FileFilter => self.project_file_query(),
            InputField::DiffSearch => self.diff_search_query(),
            InputField::CommitMessage => self.commit_message(),
            InputField::PlanEditor => &self.plan.draft,
            InputField::FileEditor | InputField::FileRevision => self.file_document_text(field),
            InputField::IssueSearch => &self.github.search,
            InputField::GithubDraft(key) => self.github.draft(key),
            InputField::SidebarFilter => &self.sidebar_filter.text,
            InputField::ThreadRename => self.thread_rename.as_ref().map_or("", |rename| rename.text.as_str()),
            InputField::Schedule(field) => self.schedule_text(field),
            InputField::ProviderConfig(field) => self.provider_config_text(field),
            InputField::Automation(field) => self.automation_text(field),
            InputField::WorkSplit(field) => self.work_splits.editor.as_ref().map_or("", |editor| editor.text(field)),
            InputField::Delegate(field) => self.delegate_dialog.as_ref().map_or("", |dialog| dialog.text(field)),
            InputField::Transfer(field) => self.transfer_dialog.as_ref().map_or("", |dialog| dialog.text(field)),
            InputField::ForkBranch => self.fork_dialog.as_ref().map_or("", |dialog| dialog.branch.as_str()),
            InputField::TerminalSearch => self.project_terminals.search.as_ref().map_or("", |search| search.query.as_str()),
            InputField::Side => &self.side.draft,
            InputField::BrowserAddress => &self.right_panel.address,
            InputField::Preview(field) => self.right_panel.preview.text(field),
            InputField::DeviceText => self.right_panel.device_text(),
            InputField::Folder | InputField::Model => &self.picker.query,
            InputField::AgentProject(field) => self.project_editor.as_ref().map_or("", |editor| editor.text(field)),
            InputField::ProjectMemory(field) => self.project_memory.as_ref().map_or("", |dialog| dialog.text(field)),
            InputField::ProjectRoleName(index) => self.project_assignments.as_ref().map_or("", |dialog| dialog.name(index)),
            InputField::ProjectRoleModelQuery => self.project_assignments.as_ref().map_or("", |dialog| dialog.model_query()),
            InputField::ProjectThreadQuery => self.project_thread_picker.as_ref().map_or("", |dialog| &dialog.query),
            InputField::SessionGroupName => self.session_group_editor.as_ref().map_or("", |editor| editor.name.as_str()),
            InputField::SessionGroupQuery => self.session_group_picker.as_ref().map_or("", |dialog| dialog.query.as_str()),
            InputField::WorkspaceName => self.workspace_editor.as_ref().map_or("", |editor| editor.draft.name.as_str()),
            InputField::Terminal => "",
        }
    }

    /// 入力欄のキャレットのバイト位置。
    pub(in crate::root) fn composer_caret(&self) -> usize {
        self.current_input(InputField::Composer).1.head.byte
    }

    pub(super) fn current_input(&self, field: InputField) -> (&str, Selection, Option<Range<usize>>) {
        if let Some(value) = self.composition_for(Some(field)) {
            return (
                &value.text,
                Selection { anchor: value.selection.start, head: value.selection.end.into() }.clamped(&value.text),
                Some(value.marked.clone()),
            );
        }
        let text = self.committed_input(field);
        let initial_all = matches!(field, InputField::Folder | InputField::Model) && self.picker.selected_all;
        let selection = if initial_all {
            Selection::all(text)
        } else {
            self.text_input.selection.as_ref()
                .filter(|state| state.field == field && state.text == text)
                .map_or_else(|| Selection::at(text.len().into()), |state| state.selection).clamped(text)
        };
        (text, selection, None)
    }

    pub(super) fn set_input_selection(&mut self, field: InputField, selection: Selection, vertical_x: Option<Pixels>) {
        if matches!(field, InputField::Folder | InputField::Model) {
            self.picker.selected_all = false;
        }
        let text = self.committed_input(field);
        // A delayed IME or drag callback can refer to the previous, longer draft.
        let selection = selection.clamped(text);
        if self.text_input.selection.as_ref().is_some_and(|state| state.field == field && state.text == text) {
            let state = self.text_input.selection.as_mut().unwrap();
            state.selection = selection;
            state.vertical_x = vertical_x;
        } else {
            self.text_input.selection = Some(InputSelection { field, text: text.to_owned(), selection, vertical_x });
        }
        self.text_input.reveal_caret = true;
        self.reset_text_caret();
    }

    pub(super) fn edit_input(&self, field: InputField, utf16: Option<Range<usize>>, text: &str) -> (String, usize) {
        let (current, selected, marked) = self.current_input(field);
        let range = utf16.map(|range| byte_range(current, range)).or(marked).unwrap_or_else(|| selected.range());
        replace_range(current, range, text)
    }

    #[cfg(windows)]
    pub(super) fn log_ime_edit(
        &self, call: &str, target: Option<InputField>, range: Option<&Range<usize>>,
        selected: Option<&Range<usize>>, inserted: &str,
    ) {
        let (selection, marked) = target.map_or((None, None), |field| {
            let (text, selection, marked) = self.current_input(field);
            (Some(utf16_range(text, selection.range())), marked.map(|range| utf16_range(text, range)))
        });
        if target.is_some_and(|field| self.private_input(field)) { return; }
        let (classes, symbols) = ime_text_profile(inserted);
        let target = format!("{target:?}");
        let range = format!("{range:?}");
        let selected = format!("{selected:?}");
        let marked = format!("{marked:?}");
        let selection = format!("{selection:?}");
        let bytes = inserted.len().to_string();
        let units = inserted.encode_utf16().count().to_string();
        let mut fields = vec![
            ("call", call), ("field", &target), ("range_utf16", &range),
            ("new_selection_utf16", &selected), ("marked_utf16", &marked),
            ("selection_utf16", &selection), ("inserted_bytes", &bytes),
            ("inserted_utf16", &units), ("classes", &classes),
            ("native", if native_ime_edit() { "1" } else { "0" }),
        ];
        if let Some(symbols) = symbols {
            fields.push(("symbols", symbols));
        }
        hisyocode_core::dlog::kv("ime.input", &fields);
    }

    #[cfg(windows)]
    pub(in crate::root) fn log_ime_key(
        &self, event: &str, keystroke: &gpui::Keystroke, held: bool, window: &Window,
    ) {
        let Some(field) = self.platform_input_target(window) else { return };
        // Only command-key names go in the log.
        let label = match keystroke.key.as_str() {
            key @ ("enter" | "escape" | "tab" | "backspace" | "delete" | "space"
                | "up" | "down" | "left" | "right" | "home" | "end" | "pageup" | "pagedown") => key,
            _ => "other",
        };
        hisyocode_core::dlog::kv("ime.key", &[
            ("message", event), ("event", label), ("field", &format!("{field:?}")),
            ("held", if held { "1" } else { "0" }),
            ("modifiers", &format!("{:?}", keystroke.modifiers)),
            ("composing", if self.is_composing() { "1" } else { "0" }),
        ]);
    }

    pub fn type_text(&mut self, text: &str) {
        if let Some(field) = self.input_target() {
            self.insert_input(field, text);
        }
    }

    pub(super) fn input_editable(&self, field: InputField) -> bool {
        !matches!(field, InputField::WorkSplit(_))
            || self.work_splits.editor.as_ref().is_some_and(|editor| editor.editable())
    }

    pub(in crate::root) fn reset_work_split_input(&mut self) {
        let input = &mut self.text_input;
        let split_field = |field| matches!(field, InputField::WorkSplit(_));
        if input.selection.as_ref().is_some_and(|state| split_field(state.field)) {
            input.selection = None;
        }
        if input.composition.as_ref().is_some_and(|state| split_field(state.field)) {
            input.end_composition(CompositionEndKind::Cancel, "work_split_changed");
        }
        if input.composition_ended.is_some_and(|state| split_field(state.field)) {
            input.composition_ended = None;
        }
        if input.drag.as_ref().is_some_and(|(field, _)| split_field(*field)) {
            input.drag = None;
        }
    }

    pub(in crate::root) fn insert_input(&mut self, field: InputField, text: &str) {
        if !self.input_editable(field) {
            return;
        }
        let (value, start) = self.edit_input(field, None, text);
        self.commit_input(field, value, start + text.len());
    }

    pub(in crate::root) fn reset_provider_config_input(&mut self) {
        let input = &mut self.text_input;
        let is_config = |field| matches!(field, InputField::ProviderConfig(_));
        input.history.retain(|(field, _), _| !is_config(*field));
        if input.selection.as_ref().is_some_and(|state| is_config(state.field)) { input.selection = None; }
        if input.composition.as_ref().is_some_and(|state| is_config(state.field)) {
            input.end_composition(CompositionEndKind::Cancel, "provider_config_changed");
        }
        if input.composition_ended.as_ref().is_some_and(|state| is_config(state.field)) { input.composition_ended = None; }
        if input.drag.as_ref().is_some_and(|(field, _)| is_config(*field)) { input.drag = None; }
        input.provider_config_scroll.set_offset(gpui::Point::default());
    }

    pub(in crate::root) fn reset_agent_project_input(&mut self) {
        self.reset_project_inputs(|field| matches!(field, InputField::AgentProject(_)));
        self.text_input.project_instructions_scroll.set_offset(gpui::Point::default());
    }

    pub(in crate::root) fn reset_project_memory_input(&mut self) {
        self.reset_project_inputs(|field| matches!(field, InputField::ProjectMemory(_)));
        self.text_input.project_memory_scroll.set_offset(gpui::Point::default());
        self.text_input.single_scroll.set_offset(gpui::Point::default());
    }

    pub(in crate::root) fn reset_project_thread_query(&mut self) {
        self.reset_project_inputs(|field| field == InputField::ProjectThreadQuery);
        self.text_input.single_scroll.set_offset(gpui::Point::default());
    }

    pub(in crate::root) fn reset_session_group_name(&mut self) {
        self.reset_project_inputs(|field| field == InputField::SessionGroupName);
        self.text_input.single_scroll.set_offset(gpui::Point::default());
    }

    pub(in crate::root) fn reset_session_group_query(&mut self) {
        self.reset_project_inputs(|field| field == InputField::SessionGroupQuery);
        self.text_input.single_scroll.set_offset(gpui::Point::default());
    }

    pub(in crate::root) fn reset_project_role_inputs(&mut self) {
        self.reset_project_inputs(|field| matches!(field, InputField::ProjectRoleName(_)));
        self.reset_project_role_query();
    }

    pub(in crate::root) fn reset_project_role_query(&mut self) {
        self.reset_project_inputs(|field| field == InputField::ProjectRoleModelQuery);
        self.text_input.single_scroll.set_offset(gpui::Point::default());
    }

    fn reset_project_inputs(&mut self, is_project: impl Fn(InputField) -> bool) {
        let input = &mut self.text_input;
        input.history.retain(|(field, _), _| !is_project(*field));
        if input.selection.as_ref().is_some_and(|state| is_project(state.field)) { input.selection = None; }
        if input.composition.as_ref().is_some_and(|state| is_project(state.field)) {
            input.end_composition(CompositionEndKind::Cancel, "agent_project_changed");
        }
        if input.composition_ended.is_some_and(|state| is_project(state.field)) { input.composition_ended = None; }
        if input.drag.as_ref().is_some_and(|(field, _)| is_project(*field)) { input.drag = None; }
    }

    pub(in crate::root) fn reset_automation_input(&mut self) {
        let is_automation = |field| matches!(field, InputField::Automation(_));
        let input = &mut self.text_input;
        if input.selection.as_ref().is_some_and(|state| is_automation(state.field)) {
            input.selection = None;
        }
        if input.composition.as_ref().is_some_and(|state| is_automation(state.field)) {
            input.end_composition(CompositionEndKind::Cancel, "automation_editor_changed");
        }
        if input.composition_ended.is_some_and(|state| is_automation(state.field)) {
            input.composition_ended = None;
        }
        if input.drag.as_ref().is_some_and(|(field, _)| is_automation(*field)) {
            input.drag = None;
        }
    }

    pub(crate) fn reset_mcp_input(&mut self) {
        let input = &mut self.text_input;
        let mcp = |field| matches!(field, InputField::AgentMcp(_));
        input.history.retain(|(field, _), _| !mcp(*field));
        if input.selection.as_ref().is_some_and(|state| mcp(state.field)) {
            input.selection = None;
        }
        if input.composition.as_ref().is_some_and(|state| mcp(state.field)) {
            input.end_composition(CompositionEndKind::Cancel, "mcp_editor_changed");
        }
        if input.composition_ended.is_some_and(|state| mcp(state.field)) {
            input.composition_ended = None;
        }
        if input.drag.as_ref().is_some_and(|(field, _)| mcp(*field)) {
            input.drag = None;
        }
    }

    pub(in crate::root) fn history_key(&self, field: InputField) -> (InputField, Option<String>) {
        use super::super::automation_ui::Field as AutomationField;
        let filter = match field {
            InputField::Automation(field) => self.automation_history_scope(field),
            InputField::ProviderConfig(_) => self.provider_config_scope(),
            InputField::WorkSplit(field) => self.work_splits.editor.as_ref().map(|editor| editor.history_scope(field)),
            InputField::AgentMcp(_) => self.settings.agent_mcp.editor_generation().map(|id| id.to_string()),
            InputField::SettingsFilter => self.settings.focused_filter.clone(),
            InputField::PluginSettingsUrl => {
                self.plugins.settings_url_filter().map(str::to_owned)
            }
            InputField::FileEditor | InputField::FileRevision => {
                let scope = serde_json::to_string(&self.file_tab_scope()).unwrap_or_default();
                let path = self.file_view().map(|file| file.path.to_string_lossy().into_owned()).unwrap_or_default();
                Some(format!("{scope}\0{path}"))
            }
            _ => None,
        };
        let field = match field {
            InputField::Automation(AutomationField::Model(_)) => InputField::Automation(AutomationField::Model(0)),
            InputField::Automation(AutomationField::Prompt(_)) => InputField::Automation(AutomationField::Prompt(0)),
            InputField::WorkSplit(field) => InputField::WorkSplit(field.history_kind()),
            field => field,
        };
        (field, filter)
    }

    pub(super) fn private_input(&self, field: InputField) -> bool {
        private_settings_field(field) || (field == InputField::Palette && self.palette.secret_argument())
    }

    fn record_text_history(&mut self, field: InputField, old_text: String, old_caret: usize, new_text: &str) {
        if field == InputField::Terminal || self.private_input(field) || old_text == new_text
            || (field == InputField::Composer && self.composer_secret())
            || (field == InputField::ChildApprovalAnswer && self.child_answer_secret())
            || field == InputField::Automation(super::super::automation_ui::Field::Secret)
        {
            return;
        }
        let key = self.history_key(field);
        let entry = self.text_input.history.entry(key).or_default();
        if entry.last_committed.as_deref() != Some(old_text.as_str()) {
            entry.undo.clear();
            entry.redo.clear();
        }
        entry.undo.push(TextSnapshot { text: old_text, caret: old_caret });
        if entry.undo.len() > TEXT_HISTORY_LIMIT {
            entry.undo.remove(0);
        }
        entry.redo.clear();
        entry.last_committed = Some(new_text.to_owned());
    }

    pub(in crate::root) fn apply_text_history(&mut self, field: InputField, redo: bool) -> bool {
        if field == InputField::Terminal || self.private_input(field) || !self.input_editable(field) {
            return false;
        }
        let key = self.history_key(field);
        let current = self.committed_input(field).to_owned();
        let cur_caret = self
            .text_input
            .selection
            .as_ref()
            .filter(|state| state.field == field && state.text == current)
            .map_or(current.len(), |state| state.selection.head.byte);
        let Some(entry) = self.text_input.history.get_mut(&key) else {
            return false;
        };
        if entry.last_committed.as_deref() != Some(current.as_str()) {
            entry.undo.clear();
            entry.redo.clear();
            entry.last_committed = None;
            return false;
        }
        let next = if redo {
            entry.redo.pop()
        } else {
            entry.undo.pop()
        };
        let Some(target) = next else {
            return false;
        };
        let opposite = if redo { &mut entry.undo } else { &mut entry.redo };
        opposite.push(TextSnapshot { text: current, caret: cur_caret });
        if opposite.len() > TEXT_HISTORY_LIMIT {
            opposite.remove(0);
        }
        entry.last_committed = Some(target.text.clone());
        self.apply_committed_input(field, target.text, target.caret);
        true
    }

    pub(in crate::root) fn commit_input(&mut self, field: InputField, text: String, caret: usize) {
        if !self.input_editable(field) {
            return;
        }
        let (text, caret) = if field == InputField::FileEditor && text.contains("\r\n") {
            let removed = text[..caret].matches("\r\n").count();
            (text.replace("\r\n", "\n"), caret - removed)
        } else {
            (text, caret)
        };
        let old_text = self.committed_input(field).to_owned();
        let old_caret = self
            .text_input
            .selection
            .as_ref()
            .filter(|state| state.field == field && state.text == old_text)
            .map_or(old_text.len(), |state| state.selection.head.byte);
        self.record_text_history(field, old_text, old_caret, &text);
        self.apply_committed_input(field, text, caret);
    }

    pub(super) fn commit_platform_input(
        &mut self, field: InputField, text: String, caret: usize, ended: Option<CompositionEndKind>,
        cx: &mut Context<Self>,
    ) {
        let focus = self.focus;
        self.commit_input(field, text, caret);
        if let Some(kind) = ended {
            self.note_composition_end(field, kind, cx);
        }
        self.notify_text_input((self.focus == focus).then_some(field), cx);
    }

    fn apply_committed_input(&mut self, field: InputField, text: String, caret: usize) {
        self.reset_text_caret();
        self.text_input.end_composition(CompositionEndKind::Cancel, "app_edit");
        match field {
            InputField::Composer => {
                if self.composer.draft != text {
                    self.hash_mention_dismissed = None;
                }
                self.composer.set_draft(text);
                #[cfg(windows)]
                self.text_input.composer_ime.draft.clone_from(&self.composer.draft);
                self.focus = Focus::Composer;
            }
            InputField::ChildFollowUp => self.child_controls.followup_draft = text,
            InputField::ChildApprovalAnswer => self.child_controls.answer_draft = text,
            InputField::Palette => {
                self.palette.edit_query(text);
                self.palette_scroll.scroll_to_item(0);
            }
            InputField::TerminalHistory => self.edit_terminal_history_query(text),
            InputField::SettingsSearch => self.settings.set_query(text),
            InputField::SettingsFilter => self.settings.set_filter_text(text),
            InputField::FinishArchiveKey => self.settings.finish_archive_key = text,
            InputField::AgentMcp(field) => self.settings.agent_mcp.set_text(field, text),
            InputField::ProviderAccountName => {
                if let Some(form) = &mut self.settings.account_form {
                    form.name = text;
                }
            }
            InputField::HermesHost => self.hermes.host = text,
            InputField::HermesProfile => self.hermes.profile = text,
            InputField::PluginSettingsUrl => self.plugins.set_editing_url_text(text),
            InputField::NativePlugin(id, key) => {
                if let Some(plugin) = super::super::plugin_host::native_plugin(id) {
                    plugin.set_field_text(self, key, text);
                }
            }
            InputField::BundleSource => self.settings.bundles.text = text,
            InputField::CustomPluginName => self.plugins.custom_name = text,
            InputField::CustomPluginUrl => self.plugins.custom_url = text,
            InputField::PluginPageUrl => self.plugins.page_url_draft = text,
            InputField::PluginBookmarkTitle => self.plugins.bookmark_title = text,
            InputField::PluginBookmarkUrl => self.plugins.bookmark_url = text,
            InputField::Find => self.set_find_query(text),
            InputField::FileFilter => self.set_project_file_query(text),
            InputField::DiffSearch => self.set_diff_search_query(text),
            InputField::CommitMessage => self.set_commit_message(text),
            InputField::PlanEditor => self.plan.draft = text,
            InputField::FileEditor | InputField::FileRevision => self.set_file_document_text(field, text),
            InputField::BrowserAddress => self.right_panel.address = text,
            InputField::Preview(field) => self.right_panel.preview.set_text(field, text),
            InputField::DeviceText => self.right_panel.set_device_text(text),
            InputField::IssueSearch => self.github.search = text,
            InputField::GithubDraft(key) => self.github.set_draft(key, text),
            InputField::SidebarFilter => self.set_sidebar_filter_text(text),
            InputField::ThreadRename => {
                if let Some(rename) = &mut self.thread_rename {
                    rename.text = text;
                }
            }
            InputField::Schedule(field) => self.set_schedule_text(field, text),
            InputField::ProviderConfig(field) => self.set_provider_config_text(field, text),
            InputField::Automation(field) => self.set_automation_text(field, text),
            InputField::Delegate(field) => {
                if let Some(dialog) = &mut self.delegate_dialog { dialog.set_text(field, text); }
            }
            InputField::WorkSplit(field) => {
                if let Some(editor) = &mut self.work_splits.editor { editor.set_text(field, text); }
            }
            InputField::Transfer(field) => {
                if let Some(dialog) = &mut self.transfer_dialog { dialog.set_text(field, text); }
            }
            InputField::ForkBranch => {
                if let Some(dialog) = &mut self.fork_dialog { dialog.branch = text; }
            }
            InputField::TerminalSearch => self.set_terminal_search_query(text),
            InputField::Side => self.side.draft = text,
            InputField::Folder | InputField::Model => self.set_picker_query(text),
            InputField::AgentProject(field) => {
                if let Some(editor) = &mut self.project_editor { editor.set_text(field, text); }
            }
            InputField::ProjectMemory(field) => {
                if let Some(dialog) = &mut self.project_memory { dialog.set_text(field, text); }
            }
            InputField::ProjectRoleName(index) => {
                if let Some(dialog) = &mut self.project_assignments { dialog.set_name(index, text); }
            }
            InputField::ProjectRoleModelQuery => {
                if let Some(dialog) = &mut self.project_assignments { dialog.set_model_query(text); }
            }
            InputField::ProjectThreadQuery => {
                if let Some(dialog) = &mut self.project_thread_picker { dialog.set_query(text); }
            }
            InputField::SessionGroupName => {
                if let Some(editor) = &mut self.session_group_editor { editor.name = text; }
            }
            InputField::SessionGroupQuery => {
                if let Some(dialog) = &mut self.session_group_picker { dialog.set_query(text); }
            }
            InputField::WorkspaceName => {
                if let Some(editor) = &mut self.workspace_editor {
                    editor.draft.name = text;
                }
            }
            InputField::Terminal if !text.is_empty() => {
                self.write_terminal_input(text.as_bytes());
            }
            InputField::Terminal => {}
        }
        if field != InputField::Terminal {
            self.set_input_selection(field, Selection::at(caret.into()), None);
        }
    }

    pub(in crate::root) fn reset_child_text_input(&mut self, field: InputField) {
        let input = &mut self.text_input;
        if input.selection.as_ref().is_some_and(|state| state.field == field) {
            input.selection = None;
        }
        if input.composition.as_ref().is_some_and(|state| state.field == field) {
            input.composition = None;
        }
        if input.composition_ended.is_some_and(|state| state.field == field) {
            input.composition_ended = None;
        }
        if input.drag.as_ref().is_some_and(|(drag, _)| *drag == field) {
            input.drag = None;
        }
        input.history.remove(&(field, None));
    }

    pub(in crate::root) fn reset_file_document_input(&mut self) {
        let input = &mut self.text_input;
        let file_field = |field| matches!(field, InputField::FileEditor | InputField::FileRevision);
        if input.selection.as_ref().is_some_and(|state| file_field(state.field)) {
            input.selection = None;
        }
        if input.composition.as_ref().is_some_and(|state| file_field(state.field)) {
            input.end_composition(CompositionEndKind::Cancel, "file_draft_switched");
        }
        input.history.retain(|(field, _), _| !file_field(*field));
        input.file_scroll.set_offset(Point::default());
    }

    pub(in crate::root) fn reset_plan_input(&mut self) {
        let input = &mut self.text_input;
        if input.selection.as_ref().is_some_and(|state| state.field == InputField::PlanEditor) {
            input.selection = None;
        }
        if input.composition.as_ref().is_some_and(|state| state.field == InputField::PlanEditor) {
            input.end_composition(CompositionEndKind::Cancel, "plan_changed");
        }
        input.history.remove(&(InputField::PlanEditor, None));
        input.plan_scroll.set_offset(Point::default());
    }
}
