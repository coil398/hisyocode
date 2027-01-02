use super::*;
use gpui::{AnyElement, AnyView, Entity, WeakEntity};
use hisyocode_core::{providers::defaults::Defaults, project::project_meta, ui_prefs::UiLanguage, project::workspaces::Workspaces};

// Compare the inputs to SidebarRequest and the phone sidebar by reference before
// cloning either snapshot. Session and remote revisions come from their owners.
pub(super) struct SidebarInputs {
    owned_revision: (u64, u64, usize),
    remotes: Vec<SidebarRemote>,
    language: UiLanguage,
    live: Vec<ThreadInfo>,
    pending: Vec<(ThreadId, ApprovalRequest)>,
    mode: ListMode,
    sort: hisyocode_core::settings::sidebar_layout::ThreadSort,
    filter: SidebarFilter,
    workspaces: Workspaces,
    agent_projects: Arc<projects::Projects>,
    session_groups: Arc<hisyocode_core::project::session_groups::SessionGroups>,
    fresh_projects: BTreeMap<ThreadKey, hisyocode_core::project::work_split::UuidString>,
    projects: project_meta::Store,
    project_order: Vec<String>,
    meta: threads::MetaStore,
    clock: u64,
    next_snooze: Option<u64>,
    fresh_workspaces: BTreeMap<ThreadKey, u64>,
    unread: u64,
    models: u64,
    defaults: Defaults,
    rail: bool,
    show_working: bool,
    open_children: BTreeMap<ThreadKey, bool>,
    initial_pending: bool,
}

struct SidebarRemote {
    id: String,
    name: String,
    generation: u64,
    revision: u64,
}

impl SidebarInputs {
    fn owned_revision(root: &RootView) -> (u64, u64, usize) {
        (root.refresh.revision, root.list.sidebar_revision, root.list.sessions.len())
    }

    fn fresh_workspaces(root: &RootView) -> impl Iterator<Item = (&ThreadKey, u64)> {
        root.fresh_launches.iter().filter_map(|(key, launch)| Some((key, launch.workspace?)))
    }

    fn fresh_projects(root: &RootView) -> impl Iterator<Item = (&ThreadKey, &hisyocode_core::project::work_split::UuidString)> {
        root.fresh_launches.iter().filter_map(|(key, launch)| Some((key, launch.project.as_ref()?)))
    }

    fn same_remote_sources(&self, root: &RootView) -> bool {
        self.language == root.fill.prefs.language && self.remotes.len() == root.remotes.len()
            && self.remotes.iter().zip(&root.remotes).all(|(old, new)| {
                old.id == new.remote.id && old.name == new.remote.name && old.generation == new.generation
            })
    }

    fn matches(&self, root: &RootView) -> bool {
        self.owned_revision == Self::owned_revision(root)
            && self.same_remote_sources(root)
            && self.remotes.iter().zip(&root.remotes).all(|(old, new)| old.revision == new.sidebar_revision)
            && self.mode == root.list_mode && self.sort == root.fill.sidebar.sort
            && self.filter == root.sidebar_filter
            && self.unread == root.unread.revision && self.models == root.models.revision
            && self.rail == root.sidebar.collapsed && self.show_working == root.fill.prefs.show_working
            && self.initial_pending == root.initial_list_pending()
            && self.clock <= root.sidebar.now_ms
            && self.next_snooze.is_none_or(|until| root.sidebar.now_ms < until)
            && self.live == root.live.threads && self.pending == root.live.pending
            && self.workspaces == root.workspaces && self.projects == root.refresh.frame.projects
            && self.agent_projects == root.agent_projects
            && self.session_groups == root.session_groups
            && self.fresh_projects.iter().map(|(key, id)| (key, id)).eq(Self::fresh_projects(root))
            && self.project_order == root.fill.sidebar.project_order && self.meta == root.sidebar.store
            && self.defaults == root.frame_data().defaults && self.open_children == root.open_children
            && self.fresh_workspaces.iter().map(|(key, &id)| (key, id)).eq(Self::fresh_workspaces(root))
    }

