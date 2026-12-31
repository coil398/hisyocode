use super::*;

#[derive(Clone, Debug)]
pub(in crate::root) struct ForkDialog {
    pub(in crate::root) use_worktree: bool,
    pub(in crate::root) branch: String,
    pub(in crate::root) git_available: bool,
    pub(in crate::root) current_branch: Option<String>,
    pub(in crate::root) base_branch: Option<String>,
    pub(in crate::root) branches: Vec<String>,
}

pub(in crate::root) enum RollbackFilePreview {
    Loading,
    Repos(Vec<RepoRestorePreview>),
    Unavailable(String),
}

pub(in crate::root) struct RollbackDialog {
    pub(in crate::root) session: Arc<Session>,
    pub(in crate::root) repos: Vec<RepoTarget>,
    pub(in crate::root) entries: Vec<RollbackEntry>,
    pub(in crate::root) selected: usize,
    pub(in crate::root) scope: Option<RollbackScope>,
    pub(in crate::root) user_chose_scope: bool,
    pub(in crate::root) can_conversation: bool,
    pub(in crate::root) conversation_reason: Option<String>,
    pub(in crate::root) file_preview: RollbackFilePreview,
    pub(in crate::root) fill_composer: bool,
    pub(in crate::root) provider: String,
    pub(in crate::root) scroll: gpui::ScrollHandle,
}

impl RollbackDialog {
    pub(in crate::root) fn scopes(&self) -> Vec<RollbackScope> {
        let can_restore = match &self.file_preview {
            RollbackFilePreview::Repos(repos) => repos.iter().any(|repo| matches!(repo.status, RepoRestoreStatus::Ready { .. })),
            _ => false,
        };
        available_scopes(self.can_conversation, can_restore)
    }

    pub(in crate::root) fn executable_scope(&self) -> Option<RollbackScope> {
        self.scope.filter(|scope| !matches!(self.file_preview, RollbackFilePreview::Loading) && self.scopes().contains(scope))
    }
}

impl RootView {
    pub(in crate::root) fn edit_from_here(&mut self) -> Result<(), String> {
        let turn = self.list.selected_session().and_then(|session| session.turns.iter().map(|turn| turn.index).max())
            .ok_or("未選択")?;
        self.edit_from_turn(turn)
    }

    pub(crate) fn edit_from_turn(&mut self, turn: u32) -> Result<(), String> {
        if self.remote_selected.is_some() || self.displaying_hermes() || self.displaying_web_plugin() {
            return Err("このスレッドはここから編集できません".into());
        }
        let provider = self
            .list
            .selected_session()
            .map(|session| crate::session_list::runtime_name(&session.agent).to_string())
            .ok_or_else(|| "未選択".to_string())?;
        let caps = self
            .live
            .providers
            .iter()
            .find(|row| row.id.0 == provider)
            .map(|row| row.capabilities)
            .unwrap_or_else(Capabilities::none);
        let selected = self.list.selected_session().ok_or("未選択")?;
        // The edit can fall back to an earlier user turn and operates on the full transcript.
        let read = self.read_owned_history(selected);
        self.manual_command("events.edit", move || {
            let session = read();
            let got = hisyocode_core::text::edit::from_turn(&session, turn, caps, &provider)?;
            Ok((session, got, provider))
        }, |root, (session, got, provider)| {
            root.composer.set_draft(got.text);
            root.focus = Focus::Composer;
            got.conversation?;
            root.rollback_local_session(session, provider, Some(got.turn), None, "この発言から巻き戻しました", None, None)
        })
    }

