//! Actions shared by the thread header and sidebar context menu.

use gpui::prelude::*;
use gpui::{ClickEvent, Context, Pixels, Point, Window, div, px, rgb};
use hisyocode_core::agent::{Capabilities, ProviderId, StartParams, ThreadId};
use hisyocode_core::handoff::{self, Budget};
use hisyocode_core::session::TurnItem;
use hisyocode_core::threads::{AutoSettle, Placement, ThreadKey};

use super::{PendingConfirm, RootView, SidebarContext, Theme, keys};

type MenuAction = (&'static str, &'static str);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ThreadSubmenu {
    Pr,
    Other,
}

struct ThreadMenu {
    primary: Vec<MenuAction>,
    pr: Vec<MenuAction>,
    other: Vec<MenuAction>,
}

impl RootView {
    fn thread_menu_items(&self, key: &ThreadKey) -> ThreadMenu {
        let mut menu = ThreadMenu {
            primary: vec![("thread.rename", "タイトルを書き換える")],
            pr: Vec::new(),
            other: Vec::new(),
        };
        if !key.0.starts_with('@') {
            let meta = self.sidebar.store.threads.get(key);
            let placement = meta.map_or(Placement::Active, |meta| meta.placement);
            menu.primary.push(if meta.is_some_and(|meta| meta.pin.is_some()) {
                ("thread.unpin", "ピン解除")
            } else {
                ("thread.pin", "ピン留め")
            });
            menu.primary.push(if matches!(placement, Placement::Archived { .. }) {
                ("thread.unarchive", "アーカイブ解除")
            } else {
                ("thread.archive", "アーカイブ")
            });
            menu.primary.push(("thread.fork", "会話をフォーク"));
            menu.other.push(if matches!(placement, Placement::Settled { .. }) {
                ("thread.unsettle", "完了を戻す")
            } else {
                ("thread.settle", "完了にする")
            });
            if self.marked.len() > 1 && self.marked.contains(key) {
                menu.other.push(("thread.settleRange", "選択を完了にする"));
            }
            if matches!(placement, Placement::Snoozed { .. }) {
                menu.other.push(("thread.wake", "スヌーズ解除"));
            } else {
                menu.other.extend([
                    ("thread.snooze", "スヌーズ"),
                    ("thread.snoozeFor", "指定時間スヌーズ"),
                    ("thread.snoozeUntilReset", "上限リセットまでスヌーズ"),
                ]);
            }
            if self.live.usage.iter().any(|(_, state)| matches!(state, hisyocode_core::agent::UsageState::Known { .. })) {
                menu.other.push(("thread.resumeAtReset", "リセット後に再開"));
            }
            menu.other.push(if meta.is_some_and(|meta| meta.auto_settle == AutoSettle::Never) {
                ("thread.followSettle", "自動完了に戻す")
            } else {
                ("thread.neverSettle", "自動完了しない")
            });
            menu.other.extend([
                ("thread.retitle", "タイトルを再生成"),
                ("thread.copyRef", "スレッド参照をコピー"),
                ("thread.mention", "スレッドの参照を入力"),
            ]);
            if let Some(cwd) = self.sidebar_session(key).and_then(|session| session.cwd.as_deref()) {
                menu.pr.extend([
                    ("pr.create", "PR を作る"),
                    ("pr.status", "PR の状態を見る"),
                    ("pr.review", "PR をレビュー"),
                    ("pr.merge", "PR をマージ"),
                    ("pr.logs", "失敗したチェックのログ"),
                    ("pr.rerun", "失敗したチェックを再実行"),
                    ("pr.threads", "レビュー指摘を見る"),
                ]);
                if !self.last_review_threads.is_empty() && self.last_review_threads_cwd.as_deref() == Some(cwd) {
                    menu.pr.extend([
                        ("pr.reply", "レビュー指摘に返信"),
                        ("pr.resolve", "レビュー指摘を解決"),
                    ]);
                }
            }
        }
        menu.primary.push(("thread.rollback", "会話を巻き戻す"));
        if !key.0.starts_with('@') {
            menu.primary.push(("thread.delete", "削除"));
        }
        let tools_open = self.displayed_key().as_ref() == Some(key) && self.expand_all_tools;
        menu.other.extend([
            ("detail.cards", "詳細カードを出す"),
            ("thread.compact", "会話を圧縮する"),
            ("thread.export", "会話を書き出す"),
            ("detail.cycleTools", if tools_open { "ツールをすべて閉じる" } else { "ツールをすべて開く" }),
        ]);
        if !key.0.starts_with('@') {
            menu.other.push(("thread.restart", "新しい会話を始める"));
        }
        menu
    }

