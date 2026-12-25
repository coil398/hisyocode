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
use hisyocode_core::account_profiles::AccountHome;
use hisyocode_core::handoff::{self, Budget};
use hisyocode_core::session::{Session, TurnItem};
use hisyocode_core::terminal::ShellChoice;
use hisyocode_core::thread_details::{EnvEdit, ShellSyntax};
use hisyocode_core::threads::{AutoSettle, Placement, ThreadKey};
use hisyocode_core::tool_view;

use super::{PendingConfirm, RootView, SidebarContext, Theme, keys, projects};

type MenuAction = (&'static str, &'static str);

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct ForkWorktreeOptions {
    pub branch: Option<String>,
    pub base: Option<String>,
}

fn cleanup_fork_worktree(location: &Location, path: &Path, base: &Path) -> Result<(), String> {
    if matches!(location, Location::Wsl { .. }) {
        let project = hisyocode_core::terminal::ProjectDirectory { cwd: path.to_owned(), location: location.clone() };
        hisyocode_core::agent::delegate::remove_child_worktree(&project)
    } else {
        hisyocode_core::worktrees::remove_managed(base, path).map_err(|error| error.to_string())
    }
}

const MENU_WIDTH: Pixels = px(252.);
const SUBMENU_GAP: Pixels = px(4.);
const SIDEBAR_MENU_MARGIN: Pixels = px(4.);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ThreadSubmenu {
    Copy,
    Pr,
    Other,
    Project,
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
        menu.other.push(("thread.workSplit", hisyocode_core::work_split::TITLE));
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
                    !session.title_from_provider && hisyocode_core::titles::supported(&session.agent)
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
    pub(super) fn resumable(&self, key: &ThreadKey) -> bool {
        !key.0.starts_with('@')
            && self.sidebar_session(self.active_switch_key(key)).is_some_and(|session| {
                hisyocode_core::thread_details::resume_command(
                    session.agent.runtime_name(), "", None, ShellSyntax::Posix, &EnvEdit::default(),
                ).is_some()
            })
    }

    /// 公式 CLI で会話を再開するコマンド。`shell` の書式で、アカウントごとの環境変数を付ける。
    /// `shell` がなければ、新しい端末の既定のシェルに合わせる。
    pub(super) fn resume_command(&self, key: &ThreadKey, with_cwd: bool, shell: Option<&ShellChoice>) -> Result<String, String> {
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
        hisyocode_core::thread_details::resume_command(
            runtime, native.as_deref().unwrap_or(&session.id.0), cwd, syntax, &env,
        ).ok_or_else(|| "この AI は CLI で再開できません".into())
    }

    /// 会話の作業フォルダーで新しい端末を開き、再開コマンドを実行する。
    pub(super) fn continue_in_terminal(&mut self, key: &ThreadKey) -> Result<(), String> {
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
        let links = hisyocode_core::thread_details::thread_urls(session).len();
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
            return Ok((hisyocode_core::deep_link::thread_url(key), "会話リンクをコピーしました"));
        }
        let session = self.sidebar_session(key).ok_or("スレッドが見つかりません")?;
        let urls = || hisyocode_core::thread_details::thread_urls(session);
        match command {
            "copy.title" => Ok((self.presented_title(session).to_string(), "タイトルをコピーしました")),
            "copy.ref" => Ok((hisyocode_core::thread_ref::format_mention(&key.0), "スレッド参照をコピーしました")),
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

    pub(super) fn copy_thread_text(&mut self, key: &ThreadKey, command: &str, cx: &mut Context<Self>) -> Result<(), String> {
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

    pub(super) fn run_thread_menu_action(&mut self, key: &ThreadKey, command: &'static str) -> Result<(), String> {
        self.thread_actions_open = false;
        self.sidebar_context = None;
        self.thread_submenu = None;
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
            "thread.unarchive" => return self.sidebar.unarchive(&self.list.sessions, key),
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

    pub(super) fn show_thread_context(&mut self, key: ThreadKey, position: Point<Pixels>) {
        if !key.0.starts_with('@') {
            self.load_thread_account_profile(&key);
        }
        self.show_sidebar_context(SidebarContext::Thread(key), position);
    }

    pub(super) fn show_sidebar_context(&mut self, target: SidebarContext, position: Point<Pixels>) {
        self.thread_actions_open = false;
        self.thread_submenu = None;
        self.context_menu = None;
        self.composer_menu = None;
        self.project_git.picker = false;
        self.close_thread_info();
        self.sidebar_context = Some((target, position));
    }

    pub(super) fn render_thread_actions(&self, theme: Theme, cx: &mut Context<Self>) -> impl IntoElement {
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

    pub(super) fn web_plugin_thread_menu_open(&self) -> bool {
        self.displaying_web_plugin()
            && (crate::webview::WebViewHost::supports_embedded() || cfg!(test))
            && matches!(self.sidebar_context, Some((SidebarContext::Thread(_), _)))
    }

    pub(super) fn sidebar_thread_menu_right(&self, viewport_width: Pixels) -> Option<Pixels> {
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

    pub(super) fn render_sidebar_context(&self, cx: &mut Context<Self>) -> impl IntoElement {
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
                                    let board = self.project_board_button("project-board-menu", id.clone(), theme, cx);
                                    let add_project = id.clone();
                                    menu.child(crate::ui::compact_button(
                                        "project-add-threads-menu", self.label("スレッドを追加"), crate::ui::ButtonVariant::Ghost, false, true, theme,
                                    ).debug_selector(|| "project-add-threads-menu".into())
                                        .on_click(cx.listener(move |root, _: &ClickEvent, window, cx| {
                                            root.open_project_thread_picker(add_project.clone());
                                            root.ensure_focus(cx).focus(window);
                                            cx.notify();
                                        })))
                                        .child(crate::ui::compact_button(
                                        "project-memory-menu", self.label("記憶"), crate::ui::ButtonVariant::Ghost, false, true, theme,
                                    ).debug_selector(|| "project-memory-menu".into())
                                        .on_click(cx.listener(move |root, _: &ClickEvent, window, cx| {
                                            root.open_project_memory(id.clone());
                                            root.ensure_focus(cx).focus(window);
                                            cx.notify();
                                        }))).child(board)
                                })),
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

    pub(super) fn mark_all_read_row(
        &self, keys: Vec<ThreadKey>, web: Vec<String>, theme: Theme, cx: &mut Context<Self>,
    ) -> impl IntoElement {
        crate::ui::compact_button("sidebar-mark-all-read", self.label("すべて既読にする"),
            crate::ui::ButtonVariant::Ghost, false, true, theme)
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
        crate::ui::compact_button("workspace-mute", self.label(if muted { "通知を再開" } else { "通知を止める" }),
            crate::ui::ButtonVariant::Ghost, false, true, theme)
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

    pub(super) fn group_mute_row(&self, group: String, theme: Theme, cx: &mut Context<Self>) -> impl IntoElement {
        let muted = self.workspaces.muted_groups.contains(&group);
        crate::ui::compact_button("group-mute", self.label(if muted { "通知を再開" } else { "通知を止める" }),
            crate::ui::ButtonVariant::Ghost, false, true, theme)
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
        ];
        let groups: Vec<_> = groups.into_iter().filter(|group| group.3)
            .map(|(group, id, label, _)| (group, id, label)).collect();
        let group_count = groups.len();
        let group_rows = Rc::new(Cell::new([Bounds::default(); 4]));
        let delete = items.primary.iter().copied().find(|(id, _)| *id == "thread.delete");
        let trailing = usize::from(delete.is_some()) * 2;
        let mut primary = thread_menu_surface(theme)
            .on_children_prepainted({
                let group_rows = group_rows.clone();
                move |bounds, _, _| {
                    let mut rows = [Bounds::default(); 4];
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
                    ThreadSubmenu::Project => Vec::new(),
                };
                let menu = thread_menu_surface(theme).id("thread-submenu")
                    .debug_selector(|| "thread-submenu".into())
                    .overflow_y_scroll()
                    .children(actions.into_iter().map(&mut action))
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

    pub(super) fn export_thread(&mut self, messages_only: bool) -> Result<(), String> {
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

    pub(super) fn fork_thread(&mut self) -> Result<(), String> {
        self.fork_thread_with_options(None)
    }

    pub(super) fn fork_thread_with_options(&mut self, worktree: Option<ForkWorktreeOptions>) -> Result<(), String> {
        let project = self.primary_project()?;
        let session = self.list.selected_snapshot().ok_or("未選択")?;
        if worktree.is_some() {
            let cwd = session.cwd.as_deref().ok_or("作業フォルダがありません")?;
            let location = session.location.clone().unwrap_or_else(|| project.location.clone());
            let source = hisyocode_core::terminal::ProjectDirectory::new(cwd, location)?;
            if !hisyocode_core::project_git::branches(&source)?.is_some_and(|branches| branches.has_head) {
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

// The composer appends a section per attachment type, separated by blank lines.
fn without_attachment_refs(mut message: &str) -> &str {
    loop {
        let (body, section) = message.rsplit_once("\n\n").unwrap_or(("", message));
        let Some((heading, paths)) = section.split_once('\n') else { break };
        if !matches!(heading, "添付:" | "添付画像:") || paths.is_empty()
            || !paths.lines().all(|path| path.starts_with('/') || path.starts_with("\\\\")
                || matches!(path.as_bytes(), [b'A'..=b'Z' | b'a'..=b'z', b':', b'/' | b'\\', ..]))
        {
            break;
        }
        message = body;
    }
    message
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

pub(super) fn copy_claude_fork_history(
    home: &Path, location: &Location, account_profile: Option<&str>, source: &Path, target: &Path, native_id: &str,
) -> Result<(), String> {
    let cli_home = if let Some(profile) = account_profile {
        AccountHome::for_location(home, location)?.resolve("claude", profile)?.host
    } else {
        hisyocode_core::provider_paths::ProviderPaths::resolve(home, location)
            .map_err(|error| error.to_string())?.claude().to_owned()
    };
    if hisyocode_core::agent::claude::transcript_path(
        &cli_home.join("projects"), Some(&source.to_string_lossy()), native_id,
    ).is_some() {
        hisyocode_core::account_transfer::copy_claude_conversation_to_cwd(home, location, account_profile, source, target, native_id)?;
    }
    Ok(())
}

pub(super) fn session_provider(session: &hisyocode_core::session::Session) -> ProviderId {
    ProviderId(crate::session_list::runtime_name(&session.agent).to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::root::InputField;
    use super::super::{Focus, LivePanel, RollbackFilePreview, RollbackScope};
    use hisyocode_core::checkpoint::{DiffStat, RepoRestoreStatus};
    use hisyocode_core::session::TurnStatus;

    fn git_repo() -> tempfile::TempDir {
        let repo = tempfile::tempdir().unwrap();
        let git = |args: &[&str]| {
            let output = std::process::Command::new("git").args(args).current_dir(repo.path()).output().unwrap();
            assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
        };
        git(&["init", "-q"]);
        git(&["config", "core.autocrlf", "false"]);
        git(&["config", "user.email", "test@example.com"]);
        git(&["config", "user.name", "Test"]);
        std::fs::write(repo.path().join("README"), "test").unwrap();
        git(&["add", "README"]);
        git(&["commit", "-qm", "initial"]);
        git(&["branch", "other"]);
        repo
    }

    fn rollback_fixture(provider: &str) -> (tempfile::TempDir, tempfile::TempDir, RootView) {
        rollback_fixture_in(provider, true)
    }

    fn rollback_fixture_in(provider: &str, linked: bool) -> (tempfile::TempDir, tempfile::TempDir, RootView) {
        use hisyocode_core::agent::{AgentEvent, FakeScript, ItemKind, ItemPhase, StartParams, TurnOutcome};
        use hisyocode_core::{checkpoint, event_replay};
        let repo = git_repo();
        let home = tempfile::tempdir().unwrap();
        let worktree = if linked {
            let worktree = repo.path().join("linked");
            let output = std::process::Command::new("git").args(["worktree", "add", "-b", "rollback-test"])
                .arg(&worktree).current_dir(repo.path()).output().unwrap();
            assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
            worktree
        } else {
            repo.path().to_owned()
        };
        let mut script = FakeScript::new("native-rollback");
        script.provider_id = Some(provider.into());
        script.capabilities.rollback = provider == "codex";
        for (turn, text) in [("one", "最初の発言"), ("two", "途中の発言"), ("three", "最後の発言")] {
            script.after_start.extend([
                AgentEvent::TurnStarted { turn_id: turn.into() },
                AgentEvent::Item {
                    turn_id: turn.into(), item_id: format!("user-{turn}"), phase: ItemPhase::Completed,
                    kind: ItemKind::UserMessage, text: text.into(), exit_code: None, outcome: None,
                },
                AgentEvent::TurnCompleted { turn_id: turn.into(), outcome: TurnOutcome::Completed },
            ]);
        }
        let live = crate::live::LivePanel::fake(script);
        let supervisor = live.supervisor_handle().unwrap();
        event_replay::persist_supervised(home.path().to_owned(), &supervisor);
        let id = live.client().start(&ProviderId(provider.into()), StartParams {
            project: None,
            side_session: false, account_profile: None, cwd: worktree.clone(), additional_folders: Vec::new(),
            model: None, permission_mode: hisyocode_core::session::PermissionMode::Supervised,
            initial_prompt: None, resume_native_id: None,
            fork_from_native_id: None, service_tier: None, effort: None, location: Location::Native,
        }).unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let row = loop {
            if let Some(row) = crate::session_list::load_thread(home.path(), &id.0, Some(&supervisor))
                .filter(|row| row.turns.len() == 3 && row.turns[2].status == TurnStatus::Completed)
            {
                break row;
            }
            assert!(std::time::Instant::now() < deadline, "fake conversation did not finish");
            std::thread::sleep(std::time::Duration::from_millis(5));
        };
        std::fs::write(worktree.join("README"), "途中\n").unwrap();
        let middle = checkpoint::save_safety(&worktree, &row.id).unwrap();
        std::fs::write(worktree.join("README"), "現在\n").unwrap();
        checkpoint::save_turn_end(&worktree, &row.id, 1, row.turns[1].started_at.unwrap(), &middle).unwrap();
        let latest = checkpoint::save_safety(&worktree, &row.id).unwrap();
        checkpoint::save_turn_end(&worktree, &row.id, 2, row.turns[2].started_at.unwrap(), &latest).unwrap();
        let mut root = RootView::with_sessions(vec![row, super::super::tests::session("other", "別の会話", TurnStatus::Completed)]);
        root.list.select(0);
        root.term_base = Some(home.path().to_owned());
        root.live = live;
        (repo, home, root)
    }

    #[gpui::test]
    fn rollback_dialog_updates_previews_and_ignores_stale_results(cx: &mut gpui::TestAppContext) {
        let (_repo, _home, mut root) = rollback_fixture("codex");
        root.dispatch("thread.rollbackChoose").unwrap();
        let key = root.displayed_key().unwrap();
        let old_generation = root.rollback_preview_generation;
        let dialog = root.rollback_dialog.as_ref().unwrap();
        assert_eq!(dialog.selected, 2);
        assert_eq!(dialog.entries[dialog.selected].dropped_messages, ["自分: 最後の発言"]);
        assert!(matches!(&dialog.file_preview, RollbackFilePreview::Repos(repos) if matches!(&repos[0].status, RepoRestoreStatus::Ready { stats } if stats == &[DiffStat { path: "README".into(), additions: 1, deletions: 1 }])));

        let (view, cx) = cx.add_window_view(|_, _| root);
        cx.simulate_keystrokes("up");
        view.update(cx, |root, _| {
            let dialog = root.rollback_dialog.as_ref().unwrap();
            assert_eq!(dialog.selected, 1);
            assert_eq!(dialog.entries[dialog.selected].dropped_turns, 2);
            assert_eq!(dialog.entries[dialog.selected].dropped_messages, ["自分: 途中の発言", "自分: 最後の発言"]);
            root.apply_rollback_preview(&key, old_generation, 1, RollbackFilePreview::Unavailable("old generation".into()));
            let generation = root.rollback_preview_generation;
            root.apply_rollback_preview(&key, generation, 2, RollbackFilePreview::Unavailable("old turn".into()));
            root.apply_rollback_preview(&ThreadKey("other".into()), generation, 1, RollbackFilePreview::Unavailable("other thread".into()));
            assert!(matches!(&root.rollback_dialog.as_ref().unwrap().file_preview,
                RollbackFilePreview::Repos(repos) if matches!(&repos[0].status, RepoRestoreStatus::Ready { stats } if stats == &[DiffStat { path: "README".into(), additions: 1, deletions: 1 }])));
        });
        cx.simulate_keystrokes("up");
        view.update(cx, |root, _| {
            let dialog = root.rollback_dialog.as_ref().unwrap();
            assert!(matches!(&dialog.file_preview, RollbackFilePreview::Unavailable(reason) if reason == "この発言にはファイルの記録がありません"));
            assert_eq!(dialog.scope, Some(RollbackScope::ConversationOnly));
        });
        cx.simulate_keystrokes("escape");
        view.update(cx, |root, cx| {
            assert!(root.rollback_dialog.is_none());
            root.dispatch("thread.rollbackChoose").unwrap();
            cx.notify();
        });
        cx.update(|window, cx| window.draw(cx).clear());
        let bounds = cx.debug_bounds("rollback-dialog-body");
        // The scrim covers a sidebar row even when the dialog body is narrower.
        assert!(bounds.is_some());
        cx.simulate_click(gpui::point(px(10.), px(100.)), gpui::Modifiers::default());
        view.update(cx, |root, _| {
            assert!(root.rollback_dialog.is_none());
            assert_eq!(root.displayed_key(), Some(key));
            root.dispatch("thread.rollbackChoose").unwrap();
            let other = ThreadKey::of(&root.list.sessions[1]);
            root.select_key(&other);
            assert!(root.rollback_dialog.is_none());
        });
    }

    #[gpui::test]
    fn rollback_shows_and_restores_multiple_repositories(cx: &mut gpui::TestAppContext) {
        use hisyocode_core::checkpoint;
        let (repo, _home, mut root) = rollback_fixture("codex");
        let extra = git_repo();
        let worktree = repo.path().join("linked");
        let session = root.list.selected_session().unwrap();
        let key = ThreadKey::of(session);
        let paths = [worktree.clone(), extra.path().to_owned()];
        root.workspaces.put(hisyocode_core::workspaces::Workspace {
            id: 54, name: "複数リポジトリ".into(), folder: worktree.display().to_string(),
            additional_folders: vec![extra.path().display().to_string()], location: Location::Native, remote: None,
        });
        root.workspaces.threads.insert(key, 1);
        let id = root.list.selected_session().unwrap().id.clone();
        std::fs::write(worktree.join("README"), "メインの記録\n").unwrap();
        std::fs::write(extra.path().join("README"), "追加の記録\n").unwrap();
        checkpoint::save_for_turn_repos_background_in(&hisyocode_core::sys::home_dir(), &paths, &Location::Native, &id, || Ok(2));
        checkpoint::wait_for_background_saves();
        std::fs::write(worktree.join("README"), "メインの変更\n").unwrap();
        std::fs::write(extra.path().join("README"), "追加の変更\n追加行\n").unwrap();
        root.open_rollback_dialog().unwrap();
        let (view, cx) = cx.add_window_view(|_, _| root);
        cx.simulate_resize(gpui::size(px(1440.), px(1000.)));
        cx.update(|window, cx| window.draw(cx).clear());
        assert!(cx.debug_bounds("rollback-repo-0").is_some());
        assert!(cx.debug_bounds("rollback-repo-1").is_some());
        view.read_with(cx, |root, _| {
            let dialog = root.rollback_dialog.as_ref().unwrap();
            assert!(dialog.entries[2].has_checkpoint);
            let RollbackFilePreview::Repos(repos) = &dialog.file_preview else { panic!("repository previews") };
            for (i, repo) in repos.iter().enumerate() {
                assert_eq!(repo.repo, paths[i]);
                assert_eq!(repo.status, RepoRestoreStatus::Ready {
                    stats: vec![DiffStat { path: "README".into(), additions: 1, deletions: i as u64 + 1 }],
                });
            }
        });
        click_rollback_control(cx, "rollback-files");
        click_rollback_control(cx, "rollback-confirm");
        assert_eq!(std::fs::read_to_string(worktree.join("README")).unwrap(), "メインの記録\n");
        assert_eq!(std::fs::read_to_string(extra.path().join("README")).unwrap(), "追加の記録\n");
        view.read_with(cx, |root, _| {
            assert_eq!(root.last_rollback.as_deref(), Some("ファイルを戻しました（2 リポジトリ、2 ファイル）"));
        });
    }

    #[gpui::test]
    fn rollback_does_not_switch_explicit_file_scope_or_confirm_on_enter(cx: &mut gpui::TestAppContext) {
        let (repo, home, mut root) = rollback_fixture("codex");
        let id = root.list.selected_session().unwrap().id.0.clone();
        root.open_rollback_dialog().unwrap();
        let (view, cx) = cx.add_window_view(|_, _| root);
        click_rollback_control(cx, "rollback-files");
        cx.simulate_keystrokes("enter");
        view.update(cx, |root, _| {
            let dialog = root.rollback_dialog.as_ref().unwrap();
            assert_eq!(dialog.executable_scope(), Some(RollbackScope::FilesOnly));
            assert!(dialog.user_chose_scope);
        });
        cx.simulate_keystrokes("up up enter");
        view.update(cx, |root, _| {
            let dialog = root.rollback_dialog.as_ref().unwrap();
            assert_eq!(dialog.selected, 0);
            assert_eq!(dialog.scope, None);
            assert_eq!(dialog.executable_scope(), None);
        });
        click_rollback_control(cx, "rollback-confirm");
        assert_eq!(hisyocode_core::event_replay::turn_ids(home.path(), &id), ["one", "two", "three"]);
        assert_eq!(std::fs::read_to_string(repo.path().join("linked/README")).unwrap(), "現在\n");
        view.update(cx, |root, _| {
            assert!(root.rollback_dialog.is_some());
            assert!(root.last_rollback.is_none());
        });
    }

    fn click_rollback_control(cx: &mut gpui::VisualTestContext, selector: &'static str) {
        cx.update(|window, cx| window.draw(cx).clear());
        let center = cx.debug_bounds(selector).unwrap().center();
        cx.simulate_click(center, gpui::Modifiers::default());
    }

    #[gpui::test]
    fn rollback_restores_desktop_worktree_checkpoints_from_first_and_second_send(cx: &mut gpui::TestAppContext) {
        use hisyocode_core::agent::{
            Adapter, AgentError, AgentEvent, ApprovalDecision, Availability, Capabilities,
            ItemKind, ItemPhase, Live, StartParams, TurnOutcome,
        };
        use hisyocode_core::{checkpoint, event_replay, project_git};
        use std::sync::{Arc, mpsc::Sender};
        use std::time::{Duration, Instant};

        struct WorktreeAdapter;
        struct WorktreeLive { events: Sender<AgentEvent> }

        impl Adapter for WorktreeAdapter {
            fn id(&self) -> ProviderId { ProviderId("codex".into()) }
            fn capabilities(&self) -> Capabilities { Capabilities::all() }
            fn probe(&self) -> Availability { Availability::Ready { version: "test".into() } }
            fn start(&self, _: StartParams, events: Sender<AgentEvent>) -> Result<Box<dyn Live>, AgentError> {
                events.send(AgentEvent::Started { native_session_id: "native-checkpoint-test".into(), model: "fake".into() }).unwrap();
                Ok(Box::new(WorktreeLive { events }))
            }
        }

        impl Live for WorktreeLive {
            fn native_session_id(&self) -> Option<String> { Some("native-checkpoint-test".into()) }
            fn send(&self, text: &str) -> Result<(), AgentError> {
                for event in [
                    AgentEvent::TurnStarted { turn_id: text.into() },
                    AgentEvent::Item {
                        turn_id: text.into(), item_id: format!("user-{text}"), phase: ItemPhase::Completed,
                        kind: ItemKind::UserMessage, text: text.into(), exit_code: None, outcome: None,
                    },
                    AgentEvent::TurnCompleted { turn_id: text.into(), outcome: TurnOutcome::Completed },
                ] {
                    self.events.send(event).unwrap();
                }
                Ok(())
            }
            fn send_prompt_with_options(
                &self, parts: &[hisyocode_core::agent::PromptPart], _: &hisyocode_core::agent::TurnOptions,
            ) -> Result<(), AgentError> {
                self.send_prompt(parts)
            }
            fn revert(&self, _: &str) -> Result<(), AgentError> { Ok(()) }
            fn steer(&self, _: &str) -> Result<(), AgentError> { unreachable!() }
            fn interrupt(&self) -> Result<(), AgentError> { unreachable!() }
            fn respond(&self, _: &str, _: ApprovalDecision) -> Result<(), AgentError> { unreachable!() }
            fn stop(&self) -> Result<(), AgentError> {
                let _ = self.events.send(AgentEvent::Exited { code: Some(0) });
                Ok(())
            }
        }

        let repo = git_repo();
        let home = tempfile::tempdir().unwrap();
        let extra = git_repo();
        let extra_file = extra.path().join("README");
        std::fs::write(&extra_file, "extra before first\n").unwrap();
        std::fs::write(repo.path().join(".worktreeinclude"), "local.txt\n").unwrap();
        std::fs::write(repo.path().join("local.txt"), "prepared\n").unwrap();
        let mut root = RootView::with_sessions(Vec::new());
        root.term_base = Some(home.path().to_owned());
        root.live = LivePanel::new(Box::new(crate::live::LocalAgent::new(vec![Arc::new(WorktreeAdapter)])));
        let supervisor = root.live.supervisor_handle().unwrap();
        event_replay::persist_supervised(home.path().to_owned(), &supervisor);
        root.open_new_thread().unwrap();
        root.set_fresh_location(None, Location::Native);
        root.set_fresh_folder(repo.path().display().to_string());
        root.workspaces.put(hisyocode_core::workspaces::Workspace {
            name: "複数リポジトリ".into(), folder: repo.path().display().to_string(),
            additional_folders: vec![extra.path().display().to_string()], ..Default::default()
        });
        root.new_thread.workspace = Some(1);
        root.new_thread.provider = Some(ProviderId("codex".into()));
        root.new_thread.worktree = Some(true);
        root.new_thread.worktree_branch = Some("desktop-checkpoint-test".into());
        root.project_git.project = Some(root.project_target().unwrap());
        root.project_git.branches = project_git::branches(&root.terminal_project().unwrap()).unwrap();

        root.desktop_services = true;
        root.composer.set_draft("first");
        root.dispatch("composer.send").unwrap();
        let (name, reserve) = root.local_jobs.pop().unwrap();
        assert_eq!(name, "supervisor.reserve");
        std::thread::spawn(reserve).join().unwrap().unwrap()(&mut root).unwrap();
        let key = root.displayed_key().unwrap();
        let (_, job) = root.local_jobs.pop().unwrap();
        let finish = std::thread::spawn(job).join().unwrap().unwrap();
        finish(&mut root).unwrap();
        let thread = root.list.sessions[root.list.index_of(&key).unwrap()].id.clone();
        let load_completed = |count: usize| {
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                if let Some(session) = crate::session_list::load_thread(home.path(), &thread.0, Some(&supervisor))
                    .filter(|session| session.turns.len() == count && session.turns[count - 1].status == TurnStatus::Completed)
                {
                    return session;
                }
                assert!(Instant::now() < deadline, "send did not record turn {count}");
                std::thread::sleep(Duration::from_millis(5));
            }
        };
        let first = load_completed(1);
        let worktree = first.cwd.as_ref().unwrap();
        assert!(checkpoint::is_linked_worktree(worktree));
        let target = worktree.join("local.txt");
        checkpoint::wait_for_background_saves();
        std::fs::write(&target, "first\n").unwrap();

        std::fs::write(&extra_file, "extra before second\n").unwrap();
        root.composer.set_draft("second");
        root.dispatch("composer.send").unwrap();
        super::super::refresh::wait_agent_jobs(&mut root);
        let mut session = load_completed(2);
        checkpoint::wait_for_background_saves();
        std::fs::write(&target, "second\n").unwrap();
        checkpoint::load_turn_baselines(&mut session);
        for index in [0, 1] {
            assert_eq!(session.turns[index].checkpoint.as_ref().unwrap().git_ref, checkpoint::ref_name(&thread, index as u32));
            session.turns[index].checkpoint = None;
        }
        std::fs::write(&extra_file, "extra after second\n").unwrap();
        root.list.set_detail(session);
        root.desktop_services = false;
        root.open_rollback_dialog().unwrap();
        let (view, cx) = cx.add_window_view(|_, _| root);
        cx.simulate_keystrokes("up");
        cx.update(|window, cx| window.draw(cx).clear());
        assert!(cx.debug_bounds("rollback-repo-0").is_some());
        view.update(cx, |root, _| {
            let dialog = root.rollback_dialog.as_ref().unwrap();
            assert_eq!(dialog.selected, 0);
            assert!(dialog.entries[0].has_checkpoint);
            let RollbackFilePreview::Repos(repos) = &dialog.file_preview else { panic!("repository previews") };
            assert_eq!(repos.len(), 2);
            for (repo, file) in repos.iter().zip(["local.txt", "README"]) {
                assert_eq!(repo.status, checkpoint::RepoRestoreStatus::Ready {
                    stats: vec![DiffStat { path: file.into(), additions: 1, deletions: 1 }],
                });
            }
        });
        click_rollback_control(cx, "rollback-files");
        click_rollback_control(cx, "rollback-confirm");
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "prepared\n");
        assert_eq!(std::fs::read_to_string(&extra_file).unwrap(), "extra before first\n");
        assert_eq!(event_replay::turn_ids(home.path(), &thread.0), ["first", "second"]);

        view.update(cx, |root, cx| { root.open_rollback_dialog().unwrap(); cx.notify(); });
        cx.update(|window, cx| window.draw(cx).clear());
        assert!(cx.debug_bounds("rollback-repo-0").is_some());
        view.update(cx, |root, _| {
            let dialog = root.rollback_dialog.as_ref().unwrap();
            assert_eq!(dialog.selected, 1);
            assert!(dialog.entries[1].has_checkpoint);
            let RollbackFilePreview::Repos(repos) = &dialog.file_preview else { panic!("repository previews") };
            assert_eq!(repos.len(), 2);
            for (repo, file) in repos.iter().zip(["local.txt", "README"]) {
                assert_eq!(repo.status, checkpoint::RepoRestoreStatus::Ready {
                    stats: vec![DiffStat { path: file.into(), additions: 1, deletions: 1 }],
                });
            }
        });
        click_rollback_control(cx, "rollback-conversation-files");
        click_rollback_control(cx, "rollback-confirm");
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "first\n");
        assert_eq!(std::fs::read_to_string(&extra_file).unwrap(), "extra before second\n");
        assert_eq!(event_replay::turn_ids(home.path(), &thread.0), ["first"]);
    }

    #[test]
    fn rollback_conversation_only_preserves_worktree_files() {
        let (repo, home, mut root) = rollback_fixture("codex");
        let before = root.list.selected_session().unwrap();
        let thread = before.id.0.clone();
        let turns: Vec<_> = before.turns[1..].iter().map(|turn| (turn.index, turn.started_at.unwrap())).collect();
        root.dispatch("thread.rollbackChoose").unwrap();
        root.handle_key("up").unwrap();
        root.rollback_dialog.as_mut().unwrap().scope = Some(RollbackScope::ConversationOnly);
        root.confirm_rollback_dialog().unwrap();
        assert_eq!(hisyocode_core::event_replay::turn_ids(home.path(), &thread), ["one"]);
        assert_eq!(root.list.selected_session().unwrap().turns.len(), 1);
        assert_eq!(std::fs::read_to_string(repo.path().join("linked/README")).unwrap(), "現在\n");
        assert_eq!(root.last_rollback.as_deref(), Some("会話を戻しました"));
        let refs = std::process::Command::new("git").current_dir(repo.path().join("linked"))
            .args(["for-each-ref", "--format=%(refname)", "refs/hisyocode/checkpoints"]).output().unwrap();
        assert!(refs.status.success());
        let refs = String::from_utf8(refs.stdout).unwrap();
        for (turn, at) in turns {
            let reference = hisyocode_core::checkpoint::ref_name(&hisyocode_core::session::SessionId(thread.clone()), turn);
            assert!(!refs.contains(&format!("{reference}-phone-{at}")));
        }
    }

    #[test]
    fn rollback_keeps_conversation_when_an_extra_repo_fails_and_can_retry() {
        use hisyocode_core::{checkpoint, event_replay, workspaces::Workspace};
        let (repo, home, mut root) = rollback_fixture("codex");
        let extra = git_repo();
        let main = repo.path().join("linked");
        let session = root.list.selected_session().unwrap();
        let id = session.id.clone();
        let key = ThreadKey::of(session);
        root.workspaces.put(Workspace {
            name: "workspace".into(), folder: main.display().to_string(),
            additional_folders: vec![extra.path().display().to_string()], ..Default::default()
        });
        root.workspaces.threads.insert(key, 1);
        let paths = [main.clone(), extra.path().to_owned()];
        let short_name = extra.path().file_name().unwrap().to_string_lossy();
        checkpoint::save_for_turn_repos_background_in(&hisyocode_core::sys::home_dir(), &paths, &Location::Native, &id, || Ok(2));
        checkpoint::wait_for_background_saves();
        std::fs::write(main.join("README"), "main changed\n").unwrap();
        std::fs::write(extra.path().join("README"), "extra changed\n").unwrap();
        root.open_rollback_dialog().unwrap();
        assert_eq!(root.rollback_dialog.as_ref().unwrap().executable_scope(), Some(RollbackScope::ConversationAndFiles));

        let lock = extra.path().join(".git/index.lock");
        std::fs::write(&lock, "").unwrap();
        let error = root.confirm_rollback_dialog().unwrap_err();
        assert!(error.contains("linked を戻しました"), "{error}");
        assert!(error.contains(short_name.as_ref()) && error.contains("戻せませんでした"), "{error}");
        assert_eq!(event_replay::turn_ids(home.path(), &id.0), ["one", "two", "three"]);
        assert_eq!(std::fs::read_to_string(main.join("README")).unwrap(), "現在\n");
        assert_eq!(std::fs::read_to_string(extra.path().join("README")).unwrap(), "extra changed\n");

        std::fs::remove_file(lock).unwrap();
        root.open_rollback_dialog().unwrap();
        root.confirm_rollback_dialog().unwrap();
        assert_eq!(event_replay::turn_ids(home.path(), &id.0), ["one", "two"]);
        assert_eq!(std::fs::read_to_string(extra.path().join("README")).unwrap(), "test");
        for path in paths {
            let output = std::process::Command::new("git").current_dir(path)
                .args(["for-each-ref", "--format=%(refname)", &checkpoint::ref_name(&id, 2)]).output().unwrap();
            assert!(output.status.success() && output.stdout.is_empty());
        }
    }

    #[test]
    fn rollback_edit_from_turn_restores_files_before_truncating() {
        let (repo, home, mut root) = rollback_fixture("codex");
        let mut session = root.list.selected_session().unwrap().clone();
        let id = session.id.0.clone();
        hisyocode_core::checkpoint::load_turn_baselines(&mut session);
        root.list.set_detail(session);
        root.edit_from_turn(1).unwrap();
        assert_eq!(hisyocode_core::event_replay::turn_ids(home.path(), &id), ["one"]);
        assert_eq!(std::fs::read_to_string(repo.path().join("linked/README")).unwrap(), "途中\n");
        assert_eq!(root.composer.draft, "途中の発言");
    }

    #[test]
    fn rollback_combined_skips_an_extra_repo_without_a_checkpoint() {
        let (repo, home, mut root) = rollback_fixture("codex");
        let extra = git_repo();
        let main = repo.path().join("linked");
        let session = root.list.selected_session().unwrap();
        let id = session.id.0.clone();
        let key = ThreadKey::of(session);
        root.workspaces.put(hisyocode_core::workspaces::Workspace {
            folder: main.display().to_string(), additional_folders: vec![extra.path().display().to_string()],
            ..Default::default()
        });
        root.workspaces.threads.insert(key, 1);
        std::fs::write(extra.path().join("README"), "keep extra\n").unwrap();
        std::fs::write(extra.path().join(".git/MERGE_HEAD"), "in-progress\n").unwrap();
        root.open_rollback_dialog().unwrap();
        root.handle_key("up").unwrap();
        let dialog = root.rollback_dialog.as_ref().unwrap();
        assert_eq!(dialog.executable_scope(), Some(RollbackScope::ConversationAndFiles));
        let RollbackFilePreview::Repos(previews) = &dialog.file_preview else { panic!("repository previews") };
        assert!(matches!(&previews[1].status, RepoRestoreStatus::Unavailable(_)) && !previews[1].blocking);

        root.confirm_rollback_dialog().unwrap();
        assert_eq!(hisyocode_core::event_replay::turn_ids(home.path(), &id), ["one"]);
        assert_eq!(std::fs::read_to_string(main.join("README")).unwrap(), "途中\n");
        assert_eq!(std::fs::read_to_string(extra.path().join("README")).unwrap(), "keep extra\n");
    }

    #[test]
    fn rollback_edit_from_turn_in_main_repo_ignores_git_operation_for_non_worktree() {
        let (repo, home, mut root) = rollback_fixture_in("codex", false);
        let session = root.list.selected_session().unwrap();
        let id = session.id.0.clone();
        std::fs::write(repo.path().join(".git/MERGE_HEAD"), "in-progress\n").unwrap();
        root.edit_from_turn(1).unwrap();
        assert_eq!(hisyocode_core::event_replay::turn_ids(home.path(), &id), ["one"]);
        assert_eq!(root.composer.draft, "途中の発言");
    }

    #[test]
    fn rollback_combined_stops_before_revert_when_an_extra_folder_is_missing() {
        let (repo, home, mut root) = rollback_fixture("codex");
        let main = repo.path().join("linked");
        let missing = repo.path().join("missing-extra");
        let session = root.list.selected_session().unwrap();
        let id = session.id.0.clone();
        let key = ThreadKey::of(session);
        root.workspaces.put(hisyocode_core::workspaces::Workspace {
            folder: main.display().to_string(), additional_folders: vec![missing.display().to_string()],
            ..Default::default()
        });
        root.workspaces.threads.insert(key, 1);
        root.open_rollback_dialog().unwrap();
        root.handle_key("up").unwrap();
        let dialog = root.rollback_dialog.as_ref().unwrap();
        assert_eq!(dialog.executable_scope(), Some(RollbackScope::ConversationAndFiles));
        let RollbackFilePreview::Repos(previews) = &dialog.file_preview else { panic!("repository previews") };
        assert!(matches!(&previews[1].status, RepoRestoreStatus::Unavailable(_)) && previews[1].blocking);

        let error = root.confirm_rollback_dialog().unwrap_err();
        assert!(error.contains("missing-extra") && error.contains("戻せませんでした"), "{error}");
        assert_eq!(hisyocode_core::event_replay::turn_ids(home.path(), &id), ["one", "two", "three"]);
        assert_eq!(std::fs::read_to_string(main.join("README")).unwrap(), "現在\n");
    }

    #[test]
    fn rollback_edit_from_phone_turn_in_main_repo_keeps_files() {
        let (repo, home, mut root) = rollback_fixture_in("codex", false);
        let mut session = root.list.selected_session().unwrap().clone();
        let id = session.id.0.clone();
        hisyocode_core::checkpoint::load_turn_baselines(&mut session);
        assert!(session.turns[1].checkpoint.as_ref().unwrap().git_ref.contains("-phone-"));
        root.list.set_detail(session);

        root.edit_from_turn(1).unwrap();
        assert_eq!(hisyocode_core::event_replay::turn_ids(home.path(), &id), ["one"]);
        assert_eq!(std::fs::read_to_string(repo.path().join("README")).unwrap(), "現在\n");
        assert_eq!(root.composer.draft, "途中の発言");
    }

    #[test]
    fn rollback_reports_revert_failure_after_restoring_files_and_refreshes_git() {
        let (repo, home, mut root) = rollback_fixture("opencode");
        let session = root.list.selected_session().unwrap().clone();
        root.project_git.dirty = false;
        let error = root.rollback_local_session(session.clone(), "opencode".into(), Some(1),
            Some(RollbackScope::ConversationAndFiles), "会話とファイルを戻しました", None, None).unwrap_err();
        assert!(error.starts_with("ファイルは戻しましたが、会話を戻せませんでした: "), "{error}");
        assert!(root.project_git.dirty);
        assert_eq!(hisyocode_core::event_replay::turn_ids(home.path(), &session.id.0), ["one", "two", "three"]);
        assert_eq!(std::fs::read_to_string(repo.path().join("linked/README")).unwrap(), "途中\n");
    }

    #[test]
    fn rollback_files_only_preserves_unsupported_provider_conversation() {
        let (repo, home, mut root) = rollback_fixture("opencode");
        let before = root.list.selected_session().unwrap().clone();
        root.dispatch("thread.rollbackChoose").unwrap();
        root.handle_key("up").unwrap();
        let dialog = root.rollback_dialog.as_ref().unwrap();
        assert!(!dialog.can_conversation);
        assert_eq!(dialog.scope, Some(RollbackScope::FilesOnly));
        root.confirm_rollback_dialog().unwrap();
        assert_eq!(hisyocode_core::event_replay::turn_ids(home.path(), &before.id.0), ["one", "two", "three"]);
        assert_eq!(root.list.selected_session(), Some(&before));
        assert_eq!(std::fs::read_to_string(repo.path().join("linked/README")).unwrap(), "途中\n");
        assert_eq!(root.last_rollback.as_deref(), Some("ファイルを戻しました"));
    }

    #[test]
    fn rollback_conversation_and_files_refills_composer_after_success() {
        let (repo, home, mut root) = rollback_fixture("codex");
        let id = root.list.selected_session().unwrap().id.0.clone();
        root.composer.set_draft("元の下書き");
        root.dispatch("thread.rollbackChoose").unwrap();
        root.handle_key("up").unwrap();
        let dialog = root.rollback_dialog.as_mut().unwrap();
        assert_eq!(dialog.scope, Some(RollbackScope::ConversationAndFiles));
        assert!(!dialog.fill_composer);
        dialog.fill_composer = true;
        root.confirm_rollback_dialog().unwrap();
        assert_eq!(hisyocode_core::event_replay::turn_ids(home.path(), &id), ["one"]);
        assert_eq!(std::fs::read_to_string(repo.path().join("linked/README")).unwrap(), "途中\n");
        assert_eq!(root.composer.draft, "途中の発言");
        assert!(root.focus == Focus::Composer);
        assert_eq!(root.last_rollback.as_deref(), Some("会話とファイルを戻しました"));
    }

    #[test]
    fn markdown_export_keeps_attachments_and_tool_results_in_item_order() {
        use hisyocode_core::agent::{AgentEvent, ItemKind, ItemOutcome, ItemPhase, ThreadEvent, TurnOutcome};

        let item = |item_id: &str, kind, phase, text: &str, outcome| AgentEvent::Item {
            turn_id: "turn".into(), item_id: item_id.into(), kind, phase, text: text.into(),
            exit_code: None, outcome,
        };
        let result_kind = || ItemKind::Other { name: "tool_result".into() };
        let home = tempfile::tempdir().unwrap();
        let id = ThreadId("h-export".into());
        let events = [
            AgentEvent::Attachment { path: "/tmp/before.png".into() },
            AgentEvent::TurnStarted { turn_id: "turn".into() },
            item("user", ItemKind::UserMessage, ItemPhase::Completed,
                "確認して\n\n添付:\nC:\\work\\notes.md\n\n添付画像:\n/tmp/inline.png", None),
            item("search", ItemKind::ToolCall, ItemPhase::Started, r#"Search {"query":"answer"}"#, None),
            item("search", result_kind(), ItemPhase::Completed, "結果1\n```\n結果2", None),
            item("exec", ItemKind::Command, ItemPhase::Started, "cat missing", None),
            item("exec", result_kind(), ItemPhase::Completed, "No such file", Some(ItemOutcome::Failed)),
            AgentEvent::Attachment { path: "/tmp/after.png".into() },
            item("assistant", ItemKind::AgentMessage, ItemPhase::Completed, "報告", None),
            AgentEvent::TurnCompleted { turn_id: "turn".into(), outcome: TurnOutcome::Completed },
        ];
        for (i, event) in events.into_iter().enumerate() {
            hisyocode_core::event_replay::append(home.path(), &ThreadEvent {
                thread_id: id.clone(), seq: i as u64 + 1, at_ms: i as u64, event,
            }).unwrap();
        }
        let session = hisyocode_core::event_replay::replay(home.path(), &id.0).unwrap();
        let full = thread_markdown("確認", &session, false);
        let expected = ["/tmp/before.png", "確認して", "C:\\work\\notes.md", "/tmp/inline.png", "Search",
            "    結果1\n    ```\n    結果2", "cat missing", "失敗", "No such file", "/tmp/after.png", "報告"];
        let offsets: Vec<_> = expected.iter().map(|part| full.find(part).unwrap_or_else(|| panic!("missing {part}"))).collect();
        assert!(offsets.windows(2).all(|pair| pair[0] < pair[1]));
        assert_eq!(thread_markdown("確認", &session, true), "# 確認\n\n## ユーザー\n\n確認して\n\n## エージェント\n\n報告\n");
        assert_eq!(without_attachment_refs("添付:\n説明します"), "添付:\n説明します");
        assert_eq!(without_attachment_refs("本文\n\n添付:\n\\\\server\\share\\notes.md"), "本文");
    }

    #[gpui::test]
    fn markdown_export_reports_the_original_conversation_after_switching(cx: &mut gpui::TestAppContext) {
        let home = tempfile::tempdir().unwrap();
        let blocked_home = home.path().join("not-a-directory");
        std::fs::write(&blocked_home, "").unwrap();
        let view = cx.new(|_| {
            let mut root = RootView::with_sessions(vec![
                super::super::tests::session("export-a", "元の会話", TurnStatus::Completed),
                super::super::tests::session("export-b", "別の会話", TurnStatus::Completed),
            ]);
            root.desktop_services = true;
            root.term_base = Some(home.path().to_owned());
            root.list.select(1);
            root
        });
        view.update(cx, |root, cx| {
            let target = ThreadKey::of(&root.list.sessions[0]);
            assert!(root.thread_menu_items(&target).other.iter().any(|item| item.0 == "thread.exportMessages"));
            root.run_thread_menu_action(&target, "thread.exportMessages").unwrap();
            assert!(root.last_thread_export.is_none());
            assert!(!home.path().join(".hisyocode/exports").exists());
            root.drive_manual_jobs(cx);
            root.list.select(1);
        });
        cx.run_until_parked();
        let saved = view.read_with(cx, |root, _| {
            assert!(root.fill.status.as_deref().unwrap().starts_with("「元の会話」を書き出した"));
            root.last_thread_export.clone().unwrap()
        });
        assert!(std::fs::read_to_string(&saved).unwrap().starts_with("# 元の会話\n"));

        view.update(cx, |root, cx| {
            root.term_base = Some(blocked_home);
            root.dispatch("thread.export").unwrap();
            root.drive_manual_jobs(cx);
            root.list.select(0);
        });
        cx.run_until_parked();
        view.read_with(cx, |root, _| {
            assert!(root.last_error.as_deref().unwrap().starts_with("「別の会話」を書き出せなかった"));
            assert_eq!(root.last_thread_export.as_ref(), Some(&saved));
        });
    }

    #[gpui::test]
    fn resume_command_uses_the_native_session_id(cx: &mut gpui::TestAppContext) {
        let home = tempfile::tempdir().unwrap();
        let view = cx.new(|_| {
            let mut root = RootView::with_sessions(vec![
                super::super::tests::session("h-resume", "会話", TurnStatus::Completed),
            ]);
            root.term_base = Some(home.path().to_owned());
            root
        });
        view.read_with(cx, |root, _| {
            let key = ThreadKey::of(&root.list.sessions[0]);
            let id = root.list.sessions[0].id.0.clone();
            let agent = root.list.sessions[0].agent.runtime_name().to_owned();
            hisyocode_core::event_replay::save_meta(home.path(), &hisyocode_core::event_replay::ThreadMeta {
                account_profile: None, thread_id: id.clone(), agent, cwd: None, location: None, title: None,
                native_session_id: Some("native-123".into()), model: None, parent: None, side_session: false,
            }).unwrap();
            assert_eq!(root.resume_command(&key, false, None).as_deref(), Ok("codex resume native-123"));
        });
    }

    #[gpui::test]
    fn resume_command_carries_the_account_folder(cx: &mut gpui::TestAppContext) {
        let home = tempfile::tempdir().unwrap();
        let view = cx.new(|_| {
            let mut root = RootView::with_sessions(vec![
                super::super::tests::session("h-account", "会話", TurnStatus::Completed),
            ]);
            root.term_base = Some(home.path().to_owned());
            root
        });
        view.read_with(cx, |root, _| {
            let key = ThreadKey::of(&root.list.sessions[0]);
            let id = root.list.sessions[0].id.0.clone();
            let agent = root.list.sessions[0].agent.runtime_name().to_owned();
            let account = AccountHome::for_location(home.path(), &Location::Native).unwrap();
            let folder = account.create("codex", "work").unwrap().host;
            hisyocode_core::event_replay::save_meta(home.path(), &hisyocode_core::event_replay::ThreadMeta {
                account_profile: Some("work".into()), thread_id: id, agent, cwd: None, location: None, title: None,
                native_session_id: Some("native-9".into()), model: None, parent: None, side_session: false,
            }).unwrap();
            assert!(root.resumable(&key));
            let shell = |program: &str| ShellChoice {
                id: program.into(), label: program.into(), program: program.into(), args: Vec::new(), location: Location::Native,
            };
            let folder = folder.to_str().unwrap();
            const FLAGS_CMD: &str = "-c \"cli_auth_credentials_store=file\" -c \"model_provider=openai\"";
            const FLAGS: &str = "-c 'cli_auth_credentials_store=file' -c 'model_provider=openai'";
            assert_eq!(
                root.resume_command(&key, false, Some(&shell("/bin/bash"))).unwrap(),
                format!("env CODEX_HOME='{folder}' codex {FLAGS} resume native-9"),
            );
            assert_eq!(
                root.resume_command(&key, false, Some(&shell("pwsh.exe"))).unwrap(),
                format!("& {{ $o = @{{ 'CODEX_HOME' = $env:CODEX_HOME }}; $env:CODEX_HOME = '{folder}'; try {{ codex {FLAGS} resume native-9 }} finally {{ $env:CODEX_HOME = $o['CODEX_HOME'] }} }}"),
            );
            assert_eq!(
                root.resume_command(&key, false, Some(&shell("cmd.exe"))).unwrap(),
                format!("cmd /c \"set \"CODEX_HOME={folder}\" && codex {FLAGS_CMD} resume native-9\""),
            );
        });
    }

    #[gpui::test]
    fn header_submenu_flips_with_the_measured_parent_position(cx: &mut gpui::TestAppContext) {
        let (_, cx) = cx.add_window_view(|_, _| {
            let row = super::super::tests::session("header-menu", "会話", TurnStatus::Completed);
            let mut root = RootView::with_sessions(vec![row]);
            root.list.select(0);
            root.fill.prefs.right_panel.open = false;
            root
        });
        cx.simulate_resize(size(px(1750.), px(1100.)));
        cx.update(|window, cx| window.draw(cx).clear());
        let trigger = cx.debug_bounds("thread-actions").unwrap();
        cx.simulate_click(trigger.center(), gpui::Modifiers::default());
        cx.update(|window, cx| window.draw(cx).clear());
        assert!(cx.debug_bounds("thread-submenu-chevron").is_some());
        assert!(cx.debug_bounds("thread-submenu").is_none());

        let row = cx.debug_bounds("thread-menu-other").unwrap();
        cx.simulate_mouse_move(row.center(), None, gpui::Modifiers::default());
        cx.update(|window, cx| window.draw(cx).clear());
        let parent = cx.debug_bounds("thread-menu").unwrap();
        let submenu = cx.debug_bounds("thread-submenu").unwrap();
        assert_eq!(submenu.left(), parent.right() + SUBMENU_GAP);
        assert_eq!(submenu.top(), row.top());
        assert!(submenu.right() <= px(1750.));

        cx.simulate_resize(size(px(1000.), px(900.)));
        cx.update(|window, cx| window.draw(cx).clear());
        let parent = cx.debug_bounds("thread-menu").unwrap();
        let row = cx.debug_bounds("thread-menu-other").unwrap();
        let submenu = cx.debug_bounds("thread-submenu").unwrap();
        assert!(parent.right() + SUBMENU_GAP + submenu.size.width > px(1000.));
        assert_eq!(submenu.right() + SUBMENU_GAP, parent.left());
        assert_eq!(submenu.top(), row.top().min(px(900.) - submenu.size.height));
        assert!(submenu.bottom() <= px(900.));
        assert!(submenu.left() >= px(0.));
        assert!(cx.debug_bounds("thread-submenu-chevron").is_some());
    }

    #[gpui::test]
    fn sidebar_submenu_stays_inside_a_short_narrow_window(cx: &mut gpui::TestAppContext) {
        let mut row = super::super::tests::session("sidebar-menu", "会話", TurnStatus::Completed);
        row.cwd = Some(std::env::temp_dir());
        let (_, cx) = cx.add_window_view(|_, _| {
            let mut root = RootView::with_sessions(vec![row]);
            root.sidebar.collapsed = false;
            root
        });
        cx.simulate_resize(size(px(1200.), px(800.)));
        cx.update(|window, cx| window.draw(cx).clear());
        let trigger = cx.debug_bounds("thread-codex/sidebar-menu").unwrap();
        cx.simulate_event(gpui::MouseDownEvent {
            position: trigger.center(),
            button: gpui::MouseButton::Right,
            click_count: 1,
            ..Default::default()
        });
        cx.update(|window, cx| window.draw(cx).clear());
        let row = cx.debug_bounds("thread-menu-pr").unwrap();
        cx.simulate_mouse_move(row.center(), None, gpui::Modifiers::default());
        cx.update(|window, cx| window.draw(cx).clear());
        let parent = cx.debug_bounds("thread-menu").unwrap();
        let submenu = cx.debug_bounds("thread-submenu").unwrap();
        assert_eq!(submenu.left(), parent.right() + SUBMENU_GAP);
        assert_eq!(submenu.top(), row.top().min(px(800.) - submenu.size.height));

        let row = cx.debug_bounds("thread-menu-other").unwrap();
        cx.simulate_mouse_move(row.center(), None, gpui::Modifiers::default());
        cx.update(|window, cx| window.draw(cx).clear());
        let submenu = cx.debug_bounds("thread-submenu").unwrap();
        assert_eq!(submenu.top(), row.top().min(px(800.) - submenu.size.height));
        let viewport = size(px(480.), px(320.));
        cx.simulate_resize(viewport);
        cx.update(|window, cx| window.draw(cx).clear());
        let submenu = cx.debug_bounds("thread-submenu").unwrap();
        assert!(submenu.left() >= px(0.) && submenu.right() <= viewport.width);
        assert!(submenu.top() >= px(0.) && submenu.bottom() <= viewport.height);
        assert!(submenu.top() < cx.debug_bounds("thread-menu-other").unwrap().top());
        assert!(cx.debug_bounds("thread-submenu-chevron").is_some());
    }

    #[test]
    fn copy_submenu_offers_title_ref_id_folder_and_links() {
        let mut row = super::super::tests::session("copy", "コピー対象", TurnStatus::Completed);
        row.cwd = Some(std::env::temp_dir());
        row.turns[0].items.push(TurnItem::AssistantMessage { text: "前の https://example.com/a".into() });
        row.turns[0].items.push(TurnItem::AssistantMessage { text: "後の https://example.com/b".into() });
        let mut root = RootView::with_sessions(vec![row]);
        let key = ThreadKey::of(&root.list.sessions[0]);
        let ids: Vec<_> = root.thread_menu_items(&key).copy.iter().map(|item| item.0).collect();
        assert_eq!(ids, ["copy.title", "copy.link", "copy.ref", "copy.id", "copy.cwd", "copy.resume", "copy.lastLink", "copy.links"]);
        assert!(root.thread_copy_text(&key, "copy.resume").unwrap().0.contains(" copy"));
        assert_eq!(root.thread_copy_text(&key, "copy.title").unwrap().0, "コピー対象");
        assert_eq!(root.thread_copy_text(&key, "copy.id").unwrap().0, "copy");
        assert_eq!(root.thread_copy_text(&key, "copy.ref").unwrap().0,
            hisyocode_core::thread_ref::format_mention(&key.0));
        assert_eq!(root.thread_copy_text(&key, "copy.cwd").unwrap().0, std::env::temp_dir().display().to_string());
        assert_eq!(root.thread_copy_text(&key, "copy.lastLink").unwrap().0, "https://example.com/b");
        assert_eq!(root.thread_copy_text(&key, "copy.links").unwrap().0, "https://example.com/b\nhttps://example.com/a");
        root.list.sessions[0].turns.clear();
        root.list.sessions[0].cwd = None;
        let ids: Vec<_> = root.thread_menu_items(&key).copy.iter().map(|item| item.0).collect();
        assert_eq!(ids, ["copy.title", "copy.link", "copy.ref", "copy.id", "copy.resume"]);
    }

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
            "thread.markUnread", "thread.mute", "thread.rename", "thread.retitle", "thread.addLabel", "thread.pin", "thread.archive",
            "thread.settle", "thread.switchProvider", "thread.shareGuest", "thread.fork", "thread.forkWorktree", "thread.delegate", "thread.transfer", "thread.rollback", "thread.rollbackChoose", "thread.delete",
        ]);
        root.run_thread_menu_action(&target, "thread.markUnread").unwrap();
        assert!(root.unread.thread(&target));
        assert_eq!(root.thread_menu_items(&target).primary[0], ("thread.markRead", "既読にする"));
        root.run_thread_menu_action(&target, "thread.markRead").unwrap();
        assert!(!root.unread.thread(&target));
        assert!(choices.pr.iter().all(|item| item.0.starts_with("pr.")));
        assert!(choices.pr.iter().any(|item| item.0 == "pr.review"));
        assert!(choices.other.iter().any(|item| item.0 == "thread.export"));
        assert!(choices.primary.iter().any(|item| item.0 == "thread.settle"));
        root.run_thread_menu_action(&target, "thread.settle").unwrap();
        assert!(matches!(root.sidebar.store.threads[&target].placement, Placement::Settled { .. }));
        assert!(root.thread_menu_items(&target).primary.iter().any(|item| item.0 == "thread.unsettle"));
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
        let home = tempfile::tempdir().unwrap();
        root.term_base = Some(home.path().to_owned());
        root.run_thread_menu_action(&target, "thread.export").unwrap();
        let export = root.last_thread_export.as_ref().unwrap();
        assert!(std::fs::read_to_string(export).unwrap().starts_with("# 変更後\n"));
        assert!(root.last_export.is_none());
        root.run_thread_menu_action(&target, "thread.rollback").unwrap();
        root.handle_key("down").unwrap();
        assert_eq!(root.selected_key().as_ref(), Some(&target));
        assert_eq!(root.pending_confirm.take().unwrap().thread_keys, vec![target.clone()]);
        root.run_thread_menu_action(&target, "thread.delete").unwrap();
        assert!(matches!(root.sidebar.store.threads[&target].placement, Placement::Deleted { .. }));
    }

    #[test]
    fn fork_dialog_reads_git_branches_and_handles_branch_input_and_escape() {
        let repo = git_repo();
        let mut row = super::super::tests::session("fork-dialog", "Test", TurnStatus::Completed);
        row.cwd = Some(repo.path().to_owned());
        row.location = Some(Location::Native);
        let mut root = RootView::with_sessions(vec![row]);
        root.list.select(0);
        root.dispatch("thread.forkChoose").unwrap();
        let dialog = root.fork_dialog.as_ref().unwrap();
        assert!(dialog.git_available && dialog.use_worktree);
        assert!(dialog.branches.contains(&"other".to_owned()));
        root.insert_input(InputField::ForkBranch, "feature-test");
        assert_eq!(root.fork_dialog.as_ref().unwrap().branch, "feature-test");
        root.set_fork_location(false);
        assert!(!root.fork_dialog.as_ref().unwrap().use_worktree);
        root.set_fork_location(true);
        assert!(root.fork_dialog.as_ref().unwrap().use_worktree);
        root.set_fork_base("other".into());
        assert_eq!(root.fork_dialog.as_ref().unwrap().base_branch.as_deref(), Some("other"));
        assert_eq!(RootView::fork_worktree_options(root.fork_dialog.as_ref().unwrap()), Some(ForkWorktreeOptions {
            branch: Some("feature-test".into()), base: Some("refs/heads/other".into()),
        }));
        root.handle_key("escape").unwrap();
        assert!(root.fork_dialog.is_none());
    }

    #[test]
    fn fork_dialog_and_worktree_action_handle_non_git_folder() {
        let folder = tempfile::tempdir().unwrap();
        let mut row = super::super::tests::session("fork-nongit", "Test", TurnStatus::Completed);
        row.cwd = Some(folder.path().to_owned());
        row.location = Some(Location::Native);
        let mut root = RootView::with_sessions(vec![row]);
        root.list.select(0);
        assert_eq!(root.dispatch("thread.forkWorktree"), Err("Git リポジトリがありません".into()));
        root.open_fork_dialog().unwrap();
        let dialog = root.fork_dialog.as_ref().unwrap();
        assert!(!dialog.git_available);
        assert!(!dialog.use_worktree);
        assert!(root.confirm_fork_dialog().is_err());
        assert!(root.fork_dialog.is_none());
    }

    #[test]
    fn fork_dialog_closes_on_thread_switch_and_ignores_stale_confirmation() {
        let repo = git_repo();
        let mut first = super::super::tests::session("fork-first", "First", TurnStatus::Completed);
        first.cwd = Some(repo.path().to_owned());
        first.location = Some(Location::Native);
        let mut second = super::super::tests::session("fork-second", "Second", TurnStatus::Completed);
        second.cwd = Some(repo.path().to_owned());
        second.location = Some(Location::Native);
        let mut root = RootView::with_sessions(vec![first, second]);
        root.list.select(0);
        root.open_fork_dialog().unwrap();
        root.select_key(&ThreadKey("codex/fork-second".into()));
        assert!(root.fork_dialog.is_none());

        root.list.select(0);
        root.open_fork_dialog().unwrap();
        root.list.select(1);
        assert!(root.confirm_fork_dialog().is_ok());
    }

    #[test]
    fn fork_worktree_failure_cleanup_removes_only_the_managed_path() {
        let base = tempfile::tempdir().unwrap();
        let worktree = base.path().join("worktrees/repo/fork");
        std::fs::create_dir_all(&worktree).unwrap();
        std::fs::write(worktree.join("partial"), "created").unwrap();
        cleanup_fork_worktree(&Location::Native, &worktree, base.path()).unwrap();
        assert!(!worktree.exists());
        let outside = base.path().join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        assert!(cleanup_fork_worktree(&Location::Native, &outside, base.path()).is_err());
        assert!(outside.exists());
    }

    #[test]
    fn fork_worktree_starts_in_new_worktree_and_keeps_parent_cwd() {
        use hisyocode_core::agent::{FakeScript, ProviderId, StartParams};
        use hisyocode_core::session::PermissionMode;
        let repo = git_repo();
        let home = tempfile::tempdir().unwrap();
        let mut script = FakeScript::new("native-fork");
        script.provider_id = Some("codex".into());
        let live = crate::live::LivePanel::fake(script);
        let parent = live.client().start(&ProviderId("codex".into()), StartParams {
            project: None,
            side_session: false, account_profile: None, cwd: repo.path().to_owned(), additional_folders: Vec::new(),
            model: None, permission_mode: PermissionMode::Supervised, initial_prompt: None, resume_native_id: None,
            fork_from_native_id: None, service_tier: None, effort: None, location: Location::Native,
        }).unwrap();
        let mut live = live;
        live.refresh();
        let mut row = super::super::tests::session(&parent.0, "Parent", TurnStatus::Completed);
        row.turns[0].items.push(TurnItem::AssistantMessage { text: "元の返事".into() });
        row.cwd = Some(repo.path().to_owned());
        row.location = Some(Location::Native);
        let mut root = RootView::with_sessions(vec![row]);
        root.list.select(0);
        root.term_base = Some(home.path().to_owned());
        root.live = live;
        root.dispatch("thread.forkWorktree").unwrap();
        let fork = root.list.sessions.iter().find(|session| session.id.0 != parent.0).unwrap();
        let cwd = fork.cwd.as_ref().unwrap();
        assert_ne!(cwd, repo.path());
        assert!(cwd.join("README").is_file());
        assert_eq!(root.list.sessions.iter().find(|session| session.id.0 == parent.0).unwrap().cwd.as_deref(), Some(repo.path()));
        let events = root.live.supervisor_handle().unwrap().events_since(&ThreadId(fork.id.0.clone()), 0).unwrap();
        assert!(events.events.iter().any(|record| matches!(
            &record.event, hisyocode_core::agent::AgentEvent::Item { text, .. } if text == "元の返事"
        )));
    }

    #[test]
    fn failed_fork_removes_the_worktree_created_for_that_attempt() {
        let repo = git_repo();
        let home = tempfile::tempdir().unwrap();
        let mut row = super::super::tests::session("missing-parent", "Parent", TurnStatus::Completed);
        row.cwd = Some(repo.path().to_owned());
        row.location = Some(Location::Native);
        let mut root = RootView::with_sessions(vec![row]);
        root.list.select(0);
        root.term_base = Some(home.path().to_owned());
        root.live = crate::live::LivePanel::empty();
        assert!(root.dispatch("thread.forkWorktree").is_err());
        let managed = home.path().join(".hisyocode/worktrees");
        assert!(!managed.exists() || std::fs::read_dir(managed).unwrap().all(|repo| {
            std::fs::read_dir(repo.unwrap().path()).unwrap().next().is_none()
        }));
    }

    #[test]
    fn failed_fork_preserves_reused_worktree_and_untracked_files() {
        let repo = git_repo();
        let home = tempfile::tempdir().unwrap();
        let base = home.path().join(".hisyocode");
        let (worktree, _, created) = hisyocode_core::agent::delegate::prepare_worktree_in_checked(
            &base, &Location::Native, repo.path(), "Parent", Some("already-there".into()), None,
        ).unwrap();
        assert!(created);
        std::fs::write(worktree.join("keep.txt"), "keep").unwrap();
        let mut row = super::super::tests::session("missing-parent", "Parent", TurnStatus::Completed);
        row.cwd = Some(repo.path().to_owned());
        row.location = Some(Location::Native);
        let mut root = RootView::with_sessions(vec![row]);
        root.list.select(0);
        root.term_base = Some(home.path().to_owned());
        root.live = crate::live::LivePanel::empty();
        assert!(root.fork_thread_with_options(Some(ForkWorktreeOptions {
            branch: Some("already-there".into()), base: None,
        })).is_err());
        assert!(worktree.is_dir());
        assert_eq!(std::fs::read_to_string(worktree.join("keep.txt")).unwrap(), "keep");
    }

    #[test]
    fn failed_fork_worktree_setup_keeps_failure_log_and_removes_new_worktree() {
        let repo = git_repo();
        let home = tempfile::tempdir().unwrap();
        let project = hisyocode_core::terminal::ProjectDirectory::new(repo.path(), Location::Native).unwrap();
        hisyocode_core::project_actions::add(repo.path(), "失敗", "sh", vec!["-c".into(), "exit 7".into()]).unwrap();
        let action = hisyocode_core::project_actions::load(repo.path()).actions.into_iter().next().unwrap();
        hisyocode_core::project_actions::set_when(repo.path(), &action.id, Some("worktree")).unwrap();
        hisyocode_core::project_actions::set_permission(home.path(), &project, true).unwrap();
        let mut row = super::super::tests::session("missing-parent", "Parent", TurnStatus::Completed);
        row.cwd = Some(repo.path().to_owned());
        row.location = Some(Location::Native);
        let mut root = RootView::with_sessions(vec![row]);
        root.list.select(0);
        root.term_base = Some(home.path().to_owned());
        root.live = crate::live::LivePanel::empty();
        assert!(root.dispatch("thread.forkWorktree").is_err());
        let failure = root.last_worktree_setup_failure.as_ref().unwrap();
        let log_path = failure.log_path.clone().unwrap();
        assert!(log_path.is_file());
        assert!(!failure.worktree_path.exists());
        root.dispatch("worktree.openSetupError").unwrap();
        assert!(log_path.is_file());
    }

    #[test]
    fn failed_fork_worktree_setup_from_subfolder_removes_root_and_keeps_log() {
        let repo = git_repo();
        let sub = repo.path().join("packages/app");
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::write(sub.join("tracked"), "tracked").unwrap();
        for args in [&["add", "packages/app"][..], &["commit", "-qm", "add subfolder"][..]] {
            assert!(std::process::Command::new("git").current_dir(repo.path()).args(args).status().unwrap().success());
        }
        let home = tempfile::tempdir().unwrap();
        let project = hisyocode_core::terminal::ProjectDirectory::new(repo.path(), Location::Native).unwrap();
        let action = hisyocode_core::project_actions::add(
            repo.path(), "準備エラー", "sh", vec!["-c".into(), "touch partial; echo setup-broken >&2; exit 7".into()],
        ).unwrap();
        hisyocode_core::project_actions::set_when(repo.path(), &action.id, Some("worktree")).unwrap();
        hisyocode_core::project_actions::set_permission(home.path(), &project, true).unwrap();
        let mut row = super::super::tests::session("fork-subfolder", "Parent", TurnStatus::Completed);
        row.cwd = Some(sub);
        row.location = Some(Location::Native);
        let mut root = RootView::with_sessions(vec![row]);
        root.list.select(0);
        root.term_base = Some(home.path().to_owned());
        root.live = crate::live::LivePanel::empty();

        let branch = "fork-subfolder-test";
        let error = root.fork_thread_with_options(Some(ForkWorktreeOptions {
            branch: Some(branch.into()), base: None,
        })).unwrap_err();
        let failure = root.last_worktree_setup_failure.as_ref().unwrap();
        assert_eq!(error, failure.summary);
        assert_eq!(failure.exit_code, Some(7));
        let expected = hisyocode_core::worktrees::worktree_path(
            &home.path().join(".hisyocode"), &hisyocode_core::worktrees::repo_name(repo.path()).unwrap(), branch,
        ).unwrap();
        assert_eq!(failure.worktree_path, expected);
        assert!(!expected.exists());
        let log = std::fs::read_to_string(failure.log_path.as_ref().unwrap()).unwrap();
        assert!(log.lines().any(|line| line == format!("cwd: {}", expected.display())));
        assert!(log.contains("stderr:\nsetup-broken"));
        root.dispatch("worktree.openSetupError").unwrap();
    }

    #[test]
    fn delegate_worktree_setup_failure_can_be_opened_from_palette() {
        use hisyocode_core::agent::FakeScript;
        use hisyocode_core::session::PermissionMode;
        let repo = git_repo();
        let home = tempfile::tempdir().unwrap();
        let project = hisyocode_core::terminal::ProjectDirectory::new(repo.path(), Location::Native).unwrap();
        let action = hisyocode_core::project_actions::add(
            repo.path(), "子スレッドの準備エラー", "sh", vec!["-c".into(), "exit 7".into()],
        ).unwrap();
        hisyocode_core::project_actions::set_when(repo.path(), &action.id, Some("worktree")).unwrap();
        hisyocode_core::project_actions::set_permission(home.path(), &project, true).unwrap();
        let mut script = FakeScript::new("native-delegate");
        script.provider_id = Some("codex".into());
        let mut live = crate::live::LivePanel::fake(script);
        let parent = live.client().start(&ProviderId("codex".into()), StartParams {
            project: None,
            side_session: false, account_profile: None, cwd: repo.path().to_owned(), additional_folders: Vec::new(),
            model: None, permission_mode: PermissionMode::Supervised, initial_prompt: None, resume_native_id: None,
            fork_from_native_id: None, service_tier: None, effort: None, location: Location::Native,
        }).unwrap();
        live.refresh();
        let mut row = super::super::tests::session(&parent.0, "Parent", TurnStatus::Completed);
        row.cwd = Some(repo.path().to_owned());
        row.location = Some(Location::Native);
        let mut root = RootView::with_sessions(vec![row]);
        root.list.select(0);
        root.term_base = Some(home.path().to_owned());
        root.live = live;
        root.composer.draft = "codex wt=delegate-setup-test task".into();

        let error = root.dispatch("thread.delegate").unwrap_err();
        let failure = root.last_worktree_setup_failure.as_ref().unwrap();
        assert_eq!(error, failure.summary);
        assert_eq!(failure.exit_code, Some(7));
        assert!(failure.log_path.as_ref().unwrap().is_file());
        root.dispatch("worktree.openSetupError").unwrap();
        assert!(root.file_preview_visible());
    }
}
