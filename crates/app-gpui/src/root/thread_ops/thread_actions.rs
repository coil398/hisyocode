//! Actions shared by the thread header and sidebar context menu.

use std::borrow::Cow;
use std::path::{Path, PathBuf};
use std::{cell::Cell, rc::Rc};

use gpui::prelude::*;
use gpui::{
    AvailableSpace, Bounds, ClickEvent, Context, Pixels, Point, canvas, div, point, px, rgb, size,
};
use hisyocode_core::agent::{Capabilities, ProviderId, StartParams, ThreadId};
use hisyocode_core::agent::location::Location;
use hisyocode_core::providers::account_profiles::AccountHome;
use hisyocode_core::session::handoff::{self, Budget};
use hisyocode_core::session::{Session, TurnItem};
use hisyocode_core::terminal::ShellChoice;
use hisyocode_core::session::thread_details::{EnvEdit, ShellSyntax};
use hisyocode_core::threads::{AutoSettle, Placement, ThreadKey};
use hisyocode_core::session::tool_view;

use super::{PendingConfirm, RootView, SidebarContext, Theme, keys, projects};
use crate::transcript::markdown::without_attachment_refs;

type MenuAction = (&'static str, &'static str);

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(in crate::root) struct ForkWorktreeOptions {
    pub branch: Option<String>,
    pub base: Option<String>,
}

fn cleanup_fork_worktree(location: &Location, path: &Path, base: &Path) -> Result<(), String> {
    if matches!(location, Location::Wsl { .. }) {
        let project = hisyocode_core::terminal::ProjectDirectory { cwd: path.to_owned(), location: location.clone() };
        hisyocode_core::agent::delegate::remove_child_worktree(&project)
    } else {
        hisyocode_core::git::worktrees::remove_managed(base, path).map_err(|error| error.to_string())
    }
}

const MENU_WIDTH: Pixels = px(252.);
const SUBMENU_GAP: Pixels = px(4.);
const SIDEBAR_MENU_MARGIN: Pixels = px(4.);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::root) enum ThreadSubmenu {
    Copy,
    Pr,
    Other,
    Project,
    Group,
}

struct ThreadMenu {
    primary: Vec<MenuAction>,
    copy: Vec<MenuAction>,
    pr: Vec<MenuAction>,
    other: Vec<MenuAction>,
}

impl RootView {
    fn thread_menu_items(&self, key: &ThreadKey) -> ThreadMenu {
        let unread = if self.unread.thread(key) {
            ("thread.markRead", "既読にする")
        } else {
            ("thread.markUnread", "未読にする")
        };
        let mute = if self.workspaces.muted_threads.contains(key) {
            ("thread.unmute", "通知を再開")
        } else {
            ("thread.mute", "通知を止める")
        };
        if key.0.starts_with("hermes:") {
            return ThreadMenu { primary: vec![unread, mute], copy: self.thread_copy_items(key), pr: Vec::new(), other: Vec::new() };
        }
        let mut menu = ThreadMenu {
            primary: vec![unread, mute, ("thread.rename", "タイトルを書き換える")],
            copy: self.thread_copy_items(key),
            pr: Vec::new(),
            other: Vec::new(),
        };
        menu.other.push(("thread.workSplit", hisyocode_core::project::work_split::TITLE));
        if key.0.starts_with('@') {
            if let Some(state) = self.remote_sidebar_state(key) {
                if state.pin.is_some() {
                    menu.primary.push(("thread.unpin", "ピン解除"));
                    menu.other.extend([("thread.pinUp", "ピンを上へ"), ("thread.pinDown", "ピンを下へ")]);
                } else {
                    menu.primary.push(("thread.pin", "ピン留め"));
                }
            }
            menu.primary.push(("thread.delegate", "子スレッドに任せる"));
            menu.primary.push(("thread.transfer", "作業場所を移す"));
        }
        if !key.0.starts_with('@') {
            let meta = self.sidebar.store.threads.get(key);
            let placement = meta.map_or(Placement::Active, |meta| meta.placement);
            menu.primary.push(("thread.addLabel", "ラベルを付ける"));
            if meta.is_some_and(|meta| !meta.labels.is_empty()) {
                menu.primary.push(("thread.removeLabel", "ラベルを外す"));
            }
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
            menu.primary.push(if matches!(placement, Placement::Settled { .. }) {
                ("thread.unsettle", "完了を戻す")
            } else {
                ("thread.settle", "完了にする")
            });
            if self.list.index_of(key).is_some() && !self.list.is_opened_external(key) {
                menu.primary.push(("thread.switchProvider", "別の AI に替える"));
            }
            if self.can_share_guest(key) {
                menu.primary.push(("thread.shareGuest", "ゲストリンクを共有"));
            }
            menu.primary.push(("thread.fork", "会話をフォーク"));
            menu.primary.push(("thread.forkWorktree", "新しい worktree でフォーク"));
            menu.primary.push(("thread.delegate", "子スレッドに任せる"));
            menu.primary.push(("thread.transfer", "作業場所を移す"));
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
            if self.sidebar_session(key).and_then(|session| self.local_thread_limit(session)).is_some() {
                menu.other.push(("thread.resumeAtReset", "リセット後に再開"));
            }
            menu.other.push(if meta.is_some_and(|meta| meta.auto_settle == AutoSettle::Never) {
                ("thread.followSettle", "自動完了に戻す")
            } else {
                ("thread.neverSettle", "自動完了しない")
            });
            if meta.is_none_or(|meta| meta.title.is_none())
                && self.sidebar_session(key).is_some_and(|session| {
                    !session.title_from_provider && hisyocode_core::session::titles::supported(&session.agent)
                })
            {
                menu.primary.insert(3, ("thread.retitle", "タイトルを生成し直す"));
            }
            menu.other.push(("thread.mention", "スレッドの参照を入力"));
            if self.resumable(key) {
                menu.other.push(("thread.openTerminal", "端末で会話を続ける"));
            }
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
            menu.primary.push(("thread.rollbackChoose", "前の発言を選んで戻す"));
            menu.primary.push(("thread.delete", "削除"));
        }
        menu.other.extend([
            ("detail.cards", "詳細カードを出す"),
            ("thread.compact", "会話を圧縮する"),
            ("thread.export", "会話を書き出す"),
            ("thread.exportMessages", "発言だけ書き出す"),
            ("detail.cycleTools", "会話の表示段階を切り替える"),
        ]);
        if !key.0.starts_with('@') {
            menu.other.push(("thread.restart", "新しい会話を始める"));
        }
        menu
    }

