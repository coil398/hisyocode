use super::*;

impl RootView {
    pub(in crate::root) fn select_diff_mode(&mut self, mode: DiffMode) -> Result<(), String> {
        if self.terminal_remote() && mode != DiffMode::Working {
            return Err("つないだ PC では作業中の差分を表示します".into());
        }
        self.sync_diff_project_target();
        if self.panel_tab() != Some(PanelTab::Diff) { self.show_panel_tab(PanelTab::Diff); }
        let state = &mut self.project_git;
        let history = std::mem::take(&mut state.flow.history_open);
        if state.mode != mode || (mode != DiffMode::Working && !history) {
            state.mode = mode;
            state.choices = None;
            state.selected_choice = None;
            state.choice_open = false;
            state.turn_session = None;
            state.reset_scope();
        }
        if mode == DiffMode::Working || history {
            self.refresh_diff_search();
        }
        Ok(())
    }

    pub(in crate::root) fn open_fanout_diff(&mut self, base: Option<String>) -> Result<(), String> {
        let Some(base) = base else { return self.select_diff_mode(DiffMode::Working); };
        self.select_diff_mode(DiffMode::Turn)?;
        let state = &mut self.project_git;
        state.turn_session = self.list.selected_session().map(|session| (session.id.clone(), session.turns.len()));
        state.choices = Some(vec![DiffChoice {
            label: "送信前からの差分".into(),
            scope: Some(DiffScope::Turn { turn: 0, from_commit: base, to_commit: None }),
            summary: None,
            turn_index: None,
        }]);
        state.selected_choice = Some(0);
        state.reset_scope();
        Ok(())
    }

    pub(in crate::root) fn sync_scoped_diff(&mut self, cx: &mut Context<Self>) {
        if self.panel_tab() != Some(PanelTab::Diff) || self.project_git.flow.history_open {
            if self.focus == Focus::DiffSearch { self.focus_composer(); }
            return;
        }
        if self.focus == Focus::DiffSearch && !self.diff_search_open() {
            self.focus_composer();
        }
        let Some(project @ ProjectTarget::Local(_)) = self.project_git.project.clone() else { return; };
        let mode = self.project_git.mode;
        let session = (mode == DiffMode::Turn).then(|| self.list.selected_session()).flatten();
        let turn_session = session.map(|session| (session.id.clone(), session.turns.len()));
        let state = &mut self.project_git;
        if state.turn_session != turn_session {
            let same_session = state.turn_session.as_ref().zip(turn_session.as_ref())
                .is_some_and(|(old, new)| old.0 == new.0);
            state.turn_session = turn_session.clone();
            if same_session {
                state.scoped_diff_generation += 1;
                state.scoped_pending = true;
                state.scoped_reading = false;
            } else {
                let initial_turn_load = state.choices.is_none() && state.scoped_pending;
                let queued = state.review.queued;
                state.choices = None;
                state.selected_choice = None;
                state.reset_scope();
                state.review.queued = initial_turn_load && queued;
            }
        }
        if state.scoped_reading || !std::mem::take(&mut state.scoped_pending) {
            return;
        }
        state.scoped_reading = true;
        let generation = state.scoped_diff_generation;
        let previous_choice = state.selected_choice.and_then(|index| state.choices.as_ref()?.get(index)).cloned();
        let session = session.cloned();
        cx.spawn(async move |view, cx| {
            let ProjectTarget::Local(directory) = project.clone() else { return; };
            let result = cx.background_executor().spawn(async move {
                read_scoped_diff(&directory, mode, session.as_ref(), previous_choice)
            }).await;
            let _ = view.update(cx, |root, cx| {
                if root.project_target().ok().as_ref() != Some(&project)
                    || (mode == DiffMode::Turn && root.list.selected_session()
                        .map(|session| (session.id.clone(), session.turns.len())) != turn_session)
                {
                    return;
                }
                let initial = root.project_git.scoped_files.unread();
                if root.project_git.accept_scoped_diff(&project, mode, generation, result) {
                    root.refresh_diff_search();
                    if initial { root.jump_to_first_diff_hit(); }
                    root.notify_right_panel(cx);
                } else if root.project_git.review.queued {
                    root.notify_right_panel(cx);
                }
            });
        }).detach();
    }

    pub(super) fn select_diff_choice(&mut self, index: usize) {
        let state = &mut self.project_git;
        state.choice_open = false;
        state.selected_choice = Some(index);
        state.reset_scope();
    }