    fn capture(root: &RootView) -> Self {
        let clock = root.sidebar.now_ms;
        Self {
            owned_revision: Self::owned_revision(root),
            remotes: root.remotes.iter().map(|remote| SidebarRemote {
                id: remote.remote.id.clone(),
                name: remote.remote.name.clone(),
                generation: remote.generation,
                revision: remote.sidebar_revision,
            }).collect(),
            language: root.fill.prefs.language,
            live: root.live.threads.clone(),
            pending: root.live.pending.clone(),
            mode: root.list_mode,
            sort: root.fill.sidebar.sort,
            filter: root.sidebar_filter.clone(),
            workspaces: root.workspaces.clone(),
            agent_projects: root.agent_projects.clone(),
            session_groups: root.session_groups.clone(),
            fresh_projects: Self::fresh_projects(root).map(|(key, id)| (key.clone(), id.clone())).collect(),
            projects: root.refresh.frame.projects.clone(),
            project_order: root.fill.sidebar.project_order.clone(),
            meta: root.sidebar.store.clone(),
            clock,
            next_snooze: root.sidebar.store.threads.values().filter_map(|meta| match meta.placement {
                threads::Placement::Snoozed { until } if until > clock => Some(until),
                _ => None,
            }).min(),
            fresh_workspaces: Self::fresh_workspaces(root).map(|(key, id)| (key.clone(), id)).collect(),
            unread: root.unread.revision,
            models: root.models.revision,
            defaults: root.frame_data().defaults.clone(),
            rail: root.sidebar.collapsed,
            show_working: root.fill.prefs.show_working,
            open_children: root.open_children.clone(),
            initial_pending: root.initial_list_pending(),
        }
    }
}

#[derive(Clone)]
pub(super) struct WindowRegions {
    pub(super) composer: Entity<WindowRegion>,
    pub(super) transcript: AnyView,
    pub(super) sidebar: Entity<WindowRegion>,
    pub(super) right_panel: Entity<WindowRegion>,
    pub(super) terminal: Entity<WindowRegion>,
}

pub(in crate::root) const REGION_SHELL: u8 = 0;
pub(in crate::root) const REGION_TRANSCRIPT: u8 = 1 << 0;
pub(in crate::root) const REGION_SIDEBAR: u8 = 1 << 1;
pub(in crate::root) const REGION_RIGHT_PANEL: u8 = 1 << 2;
pub(in crate::root) const REGION_TERMINAL: u8 = 1 << 3;
const REGION_ALL: u8 = REGION_TRANSCRIPT | REGION_SIDEBAR | REGION_RIGHT_PANEL | REGION_TERMINAL;

pub(super) struct WindowRegion {
    root: WeakEntity<RootView>,
    kind: RegionKind,
}

enum RegionKind {
    Composer,
    Transcript,
    Sidebar,
    RightPanel,
    Terminal,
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
            terminal: region(RegionKind::Terminal),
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
                    root.log_first_list_paint(window, layout.as_ref());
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
                RegionKind::Terminal => {
                    let _span = ui_diagnostics::span("render.terminal");
                    root.render_project_terminal(window, cx)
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
        self.send_job_context = Some((cx.weak_entity(), cx.to_async()));
        self.request_sidebar_index_if_changed(cx);
        let mut right_panel_was_open = self.rendered_right_panel_tab().is_some();
        // GPUI visits ancestors of a dirty view, so composer edits still pass through
        // the root layout. The sibling views can replay their cached frames until a
        // root notification or a change to their bounds invalidates them.
        cx.observe_self(move |root, cx| {
            let mask = root.region_notify_mask.take().unwrap_or(REGION_ALL);
            root.request_sidebar_index_if_changed(cx);
            root.turn_progress_cache.take();
            root.fill_panel_cache.take();
            let right_panel_open = root.rendered_right_panel_tab().is_some();
            let views = root.window_regions.as_ref().unwrap();
            if mask & REGION_TRANSCRIPT != 0 {
                App::notify(cx, views.transcript.entity_id());
            }
            if mask & REGION_SIDEBAR != 0 {
                App::notify(cx, views.sidebar.entity_id());
            }
            if (right_panel_open || right_panel_was_open)
                && (mask & REGION_RIGHT_PANEL != 0 || right_panel_open != right_panel_was_open)
            {
                // While popped out with the left column hidden, nothing shows the panel.
                let target = if root.popout_open() {
                    root.popout_sidebar_id()
                } else {
                    Some(views.right_panel.entity_id())
                };
                if let Some(target) = target {
                    App::notify(cx, target);
                }
            }
            right_panel_was_open = right_panel_open;
            if mask & REGION_TERMINAL != 0 {
                App::notify(cx, views.terminal.entity_id());
            }
        })
        .detach();
    }

