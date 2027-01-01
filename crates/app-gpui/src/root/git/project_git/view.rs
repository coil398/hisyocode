use super::*;

impl RootView {
    pub(in crate::root) fn render_diff_panel(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = Theme::current();
        let files = self.project_git.visible_files();
        let unavailable = files.error.as_ref().and_then(|_| self.folder_unavailable());
        let error = files.error.as_ref().filter(|_| unavailable.is_none()).map(|error| {
            div().p(theme::SP_3).flex_shrink_0().child(ui::error_banner_shell(theme)
                .id("diff-error").debug_selector(|| "diff-error".into()).tooltip(theme::tooltip(error.clone()))
                .child("差分を読み込めませんでした"))
        });
        let body = match &files.data {
            _ if unavailable.is_some() => crate::ui::empty_message(unavailable.map(Into::into), theme).into_any_element(),
            None if error.is_some() => div().into_any_element(),
            None => {
                let label = if self.project_git.project.is_none() {
                    self.folder_unavailable().map(Into::into)
                } else if self.project_git.last_read.is_some() && self.project_git.branches.is_none() {
                    Some("Git リポジトリがありません".into())
                } else if self.project_git.reading || !self.project_git.working() {
                    Some("読み込み中…".into())
                } else {
                    None
                };
                crate::ui::empty_message(label, theme).into_any_element()
            }
            Some(files) if files.is_empty() => crate::ui::empty_message(None, theme).into_any_element(),
            Some(_) => list(self.project_git.list.0.clone(), cx.processor(|root, index, _, cx| {
                let file = root.project_git.visible_files().data.as_ref()
                    .and_then(|files| files.get(index).map(|file| (file, files.len())));
                file.map_or_else(|| div().into_any_element(), |(file, count)| root.render_file_diff(index, file, count, cx))
            })).flex_1().min_h_0().into_any_element(),
        };
        let tabs = crate::ui::tabs("diff-tabs", theme);
        let state = &self.project_git;
        let history = state.flow.history_open && !self.terminal_remote();
        let (split, ignore) = (self.fill.prefs.diff_split, self.fill.prefs.diff_ignore_whitespace);
        let layout = ui::segment_control("diff-layout", theme);
        div().id("diff-panel").flex().flex_col().flex_1().min_h_0().min_w_0()
            .children(self.render_repo_switch("diff-repo-switch", cx)
                .map(|switch| div().px(theme::SP_3).py(theme::SP_1).child(switch)))
            .children(self.render_flow_bar(cx))
            .when(self.editable_diff_repo(), |panel| panel.child(self.render_diff_commit(cx)))
            .when(!self.terminal_remote(), |panel| panel.child(
                div().px(theme::SP_3).overflow_x_hidden().child(
                    tabs.row(DiffMode::ALL.into_iter().map(|mode| {
                        let label = mode.label();
                        let selector = match mode {
                            DiffMode::Turn => "ターンの差分",
                            DiffMode::Branch => "ブランチを比較",
                            _ => label,
                        };
                        tabs.item(label, label, !history && state.mode == mode, true)
                            .debug_selector(move || format!("diff-tab-{selector}"))
                            .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                                root.last_error = root.select_diff_mode(mode).err();
                                cx.notify();
                            }))
                    }).chain(std::iter::once(
                        tabs.item("履歴", "履歴", history, true).debug_selector(|| "diff-tab-履歴".into())
                            .on_click(cx.listener(|root, _: &ClickEvent, _, cx| {
                                root.project_git.flow.history_open = true;
                                root.project_git.choice_open = false;
                                if root.focus == Focus::DiffSearch { root.focus_composer(); }
                                cx.notify();
                            })),
                    ))).flex_wrap(),
                ),
            ))
            .children((!history && !self.terminal_remote()).then(|| self.render_diff_choices(cx)).flatten())
            .child(div().flex().flex_wrap().items_center().gap(theme::SP_1)
                .px(theme::SP_3).py(theme::SP_2).flex_shrink_0()
                .child(layout.row([(false, "一列"), (true, "左右並べ")].map(|(value, label)| {
                    layout.item(label, label, split == value, true)
                        .debug_selector(move || format!("diff-layout-{label}"))
                        .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                            root.fill.prefs.diff_split = value;
                            root.save_right_panel();
                            cx.notify();
                        }))
                })))
                .child(ui::button_shell("diff-ignore-whitespace", ButtonVariant::Ghost, ignore, true, theme)
                    .h(theme::CONTROL_SM_H).px_2()
                    .child(theme::single_line("空白を無視").text_size(theme::TEXT_XS))
                    .debug_selector(|| "diff-ignore-whitespace".into())
                    .on_click(cx.listener(|root, _: &ClickEvent, _, cx| {
                        root.fill.prefs.diff_ignore_whitespace = !root.fill.prefs.diff_ignore_whitespace;
                        root.save_right_panel();
                        root.refresh_diff_search();
                        cx.notify();
                    })))
                .when(!history, |row| row.child(
                    ui::icon_button("diff-search", Icon::Search, "差分の中を検索", ButtonVariant::Ghost, self.diff_search_open(), true, theme)
                        .on_click(cx.listener(|root, _: &ClickEvent, window, cx| {
                            root.toggle_diff_search();
                            root.ensure_focus_for_window(window, cx).focus(window);
                            cx.notify();
                        })),
                ))
                .when(!history && self.review_available(), |row| row.child(ui::compact_button(
                    "diff-review-toggle", "AI レビュー", ButtonVariant::Ghost, state.review.open, true, theme)
                    .on_click(cx.listener(|root, _: &ClickEvent, _, cx| {
                        root.project_git.review.open = !root.project_git.review.open;
                        cx.notify();
                    }))))
                .when(!history, |row| row.child(ui::compact_button(
                    "diff-ask-side", "横で質問", ButtonVariant::Ghost, false,
                    state.visible_files().data.as_ref().is_some_and(|files| !files.is_empty()), theme)
                    .debug_selector(|| "diff-ask-side".into())
                    .on_click(cx.listener(|root, _: &ClickEvent, window, cx| {
                        root.last_error = root.ask_about_diff(None).err();
                        root.ensure_focus_for_window(window, cx).focus(window);
                        cx.notify();
                    }))))
                .when(!self.terminal_remote(), |row| row
                    .child(super::super::command_button(cx, "review.guide", "レビュー", theme))))
            .when_some(state.scoped_summary.as_ref().filter(|_| !history), |panel, text| panel.child(
                div().id("diff-summary").max_h(theme::SP_12 * 3.).overflow_y_scroll()
                    .px(theme::SP_3).py(theme::SP_2).text_size(theme::TEXT_SM).child(text.clone()),
            ))
            .when(!history && self.review_available() && state.review.open, |panel| panel.child(self.render_diff_review(cx)))
            .when(self.diff_search_open(), |panel| panel.child(self.render_diff_search(cx)))
            .when(state.can_comment() && !self.cached_diff_comments().is_empty(), |panel| panel.child(self.render_diff_comments(cx)))
            .children(error.filter(|_| !history))
            .child(if history { self.render_history(cx) } else { body })
            .into_any_element()
    }

    fn render_diff_commit(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = Theme::current();
        let state = &self.project_git.commit;
        let available = self.diff_action_available();
        let staged = self.project_git.staged_count.unwrap_or(0);
        let can_commit = available && staged > 0 && !state.message.trim().is_empty();
        let can_push = available && self.project_git.branches.as_ref().is_some_and(|branches| branches.has_head);
        div().flex().flex_col().gap(theme::SP_2).px(theme::SP_3).py(theme::SP_2).flex_shrink_0()
            .child(div().flex().items_center().gap(theme::SP_2)
                .child(ui::compact_button("diff-commit-toggle", "コミット欄", ButtonVariant::Ghost, state.open, true, theme)
                    .debug_selector(|| "diff-commit-toggle".into())
                    .on_click(cx.listener(|root, _: &ClickEvent, window, cx| {
                        if root.project_git.commit.open {
                            root.project_git.commit.open = false;
                            if root.focus == Focus::CommitMessage { root.focus_composer(); }
                        } else {
                            root.last_error = root.open_diff_commit(false).err();
                        }
                        root.ensure_focus_for_window(window, cx).focus(window);
                        cx.notify();
                    })))
                .when(staged > 0, |row| row.child(div().text_size(theme::TEXT_MICRO).font_family(theme::font_mono())
                    .text_color(rgb(theme.fg[1])).child(format!("ステージ {staged} 件")))))
            .when(state.open, |section| section
                .child(ui::input_shell("diff-commit-field", self.focus == Focus::CommitMessage, false, theme)
                    .w_full().min_w_0().px(theme::SP_2).py(theme::SP_1)
                    .debug_selector(|| "diff-commit-field".into())
                    .child(input_field(&self.text_input, InputField::CommitMessage, &state.message, "コミットメッセージ", cx)))
                .child(div().flex().flex_wrap().items_center().gap(theme::SP_1)
                    .child(ui::compact_button("diff-commit-draft", if state.drafting { "作成中…" } else { "AI 文案" },
                        ButtonVariant::Secondary, false, available && staged > 0, theme)
                        .when(available && staged > 0, |button| button.on_click(cx.listener(|root, _: &ClickEvent, _, cx| {
                            root.project_git.commit.queued = Some(DiffAction::Draft);
                            cx.notify();
                        }))))
                    .children([("diff-commit-submit", "コミット", false), ("diff-commit-push", "コミットして push", true)]
                        .map(|(id, label, push)| {
                            ui::compact_button(id, label, if push { ButtonVariant::Secondary } else { ButtonVariant::Primary },
                                false, can_commit, theme)
                                .debug_selector(move || id.into())
                                .when(can_commit, |button| button.on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                                    root.project_git.commit.queued = Some(DiffAction::Commit { push });
                                    cx.notify();
                                })))
                        }))
                    .child(ui::compact_button("diff-push", "push", ButtonVariant::Secondary, false, can_push, theme)
                        .when(can_push, |button| button.on_click(cx.listener(|root, _: &ClickEvent, _, cx| {
                            root.project_git.commit.queued = Some(DiffAction::Push);
                            cx.notify();
                        }))))))
            .into_any_element()
    }

    fn diff_edit_button(
        &self, edit: DiffEdit, index: usize, path: &Path, hunk: Option<usize>, cx: &mut Context<Self>,
    ) -> gpui::Stateful<gpui::Div> {
        let enabled = self.diff_action_available();
        let label = edit.label();
        let path = path.to_path_buf();
        let theme = Theme::current();
        // ファイルの見出しは名前に幅を残すため、アイコンだけにする。
        let button = if hunk.is_some() {
            ui::compact_button(label, label, ButtonVariant::Ghost, false, enabled, theme)
        } else {
            ui::icon_button(label, edit.icon(), label, ButtonVariant::Ghost, false, enabled, theme)
        };
        button.flex_shrink_0()
            .debug_selector(move || format!("diff-{}-{label}", if hunk.is_some() { "hunk" } else { "file" }))
            .when(enabled, |button| button.on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                root.queue_diff_edit(edit, index, &path, hunk);
                cx.notify();
            })))
    }

    fn render_diff_comments(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = Theme::current();
        let comments = self.cached_diff_comments();
        div().id("diff-comments").px_2().py_1().border_b_1().border_color(rgb(theme.line))
            .text_size(theme::TEXT_XS)
            .child(div().flex().flex_wrap().items_center().gap_1()
                .child(format!("コメント {} 件", comments.len()))
                .children([
                    ("diff.insertComments", "入力欄へ入れる"),
                    ("diff.sendComments", "AI にまとめて送る"),
                    ("diff.clearComments", "すべて消す"),
                ].map(|(command, label)| super::super::command_button(cx, command, label, theme))))
            .child(div().id("diff-comments-list").max_h(theme::SP_12 * 3.).overflow_y_scroll()
                .children(comments.iter().map(|item| {
                    let path = PathBuf::from(&item.file);
                    let line = item.line as usize;
                    let old = item.side == Some(CommentSide::Old);
                    let label = diff_comments::location_label(item);
                    div().id(gpui::SharedString::from(item.id.clone())).flex().items_start().gap_1()
                        .child(ui::compact_button("diff-comment-location", label.clone(), ButtonVariant::Ghost, false, true, theme)
                            .tooltip(theme::tooltip(label))
                            .debug_selector({
                                let id = item.id.clone();
                                move || format!("diff-comment-location-{id}")
                            })
                            .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                                let result = if old {
                                    root.terminal_project().map(|project| root.load_head_file_view(project, path.clone(), line))
                                } else {
                                    root.diff_comment_cwd().and_then(|cwd| root.load_file_view_at(&cwd.join(&path), Some(line)))
                                };
                                root.last_error = result.err();
                                cx.notify();
                            })))
                        .child(div().flex_1().min_w_0().child(item.body.clone()))
                        .child(Self::diff_comment_delete_button(item, cx))
                })))
            .into_any_element()
    }

    fn diff_comment_delete_button(item: &DiffComment, cx: &mut Context<Self>) -> gpui::Stateful<gpui::Div> {
        let id = item.id.clone();
        ui::icon_close_button("diff-comment-delete", "コメントを削除", Theme::current())
            .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                root.last_error = root.command_with_value("diff.deleteComment", &id).err();
                cx.notify();
            }))
    }

    fn diff_line_number(
        path: &Path, side: CommentSide, line: Option<u32>, enabled: bool, cx: &mut Context<Self>,
    ) -> gpui::Stateful<gpui::Div> {
        let theme = Theme::current();
        let side_label = match side { CommentSide::Old => "old", CommentSide::New => "new" };
        div().id((side_label, line.unwrap_or_default() as usize))
            .w(px(36.)).pr_1().flex_shrink_0().text_right().text_color(rgb(theme.fg[1]))
            .child(line.map(|n| n.to_string()).unwrap_or_default())
            .when_some(line.filter(|_| enabled), |cell, line| {
                let path = path.to_path_buf();
                let selector = format!("diff-comment-{side_label}-{line}");
                cell.cursor_pointer().debug_selector(move || selector.clone())
                    .on_click(cx.listener(move |root, event: &ClickEvent, window, cx| {
                        root.last_error = root.comment_at_diff_line(&path, line, side, event.modifiers().shift).err();
                        root.ensure_focus_for_window(window, cx).focus(window);
                        cx.notify();
                    }))
            })
    }

    fn inline_diff_comments(
        comments: &[&DiffComment], old: Option<u32>, new: Option<u32>, cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        let theme = Theme::current();
        comments.iter().filter(|item| {
            let terminal = match item.side {
                Some(CommentSide::Old) => old,
                _ => new,
            };
            terminal == Some(item.end_line.unwrap_or(item.line))
        }).map(|item| {
            div().id(gpui::SharedString::from(item.id.clone())).px_2().flex().items_start().gap_1()
                .text_size(theme::TEXT_MICRO).text_color(rgb(theme.fg[1]))
                .child(div().flex_1().min_w_0().child(item.body.clone()))
                .child(Self::diff_comment_delete_button(item, cx))
                .into_any_element()
        }).collect()
    }

    fn render_file_diff(&self, index: usize, file: &FileDiff, count: usize, cx: &mut Context<Self>) -> AnyElement {
        let theme = Theme::current();
        let state = &self.project_git;
        let path = file.path.clone();
        let open_path = path.clone();
        let open = state.open(file, count);
        let untracked = file.untracked;
        let label = hisyocode_core::project::project_files::relative_label(&path);
        let (folder, name) = label.rsplit_once('/').unwrap_or(("", &label));
        let (folder, name) = (folder.to_owned(), name.to_owned());
        let patch = state.patch(file);
        let filtered = self.fill.prefs.diff_ignore_whitespace
            .then(|| patch.and_then(Result::ok).map(project_git::ignore_whitespace)).flatten();
        let patch = filtered.as_ref().map_or(patch, |filtered| Some(Ok(filtered)));
        let page = state.visible_display().get(&(path.clone(), untracked)).map_or(0, |display| display.page);
        div().id(("diff-file", index)).border_b_1().border_color(rgb(theme.line))
            .child(div().flex().items_center().gap_1().px_1().h(theme::DIFF_FILE_H).bg(rgb(theme.bg[1]))
                .child(ui::button_shell(("diff-collapse", index), ButtonVariant::Ghost, false, true, theme)
                    .tooltip(theme::tooltip(label))
                    .child(ui::animated_disclosure_icon(open, theme::SP_2 + theme::SP_1_5, theme.fg[1]))
                    .child(ui::icon(Icon::FileDiff, theme::SP_2 + theme::SP_1_5, theme.fg[1]))
                    .child(theme::single_line(name).debug_selector(move || format!("diff-file-name-{index}")))
                    .child(theme::single_line(folder).flex_1()
                        .text_size(theme::TEXT_XS).text_color(rgb(theme.fg[2])))
                    .justify_start().flex_1().flex_shrink().min_w_0()
                    .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                        let state = &mut root.project_git;
                        state.visible_display_mut().entry((path.clone(), untracked)).or_default().open = !open;
                        if state.working() && untracked && !open {
                            if state.patches.get(&path).is_some_and(|patch| patch.result.is_err()) {
                                state.patches.remove(&path);
                            }
                            if !state.patches.contains_key(&path) {
                                root.load_untracked_patch(path.clone(), cx);
                            }
                        }
                        cx.notify();
                    })))
                .when(untracked, |header| header.child(
                    div().text_size(crate::theme::TEXT_MICRO).text_color(rgb(theme.fg[1])).child("新規")))
                .when_some(patch.and_then(Result::ok), |header, patch| header
                    .when(patch.added > 0, |header| header.child(
                        div().text_color(rgb(theme.success)).text_size(theme::TEXT_MICRO)
                            .font_family(theme::font_mono()).child(format!("+{}", patch.added))))
                    .when(patch.removed > 0, |header| header.child(
                        div().text_color(rgb(theme.danger)).text_size(theme::TEXT_MICRO)
                            .font_family(theme::font_mono()).child(format!("−{}", patch.removed)))))
                .when(self.panel_tab() == Some(PanelTab::Diff), |header| {
                    let path = file.path.clone();
                    header.child(ui::icon_button(("diff-file-ask-side", index), Icon::MessageCircle,
                        "この差分を横で質問", ButtonVariant::Ghost, false, true, theme)
                        .debug_selector(move || format!("diff-file-ask-side-{index}"))
                        .on_click(cx.listener(move |root, _: &ClickEvent, window, cx| {
                            root.last_error = root.ask_about_diff(Some((&path, untracked))).err();
                            root.ensure_focus_for_window(window, cx).focus(window);
                            cx.notify();
                        })))
                })
                .when(self.panel_tab() == Some(PanelTab::Diff), |header| header
                    .children(self.diff_edits(false).iter().map(|&edit| self.diff_edit_button(edit, index, &file.path, None, cx))))
                .when(!file.deleted && !self.terminal_remote(), |header| header.child(
                    ui::icon_button(("diff-view-file", index), Icon::File, "ファイルを開く", ButtonVariant::Ghost, false, true, theme)
                        .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                            root.last_error = root.open_diff_file(&open_path).err();
                            cx.notify();
                        })))))
            .when(open, |section| section.child(match patch {
                Some(Ok(patch)) => self.render_patch(index, patch, page, None, cx),
                Some(Err(error)) => div().px_2().py_1().text_size(crate::theme::TEXT_XS)
                    .text_color(rgb(theme.danger)).child(error.clone()).into_any_element(),
                None => div().px_2().py_1().text_size(crate::theme::TEXT_XS)
                    .child("読み込み中…").into_any_element(),
            }))
            .into_any_element()
    }

    pub(in crate::root) fn render_patch(&self, index: usize, file: &FileDiff, page: usize, commit: Option<&str>, cx: &mut Context<Self>) -> AnyElement {
        let theme = Theme::current();
        let syntax = Syntax::for_path(&file.path);
        let total: usize = file.hunks.iter().map(|hunk| hunk.lines.len()).sum();
        let (page, hunks) = page_slices(file, page);
        let end = (page + 1) * PATCH_PAGE_LINES;
        let split = self.fill.prefs.diff_split;
        let key = (file.path.clone(), file.untracked);
        let flow = &self.project_git.flow;
        let show_owner = commit.is_none() && self.project_git.can_comment() && flow.tracks(&file.path);
        let prepare = |line: &project_git::Line| {
            let limit = line.text.floor_char_boundary(2048);
            let mut text = line.text[..limit].replace('\t', "    ").trim_end_matches('\r').to_owned();
            if limit < line.text.len() {
                text.push('…');
            }
            let colors = syntax.map_or_else(Vec::new, |syntax| syntax.highlights(&text, theme));
            StyledText::new(text).with_highlights(colors)
        };
        let comment_project = if commit.is_none() && self.project_git.can_comment() { self.terminal_project().ok() } else { None };
        let comment_path = comment_project.as_ref().map(|project| self.diff_comment_path(project, &file.path));
        let comments = comment_path.as_ref().map_or_else(Vec::new, |path| {
            let label = hisyocode_core::project::project_files::relative_label(path);
            self.cached_diff_comments().iter().filter(|item| item.file == label).collect()
        });
        let can_comment = comment_project.is_some();
        let review = &self.project_git.review;
        let review_items = if commit.is_none() && self.panel_tab() == Some(PanelTab::Diff) {
            self.project_git.visible_files().data.as_ref()
                .map_or_else(Vec::new, |files| review.findings.iter()
                    .filter(|item| review_file_index(item, files) == Some(index)).collect())
        } else { Vec::new() };
        let review_active = review_items.iter().copied().find(|item| review.active_finding == Some(item.id));
        let review_hit = |old, new| review_active.is_some_and(|item| review_location_matches(item, old, new));
        let selected = (commit.is_none() && self.diff_search_open()).then(||
            self.project_git.search.selected.and_then(|selected| self.project_git.search.hits.get(selected))
        ).flatten().filter(|hit| hit.file_index == index && hit.path == file.path);
        let highlight = Theme::mix(theme.accent, theme.card, 20);
        let tint = |mark: char| match mark {
            '+' => Some(Theme::mix(theme.success, theme.card, 13)),
            '-' => Some(Theme::mix(theme.danger, theme.card, 13)),
            _ => None,
        };
        let mono = || div().flex().flex_col().font_family(crate::theme::font_mono()).text_size(crate::theme::TEXT_XS);
        let notes = |old, new, cx: &mut Context<Self>| -> Vec<AnyElement> {
            let mut notes = Self::inline_diff_comments(&comments, old, new, cx);
            notes.extend(self.inline_review_findings(&review_items, old, new, cx));
            notes
        };
        let mut scroll = ui::HorizontalScroll::new(if split { "diff-split-lines" } else { "diff-lines" }, theme);
        for (hunk_index, lines) in hunks {
            let hunk = &file.hunks[hunk_index];
            let selected = selected.filter(|hit| hit.hunk_index == hunk_index)
                .and_then(|hit| hunk.lines.get(hit.line_index));
            let is_selected = |line: &project_git::Line| selected.is_some_and(|target| std::ptr::eq(target, line));
            let path = file.path.clone();
            let target = lines.iter().find(|line| line.mark == '+').and_then(|line| line.new)
                .or_else(|| lines.iter().find_map(|line| line.new))
                .map(|line| (line, CommentSide::New))
                .or_else(|| lines.iter().find_map(|line| line.old).map(|line| (line, CommentSide::Old)));
            scroll = scroll.pinned(div().id(("diff-hunk", hunk_index))
                .child(div().flex().items_center().gap_1().px_2().h(theme::DIFF_HUNK_H).bg(rgb(theme.bg[2]))
                    .text_color(rgb(theme.fg[1])).text_size(crate::theme::TEXT_XS)
                    .child(crate::theme::single_line(hunk.header.clone()).flex_1().min_w_0())
                    .when(commit.is_none() && self.panel_tab() == Some(PanelTab::Diff)
                        && !self.diff_edits(true).is_empty() && project_git::can_apply_hunk(file, hunk_index), |header| {
                            header.children(self.diff_edits(true).iter().map(|&edit| {
                                self.diff_edit_button(edit, index, &file.path, Some(hunk_index), cx)
                            }))
                        })
                    .when_some(target.filter(|_| can_comment), |header, (line, side)| header.child(
                        toolbar_button("diff-comment-hunk", "コメント", "差分にコメント", theme)
                            .on_click(cx.listener(move |root, _: &ClickEvent, window, cx| {
                                root.last_error = root.comment_at_diff_line(&path, line, side, false).err();
                                root.ensure_focus_for_window(window, cx).focus(window);
                                cx.notify();
                            }))))));
            if split {
                let (mut old_rows, mut new_rows) = (Vec::new(), Vec::new());
                for (left, right) in project_git::split_rows(lines) {
                    let mut cell = |line: Option<&project_git::Line>, side: CommentSide| {
                        let old = side == CommentSide::Old;
                        div().flex().h(theme::DIFF_LINE_H).whitespace_nowrap()
                            .when_some(line.and_then(|line| tint(line.mark)), |cell, color| cell.bg(color))
                            .when(line.is_some_and(|line| review_hit(
                                old.then_some(line.old).flatten(), (!old).then_some(line.new).flatten())),
                                |cell| cell.bg(rgb(theme.bg[2])))
                            .when(line.is_some_and(is_selected), |cell| cell.bg(highlight))
                            .when_some(line, |cell, line| cell
                                .child(Self::diff_line_number(&file.path, side, side_line(line, side), can_comment, cx))
                                .when(show_owner && !old, |cell| {
                                    let owner = (line.mark == '+').then(|| flow.is_ai(&file.path, &line.text)).flatten();
                                    cell.child(div().w(px(22.)).flex_shrink_0()
                                        .text_size(crate::theme::TEXT_MICRO)
                                        .text_color(rgb(if owner == Some(true) { theme.accent } else { theme.fg[1] }))
                                        .children(owner.map(|ai| if ai { "AI" } else { "手" })))
                                })
                                .child(prepare(line)))
                    };
                    let old = left.and_then(|line| line.old);
                    let new = right.and_then(|line| line.new);
                    let review_hit = review_hit(old, new);
                    let hit = left.is_some_and(is_selected) || right.is_some_and(is_selected);
                    old_rows.push(cell(left, CommentSide::Old)
                        .when(hit, |row| row.relative().debug_selector(|| "diff-search-highlight".into())
                            .child(reveal_diff_row(self.project_git.search.reveal.clone())))
                        .when(review_hit, |row| row.relative().debug_selector(|| "diff-review-highlight".into())
                            .child(reveal_diff_row(review.reveal.clone()))));
                    new_rows.push(cell(right, CommentSide::New));
                    let notes = notes(old, new, cx);
                    if !notes.is_empty() {
                        scroll = scroll.cells([mono().children(old_rows.drain(..)).into_any_element(), mono().children(new_rows.drain(..)).into_any_element()])
                            .pinned(mono().children(notes));
                    }
                }
                if !old_rows.is_empty() {
                    scroll = scroll.cells([mono().children(old_rows).into_any_element(), mono().children(new_rows).into_any_element()]);
                }
                if let Some(line) = selected.filter(|line| line.mark == '\\' && lines.iter().any(|item| is_selected(item))) {
                    scroll = scroll.pinned(mono().child(div().relative().h(theme::DIFF_LINE_H).bg(highlight)
                        .debug_selector(|| "diff-search-highlight".into()).child(prepare(line))
                        .child(reveal_diff_row(self.project_git.search.reveal.clone()))));
                }
            } else {
                let mut rows = Vec::new();
                for line in lines {
                    let owner = (line.mark == '+').then(|| flow.is_ai(&file.path, &line.text)).flatten();
                    let review_hit = review_hit(line.old, line.new);
                    rows.push(div().flex().items_center().h(theme::DIFF_LINE_H).whitespace_nowrap()
                        .when_some(if is_selected(line) { Some(highlight) } else { tint(line.mark) }, |row, color| row.bg(color))
                        .when(review_hit, |row| row.bg(rgb(theme.bg[2])).relative()
                            .debug_selector(|| "diff-review-highlight".into())
                            .child(reveal_diff_row(review.reveal.clone())))
                        .when(is_selected(line), |row| row.relative()
                            .debug_selector(|| "diff-search-highlight".into())
                            .child(reveal_diff_row(self.project_git.search.reveal.clone())))
                        .child(Self::diff_line_number(&file.path, CommentSide::Old, line.old, can_comment, cx))
                        .child(Self::diff_line_number(&file.path, CommentSide::New, line.new, can_comment, cx))
                        .when(show_owner, |row| row.child(div().w(px(22.)).flex_shrink_0()
                            .text_size(crate::theme::TEXT_MICRO)
                            .text_color(rgb(if owner == Some(true) { theme.accent } else { theme.fg[1] }))
                            .children(owner.map(|ai| if ai { "AI" } else { "手" }))))
                        .child(div().w(px(18.)).flex_shrink_0().child(line.mark.to_string()))
                        .child(prepare(line)));
                    let notes = notes(line.old, line.new, cx);
                    if !notes.is_empty() {
                        scroll = scroll.content(mono().children(rows.drain(..))).pinned(mono().children(notes));
                    }
                }
                if !rows.is_empty() {
                    scroll = scroll.content(mono().children(rows));
                }
            }
        }
        div()
            .children(file.summary.iter().map(|line| div().h(theme::DIFF_LINE_H).flex().items_center().px_2()
                .text_size(crate::theme::TEXT_XS).child(line.clone())))
            .child(scroll)
            .when(total > PATCH_PAGE_LINES, |body| body.child(
                div().flex().items_center().gap_1().p_1()
                    .children([
                        ("diff-prev", "前の行", page.checked_sub(1)),
                        ("diff-next", "次の行", (end < total).then_some(page + 1)),
                    ].into_iter().filter_map(|(id, label, target)| {
                        let target = target?;
                        let key = key.clone();
                        let sha = commit.map(str::to_owned);
                        Some(toolbar_button(id, label, label, theme)
                            .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                                let state = &mut root.project_git;
                                if let Some(sha) = &sha {
                                    state.flow.set_commit_page(sha, &key.0, target);
                                    cx.notify();
                                    return;
                                }
                                state.visible_display_mut().insert(key.clone(), FileDisplay { open: true, page: target });
                                state.list.0.scroll_to(gpui::ListOffset {
                                    item_ix: index,
                                    offset_in_item: px(0.),
                                });
                                cx.notify();
                            })))
                    }))))
            .into_any_element()
    }

    /// 開いているファイルの変更箇所へ順に移る。
    pub(in crate::root) fn step_diff_change(&mut self, forward: bool) {
        if self.panel_tab() != Some(PanelTab::Diff) || self.project_git.flow.history_open {
            return;
        }
        let state = &self.project_git;
        let Some(files) = &state.visible_files().data else { return };
        let rem = theme::text_rem_size(self.fill.prefs.text_size);
        let (line, hunk, file_head) = (
            theme::DIFF_LINE_H.to_pixels(rem), theme::DIFF_HUNK_H.to_pixels(rem), theme::DIFF_FILE_H.to_pixels(rem),
        );
        let mut targets = Vec::new();
        for (file_index, file) in files.iter().enumerate() {
            if !state.open(file, files.len()) {
                continue;
            }
            let Some(Ok(patch)) = state.patch(file) else { continue; };
            let filtered = self.fill.prefs.diff_ignore_whitespace.then(|| project_git::ignore_whitespace(patch));
            let patch = filtered.as_ref().unwrap_or(patch);
            let page = state.visible_display().get(&(file.path.clone(), file.untracked)).map_or(0, |display| display.page);
            let mut offset = file_head + line * patch.summary.len() as f32;
            for (hunk_index, lines) in page_slices(patch, page).1 {
                targets.push((file_index, hunk_index, offset));
                let rows = if self.fill.prefs.diff_split { project_git::split_rows(lines).len() } else { lines.len() };
                offset += hunk + line * rows as f32;
            }
        }
        let current = state.change_cursor;
        let target = if forward {
            targets.iter().find(|(file, hunk, _)| current.is_none_or(|cursor| (*file, *hunk) > cursor)).or(targets.first())
        } else {
            targets.iter().rev().find(|(file, hunk, _)| current.is_some_and(|cursor| (*file, *hunk) < cursor)).or(targets.last())
        };
        let Some(&(file, hunk, offset)) = target else { return };
        let state = &mut self.project_git;
        state.change_cursor = Some((file, hunk));
        state.list.0.scroll_to(gpui::ListOffset { item_ix: file, offset_in_item: offset });
    }

    pub(in crate::root) fn open_diff_file(&mut self, path: &Path) -> Result<(), String> {
        let project = self.terminal_project()?;
        let repo = &self.project_git.branches.as_ref().ok_or("Git リポジトリがありません")?.root;
        let repo = ProjectDirectory::new(repo, project.location.clone())?;
        let root = hisyocode_core::project::project_files::filesystem_root(&repo)?;
        self.load_file_view(&root.join(path))
    }

    fn diff_comment_path(&self, project: &ProjectDirectory, path: &Path) -> PathBuf {
        let Some(branches) = &self.project_git.branches else { return path.to_path_buf() };
        let repo = &branches.root;
        if let Ok(prefix) = repo.strip_prefix(&project.cwd) {
            return prefix.join(path);
        }
        if let Ok(suffix) = project.cwd.strip_prefix(repo) {
            if let Ok(relative) = path.strip_prefix(suffix) {
                return relative.to_path_buf();
            }
            return suffix.components().map(|_| "..").collect::<PathBuf>().join(path);
        }
        path.to_path_buf()
    }

    fn comment_at_diff_line(&mut self, path: &Path, line: u32, side: CommentSide, shift: bool) -> Result<(), String> {
        let project = self.terminal_project()?;
        let relative = self.diff_comment_path(&project, path);
        self.comment_at_line(project, relative, line, side, shift, |root, start, end| {
            let state = &root.project_git;
            let files = state.visible_files().data.as_ref()?;
            let patch = files.iter().rev().filter(|file| file.path == path)
                .find_map(|file| state.patch(file).and_then(Result::ok))?;
            let excerpt = patch.hunks.iter().flat_map(|hunk| &hunk.lines)
                .filter(|line| side_line(line, side).is_some_and(|line| (start..=end).contains(&line)))
                .take(6).map(|line| &line.text[..line.text.floor_char_boundary(400)])
                .collect::<Vec<_>>().join("\n");
            Some(excerpt)
        });
        Ok(())
    }

    pub(in crate::root) fn comment_at_line(
        &mut self, project: ProjectDirectory, path: PathBuf, line: u32, side: CommentSide, shift: bool,
        excerpt: impl FnOnce(&Self, u32, u32) -> Option<String>,
    ) {
        let anchor = self.project_git.comment_anchor.as_ref().filter(|(owner, anchor)| {
            shift && owner == &project && anchor.path == path && anchor.side == side
        });
        let first = anchor.map_or(line, |(_, anchor)| anchor.line);
        if anchor.is_none() {
            self.project_git.comment_anchor = Some((project.clone(), DiffLineAnchor { path: path.clone(), line, side }));
        }
        let (start_line, end) = (first.min(line), first.max(line));
        let end_line = (start_line != end).then_some(end);
        let excerpt = excerpt(self, start_line, end);
        let file = hisyocode_core::project::project_files::relative_label(&path);
        let position = end_line.map_or_else(|| format!("{file}:{start_line}"), |end| format!("{file}:{start_line}-{end}"));
        self.edit_settings_key("diff.comment");
        self.palette.argument_hint = Some(format!("{position} へコメント"));
        self.project_git.comment = Some(DiffCommentTarget { project, path, start_line, end_line, side: Some(side), excerpt });
    }

    pub(in crate::root) fn clear_diff_comment_target(&mut self) {
        self.project_git.comment = None;
    }

    pub(in crate::root) fn diff_comment_target(&self) -> Option<&DiffCommentTarget> {
        self.project_git.comment.as_ref()
    }
}