    /// 公式 CLI で再開できる会話か。他の PC の会話は含めない。
    pub(in crate::root) fn resumable(&self, key: &ThreadKey) -> bool {
        !key.0.starts_with('@')
            && self.sidebar_session(self.active_switch_key(key)).is_some_and(|session| {
                hisyocode_core::session::thread_details::resume_command(
                    session.agent.runtime_name(), "", None, ShellSyntax::Posix, &EnvEdit::default(),
                ).is_some()
            })
    }

    /// 公式 CLI で会話を再開するコマンド。`shell` の書式で、アカウントごとの環境変数を付ける。
    /// `shell` がなければ、新しい端末の既定のシェルに合わせる。
    pub(in crate::root) fn resume_command(&self, key: &ThreadKey, with_cwd: bool, shell: Option<&ShellChoice>) -> Result<String, String> {
        let session = self.sidebar_session(self.active_switch_key(key)).filter(|_| self.resumable(key)).ok_or("この AI は CLI で再開できません")?;
        let home = self.term_base.clone().unwrap_or_else(hisyocode_core::sys::home_dir);
        let runtime = session.agent.runtime_name();
        let (syntax, location) = match shell {
            Some(shell) => (ShellSyntax::of(shell), shell.location.clone()),
            // コピーは会話を動かした場所の端末で使う。WSL の会話は Linux のシェル。
            None => match self.live.session_location(session) {
                location @ Location::Wsl { .. } => (ShellSyntax::Posix, location),
                Location::Native => (ShellSyntax::default_for(&home), Location::Native),
            },
        };
        let account = match self.live.thread_info(&session.id.0) {
            Some(info) => info.account_profile.clone(),
            None => self.saved_account_profile(&session.id.0),
        };
        let env = match account {
            Some(name) => AccountHome::for_location(&home, &location)?.resolve(runtime, &name)?.terminal_env(runtime),
            None => EnvEdit::default(),
        };
        let cwd = session.cwd.as_deref().filter(|_| with_cwd);
        let native = hisyocode_core::event_replay::native_session_id(&home, &session.id.0);
        hisyocode_core::session::thread_details::resume_command(
            runtime, native.as_deref().unwrap_or(&session.id.0), cwd, syntax, &env,
        ).ok_or_else(|| "この AI は CLI で再開できません".into())
    }

    /// 会話の作業フォルダーで新しい端末を開き、再開コマンドを実行する。
    pub(in crate::root) fn continue_in_terminal(&mut self, key: &ThreadKey) -> Result<(), String> {
        if !self.resumable(key) {
            return Err("この AI は CLI で再開できません".into());
        }
        if self.displayed_key().as_ref() != Some(key) {
            self.select_key(key);
        }
        // 端末は作業フォルダーで開くので、移動は付けない。開く端末のシェルの書式で組む。
        let preferred = hisyocode_core::terminal::default_shell(
            &self.term_base.clone().unwrap_or_else(hisyocode_core::sys::home_dir),
        );
        let session = self.sidebar_session(self.active_switch_key(key)).ok_or("会話を選んでください")?;
        let cwd = session.cwd.as_deref().ok_or("作業フォルダがありません")?;
        let project = Self::local_project(cwd, self.live.session_location(session))?;
        let shell = project.shell_with(preferred.as_deref())?;
        let command = self.resume_command(key, false, Some(&shell))?;
        self.open_terminal_command(project, command)
    }

    fn thread_copy_items(&self, key: &ThreadKey) -> Vec<MenuAction> {
        const LINK: MenuAction = ("copy.link", "会話リンク");
        let Some(session) = self.sidebar_session(key) else {
            return vec![LINK];
        };
        let mut items = vec![("copy.title", "タイトル"), LINK];
        if !key.0.starts_with("hermes:") {
            items.push(("copy.ref", "スレッド参照"));
        }
        items.push(("copy.id", "セッション ID"));
        if session.cwd.is_some() {
            items.push(("copy.cwd", "作業フォルダーのパス"));
        }
        if self.resumable(key) {
            items.push(("copy.resume", "CLI の再開コマンド"));
        }
        let links = hisyocode_core::session::thread_details::thread_urls(session).len();
        if links > 0 {
            items.push(("copy.lastLink", "最新のリンク"));
        }
        if links > 1 {
            items.push(("copy.links", "会話中のリンクをすべて"));
        }
        items
    }

    /// コピーメニューの項目から、クリップボードに入れる文字列と通知を作る。
    fn thread_copy_text(&self, key: &ThreadKey, command: &str) -> Result<(String, &'static str), String> {
        if command == "copy.link" {
            return Ok((hisyocode_core::desktop::deep_link::thread_url(key), "会話リンクをコピーしました"));
        }
        let session = self.sidebar_session(key).ok_or("スレッドが見つかりません")?;
        let urls = || hisyocode_core::session::thread_details::thread_urls(session);
        match command {
            "copy.title" => Ok((self.presented_title(session).to_string(), "タイトルをコピーしました")),
            "copy.ref" => Ok((hisyocode_core::session::thread_ref::format_mention(&key.0), "スレッド参照をコピーしました")),
            "copy.id" => Ok((session.id.0.clone(), "セッション ID をコピーしました")),
            "copy.resume" => self.resume_command(key, true, None)
                .map(|command| (command, "再開コマンドをコピーしました")),
            "copy.cwd" => session.cwd.as_ref()
                .map(|cwd| (cwd.display().to_string(), "作業フォルダーのパスをコピーしました"))
                .ok_or_else(|| "作業フォルダーがありません".into()),
            "copy.lastLink" => urls().into_iter().next()
                .map(|url| (url, "リンクをコピーしました"))
                .ok_or_else(|| "リンクがありません".into()),
            "copy.links" => {
                let urls = urls();
                if urls.is_empty() {
                    return Err("リンクがありません".into());
                }
                Ok((urls.join("\n"), "リンクをすべてコピーしました"))
            }
            _ => Err("コピーできません".into()),
        }
    }