    pub(in crate::root) fn open_fork_dialog(&mut self) -> Result<(), String> {
        if self.remote_selected.is_some() || self.displaying_hermes() || self.displaying_web_plugin() {
            return Err("ローカルの会話を選んでください".into());
        }
        let session = self.list.selected_snapshot().ok_or("会話を選んでください")?;
        if session.id.0.starts_with('@') || session.id.0.starts_with("hermes:") {
            return Err("ローカルの会話を選んでください".into());
        }
        let cwd = session.cwd.as_deref().ok_or("作業フォルダがありません")?;
        let location = session.location.clone().unwrap_or_default();
        let project = hisyocode_core::terminal::ProjectDirectory::new(cwd, location)?;
        let branches = self.project_git.branches.as_ref().filter(|branches| branches.root == project.cwd)
            .map(|branches| (branches.has_head, branches.current.clone(), branches.local.clone()))
            .or_else(|| hisyocode_core::git::project_git::branches(&project).ok().flatten()
                .map(|branches| (branches.has_head, branches.current, branches.local)));
        let (git_available, current_branch, branch_names) = branches
            .unwrap_or_else(|| (false, None, Vec::new()));
        self.fork_dialog = Some(ForkDialog {
            use_worktree: git_available,
            branch: String::new(),
            git_available,
            base_branch: current_branch.clone(),
            current_branch,
            branches: branch_names,
        });
        self.fork_dialog_thread = self.displayed_key();
        self.focus = if git_available { Focus::ForkBranch } else { Focus::Composer };
        Ok(())
    }

    pub(in crate::root) fn open_rollback_dialog(&mut self) -> Result<(), String> {
        if self.remote_selected.is_some() || self.displaying_hermes() || self.displaying_web_plugin() {
            return Err("ローカルの会話を選んでください".into());
        }
        let key = self.displayed_key().ok_or("会話を選んでください")?;
        let session = self.list.selected_snapshot().ok_or("会話を選んでください")?;
        if session.id.0.starts_with('@') || session.id.0.starts_with("hermes:") {
            return Err("ローカルの会話を選んでください".into());
        }
        let provider = crate::session_list::runtime_name(&session.agent).to_string();
        let caps = self.live.providers.iter().find(|row| row.id.0 == provider)
            .map(|row| row.capabilities).unwrap_or_else(Capabilities::none);
        let history_home = self.owned_history_target(&session).map(std::path::Path::to_owned);
        let supervisor = self.live.supervisor_handle();
        let folders = session.cwd.as_deref().map(|cwd| self.checkpoint_folders(Some(&key), cwd)).unwrap_or_default();
        self.close_rollback_dialog();
        self.rollback_dialog_thread = Some(key.clone());
        let generation = self.rollback_preview_generation;
        self.serial_command("rollback.history", move || {
            let mut session = history_home.as_deref()
                .and_then(|home| session_list::load_thread(home, &session.id.0, supervisor.as_ref()))
                .map(Arc::new).unwrap_or(session);
            hisyocode_core::git::checkpoint::load_turn_baselines(Arc::make_mut(&mut session));
            let repos = repo_targets(session.cwd.as_deref().map(|cwd|
                folders.load(cwd, &session.location.clone().unwrap_or_default())).unwrap_or_default());
            let mut entries = rollback_entries(&session);
            if repos.len() > 1 {
                let recorded = hisyocode_core::git::checkpoint::checkpoint_turns_for_repos(&session, &repos);
                for entry in &mut entries {
                    entry.has_checkpoint |= recorded.contains(&entry.turn);
                }
            }
            Ok((session, entries, repos))
        }, move |root, result| {
            if !root.rollback_target_is_current(&key, generation) {
                return Ok(());
            }
            let (session, entries, repos) = result?;
            let Some(selected) = entries.len().checked_sub(1) else {
                root.close_rollback_dialog();
                return Err("戻せる発言がありません".into());
            };
            let conversation_reason = hisyocode_core::git::rollback::conversation(caps, &provider).err();
            let scroll = gpui::ScrollHandle::new();
            scroll.scroll_to_item(selected);
            root.rollback_dialog = Some(RollbackDialog {
                session, repos, entries, selected, scope: None, user_chose_scope: false,
                can_conversation: conversation_reason.is_none(),
                conversation_reason, file_preview: RollbackFilePreview::Loading,
                fill_composer: false, provider, scroll,
            });
            root.focus = Focus::List;
            root.load_rollback_preview()
        })
    }

    pub(in crate::root) fn close_rollback_dialog(&mut self) {
        if self.rollback_dialog_thread.take().is_some() {
            self.rollback_preview_generation += 1;
        }
        self.rollback_dialog = None;
    }

    fn rollback_target_is_current(&self, key: &ThreadKey, generation: u64) -> bool {
        self.rollback_preview_generation == generation
            && self.rollback_dialog_thread.as_ref() == Some(key)
            && self.displayed_key().as_ref() == Some(key)
    }