    pub(in crate::root) fn notify_regions(&mut self, mask: u8, cx: &mut Context<Self>) {
        if self.window_regions.is_some() {
            self.region_notify_mask = Some(self.region_notify_mask.unwrap_or(0) | mask);
        }
        cx.notify();
    }

    pub(in crate::root) fn notify_detail_applied(&mut self, cx: &mut Context<Self>) {
        let mut mask = REGION_TRANSCRIPT;
        if matches!(
            self.rendered_right_panel_tab(),
            Some(
                PanelTab::Artifacts
                    | PanelTab::Subagents
                    | PanelTab::Hooks
                    | PanelTab::Prompts
                    | PanelTab::Worker
                    | PanelTab::Swarm
                    | PanelTab::Mcp
            )
        ) {
            mask |= REGION_RIGHT_PANEL;
        }
        self.notify_regions(mask, cx);
    }

    fn request_sidebar_index_if_changed(&mut self, cx: &mut Context<Self>) {
        if !self.desktop_services {
            self.sidebar_inputs = None;
        } else {
            if self.sidebar_inputs.as_ref().is_some_and(|inputs| inputs.matches(self)) {
                return;
            }
            // SidebarRequest keys remote rows by ID and revision. Force a new
            // index if a connection was replaced, renamed, or relocalized.
            if self.sidebar_inputs.as_ref().is_some_and(|inputs| !inputs.same_remote_sources(self)) {
                self.sidebar_request = None;
            }
            self.sidebar_inputs = Some(SidebarInputs::capture(self));
        }
        self.request_sidebar_index(cx);
    }

    pub(super) fn window_widths(&self, window: &Window) -> WindowWidths {
        let available = f32::from(window.viewport_size().width.max(crate::theme::WIDE_W));
        let sidebar = self.sidebar_width(available);
        let chat = available - sidebar;
        let side_min = side_session::SIDE_MIN_W;
        let preferred_side = self.fill.prefs.side.width.map_or(side_session::SIDE_W, |width| width as f32);
        let split = self.conversation_split_shown() || self.session_grid_shown();
        let side_allowed = self.side_session_shown()
            && (!split || chat - side_min >= f32::from(crate::theme::SIDE_FLOW_MIN_W));
        let wanted_panel = if self.popout_open() {
            0.
        } else {
            self.right_panel_width(chat)
        };
        let panel_overlay = !self.popout_open()
            && (available <= f32::from(crate::theme::NARROW_W)
                || split
                    && chat - wanted_panel - (if side_allowed { side_min } else { 0. })
                        < f32::from(crate::theme::SIDE_FLOW_MIN_W));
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
        if let Some(sidebar_id) = self.popout_sidebar_id() {
            if matches!(
                field,
                Some(
                    InputField::FileFilter
                        | InputField::DiffSearch
                        | InputField::CommitMessage
                        | InputField::PlanEditor
                        | InputField::FileEditor
                        | InputField::FileRevision
                        | InputField::BrowserAddress
                        | InputField::Preview(_)
                        | InputField::DeviceText
                        | InputField::IssueSearch
                        | InputField::GithubDraft(_)
                )
            ) {
                return sidebar_id;
            }
        }
        if let Some(views) = &self.window_regions {
            match (field, self.focus) {
                (Some(InputField::Composer | InputField::Model), Focus::Composer) => return views.composer.entity_id(),
                (Some(InputField::Terminal), Focus::Terminal)
                | (Some(InputField::TerminalSearch), Focus::TerminalSearch) => return views.terminal.entity_id(),
                _ => {}
            }
        }
        cx.entity_id()
    }

    pub(super) fn notify_text_input(&self, field: Option<InputField>, cx: &mut Context<Self>) {
        let view = self.input_view_id(field, cx);
        App::notify(cx, view);
    }

    pub(super) fn notify_sidebar_view(&self, cx: &mut Context<Self>) {
        if let Some(views) = &self.window_regions {
            App::notify(cx, views.sidebar.entity_id());
        } else {
            cx.notify();
        }
    }