    pub(in crate::root) fn copy_thread_text(&mut self, key: &ThreadKey, command: &str, cx: &mut Context<Self>) -> Result<(), String> {
        self.thread_actions_open = false;
        self.sidebar_context = None;
        self.thread_submenu = None;
        let (text, note) = self.thread_copy_text(key, command)?;
        if command == "copy.ref" {
            self.last_copied = Some(key.0.clone());
        }
        cx.write_to_clipboard(gpui::ClipboardItem::new_string(text.clone()));
        self.fill.clipboard = Some(text);
        self.fill.note(note);
        Ok(())
    }

    /// メニューを開いた行が複数選択の中なら、選んだ全部に作用させる。
    fn menu_keys(&self, key: &ThreadKey) -> Vec<ThreadKey> {
        if self.marked.len() > 1 && self.marked.contains(key) { self.marked.clone() } else { vec![key.clone()] }
    }

    pub(in crate::root) fn resolve_owned_preview_rows(&mut self, keys: &[ThreadKey]) {
        for target in keys {
            if self.list.index_of(target).is_none() {
                if let Some(session) = self.refresh.owned_previews.get(target).cloned() {
                    // The watcher has published the title but has not sent its writer set yet.
                    let local = self.local_thread_state(Some(&session)).is_some_and(|(_, status)| !status.is_exited());
                    if let Some(home) = self.owned_history_home().filter(|_| !local) {
                        let id = &session.id.0;
                        let native = hisyocode_core::event_replay::native_session_id(home, id);
                        if hisyocode_core::agent::history_writer_active(
                            home, id, session.agent.runtime_name(), &session.location.clone().unwrap_or_default(),
                            native.as_deref().unwrap_or(id),
                        ) {
                            self.list.external_writers.insert(target.clone());
                        }
                    }
                    self.list.push(session);
                }
            }
        }
    }