    fn run_thread_menu_action(&mut self, key: &ThreadKey, command: &'static str) -> Result<(), String> {
        self.thread_actions_open = false;
        self.sidebar_context = None;
        self.thread_submenu = None;
        if self.sidebar_session(key).is_none() && !key.0.starts_with('@') {
            return Err("スレッドが見つからない".into());
        }
        self.last_error = None;
        match command {
            "thread.pin" => return self.sidebar.pin(&self.list.sessions, key),
            "thread.unpin" => return self.sidebar.unpin(&self.list.sessions, key),
            "thread.archive" => return self.sidebar.archive(&self.list.sessions, key),
            "thread.unarchive" => return self.sidebar.unarchive(&self.list.sessions, key),
            "thread.delete" => return self.sidebar.delete(&self.list.sessions, key),
            "thread.settle" => return self.settle_keys(std::slice::from_ref(key)),
            "thread.unsettle" => return self.sidebar.unsettle(&self.list.sessions, key),
            "thread.snooze" => return self.sidebar.snooze(&self.list.sessions, key),
            "thread.wake" => return self.sidebar.wake(&self.list.sessions, key),
            "thread.neverSettle" | "thread.followSettle" => return self.sidebar.set_never_settle(
                &self.list.sessions, key, command == "thread.neverSettle",
            ),
            _ => {}
        }
        if self.displayed_key().as_ref() != Some(key) {
            self.select_key(key);
        }
        if command == "thread.rollback" {
            self.pending_confirm = Some(PendingConfirm {
                command: "thread.rollback".into(),
                title: "会話を巻き戻す".into(),
                detail: "最後のターンを会話から取り除く".into(),
                thread_keys: Vec::new(),
            });
            return Ok(());
        }
        self.activate_command(command)
    }

    pub(super) fn show_thread_context(&mut self, key: ThreadKey, position: Point<Pixels>) {
        self.show_sidebar_context(SidebarContext::Thread(key), position);
    }

    pub(super) fn show_sidebar_context(&mut self, target: SidebarContext, position: Point<Pixels>) {
        self.thread_actions_open = false;
        self.thread_submenu = None;
        self.link_menu = None;
        self.composer_menu = None;
        self.project_git.picker = false;
        self.close_thread_info();
        self.sidebar_context = Some((target, position));
    }

    pub(super) fn render_thread_actions(&self, theme: Theme, cx: &mut Context<Self>) -> impl IntoElement {
        div().absolute().right(px(0.)).top(px(32.))
            .when_some(self.displayed_key(), |menu, key| {
                menu.child(self.thread_menu(&key, self.thread_menu_items(&key), true, theme, cx))
            })
    }

    pub(super) fn render_sidebar_context(&self, window: &Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = Theme::current();
        div().when_some(self.sidebar_context.as_ref(), |layer, (target, position)| {
            layer.absolute().inset_0()
                .child(div().id("sidebar-context-backdrop").absolute().inset_0().occlude()
                    .on_click(cx.listener(|root, _: &ClickEvent, _, cx| {
                        root.sidebar_context = None;
                        cx.notify();
                    }))
                    .on_mouse_down(gpui::MouseButton::Right, cx.listener(|root, _, _, cx| {
                        root.sidebar_context = None;
                        cx.notify();
                    })))
                .child(match target {
                    SidebarContext::Thread(key) => {
                        let viewport = window.viewport_size();
                        let items = self.thread_menu_items(key);
                        let groups = if items.pr.is_empty() { 1 } else { 2 };
                        let height = px((items.primary.len() + groups) as f32 * 28. + 20.);
                        let left = position.x.min(viewport.width - px(256.)).max(px(4.));
                        let open_left = left + px(520.) > viewport.width && left >= px(256.);
                        div().absolute()
                            .left(left)
                            .top(position.y.min(viewport.height - height).max(px(4.)))
                            .child(self.thread_menu(key, items, open_left, theme, cx))
                    }
                    SidebarContext::Folder(group) => div().absolute().child(
                        gpui::anchored()
                            .anchor(gpui::Corner::TopRight)
                            .position(*position)
                            .offset(gpui::point(px(0.), crate::theme::SP_3))
                            .snap_to_window_with_margin(crate::theme::SP_2)
                            .child(self.folder_menu(group.clone(), theme, cx)),
                    ),
                })
        })
    }