    pub(super) fn render_diff_choices(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let state = &self.project_git;
        if !state.mode.has_choices() { return None; }
        let choices = state.choices.as_deref().unwrap_or_default();
        let label = state.selected_choice.and_then(|index| choices.get(index)).map(|choice| choice.label.as_str())
            .unwrap_or(match state.mode {
                DiffMode::Turn => "ターンがありません",
                DiffMode::Branch => "比較するブランチがありません",
                _ => "コミットがありません",
            });
        let label = if state.scoped_files.unread() && choices.is_empty() { "読み込み中…" } else { label };
        let theme = Theme::current();
        Some(div().px(theme::SP_3).pb(theme::SP_2).child(div().relative().child(
            ui::button_shell("diff-choice", ButtonVariant::Ghost, state.choice_open, !choices.is_empty(), theme)
                .max_w_full().justify_start()
                .child(theme::single_line(label.to_owned()).min_w_0())
                .child(ui::animated_disclosure_icon(state.choice_open, theme::SP_3, theme.fg[1]))
                .on_click(cx.listener(|root, _: &ClickEvent, _, cx| {
                    root.project_git.choice_open = !root.project_git.choice_open;
                    cx.notify();
                }))
                .when(state.choice_open, |button| button.child(
                    div().absolute().inset_0().child(ui::trigger_popover(gpui::Corner::TopLeft,
                        ui::popover_surface(theme).id("diff-choice-menu").min_w_0().w(theme::SP_12 * 6.)
                            .overflow_y_scroll().on_mouse_down_out(cx.listener(|root, _, _, cx| {
                                root.project_git.choice_open = false;
                                cx.notify();
                            }))
                            .children(choices.iter().enumerate().map(|(index, choice)| {
                                ui::menu_row(("diff-choice-option", index), None, choice.label.clone(),
                                    state.selected_choice == Some(index), true, theme)
                                    .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                                        cx.stop_propagation();
                                        root.select_diff_choice(index);
                                        cx.notify();
                                    }))
                            })),
                        Some(px(250.)),
                    )),
                )),
        )).into_any_element())
    }

    pub(in crate::root) fn diff_search_open(&self) -> bool {
        self.project_git.search.open && !self.project_git.flow.history_open && self.panel_tab() == Some(PanelTab::Diff)
    }

    pub(in crate::root) fn toggle_diff_search(&mut self) {
        self.sync_diff_project_target();
        let was_open = self.diff_search_open();
        self.show_panel_tab(PanelTab::Diff);
        self.project_git.flow.history_open = false;
        if was_open {
            self.project_git.search = DiffSearch::default();
            if self.focus == Focus::DiffSearch { self.focus_composer(); }
        } else {
            self.palette.close();
            self.project_git.search.open = true;
            self.focus = Focus::DiffSearch;
            self.refresh_diff_search();
        }
    }

    pub(in crate::root) fn diff_search_query(&self) -> &str {
        &self.project_git.search.query
    }

    pub(in crate::root) fn set_diff_search_query(&mut self, text: String) {
        let search = &mut self.project_git.search;
        if search.query == text { return; }
        search.jump_pending = !text.trim().is_empty();
        search.query = text;
        search.hits.clear();
        search.selected = None;
        search.reveal.set(false);
        self.refresh_diff_search();
        self.jump_to_first_diff_hit();
    }

    pub(in crate::root) fn refresh_diff_search(&mut self) {
        let state = &self.project_git;
        if !self.diff_search_open() || state.search.query.trim().is_empty() {
            return;
        }
        let query = &state.search.query;
        let ignore = self.fill.prefs.diff_ignore_whitespace;
        let hits: Vec<_> = state.visible_files().data.as_ref()
            .into_iter().flatten().enumerate().flat_map(|(file_index, file)| {
                let Some(Ok(patch)) = state.patch(file) else { return Vec::new(); };
                let filtered = ignore.then(|| project_git::ignore_whitespace(patch));
                let mut hits = project_git::search_diff_files(std::slice::from_ref(filtered.as_ref().unwrap_or(patch)), query);
                for hit in &mut hits { hit.file_index = file_index; }
                hits
            }).collect();
        if hits == state.search.hits { return; }
        let previous = state.search.selected.and_then(|index| state.search.hits.get(index));
        let selected = previous.and_then(|hit| hits.iter().position(|candidate| {
            candidate.path == hit.path && candidate.hunk_index == hit.hunk_index && candidate.line_index == hit.line_index
                && candidate.line_number == hit.line_number && candidate.preview == hit.preview
        }));
        self.project_git.search.hits = hits;
        self.project_git.search.selected = selected;
    }

    pub(super) fn jump_to_first_diff_hit(&mut self) {
        let search = &self.project_git.search;
        if self.diff_search_open() && search.jump_pending && !search.hits.is_empty() {
            self.jump_to_diff_hit(0);
        }
    }

    pub(in crate::root) fn step_diff_search(&mut self, forward: bool) {
        if !self.diff_search_open() { return; }
        let search = &self.project_git.search;
        let count = search.hits.len();
        if count == 0 { return; }
        let index = match search.selected {
            Some(index) if forward => (index + 1) % count,
            Some(index) => index.checked_sub(1).unwrap_or(count - 1),
            None if forward => 0,
            None => count - 1,
        };
        self.jump_to_diff_hit(index);
    }

    fn jump_to_diff_hit(&mut self, index: usize) {
        let Some(hit) = self.project_git.search.hits.get(index) else { return; };
        let item_ix = hit.file_index;
        let Some((key, page, offset)) = self.diff_row_position(item_ix, hit.hunk_index, hit.line_index) else { return; };
        let state = &mut self.project_git;
        state.search.selected = Some(index);
        state.search.jump_pending = false;
        state.search.reveal.set(true);
        state.visible_display_mut().insert(key, FileDisplay { open: true, page });
        state.list.0.scroll_to(gpui::ListOffset { item_ix, offset_in_item: offset });
    }

    pub(super) fn diff_row_position(&self, file_index: usize, hunk_index: usize, line_index: usize)
        -> Option<((PathBuf, bool), usize, gpui::Pixels)> {
        let state = &self.project_git;
        let file = state.visible_files().data.as_ref()?.get(file_index)?;
        let patch = state.patch(file)?.ok()?;
        let filtered = self.fill.prefs.diff_ignore_whitespace.then(|| project_git::ignore_whitespace(patch));
        let patch = filtered.as_ref().unwrap_or(patch);
        let preceding: usize = patch.hunks.iter().take(hunk_index).map(|hunk| hunk.lines.len()).sum();
        let page = (preceding + line_index) / PATCH_PAGE_LINES;
        let line = patch.hunks.get(hunk_index)?.lines.get(line_index)?;
        let rem = theme::text_rem_size(self.fill.prefs.text_size);
        let row_height = theme::DIFF_LINE_H.to_pixels(rem);
        let hunk_height = theme::DIFF_HUNK_H.to_pixels(rem);
        let mut offset = theme::DIFF_FILE_H.to_pixels(rem) + row_height * patch.summary.len() as f32;
        for (hunk, lines) in page_slices(patch, page).1 {
            offset += hunk_height;
            let (rows, row) = if self.fill.prefs.diff_split {
                let rows = project_git::split_rows(lines);
                let row = rows.iter().position(|(left, right)| left.iter().chain(right).any(|item| std::ptr::eq(*item, line)));
                (rows.len(), row.or_else(|| (hunk == hunk_index && line.mark == '\\').then_some(rows.len())))
            } else {
                (lines.len(), lines.iter().position(|item| std::ptr::eq(item, line)))
            };
            if let Some(row) = row {
                offset += row_height * row as f32;
                break;
            }
            offset += row_height * rows as f32;
        }
        Some(((file.path.clone(), file.untracked), page, offset))
    }

    pub(super) fn render_diff_search(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = Theme::current();
        let search = &self.project_git.search;
        let hit = search.selected.and_then(|index| search.hits.get(index));
        div().px(theme::SP_3).pb(theme::SP_2)
            .child(div().flex().items_center().gap(theme::SP_1)
                .child(ui::input_shell("diff-search-input", self.focus == Focus::DiffSearch, false, theme)
                    .h(theme::CONTROL_H).px(theme::SP_2).flex_1().min_w_0().flex().items_center()
                    .child(input_field(&self.text_input, InputField::DiffSearch, &search.query, "差分の中を検索", cx).w_full().min_w_0()))
                .child(div().text_size(theme::TEXT_XS).flex_shrink_0()
                    .child(format!("{} / {}", search.selected.map_or(0, |index| index + 1), search.hits.len())))
                .children([("diff-search-prev", "前へ", false), ("diff-search-next", "次へ", true)].map(|(id, label, forward)| {
                    ui::button_shell(id, ButtonVariant::Ghost, false, !search.hits.is_empty(), theme).h(theme::CONTROL_SM_H)
                        .child(label).on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                            root.step_diff_search(forward);
                            cx.notify();
                        }))
                }))
                .child(ui::icon_close_button("diff-search-close", "検索を閉じる", theme)
                    .on_click(cx.listener(|root, _: &ClickEvent, _, cx| { root.toggle_diff_search(); cx.notify(); }))))
            .when_some(hit.zip(search.selected), |row, (hit, index)| {
                let path = hisyocode_core::project::project_files::relative_label(&hit.path);
                let location = hit.line_number.map_or(path.clone(), |line| format!("{path}:{line}"));
                row.child(ui::menu_row("diff-search-result", None, format!("{location}  {}", hit.preview.trim()),
                    false, true, theme).on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                        root.jump_to_diff_hit(index);
                        cx.notify();
                    })))
            })
            .into_any_element()
    }
}
