//! Detached Pop-out window hosting the right-panel sidebar region and independent `CodeReaderStore`.

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use gpui::prelude::*;
use gpui::{
    AnyView, AnyWindowHandle, App, Bounds, ClickEvent, Context, Entity, EntityId, FocusHandle,
    KeyDownEvent, MouseButton, MouseDownEvent, MouseMoveEvent, Pixels, Render, Subscription,
    TitlebarOptions, WeakEntity, Window, WindowBounds, WindowHandle, WindowOptions, div, point, px,
    rgb, size,
};
use hisyocode_core::ui_prefs::{PopoutPrefs, WindowBoundsPref};

use crate::theme::{self, Theme};
use crate::ui::{self, ButtonVariant, Icon};
use crate::webview::{WebViewHost, preview_protocol};

use super::super::input_keys::keystroke_label;
use super::super::{PanelTab, RootView};
use super::code_reader::{ActiveLocationSlot, CodeReaderStore, SplitAxis};

const SIDEBAR_MIN_W: f32 = 180.;
const SIDEBAR_MAX_W: f32 = 640.;
const SIDEBAR_DIVIDER_PX: f32 = 5.;
const DEFAULT_WIDTH: f32 = 1100.;
const DEFAULT_HEIGHT: f32 = 760.;

fn clamp_sidebar_width(width: f32) -> f32 {
    if width.is_finite() {
        width.clamp(SIDEBAR_MIN_W, SIDEBAR_MAX_W)
    } else {
        300.
    }
}

fn initial_window_bounds(pref: Option<WindowBoundsPref>, cx: &App) -> WindowBounds {
    if let Some(pref) = pref {
        if pref.x.is_finite()
            && pref.y.is_finite()
            && pref.width.is_finite()
            && pref.height.is_finite()
        {
            return WindowBounds::Windowed(Bounds::new(
                point(px(pref.x), px(pref.y)),
                size(px(pref.width.max(640.)), px(pref.height.max(420.))),
            ));
        }
    }
    WindowBounds::Windowed(Bounds::centered(
        None,
        size(px(DEFAULT_WIDTH), px(DEFAULT_HEIGHT)),
        cx,
    ))
}

fn capture_window_bounds(window: &Window) -> WindowBoundsPref {
    let bounds = window.bounds();
    WindowBoundsPref {
        x: f32::from(bounds.origin.x),
        y: f32::from(bounds.origin.y),
        width: f32::from(bounds.size.width),
        height: f32::from(bounds.size.height),
        display_id: None,
    }
}

/// Cached sidebar region isolating `RootView` reads from `PopoutPanelView::render`.
pub(in crate::root) struct PopoutSidebarRegion {
    root: WeakEntity<RootView>,
    width: f32,
    ready: bool,
}

impl PopoutSidebarRegion {
    fn new(root: WeakEntity<RootView>, width: f32) -> Self {
        Self {
            root,
            width,
            ready: false,
        }
    }
}

impl Render for PopoutSidebarRegion {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // `App::open_window` draws synchronously while `RootView` is still borrowed.
        if !self.ready {
            return gpui::Empty.into_any_element();
        }
        let Some(root) = self.root.upgrade() else {
            return gpui::Empty.into_any_element();
        };
        let width = self.width;
        let weak_root = self.root.clone();
        root.update(cx, |root, cx| {
            let popout_focus = root.ensure_popout_focus(cx);
            if window.is_window_active() {
                root.sync_text_input(window, cx);
            }
            let content = root.rendered_right_panel_tab().map_or_else(
                || gpui::Empty.into_any_element(),
                |tab| root.render_right_panel(tab, width, window, cx),
            );
            div()
                .id("popout-sidebar-region")
                .debug_selector(|| "popout-sidebar-region".into())
                .track_focus(&popout_focus)
                .flex()
                .flex_col()
                .w(px(width))
                .h_full()
                .min_w_0()
                .min_h_0()
                .flex_shrink_0()
                .on_key_down(move |event: &KeyDownEvent, window, cx| {
                    let Some(root) = weak_root.upgrade() else {
                        return;
                    };
                    let stroke = keystroke_label(&event.keystroke);
                    let _ = root.update(cx, |root, cx| {
                        let input = root.platform_input_target(window);
                        if let Some(result) = (stroke != "backspace")
                            .then(|| root.project_files_key(&stroke))
                            .flatten()
                        {
                            root.last_error = result.err();
                            root.sync_file_preview(cx);
                            root.notify_right_panel(cx);
                            cx.stop_propagation();
                        } else if root.on_text_edit_key(&stroke, window, cx) {
                            root.notify_text_input(input, cx);
                            cx.stop_propagation();
                        } else if let Some(result) = root.preview_field_key(&stroke) {
                            root.last_error = result.err();
                            root.sync_file_preview(cx);
                            root.notify_right_panel(cx);
                            cx.stop_propagation();
                        }
                    });
                })
                .child(content)
                .into_any_element()
        })
    }
}