    pub(in crate::root) fn run_thread_menu_action(&mut self, key: &ThreadKey, command: &'static str) -> Result<(), String> {
        self.thread_actions_open = false;
        self.sidebar_context = None;
        self.thread_submenu = None;
        let targets = self.menu_keys(key);
        if matches!(command, "thread.markRead" | "thread.markUnread") {
            self.mark_thread_unread(key, command == "thread.markUnread");
            return Ok(());
        }
        if matches!(command, "thread.mute" | "thread.unmute") {
            return self.change_workspaces(|workspaces| {
                if command == "thread.mute" {
                    workspaces.muted_threads.insert(key.clone());
                } else {
                    workspaces.muted_threads.remove(key);
                }
            });
        }
        self.resolve_owned_preview_rows(&targets);
        if self.sidebar_session(key).is_none() && !key.0.starts_with('@') {
            return Err("スレッドが見つかりません".into());
        }
        self.last_error = None;
        match command {
            "thread.shareGuest" => return self.open_guest_share(key),
            "thread.retitle" => return self.request_thread_title(key),
            "thread.pin" => return self.set_thread_pin(key, true),
            "thread.unpin" => return self.set_thread_pin(key, false),
            "thread.pinUp" => return self.move_thread_pin(key, -1),
            "thread.pinDown" => return self.move_thread_pin(key, 1),
            "thread.archive" => return self.archive_keys(&self.menu_keys(key)),
            "thread.unarchive" => {
                self.sidebar.unarchive(&self.list.sessions, key)?;
                self.request_grid_sync();
                return Ok(());
            }
            "thread.delete" => return self.delete_keys(&self.menu_keys(key)),
            "thread.settle" => return self.settle_keys(std::slice::from_ref(key)),
            "thread.unsettle" => return self.sidebar.unsettle(&self.list.sessions, key),
            "thread.openTerminal" => return self.continue_in_terminal(key),
            "thread.snooze" => return self.snooze_keys(&self.menu_keys(key)),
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
                thread_keys: vec![key.clone()],
            });
            return Ok(());
        }
        if command == "thread.delegate" {
            return self.open_delegate_dialog();
        }
        self.activate_command(command)
    }

    pub(in crate::root) fn show_thread_context(&mut self, key: ThreadKey, position: Point<Pixels>) {
        if !key.0.starts_with('@') {
            self.load_thread_account_profile(&key);
        }
        self.show_sidebar_context(SidebarContext::Thread(key), position);
    }

    pub(in crate::root) fn show_sidebar_context(&mut self, target: SidebarContext, position: Point<Pixels>) {
        self.thread_actions_open = false;
        self.thread_submenu = None;
        self.context_menu = None;
        self.composer_menu = None;
        self.project_git.picker = false;
        self.close_thread_info();
        self.sidebar_context = Some((target, position));
    }

    pub(in crate::root) fn render_thread_actions(&self, theme: Theme, cx: &mut Context<Self>) -> impl IntoElement {
        div().absolute().right(px(0.)).top(crate::theme::CONTROL_H)
            .when_some(self.displayed_key(), |menu, key| {
                menu.child(self.thread_menu(&key, self.thread_menu_items(&key), theme, cx))
            })
    }

    fn sidebar_thread_menu_items(&self, key: &ThreadKey) -> ThreadMenu {
        let mut items = self.thread_menu_items(key);
        if !key.0.starts_with("hermes:") {
            let mut conversation = vec![
                ("conversation.split", "横に並べて開く"),
                ("conversation.window", "別ウィンドウで開く"),
            ];
            if self.conversation_split_shown() {
                conversation.extend([
                    ("conversation.swap", "左右の会話を入れ替える"),
                    ("conversation.full", "全幅に戻す"),
                ]);
            }
            items.primary.splice(0..0, conversation);
        }
        items
    }

    pub(in crate::root) fn web_plugin_thread_menu_open(&self) -> bool {
        self.displaying_web_plugin()
            && (crate::webview::WebViewHost::supports_embedded() || cfg!(test))
            && matches!(self.sidebar_context, Some((SidebarContext::Thread(_), _)))
    }

    pub(in crate::root) fn sidebar_thread_menu_right(&self, viewport_width: Pixels) -> Option<Pixels> {
        if !self.web_plugin_thread_menu_open() {
            return None;
        }
        let right = SIDEBAR_MENU_MARGIN + MENU_WIDTH;
        Some(if self.thread_submenu.is_some() && submenu_fits_right(right, viewport_width) {
            right + SUBMENU_GAP + MENU_WIDTH
        } else {
            right
        })
    }

    pub(in crate::root) fn render_sidebar_context(&self, cx: &mut Context<Self>) -> impl IntoElement {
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
                    SidebarContext::Thread(key) => div().absolute().child(
                        gpui::anchored().position(if self.web_plugin_thread_menu_open() {
                            point(SIDEBAR_MENU_MARGIN, position.y)
                        } else {
                            *position
                        })
                            .snap_to_window_with_margin(SIDEBAR_MENU_MARGIN)
                            .child(div().id("sidebar-thread-menu")
                                .debug_selector(|| "sidebar-thread-menu".into())
                                .child(self.thread_menu(key, self.sidebar_thread_menu_items(key), theme, cx))),
                    ),
                    SidebarContext::Unread { keys, web, workspace, group } => div().absolute().child(
                        gpui::anchored().position(*position)
                            .snap_to_window_with_margin(crate::theme::SP_2)
                            .child(thread_menu_surface(theme).p_1()
                                .child(self.mark_all_read_row(keys.clone(), web.clone(), theme, cx))
                                .when_some(*workspace, |menu, id| menu.child(self.workspace_mute_row(id, theme, cx)))
                                .when_some(group.clone(), |menu, group| menu.child(self.group_mute_row(group, theme, cx)))
                                .when_some(group.as_deref().and_then(projects::group_project_id), |menu, id| {
                                    let grid_project = id.to_string();
                                    let board = self.project_board_button(crate::ui::menu_row(
                                        "project-board-menu", None, self.label("状況"), false, true, theme,
                                    ).debug_selector(|| "project-board-menu".into()), id.clone(), cx);
                                    let add_project = id.clone();
                                    menu.child(crate::ui::menu_row(
                                        "project-grid-menu", None, self.label("まとめて表示"), false, true, theme,
                                    ).debug_selector(|| "project-grid-menu".into())
                                        .on_click(cx.listener(move |root, _: &ClickEvent, window, cx| {
                                            root.sidebar_context = None;
                                            root.open_project_grid(&grid_project, window, cx);
                                            root.ensure_focus(cx).focus(window);
                                            cx.notify();
                                        })))
                                        .child(crate::ui::menu_row(
                                        "project-add-threads-menu", None, self.label("スレッドを追加"), false, true, theme,
                                    ).debug_selector(|| "project-add-threads-menu".into())
                                        .on_click(cx.listener(move |root, _: &ClickEvent, window, cx| {
                                            root.open_project_thread_picker(add_project.clone());
                                            root.ensure_focus(cx).focus(window);
                                            cx.notify();
                                        })))
                                        .child(crate::ui::menu_row(
                                        "project-memory-menu", None, self.label("記憶"), false, true, theme,
                                    ).debug_selector(|| "project-memory-menu".into())
                                        .on_click(cx.listener(move |root, _: &ClickEvent, window, cx| {
                                            root.open_project_memory(id.clone());
                                            root.ensure_focus(cx).focus(window);
                                            cx.notify();
                                        }))).child(board)
                                })),
                    ),
                    SidebarContext::SessionGroup(id) => div().absolute().child(
                        gpui::anchored()
                            .position(*position)
                            .snap_to_window_with_margin(crate::theme::SP_2)
                            .child(self.session_group_menu(id.clone(), theme, cx)),
                    ),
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

    pub(in crate::root) fn mark_all_read_row(
        &self, keys: Vec<ThreadKey>, web: Vec<String>, theme: Theme, cx: &mut Context<Self>,
    ) -> impl IntoElement {
        crate::ui::menu_row("sidebar-mark-all-read", None, self.label("すべて既読にする"), false, true, theme)
            .debug_selector(|| "sidebar-mark-all-read".into())
            .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                root.sidebar_context = None;
                root.mark_all_read(&keys);
                for id in &web {
                    root.unread.clear_web(id);
                }
                cx.notify();
            }))
    }

    fn workspace_mute_row(&self, id: u64, theme: Theme, cx: &mut Context<Self>) -> impl IntoElement {
        let muted = self.workspaces.muted.contains(&id);
        crate::ui::menu_row("workspace-mute", None, self.label(if muted { "通知を再開" } else { "通知を止める" }),
            false, true, theme)
            .debug_selector(|| "workspace-mute".into())
            .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                root.sidebar_context = None;
                root.last_error = root.change_workspaces(|workspaces| {
                    if !workspaces.muted.remove(&id) {
                        workspaces.muted.insert(id);
                    }
                }).err();
                cx.notify();
            }))
    }

    pub(in crate::root) fn group_mute_row(&self, group: String, theme: Theme, cx: &mut Context<Self>) -> impl IntoElement {
        let muted = self.workspaces.muted_groups.contains(&group);
        crate::ui::menu_row("group-mute", None, self.label(if muted { "通知を再開" } else { "通知を止める" }),
            false, true, theme)
            .debug_selector(|| "group-mute".into())
            .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                root.sidebar_context = None;
                root.last_error = root.change_workspaces(|workspaces| {
                    if !workspaces.muted_groups.remove(&group) {
                        workspaces.muted_groups.insert(group.clone());
                    }
                }).err();
                cx.notify();
            }))
    }

    fn thread_menu(
        &self, key: &ThreadKey, items: ThreadMenu, theme: Theme, cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let shortcuts = keys::shortcut_labels(self.focus.name());
        let mut action = |(command, label): MenuAction| {
            let key = key.clone();
            thread_menu_row(command, self.label(label), theme)
                .debug_selector(move || command.into())
                .when_some(shortcuts.get(command), |row, shortcut| {
                    row.child(crate::ui::kbd_badge(shortcut.clone(), theme))
                })
                .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                    if command.starts_with("copy.") {
                        root.last_error = root.copy_thread_text(&key, command, cx).err();
                        cx.notify();
                        return;
                    }
                    root.last_error = if command.starts_with("conversation.") {
                        root.sidebar_context = None;
                        root.request_conversation(command, Some(key.clone())).err()
                    } else { root.run_thread_menu_action(&key, command).err() };
                    if root.last_error.is_none() && command == "thread.copyRef" {
                        root.write_thread_copy_to_clipboard(cx);
                    }
                    cx.notify();
                }))
        };
        let groups = [
            (ThreadSubmenu::Copy, "thread-menu-copy", "コピー", !items.copy.is_empty()),
            (ThreadSubmenu::Pr, "thread-menu-pr", "PR", !items.pr.is_empty() && !items.other.is_empty()),
            (ThreadSubmenu::Other, "thread-menu-other", "その他", !items.other.is_empty()),
            (ThreadSubmenu::Project, "thread-menu-project", "プロジェクト",
                !self.agent_projects.entries.is_empty() && !key.0.starts_with('@') && !key.0.starts_with("hermes:")),
            (ThreadSubmenu::Group, "thread-menu-group", "グループ",
                self.session_group_eligible(key)),
        ];
        let groups: Vec<_> = groups.into_iter().filter(|group| group.3)
            .map(|(group, id, label, _)| (group, id, label)).collect();
        let group_count = groups.len();
        let group_rows = Rc::new(Cell::new([Bounds::default(); 5]));
        let delete = items.primary.iter().copied().find(|(id, _)| *id == "thread.delete");
        let trailing = usize::from(delete.is_some()) * 2;
        let mut primary = thread_menu_surface(theme)
            .on_children_prepainted({
                let group_rows = group_rows.clone();
                move |bounds, _, _| {
                    let mut rows = [Bounds::default(); 5];
                    let end = bounds.len() - trailing;
                    rows[..group_count].copy_from_slice(&bounds[end - group_count..end]);
                    group_rows.set(rows);
                }
            })
            .id("thread-menu")
            .debug_selector(|| "thread-menu".into())
            .children(items.primary.into_iter().filter(|(id, _)| *id != "thread.delete").map(&mut action))
            .when(group_count > 0, |menu| menu.child(div().mx_1().my_1().h(px(1.)).bg(rgb(theme.line))));

        for &(group, id, label) in &groups {
            primary = primary.child(thread_menu_row(id, self.label(label), theme)
                .debug_selector(move || id.into())
                .child(crate::ui::icon(crate::ui::Icon::ChevronRight, crate::theme::SP_4, theme.fg[1])
                    .debug_selector(|| "thread-submenu-chevron".into()))
                .when(self.thread_submenu == Some(group), |row| row.bg(rgb(theme.bg[2])))
                .on_hover(cx.listener(move |root, hovered: &bool, _, cx| {
                    if *hovered && root.thread_submenu != Some(group) {
                        root.thread_submenu = Some(group);
                        cx.notify();
                    }
                }))
                .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                    root.thread_submenu = Some(group);
                    cx.notify();
                })));
        }

        if let Some(delete) = delete {
            primary = primary.child(div().mx(crate::theme::SP_1).my(crate::theme::SP_1).h(px(1.)).bg(rgb(theme.line)))
                .child(action(delete));
        }

        let flyout = groups.iter().position(|(group, _, _)| self.thread_submenu == Some(*group))
            .map(|index| {
                let actions = match groups[index].0 {
                    ThreadSubmenu::Copy => items.copy,
                    ThreadSubmenu::Pr => items.pr,
                    ThreadSubmenu::Other => items.other,
                    ThreadSubmenu::Project | ThreadSubmenu::Group => Vec::new(),
                };
                let menu = thread_menu_surface(theme).id("thread-submenu")
                    .debug_selector(|| "thread-submenu".into())
                    .overflow_y_scroll()
                    .children(actions.into_iter().map(&mut action))
                    .when(groups[index].0 == ThreadSubmenu::Group, |menu| {
                        let selected = self.session_group_of(key).map(|group| group.id.as_str());
                        let create_key = key.clone();
                        let clear_key = key.clone();
                        menu.child(
                            thread_menu_row("thread-group-create", self.label("新規グループを作成"), theme)
                                .debug_selector(|| "thread-group-create".into())
                                .flex_shrink_0()
                                .child(crate::ui::icon(crate::ui::Icon::Plus, crate::theme::SP_3, theme.fg[1]))
                                .on_click(cx.listener(move |root, _: &ClickEvent, window, cx| {
                                    root.sidebar_context = None;
                                    root.thread_actions_open = false;
                                    root.thread_submenu = None;
                                    root.open_session_group_creator(Some(create_key.clone()));
                                    root.ensure_focus(cx).focus(window);
                                    cx.notify();
                                })),
                        )
                        .child(div().mx_1().my_1().h(px(1.)).flex_shrink_0().bg(rgb(theme.line)))
                        .child(
                            crate::ui::menu_row(
                                ("thread-group-option", 0usize),
                                None,
                                self.label("なし"),
                                selected.is_none(),
                                true,
                                theme,
                            )
                            .debug_selector(|| "thread-group-option-0".into())
                            .flex_shrink_0()
                            .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                                root.sidebar_context = None;
                                root.thread_actions_open = false;
                                root.thread_submenu = None;
                                root.last_error = root.remove_thread_from_session_group(&clear_key).err();
                                root.notify_sidebar(cx);
                            })),
                        )
                        .children(self.session_groups.groups.iter().enumerate().map(|(idx, group)| {
                            let key = key.clone();
                            let id = group.id.clone();
                            let option_idx = idx + 1;
                            crate::ui::menu_row(
                                ("thread-group-option", option_idx),
                                None,
                                group.name.clone(),
                                selected == Some(group.id.as_str()),
                                true,
                                theme,
                            )
                            .debug_selector(move || format!("thread-group-option-{option_idx}"))
                            .flex_shrink_0()
                            .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                                root.sidebar_context = None;
                                root.thread_actions_open = false;
                                root.thread_submenu = None;
                                root.last_error = root.add_thread_to_session_group(&id, &key).err();
                                root.notify_sidebar(cx);
                            }))
                        }))
                    })
                    .when(groups[index].0 == ThreadSubmenu::Project, |menu| {
                        let selected = self.thread_agent_project(key);
                        menu.when(self.can_become_coordinator(key), |menu| {
                            let key = key.clone();
                            menu.child(thread_menu_row("thread-coordinate", self.label("調整役にする"), theme)
                                .debug_selector(|| "thread-coordinate".into())
                                .flex_shrink_0()
                                .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                                    root.last_error = root.make_coordinator(&key).err();
                                    cx.notify();
                                })))
                                .child(div().mx_1().my_1().h(px(1.)).flex_shrink_0().bg(rgb(theme.line)))
                        })
                        .children(std::iter::once((None, self.label("なし").to_owned()))
                            .chain(self.agent_projects.entries.iter().map(|project| (Some(project.id.clone()), project.name.clone())))
                            .enumerate().map(|(index, (id, name))| {
                                let key = key.clone();
                                crate::ui::menu_row(("thread-project-option", index), None, name,
                                    id.as_ref() == selected.map(|project| &project.id), true, theme)
                                    .debug_selector(move || format!("thread-project-option-{index}"))
                                    .flex_shrink_0()
                                    .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                                        root.last_error = root.set_thread_project(&key, id.clone()).err();
                                        cx.notify();
                                    }))
                            }))
                    });
                (index, menu)
            });

        // 親メニューの計測後に、矢印とサブメニューを重ねて描く。
        let overlay = canvas(move |parent, window, cx| {
            let viewport = window.viewport_size();
            let width = MENU_WIDTH.min(viewport.width);
            let right = parent.right() + SUBMENU_GAP;
            let opens_right = submenu_fits_right(parent.right(), viewport.width);
            let rows = group_rows.get();
            let space = size(AvailableSpace::MaxContent, AvailableSpace::MaxContent);
            let mut elements = Vec::new();
            if let Some((index, menu)) = flyout {
                let shift = if opens_right { -crate::theme::MOTION_SHIFT } else { crate::theme::MOTION_SHIFT };
                let mut menu = crate::ui::offset_surface_motion(("thread-submenu-motion", index),
                    menu.w(width).max_h((viewport.height - crate::theme::SP_4).min(crate::theme::THREAD_MENU_MAX_H)),
                    crate::theme::MOTION_POP, point(shift, px(0.)),
                ).into_any_element();
                let measured = menu.layout_as_root(space, window, cx);
                let left = parent.left() - SUBMENU_GAP - measured.width;
                let x = if opens_right { right } else { left };
                menu.prepaint_at(point(
                    x.clamp(px(0.), (viewport.width - measured.width).max(px(0.))),
                    rows[index].top().clamp(px(0.), (viewport.height - measured.height).max(px(0.))),
                ), window, cx);
                elements.push(menu);
            }
            elements
        }, |_, elements, window, cx| {
            for mut element in elements {
                element.paint(window, cx);
            }
        });
        div().relative().w(MENU_WIDTH).child(primary).child(overlay.absolute().inset_0())
    }

    pub(crate) fn can_export_thread(&self) -> bool {
        self.displayed_key().is_some_and(|key| self.sidebar_session(&key).is_some())
    }

    pub(in crate::root) fn export_thread(&mut self, messages_only: bool) -> Result<(), String> {
        let key = self.displayed_key().ok_or("未選択")?;
        let session = self.sidebar_session(&key).ok_or("会話を読み込んでいない")?;
        let title = self.presented_title(session).to_owned();
        let history = self.owned_history_target(session).map(|home| {
            (home.to_owned(), session.id.0.clone(), self.live.supervisor_handle())
        });
        let snapshot = if history.is_none() {
            self.selected_remote().and_then(|(remote, thread)| remote.session_ref(thread))
                .or_else(|| self.list.selected_snapshot())
        } else {
            None
        };
        let home = self.term_base.clone().unwrap_or_else(hisyocode_core::sys::home_dir);
        let export_title = title.clone();
        self.serial_command("export.thread", move || {
            use hisyocode_core::{dlog, event_replay, events};

            let started = std::time::Instant::now();
            let mode = if messages_only { "messages" } else { "conversation" };
            dlog::kv("thread.export.start", &[("thread", &key.0), ("mode", mode)]);
            let result: Result<_, String> = (|| {
                let session = if let Some((home, id, supervisor)) = history {
                    let session = event_replay::replay_with_supervisor(&home, &id, supervisor.as_ref())
                        .map_err(|error| format!("履歴を読めない: {error}"))?;
                    if session.turns.is_empty() && !events::log_path(&home, &id)?.is_file() {
                        return Err("履歴が見つかりません".into());
                    }
                    std::sync::Arc::new(session)
                } else {
                    snapshot.ok_or("履歴を読めません")?
                };
                let text = thread_markdown(&export_title, &session, messages_only);
                let dir = home.join(".hisyocode").join("exports");
                let path = save_thread_markdown(&dir, &text)
                    .map_err(|error| format!("保存できません: {error}"))?;
                dlog::kv("thread.export.done", &[
                    ("thread", &key.0), ("mode", mode),
                    ("turns", &session.turns.len().to_string()), ("bytes", &text.len().to_string()),
                    ("ms", &started.elapsed().as_millis().to_string()),
                ]);
                Ok(path)
            })();
            if let Err(error) = &result {
                dlog::kv("thread.export.failed", &[
                    ("thread", &key.0), ("mode", mode), ("error", error),
                    ("ms", &started.elapsed().as_millis().to_string()),
                ]);
            }
            result
        }, move |root, result| {
            let path = result.map_err(|error| format!("「{title}」を書き出せなかった（{error}）"))?;
            root.fill.note(format!("「{title}」を書き出した {}", path.display()));
            root.last_thread_export = Some(path);
            Ok(())
        })
    }

    pub(in crate::root) fn fork_thread(&mut self) -> Result<(), String> {
        self.fork_thread_with_options(None)
    }

    pub(in crate::root) fn fork_thread_with_options(&mut self, worktree: Option<ForkWorktreeOptions>) -> Result<(), String> {
        let project = self.primary_project()?;
        let session = self.list.selected_snapshot().ok_or("未選択")?;
        if worktree.is_some() {
            let cwd = session.cwd.as_deref().ok_or("作業フォルダがありません")?;
            let location = session.location.clone().unwrap_or_else(|| project.location.clone());
            let source = hisyocode_core::terminal::ProjectDirectory::new(cwd, location)?;
            if !hisyocode_core::git::project_git::branches(&source)?.is_some_and(|branches| branches.has_head) {
                return Err("Git リポジトリがありません".into());
            }
        }
        let provider = session_provider(&session);
        let home = self.term_base.clone().unwrap_or_else(hisyocode_core::sys::home_dir);
        let history_home = self.owned_history_target(&session).map(std::path::Path::to_owned);
        let parent = session.id.0.clone();
        let target = self.displayed_key();
        let generation = self.selection_revision;
        let live = self.live.thread_info(&parent).cloned();
        let caps = self.live.providers.iter().find(|row| row.id == provider)
            .map_or_else(Capabilities::none, |row| row.capabilities);
        let title = format!("{}（分岐）", self.presented_title(&session));
        let permission = self.current_permission();
        let client = self.live.client();
        let setup_failure = std::sync::Arc::new(std::sync::Mutex::new(None));
        let setup_failure_work = setup_failure.clone();
        let work = move || {
            use hisyocode_core::agent::SessionStatus;
            let supervisor = client.supervisor_handle();
            let source_thread = ThreadId(parent.clone());
            let live_status = match &supervisor {
                Some(supervisor) => supervisor.status_current(
                    live.as_ref().map_or(&source_thread, |info| &info.thread_id),
                ).map_err(|error| error.to_string())?,
                None => live.as_ref().map(|info| info.status),
            };
            if live_status.is_some_and(|status| !status.is_exited() && status != SessionStatus::Idle) {
                return Err("応答が終わってからフォーク".into());
            }
            let saved = hisyocode_core::event_replay::load_meta(&home, &parent);
            let native_id = live.as_ref().and_then(|info| info.native_session_id.clone())
                .or_else(|| saved.as_ref().and_then(|meta| meta.native_session_id.clone()))
                .or_else(|| (!parent.starts_with("h-")).then(|| parent.clone()));
            let source_meta = match &supervisor {
                Some(supervisor) => supervisor.start_meta_current(&source_thread).map_err(|error| error.to_string())?,
                None => None,
            };
            let account_profile = source_meta.and_then(|(_, params, _)| params.account_profile)
                .or_else(|| saved.as_ref().and_then(|meta| meta.account_profile.clone()));
            if caps.fork && native_id.is_none() {
                return Err("会話 ID がありません".into());
            }
            let model = session.model.model.clone();
            let source_cwd = session.cwd.clone().unwrap_or(project.cwd);
            let location = live.map(|info| info.location)
                .or_else(|| saved.and_then(|meta| meta.location))
                .or_else(|| session.location.clone())
                .unwrap_or(project.location);
            let (worktree_path, worktree_created) = if let Some(options) = worktree {
                match hisyocode_core::agent::delegate::prepare_worktree_with_setup_in(&home, &location, &source_cwd, &title, options.branch, options.base.as_deref()) {
                    Ok((path, _, created, _)) => (Some(path), created),
                    Err(hisyocode_core::agent::delegate::WorktreePrepareError::Create(error)) => return Err(error),
                    Err(hisyocode_core::agent::delegate::WorktreePrepareError::Setup(failure)) => {
                        *setup_failure_work.lock().unwrap() = Some(failure.clone());
                        if let Err(cleanup) = cleanup_fork_worktree(&location, &failure.worktree_path, &home.join(".hisyocode")) { return Err(format!("{}（worktree の後始末にも失敗しました: {cleanup}）", failure.summary)); }
                        return Err(failure.summary);
                    }
                }
            } else { (None, false) };
            let path = worktree_path.clone().unwrap_or(source_cwd.clone());
            let cleanup_error = |error: String| {
                if worktree_created {
                    let Some(path) = &worktree_path else { return error; };
                    if let Err(cleanup) = cleanup_fork_worktree(
                        &location, path, &home.join(".hisyocode"),
                    ) {
                        return format!("{error}（worktree の後始末にも失敗しました: {cleanup}）");
                    }
                }
                error
            };
            let mut params = StartParams {
                project: None,
                side_session: false,
                account_profile: account_profile.clone(),
                cwd: path.clone(), additional_folders: Vec::new(), model: model.clone(),
                permission_mode: permission, initial_prompt: None, resume_native_id: None,
                fork_from_native_id: None, service_tier: None, effort: None, location: location.clone(),
            };
            let full = history_home.filter(|_| !caps.fork).and_then(|home|
                super::session_list::load_thread(&home, &parent, supervisor.as_ref()));
            let plan = handoff::plan(full.as_ref().unwrap_or(&session), &provider.0, caps, Budget::default());
            let thread = if caps.fork {
                let Some(native_id) = native_id else { return Err(cleanup_error("会話 ID がありません".into())); };
                if worktree_path.is_some() && provider.0 == "claude" {
                    copy_claude_fork_history(&home, &location, account_profile.as_deref(), &source_cwd, &path, &native_id)
                        .map_err(cleanup_error)?;
                }
                params.fork_from_native_id = Some(native_id);
                let Some(supervisor) = supervisor.as_ref() else { return Err(cleanup_error("会話をフォークできません".into())); };
                let native_history = hisyocode_core::event_replay::fork_history_fallback(&home, &session)
                    .map_err(cleanup_error)?;
                match supervisor.fork_owned(&home, &provider, params, ThreadId(parent.clone()), title.clone(), native_history) {
                    Ok(thread) => thread,
                    Err(error @ hisyocode_core::agent::AgentError::SupervisorOutcomeUnknown { .. }) => {
                        return Err(error.to_string());
                    }
                    Err(error) => return Err(cleanup_error(error.to_string())),
                }
            } else {
                params.initial_prompt = plan.initial_prompt;
                match client.start(&provider, params) {
                    Ok(thread) => thread,
                    Err(error) => return Err(cleanup_error(error)),
                }
            };
            let native_session_id = supervisor.as_ref()
                .and_then(|supervisor| supervisor.start_meta(&thread)).and_then(|(_, _, native)| native);
            let meta = hisyocode_core::event_replay::ThreadMeta {
                side_session: false,
                account_profile: account_profile.clone(),
                thread_id: thread.0, agent: provider.0, cwd: Some(path.to_string_lossy().into_owned()),
                location: Some(location), title: Some(title), native_session_id, model, parent: Some(parent),
            };
            let session = super::session_list::load_thread(&home, &meta.thread_id, supervisor.as_ref());
            Ok((meta, session, plan.parent))
        };
        let complete = move |root: &mut Self, result: Result<(_, Option<Session>, ThreadKey), String>| {
            let current = root.selection_revision == generation && root.displayed_key() == target;
            let (meta, session, parent): (hisyocode_core::event_replay::ThreadMeta, _, _) = match result {
                Ok(result) => result,
                Err(error) if current => { if let Some(failure) = setup_failure.lock().unwrap().clone() { root.last_worktree_setup_failure = Some(failure); } return Err(error) },
                Err(_) => return Ok(()),
            };
            if !root.desktop_services {
                root.live.refresh();
            }
            let mut session = session.unwrap_or_else(|| root.provisional_session(&meta));
            if session.cwd.is_none() {
                session.cwd = meta.cwd.as_deref().map(PathBuf::from);
            }
            let key = ThreadKey::of(&session);
            if root.list.index_of(&key).is_none() {
                root.provisional_owned.insert(meta.thread_id.clone(), meta);
                root.list.push(session);
            }
            root.sidebar.store.set_parent(key.clone(), Some(parent), root.sidebar.now_ms);
            root.sidebar.persist_now();
            if current {
                root.select_key(&key);
                root.focus_composer();
            }
            Ok(())
        };
        self.serial_command("thread.fork", work, complete)
    }
}

