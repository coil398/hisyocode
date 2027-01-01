use super::*;

impl RootView {
    pub(super) fn diff_action_owner(&self) -> Option<DiffActionOwner> {
        let project = self.terminal_project().ok()?;
        Some(DiffActionOwner { project, thread: self.displayed_key(), selection: self.selection_revision })
    }

    pub(super) fn sync_diff_action_owner(&mut self) {
        let owner = self.diff_action_owner();
        if self.project_git.commit.owner != owner {
            self.close_diff_discard();
            if self.focus == Focus::CommitMessage { self.focus_composer(); }
            self.reset_commit_input();
            let generation = self.project_git.commit.generation + 1;
            self.project_git.commit = DiffCommit { owner, generation, ..DiffCommit::default() };
        }
    }

    pub(in crate::root) fn close_diff_discard(&mut self) {
        if self.pending_confirm.as_ref().is_some_and(|pending| pending.command == DISCARD_CONFIRM) {
            self.pending_confirm = None;
        }
        self.project_git.commit.discard = None;
    }

    pub(super) fn editable_diff_repo(&self) -> bool {
        self.project_git.branches.is_some() && matches!(self.project_git.project, Some(ProjectTarget::Local(_)))
            && !self.terminal_remote() && !self.archived_worktree_in_panel()
    }

    pub(super) fn diff_action_available(&self) -> bool {
        let busy = self.diff_action_owner().is_some_and(|owner| self.project_git.repo_actions.contains(&owner.project.key()));
        self.editable_diff_repo() && !busy && !self.project_git.commit.running && self.project_git.commit.queued.is_none()
            && !self.project_git.switching
    }

    pub(in crate::root) fn commit_message_open(&self) -> bool {
        self.panel_tab() == Some(PanelTab::Diff) && self.editable_diff_repo() && self.project_git.commit.open
    }

    pub(in crate::root) fn commit_message(&self) -> &str {
        &self.project_git.commit.message
    }

    pub(in crate::root) fn set_commit_message(&mut self, text: String) {
        self.project_git.commit.message = text;
    }

    pub(in crate::root) fn open_diff_commit(&mut self, draft: bool) -> Result<(), String> {
        self.sync_diff_project_target();
        self.sync_diff_action_owner();
        if self.terminal_remote() || self.archived_worktree_in_panel() || self.project_git.commit.owner.is_none()
            || (self.project_git.last_read.is_some() && self.project_git.branches.is_none())
        {
            return Err("Git リポジトリがありません".into());
        }
        self.show_panel_tab(PanelTab::Diff);
        self.project_git.commit.open = true;
        self.focus = Focus::CommitMessage;
        if draft && !self.project_git.commit.running && !self.project_git.switching && self.project_git.commit.queued.is_none() {
            self.project_git.commit.queued = Some(DiffAction::Draft);
        }
        Ok(())
    }