/// Detached window view.
/// IMPORTANT: `render` MUST NEVER read or upgrade `self.root` so main-window AI streams
/// do not dirty the pop-out frame. All `RootView` reads live inside `PopoutSidebarRegion`.
pub(in crate::root) struct PopoutPanelView {
    root: WeakEntity<RootView>,
    pub(in crate::root) reader: Entity<CodeReaderStore>,
    pub(in crate::root) sidebar_entity: Entity<PopoutSidebarRegion>,
    pub(in crate::root) focus_handle: FocusHandle,
    sidebar: AnyView,
    pub(in crate::root) sidebar_open: bool,
    /// Mirror of `sidebar_open` readable by `RootView` without a `cx` (see `popout_sidebar_id`).
    sidebar_visible: Rc<Cell<bool>>,
    pub(in crate::root) sidebar_width: f32,
    sidebar_drag: Option<(Pixels, f32)>,
}

impl PopoutPanelView {
    fn new(
        root: WeakEntity<RootView>,
        reader: Entity<CodeReaderStore>,
        sidebar_entity: Entity<PopoutSidebarRegion>,
        focus_handle: FocusHandle,
        sidebar_width: f32,
        sidebar_visible: Rc<Cell<bool>>,
    ) -> Self {
        let sidebar_width = clamp_sidebar_width(sidebar_width);
        let sidebar = Self::wrap_sidebar(&sidebar_entity, sidebar_width);
        sidebar_visible.set(true);
        Self {
            root,
            reader,
            sidebar_entity,
            focus_handle,
            sidebar,
            sidebar_open: true,
            sidebar_visible,
            sidebar_width,
            sidebar_drag: None,
        }
    }

    fn wrap_sidebar(entity: &Entity<PopoutSidebarRegion>, width: f32) -> AnyView {
        AnyView::from(entity.clone())
            .cached(div().w(px(width)).h_full().flex_shrink_0().style().clone())
    }

    fn set_sidebar_width(&mut self, width: f32, cx: &mut Context<Self>) {
        let clamped = clamp_sidebar_width(width);
        if (self.sidebar_width - clamped).abs() < f32::EPSILON {
            return;
        }
        self.sidebar_width = clamped;
        self.sidebar_entity.update(cx, |sidebar, cx| {
            sidebar.width = clamped;
            cx.notify();
        });
        self.sidebar = Self::wrap_sidebar(&self.sidebar_entity, clamped);
        cx.notify();
    }

    fn persist_sidebar_width(&self, cx: &mut Context<Self>) {
        let width = self.sidebar_width.round() as u32;
        let weak_root = self.root.clone();
        cx.defer(move |cx| {
            let _ = weak_root.update(cx, |root, _| {
                root.fill.prefs.popout.sidebar_width = width;
                root.save_right_panel();
            });
        });
    }

    fn toggle_sidebar(&mut self, cx: &mut Context<Self>) {
        self.sidebar_open = !self.sidebar_open;
        self.sidebar_visible.set(self.sidebar_open);
        if self.sidebar_open {
            // Main-window updates were not forwarded while hidden: refresh once on reopen.
            self.sidebar_entity.update(cx, |_, cx| cx.notify());
        } else {
            let weak_root = self.root.clone();
            cx.defer(move |cx| {
                let _ = weak_root.update(cx, |root, _| {
                    if WebViewHost::supports_embedded() {
                        root.plugins.webview.borrow_mut().hide_all();
                    }
                });
            });
        }
        cx.notify();
    }