fn thread_markdown(title: &str, session: &Session, messages_only: bool) -> String {
    use crate::session_list::{file_change_text, tool_status_in_turn};

    let mut text = format!("# {title}\n");
    for turn in &session.turns {
        for (index, item) in turn.items.iter().enumerate() {
            match item {
                TurnItem::UserMessage { text: message } => {
                    let message = if messages_only { without_attachment_refs(message) } else { message };
                    if !message.is_empty() {
                        text.push_str(&format!("\n## ユーザー\n\n{message}\n"));
                    }
                }
                TurnItem::AssistantMessage { text: message } => {
                    text.push_str(&format!("\n## エージェント\n\n{message}\n"));
                }
                TurnItem::Attachment { path } if !messages_only => {
                    text.push_str("\n## 添付\n");
                    append_export_code(&mut text, &path.to_string_lossy());
                }
                _ if !messages_only => {
                    let stored_output = turn.tool_updates.get(&index).and_then(|update| update.output.as_deref());
                    let (heading, input, output) = match item {
                        TurnItem::Command { command, output, .. } => {
                            ("コマンド", Cow::Borrowed(command.as_str()), output.as_deref())
                        }
                        TurnItem::FileChange { path, additions, deletions } => {
                            ("ファイル変更", file_change_text(path, *additions, *deletions).into(), stored_output)
                        }
                        TurnItem::McpCall { server, tool } => ("MCP", format!("{server} / {tool}").into(), stored_output),
                        TurnItem::OtherTool { name } => ("ツール", Cow::Borrowed(name.as_str()), stored_output),
                        _ => continue,
                    };
                    text.push_str(&format!("\n## {heading}\n"));
                    append_export_code(&mut text, &input);
                    let summary = tool_status_in_turn(turn, index)
                        .map(|status| tool_view::command_summary("", &status, &None))
                        .filter(|summary| !summary.is_empty());
                    if summary.is_some() || output.is_some() {
                        text.push_str("\n### 結果\n");
                    }
                    if let Some(summary) = summary {
                        text.push_str(&format!("\n{summary}\n"));
                    }
                    if let Some(output) = output {
                        append_export_code(&mut text, output);
                    }
                }
                _ => {}
            }
        }
    }
    text
}