    pub(super) fn diff_edits(&self, hunk: bool) -> &'static [DiffEdit] {
        if !self.editable_diff_repo() || self.project_git.flow.history_open {
            return &[];
        }
        match self.project_git.mode {
            DiffMode::Staged if !hunk || !self.fill.prefs.diff_ignore_whitespace => &[DiffEdit::Unstage],
            DiffMode::Unstaged if !hunk || !self.fill.prefs.diff_ignore_whitespace => &[DiffEdit::Stage, DiffEdit::Discard],
            DiffMode::Working if !hunk => &[DiffEdit::Stage, DiffEdit::Discard],
            _ => &[],
        }
    }

    pub(super) fn queue_diff_edit(&mut self, edit: DiffEdit, index: usize, path: &Path, hunk: Option<usize>) {
        self.sync_diff_project_target();
        self.sync_diff_action_owner();
        if !self.diff_action_available() || !self.diff_edits(hunk.is_some()).contains(&edit) {
            return;
        }
        let Some(file) = self.project_git.visible_files().data.as_ref()
            .and_then(|files| files.get(index)).filter(|file| file.path == path) else { return; };
        let target = if let Some(index) = hunk {
            if !project_git::can_apply_hunk(file, index) { return; }
            EditTarget::Hunk(file.clone(), index)
        } else {
            EditTarget::File(file.path.clone(), file.untracked)
        };
        if edit == DiffEdit::Discard {
            let mut detail = hisyocode_core::project::project_files::relative_label(path);
            if let EditTarget::Hunk(file, index) = &target {
                detail.push('\n');
                detail.push_str(&file.hunks[*index].header);
            }
            detail.push_str(if matches!(&target, EditTarget::File(_, true)) {
                "\n\n未追跡ファイルを削除します。元に戻せません。"
            } else {
                "\n\n未ステージの変更を破棄します。元に戻せません。"
            });
            self.project_git.commit.discard = Some(target);
            self.pending_confirm = Some(super::super::PendingConfirm {
                command: DISCARD_CONFIRM.into(),
                title: "変更の破棄".into(),
                detail,
                thread_keys: Vec::new(),
            });
        } else {
            self.project_git.commit.queued = Some(DiffAction::Edit(edit, target));
        }
    }

    pub(in crate::root) fn confirm_diff_discard(&mut self) -> Result<(), String> {
        self.sync_diff_action_owner();
        let target = self.project_git.commit.discard.take().ok_or("取り消す変更がありません")?;
        self.project_git.commit.queued = Some(DiffAction::Edit(DiffEdit::Discard, target));
        Ok(())
    }

    pub(in crate::root) fn sync_diff_actions(&mut self, cx: &mut Context<Self>) {
        self.sync_diff_action_owner();
        if self.focus == Focus::CommitMessage && !self.commit_message_open() && self.panel_tab() != Some(PanelTab::Diff) {
            self.focus_composer();
        }
        let state = &mut self.project_git.commit;
        let Some(owner) = state.owner.clone() else { return; };
        let Some(action) = state.queued.take() else { return; };
        let draft = matches!(action, DiffAction::Draft);
        let commit = matches!(action, DiffAction::Commit { .. });
        state.running = true;
        state.drafting = draft;
        let generation = state.generation;
        let original = state.message.clone();
        let message = original.clone();
        let project = owner.project.clone();
        let home = self.term_base.clone();
        let session = draft.then(|| self.displayed_key().and_then(|key| {
            let index = self.list.index_of(&key)?;
            if self.list.selected == Some(index) { self.list.selected_session().cloned() }
            else { self.list.sessions.get(index).cloned() }
        })).flatten();
        let selected_provider = self.live.selected_provider_id().map(|provider| provider.0);
        let draft_agent = session.as_ref().map(|session| session.agent.clone()).filter(hisyocode_core::session::titles::supported)
            .unwrap_or_else(|| match selected_provider.as_deref() {
                Some("codex") => hisyocode_core::session::AgentKind::Codex,
                Some("claude") => hisyocode_core::session::AgentKind::Claude,
                Some("cursor") => hisyocode_core::session::AgentKind::Cursor,
                Some("grok") => hisyocode_core::session::AgentKind::Grok,
                Some("opencode") => hisyocode_core::session::AgentKind::OpenCode,
                Some("devin") => hisyocode_core::session::AgentKind::Devin,
                Some("deepseek") => hisyocode_core::session::AgentKind::DeepSeek,
                Some("sakana") => hisyocode_core::session::AgentKind::Sakana,
                Some(provider) => hisyocode_core::session::AgentKind::Other(provider.to_owned()),
                None => hisyocode_core::session::AgentKind::Claude,
            });
        let active_project = owner.project.key();
        if !draft { self.project_git.repo_actions.insert(active_project.clone()); }
        self.last_error = None;
        cx.spawn(async move |view, cx| {
            let result = cx.background_executor().spawn(async move {
                let _span = hisyocode_core::dlog::slow(match &action {
                    DiffAction::Edit(DiffEdit::Stage, _) => "project_git.stage",
                    DiffAction::Edit(DiffEdit::Unstage, _) => "project_git.unstage",
                    DiffAction::Edit(DiffEdit::Discard, _) => "project_git.discard",
                    DiffAction::Draft => "project_git.commit_draft",
                    DiffAction::Commit { push: false } => "project_git.commit",
                    DiffAction::Commit { push: true } => "project_git.commit_and_push",
                    DiffAction::Push => "project_git.push",
                });
                match action {
                    DiffAction::Edit(edit, target) => target.apply(&project, edit)
                        .map(|()| match edit {
                            DiffEdit::Stage => "ステージしました",
                            DiffEdit::Unstage => "ステージを解除しました",
                            DiffEdit::Discard => "変更を取り消しました",
                        }.into())
                        .map_err(|err| {
                            let message = match edit {
                                DiffEdit::Stage => "ステージできませんでした",
                                DiffEdit::Unstage => "ステージを解除できませんでした",
                                DiffEdit::Discard => "変更を取り消せませんでした",
                            };
                            format!("{message}: {err}")
                        }),
                    DiffAction::Draft => {
                        let context = project_git::staged_commit_context(&project)?;
                        let home = home.ok_or("文案を作成できませんでした")?;
                        let session = session.as_ref();
                        let agent = &draft_agent;
                        let account = session.and_then(|session| hisyocode_core::event_replay::load_meta(&home, &session.id.0))
                            .and_then(|meta| meta.account_profile);
                        let conversation = session.map(hisyocode_core::generate::conversation_excerpt).unwrap_or_default();
                        let prompt = hisyocode_core::generate::commit_draft_prompt(&context.stat, &context.diff, &conversation);
                        let output = hisyocode_core::session::titles::TitleCli
                            .complete(&home, &agent, &project.location, account.as_deref(), &prompt, 90, 16 * 1024)
                            .map_err(|_| "文案を作成できませんでした".to_owned())?;
                        hisyocode_core::generate::parse_commit_draft(&output).ok_or_else(|| "文案を作成できませんでした".into())
                    }
                    DiffAction::Commit { push: false } => project_git::commit_staged(&project, &message),
                    DiffAction::Commit { push: true } => project_git::commit_and_push(&project, &message),
                    DiffAction::Push => git_flow::push_current(&project).map(|()| "push しました".into())
                        .map_err(|err| format!("push できませんでした: {err}")),
                }
            }).await;
            let _ = view.update(cx, |root, cx| {
                root.finish_diff_action(&owner, generation, &original, draft, commit, result);
                cx.notify();
            });
        }).detach();
    }

    pub(super) fn finish_diff_action(
        &mut self, owner: &DiffActionOwner, generation: u64, original: &str, draft: bool, commit: bool, result: Result<String, String>,
    ) {
        let current = self.diff_action_owner();
        let committed = commit && (result.is_ok() || result.as_ref().is_err_and(|err| err.starts_with(project_git::COMMITTED_PUSH_FAILED)));
        self.project_git.repo_actions.remove(&owner.project.key());
        if !draft && current.as_ref().is_some_and(|current| current.project == owner.project) {
            let state = &mut self.project_git;
            state.revision += 1;
            state.reading = false;
            state.dirty = true;
            state.scoped_diff_generation += 1;
            state.scoped_reading = false;
            state.scoped_pending = !state.working();
            state.flow.reload_history();
            if committed { state.content_revision += 1; }
        }
        if draft && (current.as_ref() != Some(owner) || self.project_git.commit.generation != generation) {
            return;
        }
        if current.as_ref() == Some(owner) && self.project_git.commit.generation == generation {
            self.project_git.commit.running = false;
            self.project_git.commit.drafting = false;
        }
        let unchanged = self.commit_message() == original
            && !(self.input_target() == Some(InputField::CommitMessage) && self.is_composing());
        if committed && current.as_ref() == Some(owner) && self.project_git.commit.generation == generation {
            self.reset_commit_input();
            self.set_commit_message(String::new());
        }
        match result {
            Ok(text) if draft => {
                if unchanged {
                    let caret = text.len();
                    self.commit_input(InputField::CommitMessage, text, caret);
                    self.fill.note("文案を作成しました");
                }
            }
            Ok(text) => self.fill.note(text),
            Err(error) => self.last_error = Some(error),
        }
    }

    pub(super) fn sync_fresh_primary_branches(&mut self, cx: &mut Context<Self>) {
        if !self.new_thread.open { return; }
        let Ok(primary) = self.primary_project() else { return; };
        let state = &mut self.project_git;
        if state.project.as_ref() == Some(&ProjectTarget::Local(primary.clone()))
            || state.fresh_primary.as_ref().is_some_and(|(project, _)| project == &primary)
            || state.fresh_primary_loading.as_ref() == Some(&primary)
        {
            return;
        }
        state.fresh_primary_loading = Some(primary.clone());
        cx.spawn(async move |view, cx| {
            let project = primary.clone();
            let branches = cx.background_executor().spawn(async move {
                project_git::branches(&project).inspect_err(|error| {
                    hisyocode_core::dlog::err("project_git.primary_branches", error);
                }).ok().flatten()
            }).await;
            let _ = view.update(cx, |root, cx| {
                let state = &mut root.project_git;
                if state.fresh_primary_loading.as_ref() == Some(&primary) {
                    state.fresh_primary_loading = None;
                    state.fresh_primary = Some((primary, branches.is_some_and(|branches| branches.has_head)));
                    cx.notify();
                }
            });
        }).detach();
    }

    pub(in crate::root) fn fresh_worktree(&self) -> bool {
        if !self.new_thread.worktree.unwrap_or_else(|| self.resolved_features().auto_worktree) {
            return false;
        }
        let Ok(primary) = self.primary_project() else { return false; };
        let state = &self.project_git;
        if state.project.as_ref() == Some(&ProjectTarget::Local(primary.clone())) {
            state.branches.as_ref().map(|branches| branches.has_head)
        } else {
            None
        }.or_else(|| state.fresh_primary.as_ref().filter(|(project, _)| project == &primary).map(|(_, has_head)| *has_head))
            .unwrap_or(false)
    }

    fn choosing_worktree_branch(&self) -> bool {
        self.new_thread.open && self.primary_project() == self.terminal_project() && self.fresh_worktree()
    }

    fn change_branch(&mut self, name: String, create: bool) -> Result<(), String> {
        self.project_git.picker = false;
        if self.choosing_worktree_branch() {
            if create {
                // git validates the new name when starting the worktree.
                self.new_thread.worktree_branch = Some(name);
            } else {
                self.new_thread.worktree_base = Some(format!("refs/heads/{name}"));
            }
            return Ok(());
        }
        let project = self.project_target()?;
        if self.project_git.project.as_ref() != Some(&project) {
            return Err("作業場所が変わった".into());
        }
        let repo = self.project_git.branches.as_ref().ok_or("Git リポジトリがない")?;
        let root = repo.root.clone();
        match project {
            ProjectTarget::Local(project) => {
                let target = project.clone();
                self.queue_branch_switch(&project, &root, move || project_git::switch(&target, &name, create))
            }
            ProjectTarget::Remote { directory, agent, .. } => {
                self.submit_branch_switch(move || agent.switch_branch(&directory, &name, create))
            }
        }
    }

    pub(in crate::root) fn queue_branch_switch(
        &mut self,
        project: &ProjectDirectory,
        repo_root: &Path,
        switch: impl FnOnce() -> Result<(), String> + Send + 'static,
    ) -> Result<(), String> {
        if self.list.sessions.iter().any(|session| {
            let status = self.live.thread_info(&session.id.0).map(|info| info.status);
            let busy = if let Some(status) = status {
                matches!(status, hisyocode_core::agent::SessionStatus::Running | hisyocode_core::agent::SessionStatus::WaitingApproval)
            } else {
                session.turns.last().is_some_and(|turn| matches!(turn.status,
                    hisyocode_core::session::TurnStatus::Running | hisyocode_core::session::TurnStatus::WaitingApproval))
            };
            busy && ProjectDirectory::new(session.cwd.as_deref().unwrap_or(Path::new("")),
                self.live.session_location(session)).is_ok_and(|dir| {
                    dir.cwd.starts_with(repo_root)
                        && (dir.location == project.location || cfg!(unix))
                })
        }) {
            return Err("この作業場所でスレッドが実行中".into());
        }
        self.submit_branch_switch(switch)
    }

    fn submit_branch_switch(
        &mut self,
        switch: impl FnOnce() -> Result<(), String> + Send + 'static,
    ) -> Result<(), String> {
        if self.project_git.switching {
            return Err("ブランチを切り替え中".into());
        }
        self.queue_remote(move || {
            let result = switch();
            Ok(Box::new(move |root| {
                root.project_git.switching = false;
                root.project_git.dirty = true;
                result
            }))
        })?;
        self.project_git.switching = true;
        Ok(())
    }

    /// 入力したリモートブランチかコミットを worktree の起点にする。
    pub(in crate::root) fn set_worktree_base(&mut self) -> Result<(), String> {
        let project = self.primary_project()?;
        let base = hisyocode_core::git::github::resolve_start(&project, &self.palette_query())?;
        self.new_thread.worktree_base = Some(base);
        self.palette.close();
        Ok(())
    }

    pub(in crate::root) fn create_branch(&mut self) -> Result<(), String> {
        let name = self.palette_query();
        if name.is_empty() {
            return Err("ブランチ名を入力してください".into());
        }
        self.change_branch(name, true)
    }

    pub(in crate::root) fn render_fresh_git_controls(&self, cx: &mut Context<Self>) -> AnyElement {
        let Some(branches) = &self.project_git.branches else {
            return div().into_any_element();
        };
        let theme = Theme::current();
        let worktree = self.choosing_worktree_branch();
        let current = branches.current.as_deref().unwrap_or("detached HEAD");
        let branch = if worktree {
            self.new_thread.worktree_base.as_deref().map_or(current, base_label)
        } else {
            current
        };
        let label = if self.project_git.switching { "切り替え中" } else { branch };
        div().id("fresh-git-controls").flex().items_center().gap_1()
            .min_w_0().text_size(crate::theme::TEXT_XS)
            .child(div().relative().min_w_0()
                .child(toolbar_button("composer-branch", label, "ブランチを選ぶ", theme)
                    .debug_selector(|| "composer-branch".into())
                    .child(crate::ui::icon(crate::ui::Icon::ChevronDown, px(12.), theme.fg[1]))
                    .max_w(px(220.)).on_click(cx.listener(|root, _: &ClickEvent, _, cx| {
                        root.focus_composer();
                        root.project_git.picker = !root.project_git.picker;
                        cx.notify();
                    })))
                .when(self.project_git.picker, |row| {
                    row.child(
                        div().absolute().top_0().left_0().child(
                            gpui::deferred(
                                gpui::anchored()
                                    .anchor(gpui::Corner::BottomLeft)
                                    .offset(gpui::point(px(0.), px(-6.)))
                                    .snap_to_window_with_margin(px(8.))
                                    .child(self.render_branch_picker(branches, branch, cx)),
                            )
                            .with_priority(crate::theme::Z_POPOVER),
                        ),
                    )
                }))
            .when(branches.changed > 0, |row| row.child(div().id("branch-change-count").flex_shrink_0()
                .text_color(rgb(theme.fg[1])).child(format!("変更 {} 件", branches.changed))))
            .when(self.new_thread.open && !self.terminal_remote() && self.primary_project() == self.terminal_project() && branches.has_head, |row| row
                .child({
                    let modes = crate::ui::segment_control("workspace-mode", theme);
                    modes.row([("この場所で", false), ("新しい worktree", true)].map(|(label, mode)| {
                        modes.item(("workspace-mode", usize::from(mode)), label, mode == worktree, true)
                            .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                                root.new_thread.worktree = Some(mode);
                                root.project_git.picker = false;
                                cx.notify();
                            }))
                    }))
                }))
            .when_some(self.new_thread.worktree_branch.as_ref().filter(|_| worktree), |row, name| {
                row.child(crate::theme::single_line(name.clone()).text_color(rgb(theme.fg[1])))
            })
            .into_any_element()
    }

    pub(in crate::root) fn render_branch_picker(
        &self,
        branches: &Branches,
        current: &str,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let theme = Theme::current();
        crate::ui::popover_surface(theme)
            .id("branch-picker")
            .debug_selector(|| "branch-picker".into())
            .w(theme::MENU_W_MIN)
            .p(theme::SP_1)
            .child(div().id("branch-options").max_h(px(210.)).overflow_y_scroll()
                .children(branches.local.iter().enumerate().map(|(i, name)| {
                    let name = name.clone();
                    ui::menu_row(("local-branch", i), None, name.clone(), name == current, true, theme)
                        .tooltip(theme::tooltip(name.clone()))
                        .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                            root.last_error = root.change_branch(name.clone(), false).err();
                            cx.notify();
                        }))
                })))
            .when(self.choosing_worktree_branch(), |picker| picker.child(
                ui::menu_row("worktree-base", Some(Icon::GitBranch), "起点を指定", false, true, theme)
                    .on_click(cx.listener(|root, _: &ClickEvent, window, cx| {
                        root.project_git.picker = false;
                        root.edit_settings_key("git.worktreeBase");
                        root.ensure_focus_for_window(window, cx).focus(window);
                        cx.notify();
                    }))))
            .child(ui::menu_row("create-branch", Some(Icon::Plus), "新しいブランチ", false, true, theme)
                .on_click(cx.listener(|root, _: &ClickEvent, window, cx| {
                    root.project_git.picker = false;
                    root.close_thread_info();
                    root.edit_settings_key("git.createBranch");
                    root.ensure_focus_for_window(window, cx).focus(window);
                    if let Some(name) = root.new_thread.worktree_branch.clone().filter(|_| root.choosing_worktree_branch()) {
                        root.type_text(&name);
                    }
                    cx.notify();
                })))
    }
}