    fn request_dock(&self, cx: &mut Context<Self>) {
        let weak_root = self.root.clone();
        cx.defer(move |cx| {
            let _ = weak_root.update(cx, |root, cx| {
                root.dock_popout_panel(cx);
            });
        });
    }

    fn handle_shortcut(&self, stroke: &str, cx: &mut Context<Self>) -> bool {
        let Some(root) = self.root.upgrade() else {
            return false;
        };
        // Read-only lookup inside key handler; `render` never touches `RootView`.
        let Some(command) = root.read(cx).lookup_key(stroke) else {
            return false;
        };
        match command.as_str() {
            "panel.popout" => {
                self.request_dock(cx);
                true
            }
            "panel.lsp" => {
                let weak_root = self.root.clone();
                cx.defer(move |cx| {
                    let _ = weak_root.update(cx, |root, cx| {
                        root.show_lsp_panel();
                        root.notify_right_panel(cx);
                        cx.notify();
                    });
                });
                true
            }
            "lsp.restart" => {
                let weak_root = self.root.clone();
                cx.defer(move |cx| {
                    let _ = weak_root.update(cx, |root, cx| {
                        root.restart_active_or_project_lsp(cx);
                    });
                });
                true
            }
            "lsp.stopAll" => {
                let weak_root = self.root.clone();
                cx.defer(move |cx| {
                    let _ = weak_root.update(cx, |root, cx| {
                        root.stop_all_lsp_servers(cx);
                    });
                });
                true
            }
            "reader.splitRight" => {
                self.reader.update(cx, |store, cx| {
                    store.split_right(cx);
                });
                true
            }
            "reader.closeSplit" => {
                self.reader.update(cx, |store, cx| {
                    store.close_split(cx);
                });
                true
            }
            "reader.gotoDefinition" => {
                self.reader.update(cx, |store, cx| {
                    store.goto_definition(store.active_pane, false, cx);
                });
                true
            }
            "reader.openDefinitionSplit" => {
                self.reader.update(cx, |store, cx| {
                    store.goto_definition(store.active_pane, true, cx);
                });
                true
            }
            "reader.findReferences" => {
                self.reader.update(cx, |store, cx| {
                    store.find_references(store.active_pane, cx);
                });
                true
            }
            "reader.hover" => {
                self.reader.update(cx, |store, cx| {
                    store.request_hover(store.active_pane, cx);
                });
                true
            }
            "reader.symbols" => {
                self.reader.update(cx, |store, cx| {
                    store.open_symbols(store.active_pane, cx);
                });
                true
            }
            "reader.back" => {
                self.reader.update(cx, |store, cx| {
                    store.go_back(store.active_pane, cx);
                });
                true
            }
            "reader.forward" => {
                self.reader.update(cx, |store, cx| {
                    store.go_forward(store.active_pane, cx);
                });
                true
            }
            "file.openEditor" => {
                self.reader.update(cx, |store, cx| {
                    store.open_pane_in_editor(store.active_pane, cx);
                });
                true
            }
            _ => false,
        }
    }
}

