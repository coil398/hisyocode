use super::*;

impl RootView {
    pub(in crate::root) fn render_project_terminal(
        &self,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let visible = self.visible_project_terminal();
        let Some((panel, tab)) = visible.or_else(|| self.closing_project_terminal()) else {
            return div().into_any_element();
        };
        let theme = Theme::current();
        let fullscreen = self.fullscreen_terminal();
        let fullscreen_height = self.fullscreen_terminal_height(window);
        let widths = self.window_widths(window);
        let drawer_width = px(widths.available - widths.sidebar);
        let project = self.terminal_tab_project().expect("visible terminal");
        let key = project.as_ref().map(ProjectTarget::key);
        let repo = project.as_ref().and_then(|project| self.terminal_repo_label(project));
        let drag_key = key.clone();
        let height = panel.prefs.height.clamp(MIN_HEIGHT, max_height(window));
        let drawer_height = px(height);
        let motion_revision = panel.motion_revision;
        let closing = visible.is_none();
        let visible_ids = panel.visible_ids();
        let menu_open = self.project_terminals.menu.is_some();

        let body = div()
            .id("project-terminal")
            .debug_selector(|| "project-terminal".into())
            .flex()
            .flex_col()
            .flex_shrink_0()
            .min_w_0()
            .w_full()
            .overflow_hidden()
            .when(fullscreen, |body| body.flex_shrink_0().h(fullscreen_height).w(drawer_width))
            .when(!fullscreen, |body| body.h(drawer_height).w(drawer_width))
            .bg(rgb(theme.log))
            .when_some(drag_key.filter(|_| !fullscreen), |body, drag_key| body.child(
                div()
                    .id("terminal-resize")
                    .h(crate::theme::SP_1)
                    .flex_shrink_0()
                    .border_t_1()
                    .border_color(rgb(theme.line_strong))
                    .cursor(CursorStyle::ResizeUpDown)
                    .hover(|bar| bar.bg(rgb(theme.bg[2])))
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, event: &MouseDownEvent, _, _| {
                            this.project_terminals.drag =
                                Some((drag_key.clone(), event.position.y, height));
                        }),
                    ),
            ))
            .child(
                div()
                    .flex()
                    .items_center()
                    .h(CONTROL_H)
                    .flex_shrink_0()
                    .gap_1()
                    .px(crate::theme::SP_3)
                    .border_b_1()
                    .border_color(rgb(theme.line))
                    .children(key.as_ref().and_then(|_| self.render_repo_switch("terminal-repo-switch", cx)))
                    .child({
                        let tabs = crate::ui::tabs("terminal-tabs", theme);
                        tabs.row(panel.tabs.iter().enumerate().map(|(index, tab)| {
                                let title = terminal_tab_title(repo.as_deref(), index, &tab.title);
                                let key = key.clone();
                                let close_key = key.clone();
                                let tab_id = tab.id;
                                let tab_width = crate::theme::TEXT_SM.to_pixels(window.rem_size())
                                    * title.chars().count() as f32
                                    + crate::theme::CONTROL_SM_H.to_pixels(window.rem_size())
                                    + crate::theme::SP_4;
                                let tab = div()
                                    .id(("terminal-tab", tab.id))
                                    .flex()
                                    .items_center()
                                    .flex_shrink_0()
                                    .child(tabs.item(
                                        ("terminal-select", tab.id),
                                        title,
                                        visible_ids.contains(&tab.id),
                                        true,
                                    )
                                            .on_click(cx.listener(
                                                move |this, _: &ClickEvent, window, cx| {
                                                    if let Some(panel) = this
                                                        .project_terminals
                                                        .panel_mut(key.as_deref())
                                                    {
                                                        if panel.tabs.iter().any(|item| item.id == tab_id) {
                                                            let focus_changed = this.focus != Focus::Terminal;
                                                            panel.select(tab_id);
                                                            this.project_terminals.menu = None;
                                                            this.focus = Focus::Terminal;
                                                            this.ensure_focus(cx).focus(window);
                                                            if focus_changed { cx.notify(); } else { this.notify_terminal(cx); }
                                                        }
                                                    }
                                                },
                                            )))
                                    .child(crate::ui::icon_close_button(("terminal-close", tab.id), "タブを閉じる", theme)
                                        .on_click(
                                            cx.listener(move |this, _: &ClickEvent, _, cx| {
                                                if let Some(panel) = this
                                                    .project_terminals
                                                    .panel_mut(close_key.as_deref())
                                                {
                                                    if let Some(index) = panel
                                                        .tabs
                                                        .iter()
                                                        .position(|item| item.id == tab_id)
                                                    {
                                                        let tab = panel.remove(index);
                                                        let empty = !panel.open;
                                                        this.project_terminals.closing.insert(tab.id);
                                                        tab.worker.close();
                                                        if empty {
                                                            if this.fullscreen_terminal() {
                                                                this.leave_fullscreen_terminal();
                                                            } else {
                                                                this.focus_composer();
                                                            }
                                                        }
                                                        this.last_error = None;
                                                        cx.notify();
                                                    }
                                                }
                                            }),
                                        ));
                                if crate::theme::reduce_motion(cx) {
                                    tab.into_any_element()
                                } else {
                                    tab.with_animation(("terminal-tab-entry", tab_id), Animation::new(crate::theme::MOTION_FAST)
                                        .with_easing(crate::theme::ease_out), move |tab, progress| {
                                            tab.max_w(tab_width * progress).opacity(progress).overflow_hidden()
                                        }).into_any_element()
                                }
                            }))
                            .min_w_0()
                            .overflow_x_scroll()
                    })
                    .child(
                        crate::ui::icon_button("terminal-add", crate::ui::Icon::Plus, "タブを追加",
                            crate::ui::ButtonVariant::Ghost, false, true, theme).on_click(
                            cx.listener(|this, _: &ClickEvent, window, cx| {
                                let _ = this.dispatch("terminal.add");
                                this.ensure_focus(cx).focus(window);
                                cx.notify();
                            }),
                        ),
                    )
                    .child(self.render_terminal_menu(menu_open, theme, cx))
                    .child(div().flex_1())
                    .when(!fullscreen, |bar| bar.child(crate::ui::icon_button(
                        "terminal-cite", crate::ui::Icon::Copy, "会話に貼る",
                        crate::ui::ButtonVariant::Ghost, false, true, theme,
                    ).on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                        let _ = this.dispatch("composer.citeTerminal");
                        cx.notify();
                    }))))
                    .child(crate::ui::icon_button(
                        "terminal-maximize", if fullscreen { crate::ui::Icon::Minimize2 } else { crate::ui::Icon::Maximize2 },
                        if fullscreen { "元の表示に戻す" } else { "全画面" },
                        crate::ui::ButtonVariant::Ghost, fullscreen, true, theme,
                    ).on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                        this.last_error = this.toggle_fullscreen_terminal(true).err();
                        this.ensure_focus(cx).focus(window);
                        cx.notify();
                    })))
                    .when(!fullscreen, |bar| bar.child(
                        crate::ui::icon_close_button("terminal-hide", "閉じる", theme)
                            .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                                let _ = this.dispatch("terminal.toggle");
                                cx.notify();
                            })),
                    )),
            )
            .when_some(self.last_error.clone().filter(|_| fullscreen), |body, error| body.child(self.render_terminal_error(error, theme, cx)))
            .child(self.render_terminal_panes(panel, tab.id, window, cx));
        if crate::theme::reduce_motion(cx) {
            body.into_any_element()
        } else {
            div()
                .id(("project-terminal-motion-mask", motion_revision))
                .flex()
                .flex_col()
                .flex_shrink_0()
                .min_w_0()
                .overflow_hidden()
                .when(fullscreen, |mask| mask.flex_1().min_w_0())
                .when(!fullscreen, |mask| mask.w(drawer_width))
                .h(if fullscreen || closing { drawer_height } else { px(0.) })
                .mt(if fullscreen { fullscreen_height - drawer_height } else { px(0.) })
                .child(body)
                .when(closing, |mask| mask.child(div().absolute().inset_0().occlude()))
                .with_animation(("project-terminal-drawer", motion_revision),
                    Animation::new(if closing { crate::theme::MOTION_FAST } else { crate::theme::MOTION_BASE })
                        .with_easing(if closing { crate::theme::ease_exit } else { crate::theme::ease_out }),
                    move |body, progress| {
                    let height = if closing {
                        drawer_height * (1. - progress)
                    } else if fullscreen {
                        drawer_height + (fullscreen_height - drawer_height) * progress
                    } else {
                        drawer_height * progress
                    };
                    let offset = if fullscreen { fullscreen_height * (1. - progress) } else { px(0.) };
                    body.mt(offset).h(height).opacity(if closing { 1. - progress } else { progress })
                }).into_any_element()
        }
    }

    pub(crate) fn render_login_terminal(&self, window: &Window, cx: &mut Context<Self>) -> gpui::AnyElement {
        use crate::theme::{R_MD, SP_2, SP_3, SP_HALF};
        use crate::ui::{self, ButtonVariant, Icon};

        const COPIED_DURATION: std::time::Duration = std::time::Duration::from_secs(2);

        let Some(terminal) = self.active_login_terminal_ref() else {
            return div().into_any_element();
        };
        let theme = Theme::current();
        let id = terminal.id;
        let focused = self.focus == Focus::LoginTerminal;
        let paint_cursor = focused && window.is_window_active();
        let title = if terminal.title.is_empty() { self.label("端末") } else { &terminal.title };
        let hint = if !focused {
            self.label("クリックして入力")
        } else if cfg!(target_os = "macos") {
            self.label("入力中 · Cmd+V で貼り付け")
        } else {
            self.label("入力中 · Ctrl+V で貼り付け")
        };
        let copy_label = if terminal.copied_url_at.is_some_and(|at| at.elapsed() < COPIED_DURATION) {
            self.label("コピーしました")
        } else {
            self.label("URL をコピー")
        };
        let cell = cached_cell_size(&self.project_terminals.cell_size, window);
        let bounds = Rc::new(Cell::new(Bounds::default()));
        let prepaint_bounds = bounds.clone();
        let mouse_down_bounds = bounds.clone();
        let entity = cx.entity();

        div()
            .id("login-terminal-pane")
            .mt_3()
            .w_full()
            .min_w_0()
            .rounded(R_MD)
            .bg(rgb(theme.log))
            .border_1()
            .border_color(rgb(if focused { theme.ring } else { theme.line_strong }))
            .overflow_hidden()
            .flex()
            .flex_col()
            .child(
                div()
                    .h(CONTROL_H)
                    .px(SP_3)
                    .border_b_1()
                    .border_color(rgb(theme.line))
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .child(
                        div().flex().items_center().min_w_0().gap_2()
                            .child(ui::icon(Icon::Terminal, SP_3 + SP_HALF, theme.fg[1]))
                            .child(div().truncate().text_size(TEXT_XS).text_color(rgb(theme.fg[0])).child(title.to_owned()))
                            .child(div().truncate().text_size(TEXT_XS).text_color(rgb(theme.fg[1])).child(hint)),
                    )
                    .child(
                        div().flex().flex_shrink_0().items_center().gap_2()
                            .when_some(terminal.detected_url.clone(), |bar, url| {
                                let browser_url = url.clone();
                                bar.child(ui::compact_button(
                                    "login-terminal-open-url", self.label("ブラウザで開く"), ButtonVariant::Primary, false, true, theme,
                                ).on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                                    if let Err(error) = hisyocode_core::sys::open_url(&browser_url) {
                                        root.last_error = Some(error);
                                        cx.notify();
                                    }
                                })))
                                .child(ui::compact_button(
                                    "login-terminal-copy-url", copy_label, ButtonVariant::Secondary, false, true, theme,
                                ).debug_selector(|| "login-terminal-copy-url".into())
                                .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                                    let Some(terminal) = root.active_login_terminal_mut().filter(|terminal| terminal.id == id) else { return };
                                    let copied = Instant::now();
                                    terminal.copied_url_at = Some(copied);
                                    cx.write_to_clipboard(gpui::ClipboardItem::new_string(url.clone()));
                                    cx.notify();
                                    cx.spawn(async move |this, cx| {
                                        cx.background_executor().timer(COPIED_DURATION).await;
                                        let _ = this.update(cx, |root, cx| {
                                            if let Some(terminal) = root.active_login_terminal_mut().filter(|terminal| {
                                                terminal.id == id && terminal.copied_url_at == Some(copied)
                                            }) {
                                                terminal.copied_url_at = None;
                                                if root.login_terminal_visible() {
                                                    cx.notify();
                                                }
                                            }
                                        });
                                    }).detach();
                                })))
                            })
                            .child(ui::icon_close_button("login-terminal-close", self.label("閉じる"), theme)
                                .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                                    if root.active_login_terminal_ref().is_some_and(|terminal| terminal.id == id) {
                                        root.close_provider_terminal();
                                        cx.notify();
                                    }
                                }))),
                    ),
            )
            .child(
                div().id("login-terminal-grid")
                    .h(px(260.))
                    .px(SP_3)
                    .py(SP_2)
                    .overflow_hidden()
                    .cursor(CursorStyle::IBeam)
                    .on_mouse_down(MouseButton::Left, cx.listener(move |root, event: &MouseDownEvent, window, cx| {
                        let Some(terminal) = root.active_login_terminal_mut().filter(|terminal| terminal.id == id) else { return };
                        let (row, col, right) = mouse_cell(event.position, mouse_down_bounds.get(), cell);
                        if event.modifiers.secondary() {
                            terminal.worker.send(Command::OpenLink(row, col));
                        } else {
                            terminal.selecting = true;
                            terminal.worker.send(Command::Select(row, col, right, false));
                        }
                        if root.focus != Focus::LoginTerminal {
                            root.focus = Focus::LoginTerminal;
                            cx.notify();
                        }
                        root.ensure_focus(cx).focus(window);
                    }))
                    .on_mouse_move(cx.listener(move |root, event: &MouseMoveEvent, _, _| {
                        let Some(terminal) = root.active_login_terminal_mut().filter(|terminal| terminal.id == id) else { return };
                        let (row, col, right) = mouse_cell(event.position, bounds.get(), cell);
                        if terminal.selecting && event.pressed_button == Some(MouseButton::Left) {
                            terminal.worker.send(Command::Select(row, col, right, true));
                        }
                        let hover = (event.modifiers.secondary() && bounds.get().contains(&event.position)).then_some((row, col));
                        if terminal.hover != hover {
                            terminal.hover = hover;
                            terminal.worker.send(Command::Hover(hover));
                        }
                    }))
                    .on_scroll_wheel(cx.listener(move |root, event: &ScrollWheelEvent, _, cx| {
                        let Some(terminal) = root.active_login_terminal_mut().filter(|terminal| terminal.id == id) else { return };
                        let row_height = f32::from(cell.height);
                        terminal.wheel_pixels += f32::from(event.delta.pixel_delta(cell.height).y);
                        let lines = (terminal.wheel_pixels / row_height) as i32;
                        terminal.wheel_pixels -= lines as f32 * row_height;
                        if lines != 0 {
                            terminal.worker.send(Command::Scroll(lines));
                        }
                        cx.stop_propagation();
                    }))
                    .child(
                        div().relative().size_full()
                            .child(canvas(
                                move |bounds, _, _| prepaint_bounds.set(bounds),
                                move |bounds, (), window, cx| {
                                    entity.update(cx, |root, _| {
                                        let pace_by_paint = !root.desktop_services || root.unread.focused;
                                        let Some(terminal) = root.active_login_terminal_mut().filter(|terminal| terminal.id == id) else { return };
                                        let layout = (bounds.size, window.rem_size());
                                        let new_size = (bounds.size.width > px(0.) && terminal.size != Some(layout)).then(|| {
                                            terminal.size = Some(layout);
                                            grid_dimensions(bounds.size, cell)
                                        });
                                        let colors = (theme.fg[0], theme.log);
                                        if new_size.is_some() || terminal.colors != Some(colors) {
                                            terminal.colors = Some(colors);
                                            terminal.worker.send(Command::Layout { colors, size: new_size });
                                        }
                                        paint_grid(&terminal.grid, &mut terminal.paint_cache, theme, paint_cursor, bounds, cell, window);
                                        if std::mem::take(&mut terminal.frame_pending) {
                                            terminal.worker.drew();
                                        }
                                        if pace_by_paint {
                                            terminal.worker.draw();
                                        }
                                    });
                                },
                            ).size_full())
                            .when(focused, |body| {
                                let width = terminal.size.map_or(px(0.), |(size, _)| size.width);
                                body.child(self.terminal_cursor_input(&terminal.grid, width, cell, "login", theme, cx))
                            }),
                    ),
            )
            .into_any_element()
    }

    fn terminal_cursor_input(
        &self, grid: &Grid, width: Pixels, cell: Size<Pixels>, id: &'static str, theme: Theme, cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let cursor_col = grid.style.map_or(0, |style| style.cursor.col);
        let cursor_row = grid.style.map_or(0, |style| style.cursor.row.max(0));
        let composing = self.is_composing();
        let cursor_x = cell.width * cursor_col as f32;
        let left = if composing && width > px(140.) {
            cursor_x.min(width - px(140.))
        } else {
            cursor_x
        };
        div()
            .absolute()
            .left(left)
            .top(cell.height * cursor_row as f32)
            .max_w_full()
            .when(composing, |overlay| {
                overlay
                    .min_w(px(140.))
                    .px_1()
                    .rounded(crate::theme::R_SM)
                    .bg(rgb(theme.card))
                    .border_1()
                    .border_color(rgb(theme.ring))
            })
            .when(!composing, |overlay| overlay.right_0())
            .font_family(terminal_font())
            .text_size(TEXT_XS)
            .line_height(ROW_HEIGHT)
            .child(terminal_input_field(&self.text_input, id, cx))
    }

    fn render_terminal_grid(
        &self,
        tab: &Tab,
        pane_focused: bool,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let theme = Theme::current();
        let cell = cached_cell_size(&self.project_terminals.cell_size, window);
        let tab_id = tab.id;
        let remote_terminal = self.terminal_remote();
        let active = window.is_window_active();
        static LAST_ACTIVE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(true);
        if LAST_ACTIVE.swap(active, std::sync::atomic::Ordering::Relaxed) != active {
            hisyocode_core::dlog::kv("terminal.window_active", &[("active", if active { "true" } else { "false" })]);
        }
        let focused = pane_focused && self.focus == Focus::Terminal && active;
        let bounds = Rc::new(Cell::new(Bounds::default()));
        let prepaint_bounds = bounds.clone();
        let mouse_down_bounds = bounds.clone();
        let mouse_up_bounds = bounds.clone();
        let scroll_bounds = bounds.clone();
        let mouse = tab.grid.style.map_or(TerminalMode::empty(), |style| style.mouse);
        let reporting = mouse.intersects(TerminalMode::MOUSE_MODE);
        let entity = cx.entity();

        div()
            .flex_1()
            .min_h_0()
            .min_w_0()
            .mx(crate::theme::SP_3)
            .mt(crate::theme::SP_2)
            .relative()
            .overflow_hidden()
            .id(("terminal-grid", tab.id))
            .debug_selector(|| "terminal-grid".into())
            .cursor(CursorStyle::IBeam)
            .can_drop(move |value, _, _| !remote_terminal && value.downcast_ref::<gpui::ExternalPaths>().is_some())
            .drag_over::<gpui::ExternalPaths>(move |style, _, _, _| style.border_1().border_color(rgb(theme.ring)))
            .on_drop(cx.listener(move |this, paths: &gpui::ExternalPaths, window, cx| {
                this.drop_into_terminal(tab_id, paths.paths());
                this.focus = Focus::Terminal;
                this.ensure_focus(cx).focus(window);
                cx.notify();
            }))
            .on_any_mouse_down(cx.listener(move |this, event: &MouseDownEvent, window, cx| {
                if this.terminal_tab_mut(tab_id).is_some() {
                    let focus_changed = this.focus != Focus::Terminal;
                    let pane_changed = this.visible_project_terminal().is_some_and(|(_, tab)| tab.id != tab_id);
                    this.focus_terminal_pane(tab_id);
                    let menu_closed = this.project_terminals.menu.take().is_some();
                    let Some(tab) = this.terminal_tab_mut(tab_id) else { return };
                    let (row, col, right) = mouse_cell(event.position, mouse_down_bounds.get(), cell);
                    if event.button == MouseButton::Left && event.modifiers.secondary() && !reporting {
                        tab.worker.send(Command::OpenLink(row, col));
                    } else if reporting {
                        if let Some(button) = mouse_button(event.button) {
                            tab.report_mouse(mouse, button, false, event.modifiers, row, col);
                        }
                    } else if event.button == MouseButton::Left {
                        tab.selecting = true;
                        tab.worker.send(Command::Select(row, col, right, false));
                    }
                    this.focus = Focus::Terminal;
                    this.ensure_focus(cx).focus(window);
                    if focus_changed {
                        cx.notify();
                    } else if pane_changed || menu_closed {
                        this.notify_terminal(cx);
                    }
                }
            }))
            .when(reporting, |grid| grid.capture_any_mouse_up(cx.listener(move |this, event: &gpui::MouseUpEvent, _, _| {
                if let Some(tab) = this.terminal_tab_mut(tab_id) {
                    if let Some(button) = mouse_button(event.button) {
                        let (row, col, _) = mouse_cell(event.position, mouse_up_bounds.get(), cell);
                        tab.report_mouse(mouse, button, true, event.modifiers, row, col);
                    }
                }
            })))
            .on_mouse_move(cx.listener(move |this, event: &MouseMoveEvent, _, _| {
                if let Some(tab) = this.terminal_tab_mut(tab_id) {
                    if mouse.contains(TerminalMode::MOUSE_MOTION)
                        || (mouse.contains(TerminalMode::MOUSE_DRAG) && event.pressed_button.is_some())
                    {
                        let (row, col, _) = mouse_cell(event.position, bounds.get(), cell);
                        let button = event.pressed_button.and_then(mouse_button).unwrap_or(3);
                        tab.report_mouse(mouse, 32 + button, false, event.modifiers, row, col);
                    } else if tab.selecting && event.pressed_button == Some(MouseButton::Left) {
                        let (row, col, right) = mouse_cell(event.position, bounds.get(), cell);
                        tab.worker.send(Command::Select(row, col, right, true));
                    }
                    let hover = (event.modifiers.secondary() && !reporting).then(|| {
                        let (row, col, _) = mouse_cell(event.position, bounds.get(), cell);
                        (row, col)
                    });
                    if tab.hover != hover {
                        tab.hover = hover;
                        tab.worker.send(Command::Hover(hover));
                    }
                }
            }))
            .on_scroll_wheel(cx.listener(move |this, event: &ScrollWheelEvent, _, cx| {
                if let Some(tab) = this.terminal_tab_mut(tab_id) {
                    let row_height = f32::from(cell.height);
                    tab.wheel_pixels += f32::from(event.delta.pixel_delta(cell.height).y);
                    let lines = (tab.wheel_pixels / row_height) as i32;
                    tab.wheel_pixels -= lines as f32 * row_height;
                    if reporting {
                        let (row, col, _) = mouse_cell(event.position, scroll_bounds.get(), cell);
                        for _ in 0..lines.unsigned_abs() {
                            tab.report_mouse(mouse, if lines > 0 { 64 } else { 65 }, false, event.modifiers, row, col);
                        }
                    } else if lines != 0 {
                        tab.worker.send(Command::Scroll(lines));
                    }
                    cx.stop_propagation();
                }
            }))
            .child(canvas(
                {
                    let prepaint_bounds = prepaint_bounds.clone();
                    move |bounds, _, _| prepaint_bounds.set(bounds)
                },
                move |bounds, (), window, cx| {
                    entity.update(cx, |root, _| {
                        let pace_by_paint = !root.desktop_services || root.unread.focused;
                        if let Some(tab) = root.terminal_tab_mut(tab_id) {
                            paint_grid(&tab.grid, &mut tab.paint_cache, theme, focused, bounds, cell, window);
                            if std::mem::take(&mut tab.frame_pending) {
                                tab.worker.drew();
                            }
                            if pace_by_paint {
                                tab.worker.draw();
                            }
                        }
                    });
                },
            ).size_full())
            .when(self.focus == Focus::Terminal && pane_focused, |body| {
                body.child(self.terminal_cursor_input(&tab.grid, prepaint_bounds.get().size.width, cell, "project", theme, cx))
            })
    }

    /// 画面に出ているタブ。二つあるときは区切り線を挟んで並べる。
    fn render_terminal_panes(
        &self,
        panel: &Panel,
        focused_id: usize,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let theme = Theme::current();
        let ids = panel.visible_ids();
        let vertical = ids.len() == 2 && panel.split.as_ref().is_some_and(|split| split.vertical);
        let search = self.project_terminals.search.as_ref().filter(|search| ids.contains(&search.tab_id));
        let mut area = div()
            .flex()
            .flex_1()
            .min_h_0()
            .min_w_0()
            .relative()
            .when(vertical, |area| area.flex_col());
        for (index, id) in ids.iter().enumerate() {
            let Some(tab) = panel.tabs.iter().find(|tab| tab.id == *id) else { continue };
            if index > 0 {
                area = area.child(div().flex_shrink_0().bg(rgb(theme.line)).when(vertical, |bar| bar.h(px(1.)).w_full())
                    .when(!vertical, |bar| bar.w(px(1.)).h_full()));
            }
            area = area.child(
                div()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_h_0()
                    .min_w_0()
                    .child(self.render_terminal_grid(tab, *id == focused_id, window, cx)),
            );
        }
        area.when_some(search, |area, search| area.child(self.render_terminal_search(search, theme, cx)))
            .into_any_element()
    }

    /// 全画面では会話のエラー欄が出ないので、ターミナルの上に同じ形で出す。
    fn render_terminal_error(&self, error: String, theme: Theme, cx: &mut Context<Self>) -> gpui::AnyElement {
        let lang = self.fill.prefs.language;
        let (message, detail) = error.split_once('\n').unwrap_or((error.as_str(), error.as_str()));
        let has_detail = message != detail;
        let expanded = self.expanded_error.as_ref() == Some(&error);
        let key = error.clone();
        div().flex().flex_col().flex_shrink_0().mx(crate::theme::SP_3).mt(crate::theme::SP_2)
            .child(
                crate::ui::error_banner_shell(theme)
                    .id("terminal-error")
                    .child(div().flex_1().min_w_0().child(hisyocode_core::i18n::format_error(lang, message)))
                    .when(has_detail, |banner| banner.child(
                        crate::ui::compact_button("terminal-error-details", hisyocode_core::i18n::ui_label(lang, "詳細"), crate::ui::ButtonVariant::Ghost, expanded, true, theme)
                            .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                                this.expanded_error = (!expanded).then(|| key.clone());
                                cx.notify();
                            })),
                    ))
                    .child(crate::ui::icon_close_button("terminal-error-close", hisyocode_core::i18n::ui_label(lang, "エラーを閉じる"), theme)
                        .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                            this.last_error = None;
                            this.expanded_error = None;
                            cx.notify();
                        }))),
            )
            .when(has_detail && expanded, |banner| banner.child(crate::ui::error_banner_details(hisyocode_core::i18n::format_error(lang, detail), theme)))
            .into_any_element()
    }
}