    pub(in crate::root) fn select_rollback_entry(&mut self, selected: usize) -> Result<(), String> {
        let Some(dialog) = &mut self.rollback_dialog else { return Ok(()); };
        if selected == dialog.selected {
            return Ok(());
        }
        dialog.selected = selected;
        dialog.scroll.scroll_to_item(selected);
        self.load_rollback_preview()
    }

    fn load_rollback_preview(&mut self) -> Result<(), String> {
        let Some(dialog) = &mut self.rollback_dialog else { return Ok(()); };
        let Some(key) = self.rollback_dialog_thread.clone() else { return Ok(()); };
        let entry = &dialog.entries[dialog.selected];
        let turn = entry.turn;
        self.rollback_preview_generation += 1;
        let generation = self.rollback_preview_generation;
        if !entry.has_checkpoint && dialog.repos.len() < 2 {
            self.apply_rollback_preview(&key, generation, turn, RollbackFilePreview::Unavailable(
                "この発言にはファイルの記録がありません".into(),
            ));
            return Ok(());
        }
        dialog.file_preview = RollbackFilePreview::Loading;
        let session = dialog.session.clone();
        let repos = dialog.repos.clone();
        self.serial_command("rollback.preview", move || {
            Ok(RollbackFilePreview::Repos(hisyocode_core::git::checkpoint::preview_restore_repos(&session, &repos, turn)))
        }, move |root, result| {
            root.apply_rollback_preview(&key, generation, turn, result?);
            Ok(())
        })
    }

    pub(in crate::root) fn apply_rollback_preview(&mut self, key: &ThreadKey, generation: u64, turn: u32, preview: RollbackFilePreview) {
        if !self.rollback_target_is_current(key, generation) {
            return;
        }
        let Some(dialog) = &mut self.rollback_dialog else { return; };
        if dialog.entries[dialog.selected].turn != turn {
            return;
        }
        dialog.file_preview = preview;
        let scopes = dialog.scopes();
        dialog.scope = if dialog.user_chose_scope {
            dialog.scope.filter(|scope| scopes.contains(scope))
        } else {
            scopes.first().copied()
        };
    }

    pub(in crate::root) fn confirm_rollback_dialog(&mut self) -> Result<(), String> {
        if self.rollback_dialog_thread != self.displayed_key() {
            self.close_rollback_dialog();
            return Ok(());
        }
        let Some(dialog) = &self.rollback_dialog else { return Ok(()); };
        let Some(scope) = dialog.executable_scope() else { return Ok(()); };
        let entry = &dialog.entries[dialog.selected];
        let (session, provider, turn, draft) = (
            (*dialog.session).clone(), dialog.provider.clone(), entry.turn, dialog.fill_composer.then(|| entry.text.clone()),
        );
        let message = match scope {
            RollbackScope::ConversationAndFiles => "会話とファイルを戻しました",
            RollbackScope::ConversationOnly => "会話を戻しました",
            RollbackScope::FilesOnly => "ファイルを戻しました",
        };
        let repos = match &dialog.file_preview {
            RollbackFilePreview::Repos(previews) => Some(previews.clone()),
            _ => None,
        };
        self.close_rollback_dialog();
        self.rollback_local_session(session, provider, Some(turn), Some(scope), message, draft, repos)
    }

    pub(in crate::root) fn confirm_fork_dialog(&mut self) -> Result<(), String> {
        let dialog = self.fork_dialog.take().ok_or("フォーク先を選んでください")?;
        self.focus_composer();
        let target = self.fork_dialog_thread.take();
        if target.as_ref().is_some_and(|thread| self.displayed_key().as_ref() != Some(thread)) { return Ok(()); }
        let options = Self::fork_worktree_options(&dialog);
        self.fork_thread_with_options(options)
    }

    pub(in crate::root) fn fork_worktree_options(dialog: &ForkDialog) -> Option<thread_actions::ForkWorktreeOptions> {
        dialog.use_worktree.then(|| thread_actions::ForkWorktreeOptions {
            branch: (!dialog.branch.trim().is_empty()).then(|| dialog.branch.trim().to_owned()),
            base: dialog.base_branch.as_ref().map(|name| format!("refs/heads/{name}")),
        })
    }

