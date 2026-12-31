use super::*;

impl RootView {
    pub(in crate::root) fn terminal_menu_open(&self) -> bool {
        self.project_terminals.menu.is_some()
    }

    /// タブ列のメニューを開閉する。シェルとコマンドの一覧は裏で読む。
    pub(in crate::root) fn toggle_terminal_menu(&mut self, cx: &mut Context<Self>) {
        if self.project_terminals.menu.take().is_some() {
            return;
        }
        let target = self.terminal_tab_project().ok().flatten();
        let home = self.term_base.clone().unwrap_or_else(hisyocode_core::sys::home_dir);
        self.project_terminals.menu = Some(TerminalMenu {
            shells: Vec::new(),
            actions: Vec::new(),
            default: hisyocode_core::terminal::default_shell(&home),
            loading: true,
        });
        cx.spawn(async move |this, cx| {
            let (shells, actions, fallback) = cx.background_spawn(async move {
                let fallback = target.is_none()
                    .then(|| hisyocode_core::terminal::home_shell(None).ok().map(|(shell, _)| shell.id))
                    .flatten();
                let (shells, actions) = match target {
                    Some(ProjectTarget::Local(project)) => (
                        project.shells().unwrap_or_default(),
                        hisyocode_core::project::project_actions::config_root(&project)
                            .map(|root| hisyocode_core::project::project_actions::load(&root).actions)
                            .unwrap_or_default(),
                    ),
                    Some(ProjectTarget::Remote { .. }) => (Vec::new(), Vec::new()),
                    None => (hisyocode_core::terminal::home_shells(), Vec::new()),
                };
                (shells, actions, fallback)
            }).await;
            let _ = this.update(cx, |root, cx| {
                if let Some(menu) = &mut root.project_terminals.menu {
                    menu.shells = shells;
                    menu.actions = actions;
                    menu.default = menu.default.take().or(fallback);
                    menu.loading = false;
                    root.notify_terminal(cx);
                }
            });
        }).detach();
    }

    fn open_shell_tab(&mut self, shell: String) -> Result<(), String> {
        let project = self.terminal_tab_project()?;
        self.spawn_shell_tab(project, TabLaunch::Shell(Some(shell)), None)?;
        self.focus = Focus::Terminal;
        Ok(())
    }

    fn set_default_terminal_shell(&mut self, shell: String) -> Result<(), String> {
        let home = self.term_base.clone().unwrap_or_else(hisyocode_core::sys::home_dir);
        let saved = shell.clone();
        self.save_state_file("preferences.terminal.shell", move || hisyocode_core::terminal::set_default_shell(&home, &saved))?;
        if let Some(menu) = &mut self.project_terminals.menu {
            menu.default = Some(shell);
        }
        Ok(())
    }

    /// 保存したコマンドを新しいタブで動かす。フォルダの実行を許可していないときは先に確認する。
    fn run_terminal_action(&mut self, action: ProjectAction) -> Result<(), String> {
        let project = self.terminal_tab_project()?;
        let Some(ProjectTarget::Local(local)) = &project else {
            return Err("この PC のフォルダを選んでください".into());
        };
        let home = self.term_base.clone().unwrap_or_else(hisyocode_core::sys::home_dir);
        match hisyocode_core::project::project_actions::permission(&home, local)? {
            Some(true) => {
                self.spawn_shell_tab(project, TabLaunch::Action(action), None)?;
                self.focus = Focus::Terminal;
                Ok(())
            }
            None => {
                let (local, id) = (local.clone(), action.id);
                self.ask_action_permission(local, Some(ActionStart::TerminalTab(id)));
                Ok(())
            }
            Some(false) => Err("設定の「フォルダ」でこのフォルダを許可してください".into()),
        }
    }