fn append_export_code(text: &mut String, value: &str) {
    text.push('\n');
    for line in value.lines() {
        text.push_str("    ");
        text.push_str(line);
        text.push('\n');
    }
}

fn save_thread_markdown(dir: &Path, text: &str) -> std::io::Result<PathBuf> {
    let stamp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)
        .map_err(std::io::Error::other)?.as_nanos();
    std::fs::create_dir_all(dir)?;
    let path = dir.join(format!("thread-{}-{stamp}.md", std::process::id()));
    let tmp = path.with_extension("tmp");
    if let Err(error) = std::fs::write(&tmp, text).and_then(|()| std::fs::rename(&tmp, &path)) {
        let _ = std::fs::remove_file(tmp);
        return Err(error);
    }
    Ok(path)
}

fn submenu_fits_right(parent_right: Pixels, viewport_width: Pixels) -> bool {
    parent_right + SUBMENU_GAP + MENU_WIDTH.min(viewport_width) <= viewport_width
}

fn thread_menu_surface(theme: Theme) -> gpui::Div {
    div().occlude().flex().flex_col().w(MENU_WIDTH).p_1().rounded(crate::theme::R_MD)
        .bg(rgb(theme.card)).border_1().border_color(rgb(theme.line_strong))
        .text_size(crate::theme::TEXT_XS)
}

