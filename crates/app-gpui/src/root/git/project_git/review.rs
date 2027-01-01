use super::*;

impl RootView {
    fn sync_diff_review_owner(&mut self) {
        let owner = self.diff_action_owner();
        let reviewer = if !self.project_git.review.reviewer_chosen {
            let agent = if self.new_thread.open {
                self.composer_provider().map(|id| match id.as_str() {
                    "claude" => AgentKind::Claude,
                    "codex" => AgentKind::Codex,
                    _ => AgentKind::Other(id.0),
                })
            } else {
                self.list.selected_session().map(|session| session.agent.clone())
            };
            Some(diff_review::default_reviewer(agent.as_ref()))
        } else { None };
        let review = &mut self.project_git.review;
        if review.owner != owner {
            review.clear_results();
            review.owner = owner;
        }
        if let Some(reviewer) = reviewer {
            review.reviewer = reviewer;
        }
    }

    pub(in crate::root) fn open_diff_review(&mut self, run: bool, depth: Option<ReviewDepth>) -> Result<(), String> {
        self.terminal_project()?;
        self.sync_diff_project_target();
        self.sync_diff_review_owner();
        self.show_panel_tab(PanelTab::Diff);
        self.project_git.flow.history_open = false;
        self.palette.close();
        let review = &mut self.project_git.review;
        review.open = true;
        if !review.running {
            if let Some(depth) = depth { review.depth = depth; }
            review.queued |= run;
        }
        Ok(())
    }

    pub(super) fn review_available(&self) -> bool {
        self.project_git.branches.is_some() && matches!(self.project_git.project, Some(ProjectTarget::Local(_)))
    }

    fn review_choice(&self) -> Option<&DiffChoice> {
        let state = &self.project_git;
        state.selected_choice.and_then(|index| state.choices.as_ref()?.get(index))
    }

    fn review_scope_label(&self) -> String {
        let mode = self.project_git.mode.label();
        self.review_choice().map_or_else(|| mode.to_owned(), |choice| format!("{mode} {}", choice.label))
    }

