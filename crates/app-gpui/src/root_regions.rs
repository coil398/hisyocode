use super::*;
use gpui::{AnyElement, AnyView, Entity, WeakEntity};

#[derive(Clone)]
pub(super) struct WindowRegions {
    pub(super) composer: Entity<WindowRegion>,
    pub(super) transcript: AnyView,
    pub(super) sidebar: Entity<WindowRegion>,
    pub(super) right_panel: Entity<WindowRegion>,
}

pub(super) struct WindowRegion {
    root: WeakEntity<RootView>,
    kind: RegionKind,
}

enum RegionKind {
    Composer,
    Transcript,
    Sidebar,
    RightPanel,
}

impl WindowRegions {
    fn new(cx: &mut Context<RootView>) -> Self {
        let root = cx.weak_entity();
        let mut region = |kind| {
            cx.new(|_| WindowRegion {
                root: root.clone(),
                kind,
            })
        };
        Self {
            composer: region(RegionKind::Composer),
            transcript: AnyView::from(region(RegionKind::Transcript))
                .cached(div().flex_1().w_full().min_w_0().min_h_0().style().clone()),
            sidebar: region(RegionKind::Sidebar),
            right_panel: region(RegionKind::RightPanel),
        }
    }
}

impl Render for WindowRegion {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let Some(root) = self.root.upgrade() else {
            return gpui::Empty.into_any_element();
        };
        let region = cx.entity_id();
        root.update(cx, |root, cx| {
            if let Some(durations) = &root.live_durations {
                durations.retain(|view| view != region);
            }
            match self.kind {
                RegionKind::Composer => root.render_composer_editor(window, cx),
                RegionKind::Transcript => {
                    root.render_detail(px(root.conversation_content_width(&root.window_widths(window))), cx)
                }
                RegionKind::Sidebar => {
                    let _span = ui_diagnostics::span("render.sidebar");
                    if let Some(spinner) = &root.turn_spinner {
                        spinner.clear_sidebar_shimmers();
                    }
                    let layout = root.cached_sidebar_layout();
                    let rem = window.rem_size();
                    let line_height = |font: gpui::Rems| window.text_style().line_height
                        .to_pixels(font.to_pixels(rem).into(), rem);
                    let content_height = line_height(crate::theme::TEXT_SM).max(px(14.));
                    let row_heights = [
                        crate::theme::CONTROL_H.to_pixels(rem)
                            .max(content_height.max(px(24.)) + crate::theme::SP_HALF * 2. + px(2.)),
                        crate::theme::SIDEBAR_ROW_MIN_H.to_pixels(rem)
                            .max(content_height + line_height(crate::theme::TEXT_MICRO) + crate::theme::SP_1 * 2. + px(2.)),
                    ];
                    root.render_list(
                        root.window_widths(window).sidebar,
                        row_heights,
                        window.is_window_active() && !crate::theme::reduce_motion(cx),
                        layout.as_ref(),
                        cx,
                    )
                    .into_any_element()
                }
                RegionKind::RightPanel => {
                    let _span = ui_diagnostics::span("render.right_panel");
                    root.rendered_right_panel_tab().map_or_else(
                        || gpui::Empty.into_any_element(),
                        |tab| {
                            let widths = root.window_widths(window);
                            root.render_right_panel(tab, widths.full_panel, window, cx)
                        },
                    )
                }
            }
        })
    }
}

use hisyocode_core::ui_prefs::ChatWidth;

pub(super) struct WindowWidths {
    pub(super) available: f32,
    pub(super) sidebar: f32,
    pub(super) panel: f32,
    pub(super) full_panel: f32,
    /// 右パネルを会話の上に重ねる（狭い窓）。
    pub(super) panel_overlay: bool,
    /// 会話の右に並べるサイドセッション列の幅。0 なら閉じている。
    pub(super) side: f32,
    pub(super) conversation: f32,
    pub(super) content: f32,
}

impl RootView {
    pub(super) fn init_window_regions(&mut self, cx: &mut Context<Self>) {
        if self.window_regions.is_some() {
            return;
        }
        self.window_regions = Some(WindowRegions::new(cx));
        self.request_sidebar_index(cx);
        // GPUI visits ancestors of a dirty view, so composer edits still pass through
        // the root layout. The sibling views can replay their cached frames until a
        // root notification or a change to their bounds invalidates them.
        cx.observe_self(|root, cx| {
            root.request_sidebar_index(cx);
            root.turn_progress_cache.take();
            root.fill_panel_cache.take();
            let views = root.window_regions.as_ref().unwrap();
            App::notify(cx, views.transcript.entity_id());
            App::notify(cx, views.sidebar.entity_id());
            App::notify(cx, views.right_panel.entity_id());
        })
        .detach();
    }