impl Render for PopoutPanelView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = Theme::current();
        let sidebar_open = self.sidebar_open;
        let sidebar_width = self.sidebar_width;

        let topbar = div()
            .id("popout-topbar")
            .debug_selector(|| "popout-topbar".into())
            .flex()
            .items_center()
            .justify_between()
            .flex_shrink_0()
            .h(theme::TOPBAR_H)
            .px(theme::SP_2)
            .gap(theme::SP_2)
            .bg(rgb(theme.card))
            .border_b_1()
            .border_color(rgb(theme.line))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(theme::SP_1)
                    .child(
                        ui::icon_button(
                            "popout-toggle-sidebar",
                            Icon::PanelRight,
                            if sidebar_open {
                                "左列を閉じる"
                            } else {
                                "左列を開く"
                            },
                            ButtonVariant::Ghost,
                            sidebar_open,
                            true,
                            theme,
                        )
                        .debug_selector(|| "popout-toggle-sidebar".into())
                        .on_click(cx.listener(|view, _: &ClickEvent, _, cx| {
                            view.toggle_sidebar(cx);
                        })),
                    )
                    .child(
                        theme::single_line("コードリーダー")
                            .text_size(theme::TEXT_SM)
                            .text_color(rgb(theme.fg[1])),
                    ),
            )
            .child(
                ui::compact_button(
                    "popout-dock-back",
                    "メイン窓に戻す",
                    ButtonVariant::Secondary,
                    false,
                    true,
                    theme,
                )
                .debug_selector(|| "popout-dock-back".into())
                .on_click(cx.listener(|view, _: &ClickEvent, _, cx| {
                    view.request_dock(cx);
                })),
            );

        let body = div()
            .flex()
            .flex_row()
            .flex_1()
            .w_full()
            .min_w_0()
            .min_h_0()
            .overflow_hidden()
            .when(sidebar_open, |row| {
                row.child(self.sidebar.clone()).child(
                    div()
                        .id("popout-sidebar-resize")
                        .debug_selector(|| "popout-sidebar-resize".into())
                        .w(px(SIDEBAR_DIVIDER_PX))
                        .h_full()
                        .flex_shrink_0()
                        .flex()
                        .justify_center()
                        .cursor(gpui::CursorStyle::ResizeLeftRight)
                        .hover(|el| el.bg(rgb(theme.line_strong)))
                        .child(div().w(px(1.)).h_full().bg(rgb(theme.line)))
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(move |view, event: &MouseDownEvent, _, cx| {
                                view.sidebar_drag = Some((event.position.x, sidebar_width));
                                cx.stop_propagation();
                            }),
                        ),
                )
            })
            .child(self.reader.clone());

        div()
            .id("popout-panel-root")
            .debug_selector(|| "popout-panel-root".into())
            .track_focus(&self.focus_handle)
            .flex()
            .flex_col()
            .size_full()
            .bg(rgb(theme.bg[1]))
            .text_color(rgb(theme.fg[0]))
            .text_size(theme::TEXT_SM)
            .when_some(theme::font_sans(), |root, font| root.font_family(font))
            .on_key_down(cx.listener(|view, event: &KeyDownEvent, _, cx| {
                let stroke = keystroke_label(&event.keystroke);
                if view.handle_shortcut(&stroke, cx) {
                    cx.stop_propagation();
                }
            }))
            .on_mouse_move(cx.listener(|view, event: &MouseMoveEvent, _, cx| {
                if let Some((start_x, start_w)) = view.sidebar_drag {
                    if !event.dragging() {
                        view.sidebar_drag = None;
                        view.persist_sidebar_width(cx);
                        return;
                    }
                    view.set_sidebar_width(start_w + f32::from(event.position.x - start_x), cx);
                }
            }))
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|view, _, _, cx| {
                    if view.sidebar_drag.take().is_some() {
                        view.persist_sidebar_width(cx);
                    }
                }),
            )
            .on_mouse_up_out(
                MouseButton::Left,
                cx.listener(|view, _, _, cx| {
                    if view.sidebar_drag.take().is_some() {
                        view.persist_sidebar_width(cx);
                    }
                }),
            )
            .child(topbar)
            .child(body)
    }
}

#[derive(Clone)]
pub(in crate::root) struct PopoutHandle {
    pub(in crate::root) window: WindowHandle<PopoutPanelView>,
    pub(in crate::root) view: Entity<PopoutPanelView>,
    pub(in crate::root) sidebar: Entity<PopoutSidebarRegion>,
    pub(in crate::root) reader: Entity<CodeReaderStore>,
    sidebar_visible: Rc<Cell<bool>>,
}

#[derive(Default)]
pub(in crate::root) struct PopoutState {
    pub(in crate::root) active: Option<PopoutHandle>,
    pub(in crate::root) focus_handle: Option<FocusHandle>,
    pub(in crate::root) main_window: Option<AnyWindowHandle>,
    pub(in crate::root) reader_store: Option<Entity<CodeReaderStore>>,
    pub(in crate::root) active_location: ActiveLocationSlot,
    pub(in crate::root) toggle_pending: bool,
    pub(in crate::root) pending_reader_command: Option<&'static str>,
    main_closed: Option<Subscription>,
    docking: bool,
}

impl PopoutState {
    /// Sidebar region to notify, only while the pop-out's left column is shown.
    pub(in crate::root) fn sidebar_id(&self) -> Option<EntityId> {
        self.active
            .as_ref()
            .filter(|handle| handle.sidebar_visible.get())
            .map(|handle| handle.sidebar.entity_id())
    }
}