    pub(in crate::root) fn sync_diff_review(&mut self, cx: &mut Context<Self>) {
        #[cfg(test)]
        let complete = self.project_git.review_completion.unwrap_or(complete_review);
        #[cfg(not(test))]
        let complete = complete_review;
        if !self.project_git.review.open && self.project_git.review.owner.is_none() {
            return;
        }
        self.sync_diff_review_owner();
        let state = &self.project_git;
        if !state.review.queued || state.review.running {
            return;
        }
        if state.reading && state.branches.is_none()
            || state.mode.has_choices() && (state.scoped_pending || state.scoped_reading)
            || state.branches.is_none() && state.last_read.is_none()
        {
            return;
        }
        let Some(owner) = state.review.owner.clone() else { return; };
        let mode = state.mode;
        let scope = scoped_selection(mode, self.review_choice());
        let scope_label = self.review_scope_label();
        let repo = state.branches.as_ref()
            .ok_or_else(|| "Git リポジトリがありません".to_owned())
            .and_then(|branches| ProjectDirectory::new(&branches.root, owner.project.location.clone()));
        let prepared = repo.and_then(|repo| scope.map(|scope| (repo, scope))
            .ok_or_else(|| "レビュー対象の差分がありません".to_owned()));
        let (repo, scope) = match prepared {
            Ok(pair) => pair,
            Err(error) => {
                self.project_git.review.queued = false;
                self.last_error = Some(error);
                cx.notify();
                return;
            }
        };
        let home = self.term_base.clone().unwrap_or_else(hisyocode_core::sys::home_dir);
        let session = self.list.selected_session().filter(|session| owner.thread.as_ref() == Some(&ThreadKey::of(session)));
        let conversation = session.map(hisyocode_core::generate::conversation_excerpt);
        let review = &mut self.project_git.review;
        let reviewer = review.reviewer.clone();
        let session_id = session.filter(|session| session.agent == reviewer).map(|session| session.id.0.clone());
        let fresh_account = self.new_thread.open && self.new_thread.provider.as_ref()
            .is_some_and(|provider| provider.as_str() == reviewer.runtime_name());
        let account = fresh_account.then(|| self.new_thread.account_profile.clone()).flatten();
        let depth = review.depth;
        let seconds = match depth { ReviewDepth::Standard => 120, ReviewDepth::Deep => 180 };
        review.clear_results();
        review.running = true;
        review.scope_label = scope_label.clone();
        review.scope = Some(scope.clone());
        let generation = review.generation;
        self.last_error = None;
        cx.spawn(async move |view, cx| {
            let result = cx.background_executor().spawn(async move {
                let started = Instant::now();
                hisyocode_core::dlog::kv("diff.review.started", &[
                    ("generation", &generation.to_string()), ("cwd", &repo.cwd.to_string_lossy()),
                    ("mode", mode.label()), ("reviewer", reviewer.runtime_name()), ("depth", depth.label()),
                ]);
                let result = (|| {
                    let files = project_git::load_scoped_diff(&repo, &scope)?;
                    let diff = diff_review::render_diff_for_review(&files, diff_review::DIFF_LIMIT)?;
                    hisyocode_core::dlog::kv("diff.review.input", &[
                        ("generation", &generation.to_string()), ("files", &files.len().to_string()),
                        ("bytes", &diff.len().to_string()),
                    ]);
                    let account = session_id.and_then(|id| hisyocode_core::event_replay::load_meta(&home, &id))
                        .and_then(|meta| meta.account_profile).or(account);
                    let prompt = diff_review::review_prompt(&scope_label, depth, &diff, conversation.as_deref());
                    let output = complete(&home, &reviewer, &repo.location, account.as_deref(), &prompt, seconds, 32 * 1024, depth == ReviewDepth::Standard)
                        .map_err(|reason| {
                            hisyocode_core::dlog::err("diff.review.cli", reason);
                            "AI レビューを実行できませんでした".to_owned()
                        })?;
                    diff_review::parse_findings(&output)
                })();
                hisyocode_core::dlog::kv("diff.review.finished", &[
                    ("generation", &generation.to_string()), ("ms", &started.elapsed().as_millis().to_string()),
                    ("result", result.as_ref().map_or_else(|error| error.as_str(), |_| "ok")),
                    ("findings", &result.as_ref().map_or(0, Vec::len).to_string()),
                ]);
                result
            }).await;
            let _ = view.update(cx, |root, cx| {
                root.finish_diff_review(&owner, generation, result);
                cx.notify();
            });
        }).detach();
    }

    pub(super) fn finish_diff_review(&mut self, owner: &DiffActionOwner, generation: u64, result: Result<Vec<ReviewFinding>, String>) {
        if self.diff_action_owner().as_ref() != Some(owner) || !self.project_git.review.matches(generation, Some(owner)) {
            return;
        }
        let review = &mut self.project_git.review;
        review.running = false;
        match result {
            Ok(items) => review.apply_findings(items),
            Err(error) => self.last_error = Some(error),
        }
    }

    pub(super) fn review_fix_request(&mut self) -> Result<(DiffReviewBatch, String), String> {
        self.sync_diff_review_owner();
        let review = &self.project_git.review;
        let owner = review.owner.clone().ok_or("レビュー指摘を選んでください")?;
        let ids = review.selected_ids.clone();
        let items = review.findings.iter().filter(|item| ids.contains(&item.id)).collect::<Vec<_>>();
        let text = diff_review::format_fix_request(&items, &review.scope_label).ok_or("レビュー指摘を選んでください")?;
        Ok((DiffReviewBatch { owner, generation: review.generation, ids }, text))
    }

    fn insert_diff_review(&mut self) -> Result<(), String> {
        let (_, text) = self.review_fix_request()?;
        self.insert_diff_prompt(text, "レビュー指摘を入力欄へ入れました");
        Ok(())
    }