    pub(in crate::root) fn set_fork_location(&mut self, use_worktree: bool) {
        if let Some(dialog) = &mut self.fork_dialog {
            dialog.use_worktree = use_worktree && dialog.git_available;
        }
    }

    pub(in crate::root) fn set_fork_base(&mut self, branch: String) {
        if let Some(dialog) = &mut self.fork_dialog {
            if dialog.branches.iter().any(|name| name == &branch) {
                dialog.base_branch = Some(branch);
            }
        }
    }
}

impl RootView {
    fn event_thread_id(session: &Session) -> String {
        session.id.0.clone()
    }

    pub(in crate::root) fn rollback_thread(&mut self) -> Result<(), String> {
        if let Some((remote, thread)) = self.selected_remote() {
            let before = remote.latest_turn_id(thread).ok_or("巻き戻すターンがありません")?;
            let agent = remote.agent();
            let thread = thread.clone();
            return self.queue_thread_remote(self.displayed_key(), move || {
                agent.revert(&thread, &before)?;
                Ok(Box::new(|root| { root.palette.close(); Ok(()) }))
            });
        }
        let index = self.list.selected.ok_or_else(|| "未選択".to_string())?;
        let provider = crate::session_list::runtime_name(&self.list.sessions[index].agent).to_string();
        let caps = self
            .live
            .providers
            .iter()
            .find(|row| row.id.0 == provider)
            .map(|row| row.capabilities)
            .unwrap_or_else(Capabilities::none);
        hisyocode_core::git::rollback::conversation(caps, &provider)?;
        self.rollback_local_session(self.list.sessions[index].clone(), provider, None, Some(RollbackScope::ConversationOnly), "最後のターンを巻き戻しました", None, None)
    }