    pub(super) fn render_terminal_menu(&self, open: bool, theme: Theme, cx: &mut Context<Self>) -> gpui::AnyElement {
        use crate::ui::{self, ButtonVariant, Icon};

        let button = ui::trigger_icon_button("terminal-menu", Icon::ChevronDown, "シェルとコマンド", open, theme)
            .relative()
            .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                this.toggle_terminal_menu(cx);
                this.notify_terminal(cx);
            }));
        let Some(menu) = self.project_terminals.menu.as_ref().filter(|_| open) else {
            return button.into_any_element();
        };
        let divider = || div().h(px(1.)).my(crate::theme::SP_1).bg(rgb(theme.line));
        let effective = menu.default.clone().or_else(|| menu.shells.first().map(|shell| shell.id.clone()));
        let shells = menu.shells.iter().enumerate().map(|(index, shell)| {
            let (open_id, default_id) = (shell.id.clone(), shell.id.clone());
            let is_default = effective.as_deref() == Some(shell.id.as_str());
            div().flex().items_center().gap_1()
                .child(ui::menu_row(("terminal-shell", index), None, shell.label.clone(), false, true, theme)
                    .flex_1().min_w_0()
                    .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
                        cx.stop_propagation();
                        this.project_terminals.menu = None;
                        this.last_error = this.open_shell_tab(open_id.clone()).err();
                        this.ensure_focus(cx).focus(window);
                        cx.notify();
                    })))
                .child(ui::icon_button(
                    ("terminal-shell-default", index),
                    if is_default { Icon::StarFilled } else { Icon::Star },
                    if is_default { "既定のシェル" } else { "既定にする" },
                    ButtonVariant::Ghost, is_default, true, theme,
                ).on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                    cx.stop_propagation();
                    this.last_error = this.set_default_terminal_shell(default_id.clone()).err();
                    cx.notify();
                })))
                .into_any_element()
        });
        let split = |id: &'static str, label: &'static str, key: String, vertical: bool| {
            ui::menu_row(id, None, label, false, true, theme)
                .child(ui::kbd_badge(key, theme))
                .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
                    cx.stop_propagation();
                    this.project_terminals.menu = None;
                    this.last_error = this.split_project_terminal(vertical).err();
                    this.ensure_focus(cx).focus(window);
                    cx.notify();
                }))
                .into_any_element()
        };
        let rows = shells
            .chain([divider().into_any_element()])
            .chain([
                split("terminal-split-right", "左右に分割",
                    if cfg!(target_os = "macos") { crate::keys::plus("D") } else { crate::keys::plus_shift("D") }, false),
                split("terminal-split-down", "上下に分割",
                    if cfg!(target_os = "macos") { crate::keys::plus_shift("D") } else { crate::keys::plus_shift("O") }, true),
            ])
            .chain((!menu.actions.is_empty()).then(|| divider().into_any_element()))
            .chain(menu.actions.iter().enumerate().map(|(index, action)| {
                let action = action.clone();
                ui::menu_row(("terminal-action", index), None, action.label.clone(), false, true, theme)
                    .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
                        cx.stop_propagation();
                        this.project_terminals.menu = None;
                        this.last_error = this.run_terminal_action(action.clone()).err();
                        this.ensure_focus(cx).focus(window);
                        cx.notify();
                    }))
                    .into_any_element()
            }));
        button.child(ui::trigger_popover(
            gpui::Corner::TopLeft,
            ui::popover_surface(theme).id("terminal-menu-surface")
                .w(crate::theme::MENU_W_MIN).p(crate::theme::SP_1)
                .flex().flex_col().overflow_y_scroll()
                .children(rows),
            None,
        )).into_any_element()
    }

    /// 出力の検索を開く。開いているタブの検索語を引き継ぐ。
    pub(in crate::root) fn open_terminal_search(&mut self) -> Result<(), String> {
        let id = self.visible_project_terminal().map(|(_, tab)| tab.id).ok_or("ターミナルを開いてください")?;
        let stale = self.project_terminals.search.as_ref().filter(|search| search.tab_id != id).map(|search| search.tab_id);
        if let Some(old) = stale {
            if let Some(tab) = self.terminal_tab_mut(old) {
                tab.worker.send(Command::SearchClear);
            }
            self.project_terminals.search = None;
        }
        let search = self.project_terminals.search.get_or_insert_with(|| TermSearch {
            tab_id: id,
            query: String::new(),
            options: SearchOptions::default(),
            status: None,
            invalid: false,
        });
        let (query, options) = (search.query.clone(), search.options);
        if !query.is_empty() {
            if let Some(tab) = self.terminal_tab_mut(id) {
                tab.worker.send(Command::Search(query, options));
            }
        }
        self.focus = Focus::TerminalSearch;
        Ok(())
    }

    pub(in crate::root) fn close_terminal_search(&mut self) {
        if let Some(search) = self.project_terminals.search.take() {
            if let Some(tab) = self.terminal_tab_mut(search.tab_id) {
                tab.worker.send(Command::SearchClear);
            }
        }
        if self.focus == Focus::TerminalSearch {
            self.focus = Focus::Terminal;
        }
    }

    pub(in crate::root) fn set_terminal_search_query(&mut self, query: String) {
        let Some(search) = &mut self.project_terminals.search else { return };
        search.query = query.clone();
        let (id, options) = (search.tab_id, search.options);
        if query.is_empty() {
            search.status = None;
            search.invalid = false;
        }
        if let Some(tab) = self.terminal_tab_mut(id) {
            tab.worker.send(Command::Search(query, options));
        }
    }

    fn toggle_terminal_search_option(&mut self, regex: bool) {
        let Some(search) = &mut self.project_terminals.search else { return };
        if regex {
            search.options.regex = !search.options.regex;
        } else {
            search.options.case_sensitive = !search.options.case_sensitive;
        }
        let query = search.query.clone();
        self.set_terminal_search_query(query);
    }

    fn step_terminal_search(&mut self, forward: bool) {
        let Some(id) = self.project_terminals.search.as_ref().map(|search| search.tab_id) else { return };
        if let Some(tab) = self.terminal_tab_mut(id) {
            tab.worker.send(Command::SearchStep(forward));
        }
    }

    /// 検索欄にフォーカスがあるときのキー。ほかのキーは入力欄が受ける。
    /// ターミナルを操作中だけ効く、分割・検索のキー。
    pub(in crate::root) fn terminal_shortcut(&self, stroke: &str) -> Option<String> {
        if !(self.fullscreen_terminal() || self.terminal_input_focused()) {
            return None;
        }
        let command = self.lookup_key(stroke)?;
        match command.as_str() {
            command if is_terminal_only(command) => Some(command.to_owned()),
            "find.open" if stroke == "cmd-f" => Some("terminal.search".into()),
            _ => None,
        }
    }

    pub(in crate::root) fn terminal_search_key(&mut self, key: &str) -> Option<Result<(), String>> {
        if self.focus != Focus::TerminalSearch || self.project_terminals.search.is_none() {
            return None;
        }
        match key {
            "enter" | "f3" => self.step_terminal_search(true),
            "shift-enter" | "shift-f3" => self.step_terminal_search(false),
            "escape" => self.close_terminal_search(),
            "backspace" => {
                let mut query = self.project_terminals.search.as_ref().map(|search| search.query.clone()).unwrap_or_default();
                query.pop();
                self.set_terminal_search_query(query);
            }
            _ => return None,
        }
        Some(Ok(()))
    }

    pub(super) fn render_terminal_search(&self, search: &TermSearch, theme: Theme, cx: &mut Context<Self>) -> gpui::AnyElement {
        use crate::ui::{self, ButtonVariant, Icon};

        let focused = self.focus == Focus::TerminalSearch;
        let status = if search.invalid {
            Some(("正規表現が正しくありません".to_owned(), theme.danger))
        } else {
            (!search.query.is_empty()).then(|| {
                let (current, total) = search.status.unwrap_or((0, 0));
                (format!("{current}/{total}"), theme.fg[1])
            })
        };
        let case_button = ui::compact_button("terminal-search-case", "Aa", ButtonVariant::Ghost, search.options.case_sensitive, true, theme)
            .font_family(crate::theme::font_mono())
            .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                let focus_changed = this.focus != Focus::TerminalSearch;
                this.toggle_terminal_search_option(false);
                this.focus = Focus::TerminalSearch;
                this.ensure_focus(cx).focus(window);
                if focus_changed { cx.notify(); } else { this.notify_terminal(cx); }
            }));
        let regex_button = ui::compact_button("terminal-search-regex", ".*", ButtonVariant::Ghost, search.options.regex, true, theme)
            .font_family(crate::theme::font_mono())
            .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                let focus_changed = this.focus != Focus::TerminalSearch;
                this.toggle_terminal_search_option(true);
                this.focus = Focus::TerminalSearch;
                this.ensure_focus(cx).focus(window);
                if focus_changed { cx.notify(); } else { this.notify_terminal(cx); }
            }));
        let previous = ui::icon_button("terminal-search-prev", Icon::ArrowUp, "前の一致", ButtonVariant::Ghost, false, true, theme)
            .on_click(cx.listener(|this, _: &ClickEvent, _, _| {
                this.step_terminal_search(false);
            }));
        let next = ui::icon_button("terminal-search-next", Icon::ArrowDown, "次の一致", ButtonVariant::Ghost, false, true, theme)
            .on_click(cx.listener(|this, _: &ClickEvent, _, _| {
                this.step_terminal_search(true);
            }));
        ui::popover_surface(theme)
            .id("terminal-search")
            .debug_selector(|| "terminal-search".into())
            .absolute()
            .top(crate::theme::SP_2)
            .right(crate::theme::SP_4)
            .flex()
            .items_center()
            .gap_1()
            .p(crate::theme::SP_1)
            .child(
                ui::input_shell("terminal-search-field", focused, true, theme)
                    .flex()
                    .items_center()
                    .w(px(200.))
                    .h(crate::theme::CONTROL_SM_H)
                    .px(crate::theme::SP_2)
                    .child(super::super::input_field(
                        &self.text_input, InputField::TerminalSearch, &search.query, "検索", cx,
                    ).flex_1().min_w_0())
                    .on_mouse_down(MouseButton::Left, cx.listener(|this, _: &MouseDownEvent, window, cx| {
                        if this.focus != Focus::TerminalSearch {
                            this.focus = Focus::TerminalSearch;
                            this.ensure_focus(cx).focus(window);
                            cx.notify();
                        }
                    })),
            )
            .children(status.map(|(text, color)| {
                div().flex_shrink_0().px_1().text_size(TEXT_XS).text_color(rgb(color)).child(text)
            }))
            .child(case_button)
            .child(regex_button)
            .child(previous)
            .child(next)
            .child(ui::icon_close_button("terminal-search-close", "検索を閉じる", theme)
                .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                    this.close_terminal_search();
                    this.ensure_focus(cx).focus(window);
                    cx.notify();
                })))
            .into_any_element()
    }

    /// 端末に出た URL はブラウザ、パスはプレビューで開く。
    pub(super) fn open_terminal_link(&mut self, link: TerminalLink) {
        let result = match link {
            TerminalLink::Url(url) => {
                self.open_external_url(url);
                Ok(())
            }
            TerminalLink::Path { path, line } => {
                let (cwd, location) = match self.terminal_tab_project() {
                    Ok(Some(ProjectTarget::Local(project))) => (Some(project.cwd), project.location),
                    _ => (None, Location::Native),
                };
                self.leave_fullscreen_terminal();
                self.open_transcript_file(&path, line, cwd.as_deref(), &location)
            }
        };
        self.last_error = result.err();
    }

    /// 落としたファイルや画像のパスを、動いているプログラムへ入力する。
    pub(super) fn drop_into_terminal(&mut self, id: usize, paths: &[std::path::PathBuf]) {
        if self.terminal_remote() {
            self.last_error = Some("つないだ PC のターミナルにはファイルを渡せませんでした".into());
            return;
        }
        let Some(tab) = self.terminal_tab_mut(id) else { return };
        let text = paths.iter().map(|path| terminal_path_text(path, tab.wsl)).collect::<Vec<_>>().join(" ");
        if !text.is_empty() {
            tab.worker.send(Command::Paste(text));
        }
        self.focus_terminal_pane(id);
    }

    /// 貼り付け。文字があれば文字を、画像だけなら保存してパスを入力する。
    pub(in crate::root) fn paste_terminal_clipboard(&mut self, cx: &mut Context<Self>) {
        let Some(item) = cx.read_from_clipboard() else { return };
        if let Some(text) = item.text() {
            self.paste_project_terminal(text);
            return;
        }
        let Some((id, wsl)) = self.visible_project_terminal().map(|(_, tab)| (tab.id, tab.wsl)) else { return };
        let home = self.term_base.clone().unwrap_or_else(hisyocode_core::sys::home_dir);
        let image = item.into_entries().find_map(|entry| match entry {
            gpui::ClipboardEntry::Image(image) => Some(image),
            _ => None,
        });
        let Some(image) = image else { return };
        if self.terminal_remote() {
            self.last_error = Some("つないだ PC のターミナルにはファイルを渡せませんでした".into());
            return;
        }
        cx.spawn(async move |this, cx| {
            let saved = cx.background_spawn(async move {
                crate::composer::Attachment::save_image(&home, image.format, image.bytes, true)
            }).await;
            let _ = this.update(cx, |root, cx| {
                match saved {
                    Ok(attachment) => {
                        if let Some(tab) = root.terminal_tab_mut(id) {
                            tab.worker.send(Command::Paste(terminal_path_text(&attachment.path, wsl)));
                        }
                    }
                    Err(error) => root.last_error = Some(error),
                }
                cx.notify();
            });
        }).detach();
    }
}