    pub(super) fn send_diff_review(&mut self) -> Result<(), String> {
        let (batch, text) = self.review_fix_request()?;
        self.send_diff_prompt(super::super::DiffPromptBatch::Review(batch), text)
    }

    pub(in crate::root) fn carry_diff_review_to_started_thread(&mut self, batch: &mut DiffReviewBatch) {
        let Some(owner) = self.diff_action_owner().filter(|owner| owner.project == batch.owner.project) else { return; };
        let review = &mut self.project_git.review;
        if review.matches(batch.generation, Some(&batch.owner)) {
            review.owner = Some(owner.clone());
            batch.owner = owner;
        }
    }

    pub(in crate::root) fn complete_diff_review_send(&mut self, batch: DiffReviewBatch) {
        batch.log_result("sent");
        if self.diff_action_owner().as_ref() != Some(&batch.owner)
            || !self.project_git.review.matches(batch.generation, Some(&batch.owner)) {
            return;
        }
        let review = &mut self.project_git.review;
        review.selected_ids.retain(|id| !batch.ids.contains(id));
        self.fill.note(format!("レビュー指摘 {} 件を送信しました", batch.ids.len()));
        review.sent_ids.extend(batch.ids);
    }

    pub(super) fn jump_to_review_finding(&mut self, id: usize, cx: &mut Context<Self>) -> Result<(), String> {
        self.sync_diff_review_owner();
        let state = &mut self.project_git;
        let Some(item) = state.review.findings.iter().find(|item| item.id == id).cloned() else { return Ok(()); };
        state.review.active_finding = Some(id);
        state.review.pending_jump = None;
        state.review.reveal.set(false);
        if item.file.is_empty() { return Ok(()); }
        let state = &self.project_git;
        let files = state.visible_files().data.as_ref();
        let matched = files.and_then(|files| review_file_index(&item, files).map(|index| (index, &files[index])));
        let path = matched.map_or_else(|| PathBuf::from(&item.file), |(_, file)| file.path.clone());
        if let Some((file_index, file)) = matched.filter(|_| item.line.is_some()) {
            if state.working() && file.untracked && state.patch(file).is_none() {
                self.project_git.review.pending_jump = Some((id, path.clone()));
                self.load_untracked_patch(path, cx);
                return Ok(());
            }
            if let Some(Ok(patch)) = state.patch(file) {
                let filtered = self.fill.prefs.diff_ignore_whitespace.then(|| project_git::ignore_whitespace(patch));
                let patch = filtered.as_ref().unwrap_or(patch);
                let location = patch.hunks.iter().enumerate().find_map(|(hunk, value)| {
                    value.lines.iter().position(|line| review_location_matches(&item, line.old, line.new))
                        .map(|line| (hunk, line))
                });
                if let Some((hunk, line)) = location {
                    if let Some((key, page, offset)) = self.diff_row_position(file_index, hunk, line) {
                        let state = &mut self.project_git;
                        state.review.reveal.set(true);
                        state.visible_display_mut().insert(key, FileDisplay { open: true, page });
                        state.list.0.scroll_to(gpui::ListOffset { item_ix: file_index, offset_in_item: offset });
                        return Ok(());
                    }
                }
            }
        }
        let path = if item.side == FindingSide::Old {
            matched.and_then(|(_, file)| review_previous_path(file)).map(Path::to_path_buf).unwrap_or(path)
        } else { path };
        if path.as_os_str().is_empty() || path.components().any(|part| !matches!(part, std::path::Component::Normal(_)))
            || path.to_string_lossy().contains(':') {
            return Err("指摘のファイルを開けませんでした".into());
        }
        let owner = state.review.owner.as_ref().ok_or("作業フォルダがありません")?;
        let root = &state.branches.as_ref().ok_or("Git リポジトリがありません")?.root;
        let repo = ProjectDirectory::new(root, owner.project.location.clone())?;
        let scope = state.review.scope.clone().ok_or("差分がありません")?;
        self.load_diff_review_file_view(repo, scope, path, item.side, item.line.map(|line| line as usize));
        Ok(())
    }
}