    fn thread_menu(
        &self, key: &ThreadKey, items: ThreadMenu, open_left: bool, theme: Theme, cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let shortcuts = keys::shortcut_labels(self.focus.name());
        let mut action = |(command, label): MenuAction| {
            let key = key.clone();
            thread_menu_row(command, label, theme)
                .when_some(shortcuts.get(command), |row, shortcut| {
                    row.child(div().flex_shrink_0().text_color(rgb(theme.fg[1])).child(shortcut.clone()))
                })
                .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                    root.last_error = root.run_thread_menu_action(&key, command).err();
                    if root.last_error.is_none() && command == "thread.copyRef" {
                        root.write_thread_ref_to_clipboard(cx);
                    }
                    cx.notify();
                }))
        };
        let primary = thread_menu_surface("thread-menu", theme)
            .children(items.primary.into_iter().map(&mut action))
            .child(div().mx_1().my_1().h(px(1.)).bg(rgb(theme.line)));
        let submenu = match self.thread_submenu {
            Some(ThreadSubmenu::Pr) => Some(items.pr.as_slice()),
            Some(ThreadSubmenu::Other) => Some(items.other.as_slice()),
            None => None,
        };
        let flyout = submenu.map(|actions| {
            thread_menu_surface("thread-submenu", theme)
                .max_h(px(490.))
                .overflow_y_scroll()
                .children(actions.iter().copied().map(&mut action))
        });
        let mut primary = primary;
        for (group, id, label) in [
            (ThreadSubmenu::Pr, "thread-menu-pr", "PR"),
            (ThreadSubmenu::Other, "thread-menu-other", "その他"),
        ] {
            if group == ThreadSubmenu::Pr && items.pr.is_empty() {
                continue;
            }
            primary = primary.child(thread_menu_row(id, label, theme)
                .when(self.thread_submenu == Some(group), |row| row.bg(rgb(theme.bg[2])))
                .child(div().text_color(rgb(theme.fg[1])).child(if open_left { "‹" } else { "›" }))
                .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                    root.thread_submenu = if root.thread_submenu == Some(group) { None } else { Some(group) };
                    cx.notify();
                })));
        }
        div().relative().child(primary).when_some(flyout, |menu, flyout| {
            menu.child(div().absolute().top(px(0.)).left(px(if open_left { -256. } else { 256. }))
                .child(gpui::anchored().snap_to_window_with_margin(px(4.)).child(flyout)))
        })
    }

    pub(crate) fn can_export_thread(&self) -> bool {
        self.displayed_key().is_some_and(|key| self.sidebar_session(&key).is_some())
    }

    pub(super) fn export_thread(&mut self) -> Result<(), String> {
        let key = self.displayed_key().ok_or("未選択")?;
        let session = self.sidebar_session(&key).ok_or("会話を読み込んでいない")?;
        let mut text = format!("# {}\n", self.presented_title(session));
        for turn in &session.turns {
            for item in &turn.items {
                match item {
                    TurnItem::UserMessage { text: message } => text.push_str(&format!("\n## ユーザー\n\n{message}\n")),
                    TurnItem::AssistantMessage { text: message } => text.push_str(&format!("\n## エージェント\n\n{message}\n")),
                    _ => {}
                }
            }
        }
        let home = self.term_base.clone().unwrap_or_else(hisyocode_core::sys::home_dir);
        let dir = home.join(".hisyocode").join("exports");
        let stamp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)
            .map_err(|err| err.to_string())?.as_nanos();
        let path = dir.join(format!("thread-{}-{stamp}.md", std::process::id()));
        std::fs::create_dir_all(dir).map_err(|err| err.to_string())?;
        std::fs::write(&path, text).map_err(|err| err.to_string())?;
        self.fill.note(format!("会話を書き出した {}", path.display()));
        self.last_thread_export = Some(path);
        Ok(())
    }

    pub(super) fn fork_thread(&mut self) -> Result<(), String> {
        let project = self.terminal_project()?;
        let session = self.list.selected_session().ok_or("未選択")?;
        let provider = session_provider(session);
        let home = self.term_base.clone().unwrap_or_else(hisyocode_core::sys::home_dir);
        let parent = session.id.0.clone();
        let saved = hisyocode_core::event_replay::load_meta(&home, &parent);
        let live = self.live.thread_info(&parent);
        if live.is_some_and(|thread| !thread.status.is_exited()
            && thread.status != hisyocode_core::agent::SessionStatus::Idle)
        {
            return Err("応答が終わってからフォーク".into());
        }
        let native_id = live.and_then(|info| info.native_session_id.clone())
            .or_else(|| saved.as_ref().and_then(|meta| meta.native_session_id.clone()))
            .or_else(|| (!parent.starts_with("h-")).then(|| parent.clone()));
        let caps = self.live.providers.iter().find(|row| row.id == provider)
            .map_or_else(Capabilities::none, |row| row.capabilities);
        let model = session.model.model.clone();
        let path = session.cwd.clone().unwrap_or(project.cwd);
        let location = live.map(|info| info.location.clone())
            .or_else(|| saved.as_ref().and_then(|meta| meta.location.clone()))
            .or_else(|| session.location.clone())
            .unwrap_or(project.location);
        let title = format!("{}（分岐）", self.presented_title(session));
        let mut params = StartParams {
            cwd: path.clone(),
            additional_folders: Vec::new(),
            model: model.clone(),
            permission_mode: self.current_permission(),
            initial_prompt: None,
            resume_native_id: None,
            fork_from_native_id: None,
            effort: None,
            location: location.clone(),
        };
        let plan = handoff::plan(session, &provider.0, caps, Budget::default());
        let thread = if caps.fork {
            params.fork_from_native_id = Some(native_id.ok_or("会話 ID がない")?);
            let supervisor = self.live.supervisor_handle().ok_or("会話をフォークできない")?;
            let history = hisyocode_core::event_replay::fork_history(&home, session)?;
            supervisor.fork_owned(&provider, params, ThreadId(parent.clone()), title.clone(), history)
                .map_err(|error| error.to_string())?
        } else {
            params.initial_prompt = plan.initial_prompt;
            self.live.client().start(&provider, params)?
        };
        let native_session_id = self.live.supervisor_handle()
            .and_then(|supervisor| supervisor.start_meta(&thread)).and_then(|(_, _, native)| native);
        let meta = hisyocode_core::event_replay::ThreadMeta {
            thread_id: thread.0.clone(),
            agent: provider.0,
            cwd: Some(path.to_string_lossy().into_owned()),
            location: Some(location),
            title: Some(title),
            native_session_id,
            model,
            parent: Some(parent),
        };
        self.live.refresh();
        self.provisional_owned.insert(thread.0, meta.clone());
        let session = crate::session_list::load_thread(&home, &meta.thread_id, self.live.supervisor_handle().as_ref())
            .unwrap_or_else(|| self.provisional_session(&meta));
        let key = ThreadKey::of(&session);
        self.sidebar.store.set_parent(key.clone(), Some(plan.parent), self.sidebar.now_ms);
        self.sidebar.persist_now();
        self.list.sessions.push(session);
        self.select_key(&key);
        self.focus_composer();
        Ok(())
    }
}