    pub(super) fn window_widths(&self, window: &Window) -> WindowWidths {
        let available = f32::from(window.viewport_size().width.max(crate::theme::WIDE_W));
        let sidebar = self.sidebar_width(available);
        let chat = available - sidebar;
        let side_min = side_session::SIDE_MIN_W;
        let preferred_side = self.fill.prefs.side.width.map_or(side_session::SIDE_W, |width| width as f32);
        let split = self.conversation_split_shown();
        let side_allowed = self.side_session_shown()
            && (!split || chat - side_min >= f32::from(crate::theme::SIDE_FLOW_MIN_W));
        let wanted_panel = self.right_panel_width(chat);
        let panel_overlay = available <= f32::from(crate::theme::NARROW_W)
            || split && chat - wanted_panel - (if side_allowed { side_min } else { 0. }) < f32::from(crate::theme::SIDE_FLOW_MIN_W);
        // サイドセッションを開いている間は、会話に最小幅を残せない右パネルを畳む。
        let panel = if side_allowed && (panel_overlay || chat - wanted_panel - side_min < f32::from(crate::theme::SIDE_FLOW_MIN_W)) {
            0.
        } else {
            wanted_panel
        };
        let flowing_panel = if panel_overlay { 0. } else { panel };
        let side = if side_allowed {
            preferred_side.min((chat - flowing_panel - f32::from(crate::theme::SIDE_FLOW_MIN_W)).max(side_min)).min(chat * 0.9)
        } else {
            0.
        };
        let conversation = chat - flowing_panel - side;
        let gutter = f32::from(crate::theme::SP_4) * 2.;
        let widest = match self.fill.prefs.chat_width {
            ChatWidth::Standard => f32::from(crate::theme::CHAT_W),
            ChatWidth::Wide => f32::from(crate::theme::CHAT_W) * 1.3,
            ChatWidth::Full => f32::MAX,
        };
        let content = (conversation - gutter).clamp(0., widest);
        WindowWidths {
            available,
            sidebar,
            panel,
            full_panel: self.right_panel_full_width(chat),
            panel_overlay,
            side,
            conversation,
            content,
        }
    }

    pub(super) fn cached_sidebar_layout(&mut self) -> Rc<SidebarIndex> {
        if let Some(layout) = &self.sidebar_layout_cache {
            return layout.clone();
        }
        let _span = ui_diagnostics::span("render.sidebar.layout");
        let layout = Rc::new(if self.desktop_services { SidebarIndex::default() } else { self.compute_sidebar_index() });
        self.sidebar_layout_cache = Some(layout.clone());
        layout
    }

    pub(super) fn input_view_id(
        &self,
        field: Option<InputField>,
        cx: &Context<Self>,
    ) -> gpui::EntityId {
        if field == Some(InputField::Composer) && self.focus == Focus::Composer {
            if let Some(views) = &self.window_regions {
                return views.composer.entity_id();
            }
        }
        cx.entity_id()
    }

    pub(super) fn notify_text_input(&self, field: Option<InputField>, cx: &mut Context<Self>) {
        let view = self.input_view_id(field, cx);
        App::notify(cx, view);
    }

    pub(super) fn notify_composer(&self, cx: &mut Context<Self>) {
        if let Some(views) = self
            .window_regions
            .as_ref()
            .filter(|_| !self.displaying_hermes() || self.hermes.can_compose())
        {
            App::notify(cx, views.composer.entity_id());
        } else {
            cx.notify();
        }
    }

    pub(crate) fn notify_right_panel(&self, cx: &mut Context<Self>) {
        if let Some(views) = &self.window_regions {
            App::notify(cx, views.right_panel.entity_id());
        } else {
            cx.notify();
        }
    }

    pub(super) fn render_composer_editor(
        &self,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let _span = ui_diagnostics::span("render.composer");
        let content_width = self.conversation_content_width(&self.window_widths(window));
        self.text_input.composer_secret.set(self.composer_secret());
        let bar = if self.displaying_hermes() {
            self.render_hermes_composer_bar(cx)
        } else {
            self.render_composer_bar(content_width, window, cx)
                .into_any_element()
        };
        self.composer
            .element(
                &self.text_input,
                bar,
                self.render_window_picker(cx),
                px(content_width),
                self.focus == Focus::Composer
                    && window.is_window_active()
                    && self.composer_menu.is_none(),
                self.label(if self.composer_answers_question() { "ほかの答えを入力" } else { "指示を入力" }),
                self.fill.prefs.composer_wysiwyg,
                self.fill.prefs.language,
                window,
                cx,
            )
            .into_any_element()
    }
}