impl RootView {
    pub(in crate::root) fn popout_open(&self) -> bool {
        self.right_panel.popout.active.is_some()
    }

    pub(in crate::root) fn popout_is_active(&self, cx: &App) -> bool {
        self.right_panel
            .popout
            .active
            .as_ref()
            .is_some_and(|handle| {
                let any: AnyWindowHandle = handle.window.into();
                cx.active_window() == Some(any)
            })
    }

    pub(in crate::root) fn is_any_window_active(&self, window: &Window, cx: &App) -> bool {
        window.is_window_active() || self.popout_is_active(cx)
    }

    pub(in crate::root) fn popout_sidebar_visible(&self, cx: &App) -> bool {
        self.right_panel
            .popout
            .active
            .as_ref()
            .is_some_and(|handle| handle.view.read(cx).sidebar_open)
    }

    pub(in crate::root) fn popout_sidebar_id(&self) -> Option<EntityId> {
        self.right_panel.popout.sidebar_id()
    }

    pub(in crate::root) fn ensure_popout_focus(&mut self, cx: &mut Context<Self>) -> FocusHandle {
        self.right_panel
            .popout
            .focus_handle
            .get_or_insert_with(|| cx.focus_handle())
            .clone()
    }

    pub(in crate::root) fn ensure_focus_for_window(
        &mut self,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> FocusHandle {
        let is_popout = self
            .right_panel
            .popout
            .active
            .as_ref()
            .is_some_and(|handle| {
                let any: AnyWindowHandle = handle.window.into();
                any == window.window_handle()
            });
        if is_popout {
            self.ensure_popout_focus(cx)
        } else {
            self.ensure_focus(cx)
        }
    }

    pub(in crate::root) fn focused_input_handle(&self, window: &Window) -> Option<&FocusHandle> {
        if let Some(handle) = self.focus_handle.as_ref().filter(|f| f.is_focused(window)) {
            return Some(handle);
        }
        self.right_panel
            .popout
            .focus_handle
            .as_ref()
            .filter(|f| f.is_focused(window))
    }

    pub(crate) fn request_reader_command(&mut self, command: &str) {
        self.right_panel.popout.pending_reader_command = match command {
            "reader.splitRight" => Some("reader.splitRight"),
            "reader.closeSplit" => Some("reader.closeSplit"),
            "reader.gotoDefinition" => Some("reader.gotoDefinition"),
            "reader.openDefinitionSplit" => Some("reader.openDefinitionSplit"),
            "reader.findReferences" => Some("reader.findReferences"),
            "reader.hover" => Some("reader.hover"),
            "reader.symbols" => Some("reader.symbols"),
            "reader.back" => Some("reader.back"),
            "reader.forward" => Some("reader.forward"),
            _ => None,
        };
    }

    pub(in crate::root) fn run_popout_requests(
        &mut self,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        self.right_panel.popout.main_window = Some(window.window_handle());
        if std::mem::take(&mut self.right_panel.popout.toggle_pending) {
            let owner = cx.weak_entity();
            cx.defer(move |cx| {
                let _ = owner.update(cx, |root, cx| {
                    root.last_error = root.toggle_popout_panel(cx).err();
                });
            });
        }
        if let Some(command) = self.right_panel.popout.pending_reader_command.take() {
            let owner = cx.weak_entity();
            cx.defer(move |cx| {
                let _ = owner.update(cx, |root, cx| {
                    if command == "reader.closeSplit" && !root.popout_open() {
                        if let Some(store) = root.right_panel.popout.reader_store.clone() {
                            store.update(cx, |s, cx| s.close_split(cx));
                        }
                        return;
                    }
                    let reader = match root.open_popout_panel(cx) {
                        Ok(reader) => reader,
                        Err(err) => {
                            root.last_error = Some(err);
                            return;
                        }
                    };
                    reader.update(cx, |store, cx| {
                        let pane = store.active_pane;
                        match command {
                            "reader.splitRight" => {
                                store.split_right(cx);
                            }
                            "reader.closeSplit" => {
                                store.close_split(cx);
                            }
                            "reader.gotoDefinition" => {
                                store.goto_definition(pane, false, cx);
                            }
                            "reader.openDefinitionSplit" => {
                                store.goto_definition(pane, true, cx);
                            }
                            "reader.findReferences" => {
                                store.find_references(pane, cx);
                            }
                            "reader.hover" => {
                                store.request_hover(pane, cx);
                            }
                            "reader.symbols" => {
                                store.open_symbols(pane, cx);
                            }
                            "reader.back" => {
                                store.go_back(pane, cx);
                            }
                            "reader.forward" => {
                                store.go_forward(pane, cx);
                            }
                            _ => {}
                        }
                    });
                });
            });
        }
    }

    pub(in crate::root) fn toggle_popout_panel(
        &mut self,
        cx: &mut Context<Self>,
    ) -> Result<(), String> {
        if self.popout_open() {
            self.dock_popout_panel(cx);
            Ok(())
        } else {
            self.open_popout_panel(cx).map(drop)
        }
    }

    pub(in crate::root) fn open_popout_panel(
        &mut self,
        cx: &mut Context<Self>,
    ) -> Result<Entity<CodeReaderStore>, String> {
        if let Some(handle) = &self.right_panel.popout.active {
            let window = handle.window;
            let reader = handle.reader.clone();
            cx.defer(move |cx| {
                let _ = window.update(cx, |_, window, _| window.activate_window());
            });
            return Ok(reader);
        }

        if !self.fill.prefs.right_panel.open {
            self.fill.prefs.right_panel.open = true;
            self.save_right_panel();
        }

        let prefs: PopoutPrefs = self.fill.prefs.popout;
        let weak_root = cx.weak_entity();
        let active_location: ActiveLocationSlot = Rc::new(RefCell::new(None));
        self.right_panel.popout.active_location = active_location.clone();

        let (exported_tabs, exported_active) = self.export_active_scope_to_reader();
        let reader = match self.right_panel.popout.reader_store.take() {
            Some(existing) => {
                existing.update(cx, |store, cx| {
                    store.active_location = active_location.clone();
                    if !exported_tabs.is_empty() {
                        store.copy_from_file_tabs(exported_tabs, exported_active, cx);
                    } else {
                        store.sync_active_location();
                        store.ensure_active_highlights(cx);
                    }
                    store.refill_empty_secondary();
                });
                existing
            }
            None => cx.new(|cx| {
                let mut store =
                    CodeReaderStore::new(prefs.split_axis.into(), prefs.clamped_split_ratio());
                store.active_location = active_location.clone();
                if !exported_tabs.is_empty() {
                    store.copy_from_file_tabs(exported_tabs, exported_active, cx);
                }
                if prefs.split_open {
                    store.restore_split_from_prefs(
                        true,
                        prefs.split_axis.into(),
                        prefs.clamped_split_ratio(),
                        cx,
                    );
                }
                store
            }),
        };

        // Wire callbacks without storing `Entity<RootView>` inside `CodeReaderStore`.
        let lsp_ctx = self.lsp_query_context();
        let on_open_lsp_panel = self.open_lsp_panel_callback(cx);
        let on_approve_project_command = self.approve_project_command_callback(cx);
        let lsp_badges = self.right_panel.lsp.badge_map();
        let send_root = weak_root.clone();
        let layout_root = weak_root.clone();
        let editor_root = weak_root.clone();
        let installed_root = weak_root.clone();
        reader.update(cx, |store, cx| {
            store.set_lsp_context(lsp_ctx);
            store.on_open_lsp_panel = Some(on_open_lsp_panel);
            store.on_lsp_installed = Some(Rc::new(move |cx| {
                let _ = installed_root.update(cx, |root, cx| {
                    root.force_refresh_lsp_panel(cx);
                });
            }));
            store.on_approve_project_command = Some(on_approve_project_command);
            store.set_lsp_badges(lsp_badges, cx);
            store.on_send_context = Some(Rc::new(move |chip, cx| {
                let _ = send_root.update(cx, |root, cx| {
                    if !root.composer.draft.is_empty() {
                        root.composer.draft.push_str("\n\n");
                    }
                    root.composer.draft.push_str(&chip);
                    root.reset_composer_input();
                    root.notify_composer(cx);
                });
            }));
            store.on_layout_change = Some(Rc::new(move |split_open, axis, ratio, cx| {
                let _ = layout_root.update(cx, |root, _| {
                    root.fill.prefs.popout.split_open = split_open;
                    root.fill.prefs.popout.split_axis = axis.into();
                    root.fill.prefs.popout.split_ratio =
                        hisyocode_core::ui_prefs::clamp_split_ratio(ratio);
                    root.save_right_panel();
                });
            }));
            store.on_open_editor = Some(Rc::new(move |path, line, col, cx| {
                let _ = editor_root.update(cx, |root, _| {
                    let result = hisyocode_core::text::file_view::open_in_editor_at(
                        &path,
                        line,
                        col,
                        &root.fill.prefs.editor,
                    );
                    match result {
                        Ok(note) => root.fill.note(note),
                        Err(err) => root.last_error = Some(err),
                    }
                });
            }));
        });

        let sidebar_width = clamp_sidebar_width(prefs.sidebar_width as f32);
        let sidebar_entity = cx.new(|_| PopoutSidebarRegion::new(weak_root.clone(), sidebar_width));
        let sidebar_visible = Rc::new(Cell::new(true));
        let view = cx.new(|cx| {
            PopoutPanelView::new(
                weak_root.clone(),
                reader.clone(),
                sidebar_entity.clone(),
                cx.focus_handle(),
                sidebar_width,
                sidebar_visible.clone(),
            )
        });

        let options = WindowOptions {
            window_bounds: Some(initial_window_bounds(prefs.bounds, cx)),
            window_min_size: Some(size(px(640.), px(420.))),
            titlebar: Some(TitlebarOptions {
                title: Some(format!("{} — コードリーダー", hisyocode_core::app_name()).into()),
                ..Default::default()
            }),
            ..Default::default()
        };

        let remount_browser = (self.panel_tab() == Some(PanelTab::Browser))
            .then(|| self.right_panel.preview.current_page_url().map(str::to_owned))
            .flatten();
        if remount_browser.is_some() && WebViewHost::supports_embedded() {
            self.plugins.webview.borrow_mut().remove(preview_protocol::ID);
            self.right_panel.preview.clear_selection();
        }

        let handle = cx
            .open_window(options, {
                let view = view.clone();
                let close_root = weak_root.clone();
                let activate_webview = self.plugins.webview.clone();
                let activate_root = weak_root.clone();
                let activate_lsp = self.right_panel.lsp.backend.clone();
                move |window, cx| {
                    window.on_window_should_close(cx, move |window, cx| {
                        let bounds = capture_window_bounds(window);
                        let _ = close_root.update(cx, |root, cx| {
                            root.fill.prefs.popout.bounds = Some(bounds);
                            root.dock_popout_panel_inner(false, cx);
                        });
                        true
                    });
                    view.update(cx, |v, cx| {
                        v.focus_handle.focus(window);
                        cx.observe_window_activation(window, move |_, window, cx| {
                            if window.is_window_active() {
                                WebViewHost::schedule(
                                    &activate_webview,
                                    activate_root.clone(),
                                    window,
                                    cx,
                                );
                                // Activation changes nothing this view renders; the WebView is
                                // repositioned by the scheduled host task above.
                                activate_lsp.refresh_open_files_mtime(cx);
                            }
                        })
                        .detach();
                    });
                    view
                }
            })
            .map_err(|error| format!("別ウィンドウを開けませんでした: {error}"))?;

        let main = self.right_panel.popout.main_window;
        if let Some(main) = main {
            let owner = cx.entity();
            let sub = cx.on_window_closed(move |cx| {
                if !cx.windows().contains(&main) {
                    let owner = owner.clone();
                    cx.defer(move |cx| {
                        owner.update(cx, |root, cx| root.close_popout_window_on_main_close(cx));
                    });
                }
            });
            self.right_panel.popout.main_closed = Some(sub);
        }

        self.right_panel.popout.active = Some(PopoutHandle {
            window: handle,
            view,
            sidebar: sidebar_entity.clone(),
            reader: reader.clone(),
            sidebar_visible,
        });

        let sidebar_to_ready = sidebar_entity.clone();
        cx.defer(move |cx| {
            sidebar_to_ready.update(cx, |sidebar, cx| {
                sidebar.ready = true;
                cx.notify();
            });
        });

        if let Some(url) = remount_browser.filter(|_| WebViewHost::supports_embedded()) {
            let weak_root = weak_root.clone();
            let sidebar_id = sidebar_entity.entity_id();
            cx.defer(move |cx| {
                let _ = weak_root.update(cx, |root, cx| {
                    root.plugins
                        .webview
                        .borrow_mut()
                        .open_preview(&url, root.label("開発プレビュー"), false);
                    gpui::App::notify(cx, sidebar_id);
                });
            });
        }

        cx.notify();
        Ok(reader)
    }

    pub(in crate::root) fn dock_popout_panel(&mut self, cx: &mut Context<Self>) {
        self.dock_popout_panel_inner(true, cx);
    }

    fn dock_popout_panel_inner(&mut self, remove_window: bool, cx: &mut Context<Self>) {
        if std::mem::replace(&mut self.right_panel.popout.docking, true) {
            return;
        }
        let Some(handle) = self.right_panel.popout.active.take() else {
            self.right_panel.popout.docking = false;
            return;
        };
        self.right_panel.popout.main_closed = None;

        if cx.windows().contains(&handle.window.into()) {
            if let Ok(bounds) = handle.window.update(cx, |_, window, _| capture_window_bounds(window)) {
                self.fill.prefs.popout.bounds = Some(bounds);
            }
        }
        let sidebar_width = handle.view.read(cx).sidebar_width.round() as u32;
        self.fill.prefs.popout.sidebar_width = sidebar_width;

        let (split_open, split_axis, split_ratio, tabs, active) = handle.reader.read_with(cx, |store, _| {
            let (split_open, axis, ratio) = match store.layout {
                super::code_reader::ReaderLayout::Single(_) => (
                    false,
                    store.preferred_split_axis,
                    store.preferred_split_ratio,
                ),
                super::code_reader::ReaderLayout::Split { axis, ratio, .. } => (true, axis, ratio),
            };
            let pane = store.primary_pane();
            (split_open, axis, ratio, pane.tabs.clone(), pane.active)
        });

        self.fill.prefs.popout.split_open = split_open;
        self.fill.prefs.popout.split_axis = split_axis.into();
        self.fill.prefs.popout.split_ratio =
            hisyocode_core::ui_prefs::clamp_split_ratio(split_ratio);
        self.save_right_panel();

        // Keep the reader store (split layout and jump history) for the next pop-out, but drop
        // its tab copies: the main window now owns the tabs and `prefs.popout` the split state.
        handle.reader.update(cx, |store, _| store.release_tabs_after_dock());
        self.right_panel.popout.reader_store = Some(handle.reader.clone());
        self.import_tabs_from_reader(tabs, active, cx);

        let remount_browser = (self.panel_tab() == Some(PanelTab::Browser))
            .then(|| self.right_panel.preview.current_page_url().map(str::to_owned))
            .flatten();
        if remount_browser.is_some() && WebViewHost::supports_embedded() {
            self.plugins.webview.borrow_mut().remove(preview_protocol::ID);
            self.right_panel.preview.clear_selection();
        }

        if remove_window && cx.windows().contains(&handle.window.into()) {
            let win = handle.window;
            cx.defer(move |cx| {
                let _ = win.update(cx, |_, window, _| window.remove_window());
            });
        }

        if let Some(url) = remount_browser.filter(|_| WebViewHost::supports_embedded()) {
            let weak_root = cx.weak_entity();
            cx.defer(move |cx| {
                let _ = weak_root.update(cx, |root, cx| {
                    root.plugins
                        .webview
                        .borrow_mut()
                        .open_preview(&url, root.label("開発プレビュー"), false);
                    cx.notify();
                });
            });
        }

        self.right_panel.popout.docking = false;
        cx.notify();
    }

    fn close_popout_window_on_main_close(&mut self, cx: &mut Context<Self>) {
        self.right_panel.popout.main_closed = None;
        if let Some(handle) = self.right_panel.popout.active.take() {
            if cx.windows().contains(&handle.window.into()) {
                let _ = handle.window.update(cx, |_, window, _| window.remove_window());
            }
        }
    }
}

#[allow(dead_code)]
fn _assert_split_axis_roundtrip() {
    let _ = SplitAxis::Horizontal;
}