    pub(in crate::root) fn rollback_local_session(
        &mut self, session: Session, provider: String, turn: Option<u32>, scope: Option<RollbackScope>,
        message: &'static str, draft: Option<String>, previews: Option<Vec<RepoRestorePreview>>,
    ) -> Result<(), String> {
        use hisyocode_core::git::checkpoint;
        let home = self.term_base.clone().unwrap_or_else(hisyocode_core::sys::home_dir);
        let session_id = Self::event_thread_id(&session);
        let permission = self.session_permission(&session);
        let key = ThreadKey::of(&session);
        let folders = session.cwd.as_deref().map(|cwd| self.checkpoint_folders(Some(&key), cwd)).unwrap_or_default();
        let client = self.live.client();
        self.manual_command("events.rollback", move || {
            let configured_repos = || repo_targets(session.cwd.as_deref().map(|cwd|
                folders.load(cwd, &session.location.clone().unwrap_or_default())).unwrap_or_default());
            let mut previews = previews;
            let scope = match scope {
                Some(scope) => scope,
                None => {
                    let index = turn.ok_or("戻せる発言がありません")?;
                    let repos = previews.get_or_insert_with(||
                        checkpoint::preview_restore_repos(&session, &configured_repos(), index));
                    if repos.iter().any(|repo| repo.blocking || matches!(repo.status, RepoRestoreStatus::Ready { .. })) {
                        RollbackScope::ConversationAndFiles
                    } else {
                        RollbackScope::ConversationOnly
                    }
                }
            };
            let files_requested = scope != RollbackScope::ConversationOnly;
            let conversation = if scope == RollbackScope::FilesOnly {
                None
            } else {
                let events = hisyocode_core::events::load(&home, &session_id)?;
                let ids = hisyocode_core::event_replay::visible_turn_ids(&events, provider == "claude");
                let before = match turn {
                    Some(index) => hisyocode_core::text::edit::provider_turn(&session, index, &events),
                    None => ids.last().cloned(),
                }.ok_or("巻き戻すターンがありません")?;
                let pos = ids.iter().rposition(|id| id == &before).ok_or("巻き戻すターンがありません")?;
                Some((events, ids, pos))
            };
            let mut restored = Ok(message.to_owned());
            if files_requested {
                let index = turn.ok_or("戻せる発言がありません")?;
                let previews = previews.get_or_insert_with(||
                    checkpoint::preview_restore_repos(&session, &configured_repos(), index));
                let started = Instant::now();
                let outcomes = checkpoint::restore_previewed_repos(&session, previews, scope == RollbackScope::ConversationAndFiles);
                let mut succeeded = Vec::new();
                let mut failed = Vec::new();
                let mut files = 0;
                if outcomes.is_empty() {
                    failed.push("ファイルの記録がありません".to_owned());
                }
                for outcome in outcomes {
                    match outcome.result {
                        Ok(stats) => {
                            files += stats.len();
                            succeeded.push(outcome.label);
                        }
                        Err(error) => {
                            hisyocode_core::dlog::err("checkpoint.restore", &format!("thread={} turn={index} repo={} {error}",
                                session.id.0, outcome.repo.display()));
                            failed.push(format!("{}（{error}）", outcome.label));
                        }
                    }
                }
                hisyocode_core::dlog::kv("checkpoint.restore.repos", &[
                    ("thread", &session.id.0), ("turn", &index.to_string()), ("restored", &succeeded.len().to_string()),
                    ("files", &files.to_string()), ("failed", &failed.len().to_string()),
                    ("ms", &started.elapsed().as_millis().to_string()),
                ]);
                if !failed.is_empty() {
                    let failure = format!("{} を戻せませんでした", failed.join("、"));
                    let error = if succeeded.is_empty() { failure } else {
                        format!("{} を戻しました（{files} ファイル）。{failure}", succeeded.join("、"))
                    };
                    return Ok((None, Err(error), files_requested));
                }
                if previews.len() > 1 {
                    restored = Ok(format!("{message}（{} リポジトリ、{files} ファイル）", succeeded.len()));
                }
            }
            let detail = if let Some((events, ids, pos)) = conversation {
                let repos = match previews {
                    Some(previews) => previews.into_iter().filter(|repo| !repo.repo_root.as_os_str().is_empty())
                        .map(|repo| RepoTarget { repo: repo.repo_root, label: repo.label }).collect(),
                    None => configured_repos(),
                };
                // 実行順が来た時点のプロセスを使う。
                let thread_id = (|| {
                    let threads = client.list()?;
                    match threads.iter().rev().find(|info| info.thread_id.0 == session_id
                        || info.native_session_id.as_deref() == Some(&session_id))
                    {
                        Some(info) if provider == "claude" || !info.status.is_exited() => Ok(info.thread_id.clone()),
                        _ => LivePanel::resume_session_in(client.as_ref(), &home, &session, &Default::default(), permission),
                    }
                })();
                let conversation_error = |error| {
                    if files_requested {
                        Ok((None, Err(format!("ファイルは戻しましたが、会話を戻せませんでした: {error}")), true))
                    } else {
                        Err(error)
                    }
                };
                let thread_id = match thread_id {
                    Ok(id) => id,
                    Err(error) => return conversation_error(error),
                };
                let mut removed = pos;
                if provider == "claude" {
                    // Claude は最後のターンから 1 件ずつ巻き戻す。
                    removed = ids.len();
                    for index in (pos..ids.len()).rev() {
                        if let Err(error) = client.revert(&thread_id, &ids[index]) {
                            let done = ids.len() - removed;
                            if done == 0 { return conversation_error(error); }
                            let failure = format!("{done} ターン巻き戻したところで止まりました: {error}");
                            restored = Err(if files_requested { format!("ファイルは戻しました。会話は {failure}") } else { failure });
                            break;
                        }
                        removed = index;
                    }
                } else if let Err(error) = client.revert(&thread_id, &ids[pos]) {
                    return conversation_error(error);
                }
                let from = turn.filter(|_| removed == pos).or_else(|| {
                    let complete;
                    let index_session = if turn.is_none() {
                        let meta = hisyocode_core::event_replay::load_meta(&home, &session_id);
                        complete = hisyocode_core::event_replay::session_from_events(&session_id, meta.as_ref(), &events);
                        &complete
                    } else {
                        &session
                    };
                    index_session.turns.iter().rev().find(|entry|
                        hisyocode_core::text::edit::provider_turn(index_session, entry.index, &events).as_ref() == Some(&ids[removed]))
                        .map(|entry| entry.index)
                }).unwrap_or(removed as u32);
                if let Err(error) = checkpoint::discard_turn_checkpoints_in(&home, &session, &repos, from) {
                    hisyocode_core::dlog::err("checkpoint.rollback.discard", &format!("thread={} turn={from} {error}", session.id.0));
                    let failure = format!("ファイルの記録を削除できませんでした（{error}）");
                    restored = Err(match restored {
                        Ok(message) => format!("{message}。{failure}"),
                        Err(error) => format!("{error}。{failure}"),
                    });
                }
                match session_list::load_thread(&home, &session_id, client.supervisor_handle().as_ref()) {
                    Some(detail) => Some(detail),
                    None => return Ok((None, Err("会話を巻き戻しました。履歴を読み直せません".into()), files_requested)),
                }
            } else {
                None
            };
            Ok((detail, restored, files_requested))
        }, move |root, (detail, restored, files_requested)| {
            if let Some((detail, index)) = detail.zip(root.list.index_of(&key)) {
                root.list.sessions[index] = detail.clone();
                root.list.sidebar_revision += 1;
                root.list.set_detail(detail);
            }
            if files_requested {
                root.project_git.dirty = true;
            }
            let message = restored?;
            if let Some(text) = draft {
                root.composer.set_draft(text);
                root.focus_composer();
            }
            root.last_rollback = Some(message.clone());
            root.fill.note(message);
            root.palette.close();
            if !root.desktop_services {
                root.live.refresh();
            }
            Ok(())
        })
    }
}