fn thread_menu_surface(id: &'static str, theme: Theme) -> gpui::Stateful<gpui::Div> {
    div().id(id).occlude().flex().flex_col().w(px(252.)).p_1().rounded(crate::theme::R_MD)
        .bg(rgb(theme.card)).border_1().border_color(rgb(theme.line_strong))
        .text_size(crate::theme::TEXT_XS)
}

fn thread_menu_row(id: &'static str, label: &'static str, theme: Theme) -> gpui::Stateful<gpui::Div> {
    div().id(id).flex().items_center().justify_between().gap_2().px_2().h(px(28.)).flex_shrink_0()
        .rounded(crate::theme::R_SM).cursor_pointer()
        .hover(|row| row.bg(rgb(theme.bg[2])))
        .child(label)
}

fn session_provider(session: &hisyocode_core::session::Session) -> ProviderId {
    ProviderId(crate::session_list::runtime_name(&session.agent).to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use hisyocode_core::session::TurnStatus;

    #[test]
    fn context_menu_updates_the_clicked_row_and_tracks_its_state() {
        let mut row = super::super::tests::session("b", "B", TurnStatus::Completed);
        row.cwd = Some(std::env::temp_dir());
        let mut root = RootView::with_sessions(vec![
            super::super::tests::session("a", "A", TurnStatus::Completed),
            row,
        ]);
        root.list.select(0);
        let selected = root.selected_key().unwrap();
        let target = ThreadKey::of(&root.list.sessions[1]);
        root.show_thread_context(target.clone(), gpui::point(px(20.), px(30.)));
        let choices = root.thread_menu_items(&target);
        assert_eq!(choices.primary.iter().map(|item| item.0).collect::<Vec<_>>(), [
            "thread.rename", "thread.pin", "thread.archive", "thread.fork", "thread.rollback", "thread.delete",
        ]);
        assert!(choices.pr.iter().all(|item| item.0.starts_with("pr.")));
        assert!(choices.pr.iter().any(|item| item.0 == "pr.review"));
        assert!(choices.other.iter().any(|item| item.0 == "thread.export"));
        assert!(choices.other.iter().any(|item| item.0 == "thread.settle"));
        root.run_thread_menu_action(&target, "thread.settle").unwrap();
        assert!(matches!(root.sidebar.store.threads[&target].placement, Placement::Settled { .. }));
        assert!(root.thread_menu_items(&target).other.iter().any(|item| item.0 == "thread.unsettle"));
        root.run_thread_menu_action(&target, "thread.unsettle").unwrap();
        root.run_thread_menu_action(&target, "thread.pin").unwrap();
        assert!(root.sidebar.store.threads[&target].pin.is_some());
        assert_eq!(root.selected_key(), Some(selected));
        assert!(root.sidebar_context.is_none());
        assert!(root.thread_menu_items(&target).primary.iter().any(|item| item.0 == "thread.unpin"));
        root.run_thread_menu_action(&target, "thread.archive").unwrap();
        assert!(root.thread_menu_items(&target).primary.iter().any(|item| item.0 == "thread.unarchive"));
        root.run_thread_menu_action(&target, "thread.unarchive").unwrap();
        root.run_thread_menu_action(&target, "thread.rename").unwrap();
        assert_eq!(root.selected_key(), Some(target.clone()));
        root.type_text("変更後");
        root.dispatch("confirm").unwrap();
        assert_eq!(root.sidebar.store.threads[&target].title.as_deref(), Some("変更後"));
        root.term_base = Some(std::env::temp_dir().join("context-menu-export"));
        root.run_thread_menu_action(&target, "thread.export").unwrap();
        let export = root.last_thread_export.as_ref().unwrap();
        assert!(std::fs::read_to_string(export).unwrap().starts_with("# 変更後\n"));
        assert!(root.last_export.is_none());
        root.run_thread_menu_action(&target, "thread.rollback").unwrap();
        assert_eq!(root.pending_confirm.take().unwrap().command, "thread.rollback");
        root.run_thread_menu_action(&target, "thread.delete").unwrap();
        assert!(matches!(root.sidebar.store.threads[&target].placement, Placement::Deleted { .. }));
    }
}