    pub(super) fn notify_sidebar(&mut self, cx: &mut Context<Self>) {
        self.request_sidebar_index(cx);
        self.notify_sidebar_view(cx);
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

    pub(super) fn notify_terminal(&self, cx: &mut Context<Self>) {
        if let Some(views) = &self.window_regions {
            App::notify(cx, views.terminal.entity_id());
        } else {
            cx.notify();
        }
    }

    pub(crate) fn notify_right_panel(&self, cx: &mut Context<Self>) {
        if self.popout_open() {
            // The panel lives in the pop-out; a hidden left column needs no redraw.
            if let Some(id) = self.popout_sidebar_id() {
                App::notify(cx, id);
            }
        } else if let Some(views) = &self.window_regions {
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

/// ウィンドウ全体と、右パネルだけの描き直しの依頼を数える。
#[cfg(test)]
#[derive(Clone, Default)]
pub(crate) struct NotifyCount {
    window: Rc<std::cell::Cell<usize>>,
    right_panel: Rc<std::cell::Cell<usize>>,
}

#[cfg(test)]
impl NotifyCount {
    pub(crate) fn watch(view: &Entity<RootView>, cx: &mut gpui::VisualTestContext) -> Self {
        let count = Self::default();
        let (window, right_panel) = (count.window.clone(), count.right_panel.clone());
        cx.update(|_, cx| {
            cx.observe(view, move |_, _| window.set(window.get() + 1)).detach();
            let region = view.read(cx).window_regions.as_ref().expect("window regions").right_panel.clone();
            cx.observe(&region, move |_, _| right_panel.set(right_panel.get() + 1)).detach();
        });
        count
    }

    /// (ウィンドウ全体, 右パネル) の回数を返し、0 に戻す。
    pub(crate) fn take(&self) -> (usize, usize) {
        (self.window.take(), self.right_panel.take())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sidebar_snapshot_detects_content_changes_and_snooze_expiry() {
        let row = test_session("sidebar-input", "A", TurnStatus::Completed);
        let key = ThreadKey::of(&row);
        let mut root = RootView::with_sessions(vec![row]);
        let meta = root.sidebar.store.threads.entry(key.clone()).or_default();
        meta.placement = threads::Placement::Snoozed { until: 110 };
        root.sidebar.now_ms = 100;
        let inputs = SidebarInputs::capture(&root);

        root.composer.set_draft("編集中");
        root.sidebar.now_ms = 109;
        assert!(inputs.matches(&root));
        root.sidebar_filter.text = "検索".into();
        assert!(!inputs.matches(&root));
        root.sidebar_filter.text.clear();
        root.unread.revision += 1;
        assert!(!inputs.matches(&root));
        root.unread.revision -= 1;
        root.sidebar.now_ms = 110;
        assert!(!inputs.matches(&root));
        root.sidebar.now_ms = 109;
        root.sidebar.store.threads.get_mut(&key).unwrap().title = Some("B".into());
        assert!(!inputs.matches(&root));
    }

    #[gpui::test]
    fn send_jobs_wake_without_waiting_for_a_tick(cx: &mut gpui::TestAppContext) {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let view = cx.new(|_| RootView::with_sessions(Vec::new()));
        let count = Arc::new(AtomicUsize::new(0));
        view.update(cx, |root, cx| {
            root.init_window_regions(cx);
            let local_count = count.clone();
            root.local_jobs.push(("test.start", Box::new(move || {
                local_count.fetch_add(1, Ordering::Relaxed);
                Ok(Box::new(|_| Ok(())))
            })));
            let manual_count = count.clone();
            root.manual_jobs.push_back(("test.steer", Box::new(move || {
                manual_count.fetch_add(1, Ordering::Relaxed);
                Ok(Box::new(|_| Ok(())))
            })));
            let remote_count = count.clone();
            root.composer.set_draft("送信");
            root.queue_remote_composer(None, false, None, None, move || {
                remote_count.fetch_add(1, Ordering::Relaxed);
                Ok(Box::new(|_| Ok(())))
            }).unwrap();
            root.wake_send_jobs(RootView::drive_local_jobs);
            root.wake_send_jobs(RootView::drive_manual_jobs);
            root.wake_send_jobs(RootView::drive_remote_job);
        });
        cx.run_until_parked();
        assert_eq!(count.load(Ordering::Relaxed), 3);
        view.read_with(cx, |root, _| {
            assert!(!root.remote_busy && !root.manual_job_busy);
        });
    }
}