impl RootView {
    pub(in crate::root) fn render_fork_dialog(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = Theme::current();
        if let Some(dialog) = &self.fork_dialog {
            let location_tabs = crate::ui::segment_control("fork-location", theme);
            div().id("fork-dialog").absolute().inset_0().flex().items_center().justify_center()
                .child(crate::ui::scrim("fork-dialog-scrim", theme).absolute().inset_0().occlude()
                    .on_mouse_down(gpui::MouseButton::Left, cx.listener(|root, _, _, cx| { root.fork_dialog = None; root.fork_dialog_thread = None; root.focus_composer(); cx.notify(); })))
                .child(crate::ui::modal_surface(theme).id("fork-dialog-body").w(crate::theme::SHEET_W)
                    .rounded(crate::theme::R_LG).p(crate::theme::SP_4).gap_3()
                    .on_mouse_down(gpui::MouseButton::Left, cx.listener(|_, _, _, cx| cx.stop_propagation()))
                    .on_click(cx.listener(|_, _: &ClickEvent, _, cx| cx.stop_propagation()))
                    .child(div().text_size(crate::theme::TEXT_BASE).font_weight(gpui::FontWeight::SEMIBOLD).child("会話をフォーク"))
                    .child(location_tabs.row([
                        location_tabs.item("fork-here", "この場所で", !dialog.use_worktree, true)
                            .on_click(cx.listener(|root, _: &ClickEvent, _, cx| { root.set_fork_location(false); cx.notify(); })),
                        location_tabs.item("fork-worktree", "新しい worktree", dialog.use_worktree, dialog.git_available)
                            .on_click(cx.listener(|root, _: &ClickEvent, _, cx| { root.set_fork_location(true); cx.notify(); })),
                    ]))
                    .when(dialog.use_worktree, |body| body
                        .child(input_field(&self.text_input, InputField::ForkBranch, &dialog.branch, "空欄なら自動で付けます", cx))
                        .child(div().flex().items_center().gap_1().child(format!("起点ブランチ（現在: {}）", dialog.current_branch.as_deref().unwrap_or("不明")))
                            .children(dialog.branches.iter().enumerate().map(|(index, name)| {
                                let selected = dialog.base_branch.as_deref() == Some(name.as_str());
                                let name_for_click = name.clone();
                                crate::ui::button_shell(("fork-base", index),
                                    if selected { crate::ui::ButtonVariant::Secondary } else { crate::ui::ButtonVariant::Ghost },
                                    false, true, theme)
                                    .child(name.clone())
                                    .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                                        root.set_fork_base(name_for_click.clone());
                                        cx.notify();
                                    }))
                            }))))
                    .child(div().flex().justify_end().gap_2().mt_2()
                        .child(crate::ui::button_shell("fork-cancel", crate::ui::ButtonVariant::Ghost, false, true, theme)
                            .child("キャンセル").on_click(cx.listener(|root, _: &ClickEvent, _, cx| { root.fork_dialog = None; root.fork_dialog_thread = None; root.focus_composer(); cx.notify(); })))
                        .child(crate::ui::button_shell("fork-confirm", crate::ui::ButtonVariant::Primary, false, true, theme)
                            .child("フォーク").on_click(cx.listener(|root, _: &ClickEvent, _, cx| { root.last_error = root.confirm_fork_dialog().err(); cx.notify(); }))))
                )
        } else {
            div().id("fork-dialog-empty")
        }
    }

    pub(in crate::root) fn render_rollback_dialog(&self, cx: &mut Context<Self>) -> impl IntoElement {
        use crate::ui::{ButtonVariant, button_shell};
        use RollbackScope::*;
        let Some(dialog) = &self.rollback_dialog else { return div().id("rollback-dialog-empty"); };
        let theme = Theme::current();
        let entry = &dialog.entries[dialog.selected];
        let scopes = dialog.scopes();
        let scope_segments = crate::ui::segment_control("rollback-scopes", theme);
        let can_confirm = dialog.executable_scope().is_some();
        let heading = |text: String| div().font_weight(gpui::FontWeight::SEMIBOLD).child(text);
        let mut conversation = div().flex().flex_col().gap_1();
        if dialog.scope == Some(FilesOnly) {
            conversation = conversation.child("会話は残ります");
        } else if dialog.can_conversation {
            conversation = conversation.child(heading(format!("消える会話（{} ターン）", entry.dropped_turns)))
                .children(entry.dropped_messages.iter().cloned().map(|text| div().child(text)));
        }
        if let Some(reason) = &dialog.conversation_reason {
            conversation = conversation.child(reason.clone());
        }
        let mut files = div().flex().flex_col().gap_1();
        match &dialog.file_preview {
            RollbackFilePreview::Loading => files = files.child("変更を確認しています…"),
            RollbackFilePreview::Unavailable(reason) => {
                files = files.child(reason.clone());
                if dialog.scope == Some(ConversationOnly) {
                    files = files.child("ファイルは残ります");
                }
            }
            RollbackFilePreview::Repos(repos) if repos.len() == 1 => {
                files = files.child(heading(repos[0].label.clone()));
                files = match &repos[0].status {
                    RepoRestoreStatus::Unavailable(reason) => files.child(reason.clone())
                        .when(dialog.scope == Some(ConversationOnly), |files| files.child("ファイルは残ります")),
                    RepoRestoreStatus::Ready { .. } if dialog.scope == Some(ConversationOnly) => files.child("ファイルは残ります"),
                    RepoRestoreStatus::Ready { stats } if stats.is_empty() => files.child("ファイルに変更はありません"),
                    RepoRestoreStatus::Ready { stats } => files.child(heading(format!("戻る変更（{} ファイル）", stats.len()))
                        .id("rollback-file-changes").debug_selector(|| "rollback-file-changes".into()))
                        .children(stats.iter().map(|stat| div().child(format!(
                            "{} (+{} -{})", stat.path.display(), stat.additions, stat.deletions,
                        )))),
                };
            }
            RollbackFilePreview::Repos(repos) => {
                files = files.child(heading("対象リポジトリ".into()))
                    .when(dialog.scope == Some(ConversationOnly), |files| files.child("ファイルは残ります"))
                    .children(repos.iter().enumerate().map(|(index, repo)| {
                        let role = if index == 0 { "メイン" } else { "追加" };
                        let row = div().id(("rollback-repo", index)).debug_selector(move || format!("rollback-repo-{index}"))
                            .flex().flex_col().gap_1().pt(crate::theme::SP_2)
                            .child(heading(format!("{}（{role}）", repo.label)));
                        match &repo.status {
                            RepoRestoreStatus::Ready { stats } if stats.is_empty() => row.child("ファイルに変更はありません"),
                            RepoRestoreStatus::Ready { stats } => row.child(format!("{} ファイル", stats.len()))
                                .children(stats.iter().map(|stat| div().child(format!(
                                    "{} (+{} -{})", stat.path.display(), stat.additions, stat.deletions,
                                )))),
                            RepoRestoreStatus::Unavailable(reason) => row.child(reason.clone()),
                        }
                    }));
            }
        }
        let close = cx.listener(|root, _: &ClickEvent, _, cx| {
            root.close_rollback_dialog();
            root.focus_composer();
            cx.notify();
        });

        div().id("rollback-dialog").absolute().inset_0().p(crate::theme::SP_4).flex().items_center().justify_center()
            .child(crate::ui::scrim("rollback-dialog-scrim-motion", theme).id("rollback-dialog-scrim")
                .absolute().inset_0().occlude().on_click(close))
            .child(crate::ui::modal_surface(theme).id("rollback-dialog-body").debug_selector(|| "rollback-dialog-body".into())
                .occlude().w(crate::theme::SHEET_W)
                .max_w_full().max_h_full().rounded(crate::theme::R_LG)
                .on_mouse_down(gpui::MouseButton::Left, cx.listener(|_, _, _, cx| cx.stop_propagation()))
                .child(heading("前の発言を選んで戻す".into()).text_size(crate::theme::TEXT_BASE))
                .child(div().id("rollback-dialog-content").min_h_0().overflow_y_scroll().flex().flex_col().gap_3()
                    .child(div().id("rollback-timeline").flex_none().max_h(px(180.)).overflow_y_scroll().track_scroll(&dialog.scroll)
                        .flex().flex_col().gap_1()
                        .children(dialog.entries.iter().enumerate().map(|(index, entry)| {
                            button_shell(("rollback-entry", index), ButtonVariant::Secondary, index == dialog.selected, true, theme)
                                .flex_none().justify_start()
                                .child(div().flex_none().child(format!("{} ターン目", entry.turn + 1)))
                                .child(div().min_w_0().flex_1().truncate().child(entry.summary.clone()))
                                .when(entry.has_checkpoint, |row| row.child(div().flex_none().child("ファイル記録")))
                                .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                                    root.last_error = root.select_rollback_entry(index).err();
                                    cx.notify();
                                }))
                        })))
                    .child(div().flex().child(scope_segments.row([
                        (ConversationAndFiles, "rollback-conversation-files", "会話とファイル"),
                        (ConversationOnly, "rollback-conversation", "会話だけ"),
                        (FilesOnly, "rollback-files", "ファイルだけ"),
                    ].into_iter().map(|(scope, id, label)| {
                        let enabled = scopes.contains(&scope);
                        scope_segments.item(id, label, dialog.scope == Some(scope), enabled)
                            .debug_selector(move || id.into())
                            .when(enabled, |button| button.on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                                if let Some(dialog) = &mut root.rollback_dialog {
                                    dialog.scope = Some(scope);
                                    dialog.user_chose_scope = true;
                                }
                                cx.notify();
                            })))
                    }))))
                    .child(conversation)
                    .child(files)
                    .child(div().flex().items_center().gap_2()
                        .child(crate::ui::toggle_switch("rollback-fill-composer", "選んだ発言を入力欄に戻す", dialog.fill_composer, theme)
                            .on_click(cx.listener(|root, _: &ClickEvent, _, cx| {
                                if let Some(dialog) = &mut root.rollback_dialog {
                                    dialog.fill_composer = !dialog.fill_composer;
                                }
                                cx.notify();
                            })))
                        .child("選んだ発言を入力欄に戻す")))
                .child(div().flex().justify_end().gap_2()
                    .child(button_shell("rollback-cancel", ButtonVariant::Secondary, false, true, theme)
                        .child("キャンセル").on_click(cx.listener(|root, _: &ClickEvent, _, cx| {
                            root.close_rollback_dialog();
                            root.focus_composer();
                            cx.notify();
                        })))
                    .child(button_shell("rollback-confirm", ButtonVariant::Danger, false, can_confirm, theme)
                        .debug_selector(|| "rollback-confirm".into()).child("戻す")
                        .when(can_confirm, |button| button.on_click(cx.listener(|root, _: &ClickEvent, _, cx| {
                            root.last_error = root.confirm_rollback_dialog().err();
                            cx.notify();
                        }))))))
    }
}