impl DiffReviewBatch {
    pub(in crate::root) fn log_result(&self, result: &str) {
        hisyocode_core::dlog::kv("diff.review.send", &[
            ("generation", &self.generation.to_string()), ("cwd", &self.owner.project.cwd.to_string_lossy()),
            ("count", &self.ids.len().to_string()), ("result", result),
        ]);
    }
}

impl RootView {
    pub(super) fn render_diff_review(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = Theme::current();
        let review = &self.project_git.review;
        let reviewer_choices = ui::segment_control("diff-review-reviewer", theme);
        let depth_choices = ui::segment_control("diff-review-depth", theme);
        let busy = review.running || review.queued;
        let toggle_all = |id, label, select: bool, cx: &mut Context<Self>| {
            ui::compact_button(id, label, ButtonVariant::Ghost, false, true, theme)
                .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                    let review = &mut root.project_git.review;
                    review.selected_ids = if select {
                        review.findings.iter().map(|item| item.id).collect()
                    } else {
                        BTreeSet::new()
                    };
                    cx.notify();
                }))
        };
        div().id("diff-review").flex().flex_col().flex_shrink_0().min_w_0().gap(theme::SP_2)
            .px(theme::SP_3).py(theme::SP_2)
            .child(theme::single_line(format!("対象: {}", self.review_scope_label())).text_size(theme::TEXT_SM))
            .child(div().flex().flex_wrap().items_center().gap(theme::SP_2)
                .child(reviewer_choices.row([(AgentKind::Claude, "Claude"), (AgentKind::Codex, "Codex")].map(|(agent, label)| {
                    reviewer_choices.item(label, label, review.reviewer == agent, !busy)
                        .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                            let review = &mut root.project_git.review;
                            if !review.running && !review.queued {
                                review.reviewer = agent.clone();
                                review.reviewer_chosen = true;
                            }
                            cx.notify();
                        }))
                })))
                .child(depth_choices.row([ReviewDepth::Standard, ReviewDepth::Deep].map(|depth| {
                    let label = depth.label();
                    depth_choices.item(label, label, review.depth == depth, !busy)
                        .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                            let review = &mut root.project_git.review;
                            if !review.running && !review.queued { review.depth = depth; }
                            cx.notify();
                        }))
                })))
                .child(ui::compact_button("diff-review-run", if busy { "レビュー中…" } else { "レビューを頼む" },
                    ButtonVariant::Primary, false, !busy, theme)
                    .debug_selector(|| "diff-review-run".into())
                    .on_click(cx.listener(|root, _: &ClickEvent, _, cx| {
                        root.last_error = root.open_diff_review(true, None).err();
                        cx.notify();
                    }))))
            .when(review.ran && review.findings.is_empty(), |panel| {
                panel.child(div().text_size(theme::TEXT_SM).text_color(rgb(theme.fg[1])).child("指摘はありませんでした"))
            })
            .when(!review.findings.is_empty(), |panel| panel
                .child(div().flex().flex_wrap().items_center().gap(theme::SP_1).text_size(theme::TEXT_SM)
                    .child(format!("指摘 {} 件", review.findings.len()))
                    .child(toggle_all("diff-review-select-all", "すべて選ぶ", true, cx))
                    .child(toggle_all("diff-review-select-none", "選択を外す", false, cx)))
                .child(div().id("diff-review-results").max_h(theme::SP_12 * 3.).overflow_y_scroll()
                    .children(review.findings.iter().map(|item| {
                        let id = item.id;
                        let location = item.location();
                        div().id(("diff-review-finding", id)).flex().flex_col().gap(theme::SP_1)
                            .border_b_1().border_color(rgb(theme.line)).p(theme::SP_1).text_size(theme::TEXT_SM)
                            .when(review.active_finding == Some(id), |row| row.bg(rgb(theme.bg[2])))
                            .child(div().flex().items_center().gap(theme::SP_1).min_w_0()
                                .child(self.review_finding_check(id, false, cx))
                                .child(Self::review_severity(item, theme))
                                .when(!item.file.is_empty(), |row| row.child(ui::compact_button(
                                    "diff-review-location", location.clone(), ButtonVariant::Ghost, false, true, theme)
                                    .flex_shrink().min_w_0().tooltip(theme::tooltip(location))
                                    .debug_selector(move || format!("diff-review-location-{id}"))
                                    .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                                        root.last_error = root.jump_to_review_finding(id, cx).err();
                                        cx.notify();
                                    }))))
                                .when(review.sent_ids.contains(&id), |row| row.child(
                                    div().text_size(theme::TEXT_XS).text_color(rgb(theme.fg[1])).child("送信しました"))))
                            .when(!item.title.is_empty(), |row| row.child(div().font_weight(gpui::FontWeight::MEDIUM).child(item.title.clone())))
                            .when(!item.body.is_empty(), |row| row.child(div().whitespace_normal().child(item.body.clone())))
                    })))
                .when(!review.selected_ids.is_empty(), |panel| panel.child(
                    div().flex().flex_wrap().items_center().gap(theme::SP_1)
                        .child(ui::compact_button("diff-review-insert", "入力欄へ入れる", ButtonVariant::Ghost, false, true, theme)
                            .debug_selector(|| "diff-review-insert".into())
                            .on_click(cx.listener(|root, _: &ClickEvent, window, cx| {
                                root.last_error = root.insert_diff_review().err();
                                root.ensure_focus_for_window(window, cx).focus(window);
                                cx.notify();
                            })))
                        .child(ui::compact_button("diff-review-send", "修正を頼む", ButtonVariant::Primary, false, true, theme)
                            .debug_selector(|| "diff-review-send".into())
                            .on_click(cx.listener(|root, _: &ClickEvent, _, cx| {
                                root.last_error = root.send_diff_review().err();
                                cx.notify();
                            }))))))
            .into_any_element()
    }

    fn review_finding_check(&self, id: usize, inline: bool, cx: &mut Context<Self>) -> gpui::Stateful<gpui::Div> {
        let selected = self.project_git.review.selected_ids.contains(&id);
        let label = if selected { "選択を外す" } else { "指摘を選ぶ" };
        ui::compact_button(("diff-review-check", id), if selected { "☑" } else { "☐" },
            ButtonVariant::Ghost, selected, true, Theme::current())
            .tooltip(theme::tooltip(label))
            .debug_selector(move || if inline { format!("diff-review-inline-check-{id}") } else { format!("diff-review-card-check-{id}") })
            .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                root.project_git.review.toggle_selection(id);
                cx.notify();
            }))
    }

    fn review_severity(item: &ReviewFinding, theme: Theme) -> impl IntoElement {
        let color = match item.severity {
            FindingSeverity::High => theme.danger,
            FindingSeverity::Medium => theme.warn,
            FindingSeverity::Low => theme.fg[1],
        };
        div().text_size(theme::TEXT_XS).text_color(rgb(color)).child(item.severity.label())
    }

    pub(super) fn inline_review_findings(
        &self, items: &[&ReviewFinding], old: Option<u32>, new: Option<u32>, cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        let theme = Theme::current();
        items.iter().filter(|item| review_location_matches(item, old, new)).map(|item| {
            let id = item.id;
            div().id(("diff-inline-review", id)).px_2().flex().items_center().gap(theme::SP_1)
                .debug_selector(move || format!("diff-inline-review-{id}"))
                .text_size(theme::TEXT_XS).text_color(rgb(theme.fg[1]))
                .child(self.review_finding_check(id, true, cx))
                .child(Self::review_severity(item, theme))
                .child(theme::single_line(if item.title.is_empty() { item.body.clone() } else { item.title.clone() }).min_w_0())
                .into_any_element()
        }).collect()
    }
}