fn thread_menu_row(id: &'static str, label: &'static str, theme: Theme) -> gpui::Stateful<gpui::Div> {
    crate::ui::menu_row_shell(id, true, theme)
        .child(crate::theme::single_line(label).flex_1().min_w_0()
            .text_color(rgb(if id == "thread.delete" { theme.danger } else { theme.fg[0] })))
}

pub(in crate::root) fn copy_claude_fork_history(
    home: &Path, location: &Location, account_profile: Option<&str>, source: &Path, target: &Path, native_id: &str,
) -> Result<(), String> {
    let cli_home = if let Some(profile) = account_profile {
        AccountHome::for_location(home, location)?.resolve("claude", profile)?.host
    } else {
        hisyocode_core::providers::provider_paths::ProviderPaths::resolve(home, location)
            .map_err(|error| error.to_string())?.claude().to_owned()
    };
    if hisyocode_core::agent::claude::transcript_path(
        &cli_home.join("projects"), Some(&source.to_string_lossy()), native_id,
    ).is_some() {
        hisyocode_core::providers::account_transfer::copy_claude_conversation_to_cwd(home, location, account_profile, source, target, native_id)?;
    }
    Ok(())
}

pub(in crate::root) fn session_provider(session: &hisyocode_core::session::Session) -> ProviderId {
    ProviderId(crate::session_list::runtime_name(&session.agent).to_owned())
}

#[cfg(test)]
mod tests;
