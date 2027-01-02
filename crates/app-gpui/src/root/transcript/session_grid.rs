//! 複数セッションの分割グリッド（自動グリッド・横並び・縦並び・自由分割）と
//! タイルごとの再描画分離・ドラッグ＆ドロップ・入力モード切替。

use std::collections::{BTreeMap, BTreeSet};

use gpui::{
    AnyElement, App, ClickEvent, Context, CursorStyle, Div, Pixels, SharedString, Size, Window,
    canvas, div, prelude::*, px, rgb,
};
use hisyocode_core::{
    agent::SessionStatus,
    project::session_groups::{
        DropEdge, GridInputMode, GridLayoutMode, GroupGridPrefs, SplitAxis, SplitNode,
        auto_grid_dims, clamp_ratio,
    },
    providers::provider_switch::SwitchChain,
    queue::AutoResume,
    threads::ThreadKey,
    ui_prefs::{TextSize, TranscriptDetail, UiLanguage},
};

use super::{
    ApprovalRequest, Focus, QueueItem, RootView, Theme, ThemePreset, root_regions::WindowWidths,
    sidebar_reorder::SidebarItem, workspaces,
};
use crate::{
    theme,
    ui::{self, ButtonVariant, Icon},
};

pub(in crate::root) const GRID_DIVIDER: f32 = 6.;
pub(in crate::root) const MIN_TILE_W: f32 = 260.;
pub(in crate::root) const MIN_TILE_H_PER_TILE: f32 = 220.;
pub(in crate::root) const MIN_TILE_H_SHARED: f32 = 160.;
const DROP_EDGE_BAND: f32 = 0.22;
const DROP_PROMOTE_BAND: f32 = 0.20;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::root) enum GridSource {
    Group(String),
    Project(String),
    AdHoc,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::root) enum GridDragItem {
    Tile(ThreadKey),
}

#[derive(Clone, Debug)]
pub(in crate::root) struct GridSplitterDrag {
    pub(in crate::root) split_id: u64,
    pub(in crate::root) axis: SplitAxis,
    pub(in crate::root) start_pos: Pixels,
    pub(in crate::root) start_ratio: f32,
    pub(in crate::root) container_span: f32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::root) enum GridPickTarget {
    Add,
    Split { target: ThreadKey, edge: DropEdge },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::root) enum GridRequest {
    OpenGroup {
        group_id: String,
        focus_key: Option<ThreadKey>,
    },
    Activate(ThreadKey),
    Close,
    CloseAndSelect(ThreadKey),
    SyncSource,
    OpenFind,
    SetLayoutMode(GridLayoutMode),
    ToggleInputMode,
    Picked {
        target: GridPickTarget,
        key: ThreadKey,
    },
    Split {
        target: ThreadKey,
        incoming: ThreadKey,
        edge: DropEdge,
    },
    SwapOrAdd {
        target: ThreadKey,
        incoming: ThreadKey,
    },
    PromoteSingle {
        incoming: ThreadKey,
        edge: DropEdge,
    },
    PromotePair {
        target: ThreadKey,
        incoming: ThreadKey,
        edge: DropEdge,
    },
}

/// タイルごとの同期スタンプ。値が変わったタイルだけ `sync_conversation` と `cx.notify()` を呼ぶ。
#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::root) struct TileSyncStamp {
    thread_revision: u64,
    remote_display_ptr: Option<usize>,
    remote_connected: bool,
    remote_status: Option<(SessionStatus, usize)>,
    live_status: Option<(SessionStatus, usize)>,
    pending_ids: Vec<(ThreadKey, String)>,
    approval_answers: BTreeMap<(ThreadKey, String), bool>,
    input_answers: BTreeMap<(ThreadKey, String), BTreeMap<String, Vec<String>>>,
    input_choices: BTreeMap<(ThreadKey, String), (usize, BTreeSet<usize>)>,
    queue_items: Vec<QueueItem>,
    queue_held: bool,
    queue_auto_resume: Option<AutoResume>,
    queue_waiting: bool,
    queue_send_when_ready: bool,
    thread_error: Option<String>,
    provider_switch: Option<SwitchChain>,
    has_owned_history: bool,
    title_override: Option<String>,
    session_title: Option<String>,
    allocated_width_bits: u32,
    show_composer: bool,
    is_active_tile: bool,
    language: UiLanguage,
    text_size: TextSize,
    transcript_detail: TranscriptDetail,
    composer_wysiwyg: bool,
    shift_enter_sends: bool,
    theme_light: bool,
    theme_preset: ThemePreset,
    supervisor_present: bool,
}

#[derive(Default)]
pub(in crate::root) struct SessionGrid {
    pub(in crate::root) open: bool,
    pub(in crate::root) source: Option<GridSource>,
    pub(in crate::root) threads: Vec<ThreadKey>,
    pub(in crate::root) layout_mode: GridLayoutMode,
    pub(in crate::root) input_mode: GridInputMode,
    pub(in crate::root) split_tree: Option<SplitNode>,
    pub(in crate::root) active_key: Option<ThreadKey>,
    pub(in crate::root) tiles: BTreeMap<ThreadKey, gpui::Entity<RootView>>,
    pub(in crate::root) measured: std::rc::Rc<std::cell::Cell<Size<Pixels>>>,
    pub(in crate::root) last_avail: std::cell::Cell<(f32, f32)>,
    pub(in crate::root) drag_splitter: Option<GridSplitterDrag>,
    pub(in crate::root) pick_target: Option<GridPickTarget>,
    pub(in crate::root) requests: Vec<GridRequest>,
    pub(in crate::root) scroll: gpui::ScrollHandle,
    #[cfg(test)]
    pub(in crate::root) sync_count: BTreeMap<ThreadKey, usize>,
}

impl SessionGrid {
    pub(in crate::root) fn min_tile_height(&self) -> f32 {
        match self.input_mode {
            GridInputMode::PerTile => MIN_TILE_H_PER_TILE,
            GridInputMode::SharedComposer => MIN_TILE_H_SHARED,
        }
    }

    pub(in crate::root) fn is_visible_tile_entity(&self, id: gpui::EntityId) -> bool {
        self.open && self.tiles.values().any(|entity| entity.entity_id() == id)
    }

    pub(in crate::root) fn cancel_pick(&mut self) {
        self.pick_target = None;
    }

    pub(in crate::root) fn prefs(&self) -> GroupGridPrefs {
        GroupGridPrefs {
            layout_mode: self.layout_mode,
            input_mode: self.input_mode,
            split_tree: self.split_tree.clone(),
            active_thread: self.active_key.clone(),
        }
    }

    fn ensure_split_tree(&mut self) {
        if self.threads.is_empty() {
            self.split_tree = None;
            return;
        }
        let next = match self.split_tree.take() {
            Some(tree) => tree.reconcile(&self.threads),
            None => SplitNode::from_threads(self.layout_mode, &self.threads),
        };
        self.split_tree = next;
    }
}

struct GridDragPreview {
    label: SharedString,
    theme: Theme,
}

impl Render for GridDragPreview {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        ui::surface_motion(
            "grid-drag-preview",
            div()
                .h(theme::CONTROL_H)
                .px(theme::SP_2)
                .flex()
                .items_center()
                .rounded(theme::R_SM)
                .border_1()
                .border_color(rgb(self.theme.line_strong))
                .bg(rgb(self.theme.card))
                .opacity(0.95)
                .text_size(theme::TEXT_SM)
                .text_color(rgb(self.theme.fg[0]))
                .child(theme::single_line(self.label.clone())),
            theme::MOTION_FAST,
            theme::MOTION_SHIFT,
        )
    }
}

pub(in crate::root) fn grid_drag_handle(
    handle: gpui::Stateful<Div>,
    key: ThreadKey,
    label: String,
    theme: Theme,
) -> gpui::Stateful<Div> {
    let preview_label = SharedString::from(label);
    handle
        .drag_threshold(theme::SP_1)
        .on_drag(GridDragItem::Tile(key), move |_, _, _, cx| {
            cx.new(|_| GridDragPreview {
                label: preview_label.clone(),
                theme,
            })
        })
        .cursor(CursorStyle::OpenHand)
}

fn ring_tint(theme: Theme) -> gpui::Rgba {
    let mut color = rgb(theme.ring);
    color.a = 0.18;
    color
}

fn pending_for_tile<'a>(
    owner: &'a RootView,
    key: &ThreadKey,
) -> Vec<(ThreadKey, &'a ApprovalRequest)> {
    if let Some((remote, thread)) = owner.remote_conversation(key) {
        let remote_key = remote.key(thread);
        return remote
            .panel
            .pending
            .iter()
            .filter(|(id, _)| id == thread)
            .map(|(_, req)| (remote_key.clone(), req))
            .collect();
    }
    let Some(session) = owner
        .list
        .selected_session()
        .filter(|session| ThreadKey::of(session) == *key)
        .or_else(|| owner.sidebar_session(key))
    else {
        return Vec::new();
    };
    let active_id = owner.active_switch_thread_id(session);
    owner
        .live
        .pending
        .iter()
        .filter(|(id, _)| id.0 == active_id)
        .map(|(id, req)| (ThreadKey(id.0.clone()), req))
        .collect()
}

pub(in crate::root) fn compute_tile_widths(
    mode: GridLayoutMode,
    threads: &[ThreadKey],
    split_tree: Option<&SplitNode>,
    avail_w: f32,
    avail_h: f32,
    min_h: f32,
) -> BTreeMap<ThreadKey, (f32, f32)> {
    let mut out = BTreeMap::new();
    let n = threads.len();
    if n == 0 {
        return out;
    }
    match mode {
        GridLayoutMode::AutoGrid => {
            let (cols, rows) = auto_grid_dims(n, avail_w, MIN_TILE_W);
            let visible_rows = rows.min(3).max(1);
            let row_h = ((avail_h - GRID_DIVIDER * visible_rows.saturating_sub(1) as f32)
                / visible_rows as f32)
                .max(min_h);
            for chunk in threads.chunks(cols.max(1)) {
                let k = chunk.len();
                let tile_w = ((avail_w - GRID_DIVIDER * k.saturating_sub(1) as f32) / k as f32)
                    .max(MIN_TILE_W);
                for key in chunk {
                    out.insert(key.clone(), (tile_w, row_h));
                }
            }
        }
        GridLayoutMode::Horizontal => {
            let tile_w = ((avail_w - GRID_DIVIDER * n.saturating_sub(1) as f32) / n as f32)
                .max(MIN_TILE_W);
            let tile_h = avail_h.max(min_h);
            for key in threads {
                out.insert(key.clone(), (tile_w, tile_h));
            }
        }
        GridLayoutMode::Vertical => {
            let tile_w = avail_w.max(MIN_TILE_W);
            let tile_h = ((avail_h - GRID_DIVIDER * n.saturating_sub(1) as f32) / n as f32)
                .max(min_h);
            for key in threads {
                out.insert(key.clone(), (tile_w, tile_h));
            }
        }
        GridLayoutMode::FreeSplit => {
            if let Some(tree) = split_tree {
                let req_w = avail_w.max(
                    tree.min_cols() as f32 * MIN_TILE_W
                        + tree.min_cols().saturating_sub(1) as f32 * GRID_DIVIDER,
                );
                let req_h = avail_h.max(
                    tree.min_rows() as f32 * min_h
                        + tree.min_rows().saturating_sub(1) as f32 * GRID_DIVIDER,
                );
                collect_split_rects(tree, req_w, req_h, min_h, &mut out);
            } else if let Some(built) = SplitNode::from_threads(GridLayoutMode::AutoGrid, threads) {
                let req_w = avail_w.max(
                    built.min_cols() as f32 * MIN_TILE_W
                        + built.min_cols().saturating_sub(1) as f32 * GRID_DIVIDER,
                );
                let req_h = avail_h.max(
                    built.min_rows() as f32 * min_h
                        + built.min_rows().saturating_sub(1) as f32 * GRID_DIVIDER,
                );
                collect_split_rects(&built, req_w, req_h, min_h, &mut out);
            }
        }
    }
    out
}

fn split_spans(
    axis: SplitAxis,
    ratio: f32,
    first: &SplitNode,
    second: &SplitNode,
    total_w: f32,
    total_h: f32,
    min_h: f32,
) -> (f32, f32, f32, f32, f32) {
    match axis {
        SplitAxis::Horizontal => {
            let usable = (total_w - GRID_DIVIDER).max(0.);
            let min_first = first.min_cols() as f32 * MIN_TILE_W
                + first.min_cols().saturating_sub(1) as f32 * GRID_DIVIDER;
            let min_second = second.min_cols() as f32 * MIN_TILE_W
                + second.min_cols().saturating_sub(1) as f32 * GRID_DIVIDER;
            let first_w = if usable >= min_first + min_second {
                (usable * clamp_ratio(ratio)).clamp(min_first, usable - min_second)
            } else {
                (usable * clamp_ratio(ratio)).clamp(0., usable)
            };
            let second_w = (usable - first_w).max(0.);
            (first_w, total_h, second_w, total_h, usable)
        }
        SplitAxis::Vertical => {
            let usable = (total_h - GRID_DIVIDER).max(0.);
            let min_first = first.min_rows() as f32 * min_h
                + first.min_rows().saturating_sub(1) as f32 * GRID_DIVIDER;
            let min_second = second.min_rows() as f32 * min_h
                + second.min_rows().saturating_sub(1) as f32 * GRID_DIVIDER;
            let first_h = if usable >= min_first + min_second {
                (usable * clamp_ratio(ratio)).clamp(min_first, usable - min_second)
            } else {
                (usable * clamp_ratio(ratio)).clamp(0., usable)
            };
            let second_h = (usable - first_h).max(0.);
            (total_w, first_h, total_w, second_h, usable)
        }
    }
}

fn collect_split_rects(
    node: &SplitNode,
    w: f32,
    h: f32,
    min_h: f32,
    out: &mut BTreeMap<ThreadKey, (f32, f32)>,
) {
    match node {
        SplitNode::Leaf { thread } => {
            out.insert(thread.clone(), (w, h));
        }
        SplitNode::Split {
            axis,
            ratio,
            first,
            second,
            ..
        } => {
            let (fw, fh, sw, sh, _) = split_spans(*axis, *ratio, first, second, w, h, min_h);
            collect_split_rects(first, fw, fh, min_h, out);
            collect_split_rects(second, sw, sh, min_h, out);
        }
    }
}

impl RootView {
    pub(in crate::root) fn bump_thread_revision(&mut self, key: &ThreadKey) {
        let entry = self.per_thread_revision.entry(key.clone()).or_insert(0);
        *entry = entry.wrapping_add(1);
    }

    pub(in crate::root) fn thread_revision(&self, key: &ThreadKey) -> u64 {
        self.per_thread_revision.get(key).copied().unwrap_or(0)
    }

    pub(in crate::root) fn session_grid_shown(&self) -> bool {
        self.session_grid.open
            && !self.file_preview_visible()
            && !self.settings.open
            && !self.usage_page.open
            && !self.new_thread.open
            && !self.fullscreen_terminal()
            && !self.displaying_web_plugin()
            && !self.displaying_hermes()
    }

    fn grid_allows_tile_focus(&self) -> bool {
        self.focus == Focus::Composer
            && self.input_target() == Some(crate::root::text_input::InputField::Composer)
            && self.pending_confirm.is_none()
            && self.guest.dialog.is_none()
            && !self.fanout_modal_open()
            && self.provider_switch.dialog.is_none()
            && self.fork_dialog.is_none()
            && self.rollback_dialog.is_none()
            && !self.automation_open()
            && self.schedule_ui.dialog.is_none()
            && self.project_board.is_none()
            && self.project_editor.is_none()
            && self.project_assignments.is_none()
            && self.project_memory.is_none()
            && self.project_thread_picker.is_none()
            && self.session_group_editor.is_none()
            && self.session_group_picker.is_none()
            && self.workspace_editor.is_none()
            && self.composer_menu.is_none()
    }

    pub(in crate::root) fn tile_owns_focus(&self) -> bool {
        self.session_grid_shown()
            && self.session_grid.input_mode == GridInputMode::PerTile
            && self.grid_allows_tile_focus()
    }

    pub(in crate::root) fn tile_find_owns_focus(&self, cx: &gpui::App) -> bool {
        self.session_grid_shown()
            && self.session_grid.input_mode == GridInputMode::SharedComposer
            && self.grid_allows_tile_focus()
            && self
                .session_grid
                .active_key
                .as_ref()
                .and_then(|key| self.session_grid.tiles.get(key))
                .is_some_and(|tile| {
                    let pane = tile.read(cx);
                    pane.find.open && pane.focus == Focus::Find
                })
    }

    fn conversation_visible_in_grid(&self, key: &ThreadKey) -> bool {
        self.conversation_exists(key)
            && !hisyocode_core::threads::is_archived(self.sidebar.store.threads.get(key))
    }

    pub(in crate::root) fn request_grid_sync(&mut self) {
        if self.session_grid.open {
            self.session_grid.requests.push(GridRequest::SyncSource);
        }
    }

    pub(in crate::root) fn request_grid_find_open(&mut self) {
        if self.session_grid.open {
            self.session_grid.requests.push(GridRequest::OpenFind);
        }
    }

    pub(in crate::root) fn open_grid_tile_find(
        &mut self,
        key: &ThreadKey,
        window: Option<&mut Window>,
        cx: &mut Context<Self>,
    ) -> Result<(), String> {
        let Some(tile) = self.session_grid.tiles.get(key).cloned() else {
            return Err("この画面では検索できません".into());
        };
        self.session_grid.active_key = Some(key.clone());
        let focus = tile.update(cx, |pane, cx| {
            let result = pane.dispatch("find.open");
            let focus = pane.ensure_focus(cx);
            cx.notify();
            result.map(|_| focus)
        })?;
        if let Some(window) = window {
            focus.focus(window);
        } else if let Some(main) = self.conversations.main_window {
            let _ = main.update(cx, |_, window, _| {
                focus.focus(window);
            });
        }
        self.sync_grid_tiles(cx);
        Ok(())
    }

    pub(in crate::root) fn open_active_grid_tile_find(
        &mut self,
        window: Option<&mut Window>,
        cx: &mut Context<Self>,
    ) -> Result<(), String> {
        let Some(key) = self
            .session_grid
            .active_key
            .clone()
            .or_else(|| self.session_grid.threads.first().cloned())
        else {
            return Err("この画面では検索できません".into());
        };
        self.open_grid_tile_find(&key, window, cx)
    }

    pub(in crate::root) fn active_grid_tile_focus(&self, cx: &gpui::App) -> Option<gpui::FocusHandle> {
        let key = self.session_grid.active_key.as_ref()?;
        self.session_grid
            .tiles
            .get(key)
            .and_then(|tile| tile.read(cx).focus_handle.clone())
    }

    pub(in crate::root) fn tile_sync_stamp(
        &self,
        key: &ThreadKey,
        allocated_width: f32,
        show_composer: bool,
        is_active_tile: bool,
    ) -> TileSyncStamp {
        let active = self.active_switch_key(key).clone();
        let thread_revision = self.thread_revision(key).wrapping_add(if active != *key {
            self.thread_revision(&active)
        } else {
            0
        });
        let (remote_display_ptr, remote_connected, remote_status, live_status, has_owned_history, session_title) =
            if let Some((remote, thread)) = self.remote_conversation(key) {
                let ptr = remote.display_ptr(thread);
                let status = remote
                    .panel
                    .threads
                    .iter()
                    .find(|info| info.thread_id == *thread)
                    .map(|info| (info.status, info.pending_approvals_count));
                let title = remote
                    .session(thread)
                    .and_then(|session| session.title.clone())
                    .or_else(|| {
                        remote
                            .panel
                            .threads
                            .iter()
                            .find(|info| info.thread_id == *thread)
                            .and_then(|info| info.prompt_title.clone())
                    });
                (ptr, remote.connected(), status, None, false, title)
            } else {
                let session = self
                    .list
                    .selected_session()
                    .filter(|session| ThreadKey::of(session) == *key)
                    .or_else(|| self.sidebar_session(key));
                let active_id = session.map(|session| self.active_switch_thread_id(session));
                let live_status = active_id.and_then(|id| {
                    self.live
                        .thread_info(id)
                        .map(|info| (info.status, info.pending_approvals_count))
                });
                let has_owned = session.is_some_and(|session| self.owned_history_target(session).is_some());
                let title = session.and_then(|session| session.title.clone());
                (None, false, None, live_status, has_owned, title)
            };

        let pending_entries = pending_for_tile(self, key);
        let pending_ids: Vec<(ThreadKey, String)> = pending_entries
            .into_iter()
            .map(|(owner_key, req)| (owner_key, req.id.clone()))
            .collect();
        let owner_keys: BTreeSet<ThreadKey> = {
            let mut keys = BTreeSet::from([key.clone(), active.clone()]);
            if let Some(session) = self
                .list
                .selected_session()
                .filter(|session| ThreadKey::of(session) == *key)
                .or_else(|| self.sidebar_session(key))
            {
                keys.insert(ThreadKey(self.active_switch_thread_id(session).to_owned()));
            }
            keys
        };
        let approval_answers = self
            .approval_answers
            .iter()
            .filter(|((owner_key, _), _)| owner_keys.contains(owner_key))
            .map(|(k, v)| (k.clone(), *v))
            .collect();
        let input_answers = self
            .input_answers
            .iter()
            .filter(|((owner_key, _), _)| owner_keys.contains(owner_key))
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        let input_choices = self
            .input_choices
            .iter()
            .filter(|((owner_key, _), _)| owner_keys.contains(owner_key))
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        let (queue_items, queue_held) = self
            .queue
            .threads
            .get(key)
            .map(|q| (q.items.clone(), q.held))
            .unwrap_or_default();
        let queue_auto_resume = self.queue.auto_resume.get(key).cloned();
        let provider_switch = self
            .provider_switch
            .store
            .chains
            .get(key)
            .filter(|chain| chain.segments.len() > 1 || chain.pending.is_some())
            .cloned();
        let title_override = self
            .sidebar
            .store
            .threads
            .get(key)
            .and_then(|meta| meta.title.clone());

        TileSyncStamp {
            thread_revision,
            remote_display_ptr,
            remote_connected,
            remote_status,
            live_status,
            pending_ids,
            approval_answers,
            input_answers,
            input_choices,
            queue_items,
            queue_held,
            queue_auto_resume,
            queue_waiting: self.conversation_queue_waiting(key),
            queue_send_when_ready: self.conversation_queue_send_when_ready(key),
            thread_error: self.thread_errors.get(key).cloned(),
            provider_switch,
            has_owned_history,
            title_override,
            session_title,
            allocated_width_bits: allocated_width.to_bits(),
            show_composer,
            is_active_tile,
            language: self.fill.prefs.language,
            text_size: self.fill.prefs.text_size,
            transcript_detail: self.fill.prefs.transcript_detail,
            composer_wysiwyg: self.fill.prefs.composer_wysiwyg,
            shift_enter_sends: self.fill.prefs.shift_enter_sends,
            theme_light: self.settings.light,
            theme_preset: self.settings.theme_preset,
            supervisor_present: self.live.supervisor_handle().is_some(),
        }
    }

    pub(in crate::root) fn sync_grid_tiles(&mut self, cx: &mut Context<Self>) {
        if !self.session_grid.open {
            return;
        }
        let sizes = self.current_grid_tile_sizes();
        self.sync_grid_tiles_with_sizes(&sizes, None, cx);
    }

    pub(in crate::root) fn sync_grid_tiles_for(
        &mut self,
        only: &BTreeSet<ThreadKey>,
        cx: &mut Context<Self>,
    ) {
        if !self.session_grid.open || only.is_empty() {
            return;
        }
        let sizes = self.current_grid_tile_sizes();
        self.sync_grid_tiles_with_sizes(&sizes, Some(only), cx);
    }

    fn current_grid_tile_sizes(&self) -> BTreeMap<ThreadKey, (f32, f32)> {
        let measured = self.session_grid.measured.get();
        let (last_w, last_h) = self.session_grid.last_avail.get();
        let avail_w = if f32::from(measured.width) > 1. {
            f32::from(measured.width)
        } else if last_w > 1. {
            last_w
        } else {
            960.
        };
        let avail_h = if f32::from(measured.height) > 1. {
            f32::from(measured.height)
        } else if last_h > 1. {
            last_h
        } else {
            640.
        };
        compute_tile_widths(
            self.session_grid.layout_mode,
            &self.session_grid.threads,
            self.session_grid.split_tree.as_ref(),
            avail_w,
            avail_h,
            self.session_grid.min_tile_height(),
        )
    }

    fn sync_grid_tiles_with_sizes(
        &mut self,
        sizes: &BTreeMap<ThreadKey, (f32, f32)>,
        only: Option<&BTreeSet<ThreadKey>>,
        cx: &mut Context<Self>,
    ) {
        let show_composer = self.session_grid.input_mode == GridInputMode::PerTile;
        let active_key = self.session_grid.active_key.clone();
        let keys: Vec<ThreadKey> = self.session_grid.threads.clone();
        for key in keys {
            if let Some(only) = only {
                let active = self.active_switch_key(&key);
                if !only.contains(&key) && !only.contains(active) {
                    continue;
                }
            }
            let allocated_width = sizes.get(&key).map_or(MIN_TILE_W, |(w, _)| *w);
            let is_active_tile = active_key.as_ref() == Some(&key);
            let stamp = self.tile_sync_stamp(&key, allocated_width, show_composer, is_active_tile);
            let Some(tile) = self.session_grid.tiles.get(&key).cloned() else {
                continue;
            };
            let (stamp_changed, draft_changed, memory_changed) = {
                let pane = tile.read(cx);
                let comp = pane.companion.as_ref();
                let stamp_changed = comp.and_then(|c| c.sync_stamp.as_ref()) != Some(&stamp);
                let draft_changed = if let Some(comp) = comp {
                    if !pane.composer_secret()
                        && !pane.text_input.composer_secret.get()
                        && pane.queue_editing.is_none()
                    {
                        let incoming = self.conversation_draft(&key);
                        pane.composer.draft == comp.tracked_draft().draft
                            && pane.composer.attachments == comp.tracked_draft().attachments
                            && (pane.composer.draft != incoming.draft
                                || pane.composer.attachments != incoming.attachments)
                    } else {
                        false
                    }
                } else {
                    false
                };
                // For in-memory / provisional local sessions (not disk-backed), detect direct mutation.
                let memory_changed = !stamp.has_owned_history
                    && stamp.remote_display_ptr.is_none()
                    && self.remote_conversation(&key).is_none()
                    && {
                        let session = self
                            .list
                            .selected_session()
                            .filter(|session| ThreadKey::of(session) == key)
                            .or_else(|| self.sidebar_session(&key));
                        let active = self.active_switch_key(&key);
                        let active_session = (active != &key)
                            .then(|| self.sidebar_session(active))
                            .flatten();
                        pane.list.selected_session() != session
                            || pane.sidebar_session(active).filter(|_| active != &key)
                                != active_session
                    };
                (stamp_changed, draft_changed, memory_changed)
            };
            if !(stamp_changed || draft_changed || memory_changed) {
                continue;
            }
            let owner_ref: &RootView = self;
            let request = tile.update(cx, |pane, cx| {
                if let Some(comp) = pane.companion.as_mut() {
                    comp.allocated_width = allocated_width;
                    comp.show_composer = show_composer;
                    comp.is_active_tile = is_active_tile;
                    comp.sync_stamp = Some(stamp);
                }
                let request = pane.sync_conversation(owner_ref);
                cx.notify();
                request
            });
            tile.update(cx, |pane, cx| {
                pane.load_conversation_history(request, cx);
            });
            #[cfg(test)]
            {
                *self.session_grid.sync_count.entry(key).or_insert(0) += 1;
            }
        }
    }

    fn ensure_grid_tiles(&mut self, cx: &mut Context<Self>) {
        let keep: BTreeSet<ThreadKey> = self.session_grid.threads.iter().cloned().collect();
        let removed: Vec<(ThreadKey, gpui::Entity<RootView>)> = self
            .session_grid
            .tiles
            .iter()
            .filter(|(k, _)| !keep.contains(*k))
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        for (key, tile) in removed {
            self.save_unshared_pane_draft(&tile, cx);
            self.session_grid.tiles.remove(&key);
        }
        let sizes = self.current_grid_tile_sizes();
        let show_composer = self.session_grid.input_mode == GridInputMode::PerTile;
        let active_key = self.session_grid.active_key.clone();
        let keys = self.session_grid.threads.clone();
        for key in keys {
            if self.session_grid.tiles.contains_key(&key) {
                continue;
            }
            let allocated_width = sizes.get(&key).map_or(MIN_TILE_W, |(w, _)| *w);
            let is_active_tile = active_key.as_ref() == Some(&key);
            let stamp = self.tile_sync_stamp(&key, allocated_width, show_composer, is_active_tile);
            let tile = self.new_grid_tile(key.clone(), allocated_width, show_composer, is_active_tile, stamp, cx);
            self.session_grid.tiles.insert(key, tile);
        }
    }

    pub(in crate::root) fn persist_grid_prefs(&mut self) {
        let Some(source) = self.session_grid.source.clone() else {
            return;
        };
        let prefs = self.session_grid.prefs();
        match source {
            GridSource::Group(id) => {
                if self.session_groups.get(&id).is_none() {
                    return;
                }
                if let Err(error) = self.change_session_groups(|groups| {
                    if let Some(group) = groups.get_mut(&id) {
                        group.grid = prefs;
                    }
                }) {
                    self.last_error = Some(error);
                }
            }
            GridSource::Project(id) => {
                if let Err(error) = self.change_session_groups(|groups| {
                    groups.project_layouts.insert(id, prefs);
                }) {
                    self.last_error = Some(error);
                }
            }
            GridSource::AdHoc => {}
        }
    }

    pub(in crate::root) fn open_session_group_grid(
        &mut self,
        group_id: &str,
        focus_key: Option<ThreadKey>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(group) = self.session_groups.get(group_id).cloned() else {
            return;
        };
        let threads: Vec<ThreadKey> = group
            .threads
            .into_iter()
            .filter(|key| self.conversation_visible_in_grid(key))
            .collect();
        let active = focus_key
            .filter(|key| threads.contains(key))
            .or_else(|| group.grid.active_thread.filter(|key| threads.contains(key)))
            .or_else(|| threads.first().cloned());
        self.open_grid_with(
            GridSource::Group(group.id),
            threads,
            group.grid.layout_mode,
            group.grid.input_mode,
            group.grid.split_tree,
            active,
            Some(window),
            cx,
        );
    }

    pub(in crate::root) fn open_project_grid(
        &mut self,
        project_id: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let prefix = format!("agent-project:{project_id}");
        let (sections, parents, _) = self.sidebar_layout();
        let mut threads = Vec::new();
        let mut seen = BTreeSet::new();
        for key in sections
            .into_iter()
            .filter(|(section, _, _)| workspaces::sidebar_group(section) == Some(prefix.as_str()))
            .flat_map(|(_, _, keys)| keys)
            .filter(|key| !parents.contains_key(key))
        {
            if self.conversation_visible_in_grid(&key) && seen.insert(key.clone()) {
                threads.push(key);
            }
        }
        let prefs = self
            .session_groups
            .project_layouts
            .get(project_id)
            .cloned()
            .unwrap_or_default();
        let active = prefs
            .active_thread
            .filter(|key| threads.contains(key))
            .or_else(|| threads.first().cloned());
        self.open_grid_with(
            GridSource::Project(project_id.to_owned()),
            threads,
            prefs.layout_mode,
            prefs.input_mode,
            prefs.split_tree,
            active,
            Some(window),
            cx,
        );
    }

    pub(in crate::root) fn open_adhoc_grid(
        &mut self,
        threads: Vec<ThreadKey>,
        layout_mode: GridLayoutMode,
        split_tree: Option<SplitNode>,
        active_key: Option<ThreadKey>,
        window: Option<&mut Window>,
        cx: &mut Context<Self>,
    ) {
        self.open_grid_with(
            GridSource::AdHoc,
            threads,
            layout_mode,
            GridInputMode::PerTile,
            split_tree,
            active_key,
            window,
            cx,
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn open_grid_with(
        &mut self,
        source: GridSource,
        threads: Vec<ThreadKey>,
        layout_mode: GridLayoutMode,
        input_mode: GridInputMode,
        split_tree: Option<SplitNode>,
        active_key: Option<ThreadKey>,
        window: Option<&mut Window>,
        cx: &mut Context<Self>,
    ) {
        self.flush_active_drafts_for_grid_transition(cx);
        self.close_conversation_split();
        self.close_overlays();
        self.leave_hermes();
        self.leave_plugin();
        self.usage_page.open = false;
        self.new_thread.open = false;
        self.show_conversation();
        self.leave_fullscreen_terminal();

        let mut deduped = Vec::new();
        let mut seen = BTreeSet::new();
        for key in threads {
            if self.conversation_exists(&key) && seen.insert(key.clone()) {
                deduped.push(key);
            }
        }
        let active = active_key
            .filter(|key| deduped.contains(key))
            .or_else(|| deduped.first().cloned());
        self.session_grid.open = true;
        self.session_grid.source = Some(source);
        self.session_grid.threads = deduped;
        self.session_grid.layout_mode = layout_mode;
        self.session_grid.input_mode = input_mode;
        self.session_grid.split_tree = split_tree;
        self.session_grid.active_key = active.clone();
        self.session_grid.drag_splitter = None;
        self.session_grid.pick_target = None;
        if self.session_grid.layout_mode == GridLayoutMode::FreeSplit {
            self.session_grid.ensure_split_tree();
        } else if let Some(tree) = self.session_grid.split_tree.take() {
            self.session_grid.split_tree = tree.reconcile(&self.session_grid.threads);
        }
        self.ensure_grid_tiles(cx);
        self.sync_grid_tiles(cx);
        if let Some(key) = active {
            if input_mode == GridInputMode::SharedComposer {
                self.select_key_for_grid(&key);
            }
        }
        self.focus_grid_active(window, cx);
        cx.notify();
    }

    fn flush_active_drafts_for_grid_transition(&mut self, cx: &App) {
        self.claim_thread_draft();
        self.persist_thread_drafts();
        if let Some(pane) = self.conversations.split.clone() {
            self.save_unshared_pane_draft(&pane, cx);
        }
        self.collect_grid_drafts(cx);
    }

    pub(in crate::root) fn collect_grid_drafts(&mut self, cx: &App) {
        let tiles: Vec<gpui::Entity<RootView>> = self.session_grid.tiles.values().cloned().collect();
        for tile in tiles {
            self.save_unshared_pane_draft(&tile, cx);
        }
    }

    pub(in crate::root) fn close_session_grid(&mut self, cx: &mut Context<Self>) {
        self.close_session_grid_inner(true, cx);
    }

    fn close_session_grid_inner(&mut self, select_active: bool, cx: &mut Context<Self>) {
        if !self.session_grid.open {
            return;
        }
        self.collect_grid_drafts(cx);
        self.persist_thread_drafts();
        self.persist_grid_prefs();
        let active = self.session_grid.active_key.clone();
        self.session_grid.open = false;
        self.session_grid.source = None;
        self.session_grid.threads.clear();
        self.session_grid.split_tree = None;
        self.session_grid.active_key = None;
        self.session_grid.tiles.clear();
        self.session_grid.drag_splitter = None;
        self.session_grid.pick_target = None;
        if select_active {
            if let Some(key) = active.filter(|key| self.conversation_exists(key)) {
                self.select_key(&key);
            }
        }
        cx.notify();
    }

    pub(in crate::root) fn select_key_for_grid(&mut self, key: &ThreadKey) {
        let anchor = self.provider_switch.store.resolve_anchor(key);
        let key = &anchor;
        self.claim_thread_draft();
        self.close_diff_discard();
        self.close_conversation_preview();
        self.usage_page.open = false;
        if self.new_thread.open {
            self.close_new_thread();
        }
        if self.queue_key().as_ref() != Some(key) {
            self.cancel_queue_edit();
        }
        if let Some((remote_id, thread_id)) = self.remotes.iter().find_map(|remote| {
            let thread = remote
                .panel
                .threads
                .iter()
                .find(|thread| remote.key(&thread.thread_id) == *key)?;
            Some((remote.remote.id.clone(), thread.thread_id.clone()))
        }) {
            self.remote_selected = Some((remote_id, thread_id));
            self.list.selected = None;
            self.live.selected_thread = None;
            self.leave_hermes();
            self.leave_plugin();
            self.sync_thread_draft();
            return;
        }
        if let Some(index) = self.list.index_of(key) {
            self.leave_hermes();
            self.leave_plugin();
            self.remote_selected = None;
            self.list.select(index);
            self.live.selected_thread = self
                .live
                .threads
                .iter()
                .position(|thread| thread.thread_id.0 == self.list.sessions[index].id.0);
            self.sync_thread_draft();
        }
    }

    pub(in crate::root) fn activate_grid_tile(
        &mut self,
        key: &ThreadKey,
        window: Option<&mut Window>,
        cx: &mut Context<Self>,
    ) {
        if !self.session_grid.open || !self.session_grid.threads.contains(key) {
            return;
        }
        self.session_grid.active_key = Some(key.clone());
        if self.session_grid.input_mode == GridInputMode::SharedComposer {
            self.select_key_for_grid(key);
        }
        self.sync_grid_tiles(cx);
        self.focus_grid_active(window, cx);
        cx.notify();
    }

    fn focus_grid_active(&mut self, window: Option<&mut Window>, cx: &mut Context<Self>) {
        self.focus_composer();
        let target_focus = if self.session_grid.input_mode == GridInputMode::PerTile {
            self.session_grid
                .active_key
                .as_ref()
                .and_then(|key| self.session_grid.tiles.get(key))
                .map(|tile| {
                    tile.update(cx, |pane, cx| {
                        pane.focus_composer();
                        cx.notify();
                        pane.ensure_focus(cx)
                    })
                })
        } else {
            Some(self.ensure_focus(cx))
        };
        if let Some(focus) = target_focus {
            if let Some(window) = window {
                focus.focus(window);
            } else if let Some(main) = self.conversations.main_window {
                cx.defer(move |cx| {
                    let _ = main.update(cx, |_, window, _| focus.focus(window));
                });
            }
        }
    }

    pub(in crate::root) fn set_grid_layout_mode(
        &mut self,
        mode: GridLayoutMode,
        cx: &mut Context<Self>,
    ) {
        if !self.session_grid.open {
            return;
        }
        if mode == GridLayoutMode::FreeSplit && self.session_grid.split_tree.is_none() {
            self.session_grid.split_tree =
                SplitNode::from_threads(self.session_grid.layout_mode, &self.session_grid.threads);
        }
        self.session_grid.layout_mode = mode;
        if mode == GridLayoutMode::FreeSplit {
            self.session_grid.ensure_split_tree();
        }
        self.persist_grid_prefs();
        self.sync_grid_tiles(cx);
        cx.notify();
    }

    pub(in crate::root) fn set_grid_input_mode(
        &mut self,
        mode: GridInputMode,
        window: Option<&mut Window>,
        cx: &mut Context<Self>,
    ) {
        if !self.session_grid.open || self.session_grid.input_mode == mode {
            return;
        }
        match mode {
            GridInputMode::SharedComposer => {
                // PerTile -> SharedComposer: flush every tile draft, sync root selection, focus root.
                self.collect_grid_drafts(cx);
                self.persist_thread_drafts();
                self.session_grid.input_mode = mode;
                if let Some(active) = self.session_grid.active_key.clone() {
                    self.select_key_for_grid(&active);
                }
                self.sync_grid_tiles(cx);
                self.focus_grid_active(window, cx);
            }
            GridInputMode::PerTile => {
                // SharedComposer -> PerTile: persist shared composer draft, reload active draft into tiles, focus active tile.
                self.claim_thread_draft();
                self.persist_thread_drafts();
                self.session_grid.input_mode = mode;
                self.sync_grid_tiles(cx);
                self.focus_grid_active(window, cx);
            }
        }
        self.persist_grid_prefs();
        cx.notify();
    }

    pub(in crate::root) fn toggle_grid_input_mode(
        &mut self,
        window: Option<&mut Window>,
        cx: &mut Context<Self>,
    ) {
        let next = match self.session_grid.input_mode {
            GridInputMode::PerTile => GridInputMode::SharedComposer,
            GridInputMode::SharedComposer => GridInputMode::PerTile,
        };
        self.set_grid_input_mode(next, window, cx);
    }

    pub(in crate::root) fn cycle_grid_focus(&mut self, cx: &mut Context<Self>) {
        if !self.session_grid.open || self.session_grid.threads.is_empty() {
            return;
        }
        let ordered = if self.session_grid.layout_mode == GridLayoutMode::FreeSplit {
            self.session_grid
                .split_tree
                .as_ref()
                .map(SplitNode::leaves)
                .unwrap_or_else(|| self.session_grid.threads.clone())
        } else {
            self.session_grid.threads.clone()
        };
        if ordered.is_empty() {
            return;
        }
        let idx = self
            .session_grid
            .active_key
            .as_ref()
            .and_then(|active| ordered.iter().position(|k| k == active))
            .map_or(0, |i| (i + 1) % ordered.len());
        let next = ordered[idx].clone();
        self.activate_grid_tile(&next, None, cx);
    }

    pub(in crate::root) fn sync_session_grid_source(&mut self, cx: &mut Context<Self>) {
        if !self.session_grid.open {
            return;
        }
        let Some(GridSource::Group(group_id)) = self.session_grid.source.clone() else {
            return;
        };
        let Some(group) = self.session_groups.get(&group_id).cloned() else {
            self.close_session_grid(cx);
            return;
        };
        let threads: Vec<ThreadKey> = group
            .threads
            .into_iter()
            .filter(|key| self.conversation_visible_in_grid(key))
            .collect();
        let previous_active = self.session_grid.active_key.clone();
        if self.session_grid.threads != threads {
            self.session_grid.threads = threads;
            if let Some(tree) = self.session_grid.split_tree.take() {
                self.session_grid.split_tree = tree.reconcile(&self.session_grid.threads);
            }
            if self.session_grid.layout_mode == GridLayoutMode::FreeSplit {
                self.session_grid.ensure_split_tree();
            }
            if self
                .session_grid
                .active_key
                .as_ref()
                .is_none_or(|key| !self.session_grid.threads.contains(key))
            {
                self.session_grid.active_key = self.session_grid.threads.first().cloned();
            }
            self.ensure_grid_tiles(cx);
        }
        if self.session_grid.active_key != previous_active
            && self.session_grid.input_mode == GridInputMode::SharedComposer
            && !self.displaying_hermes()
            && !self.displaying_web_plugin()
        {
            if let Some(next) = self.session_grid.active_key.clone() {
                self.select_key_for_grid(&next);
            }
        }
        self.sync_grid_tiles(cx);
    }

    pub(in crate::root) fn apply_grid_split(
        &mut self,
        target: &ThreadKey,
        incoming: ThreadKey,
        edge: DropEdge,
        cx: &mut Context<Self>,
    ) {
        if !self.session_grid.open || target == &incoming || !self.conversation_exists(&incoming) {
            return;
        }
        if self.session_grid.layout_mode != GridLayoutMode::FreeSplit
            || self.session_grid.split_tree.is_none()
        {
            self.session_grid.split_tree =
                SplitNode::from_threads(self.session_grid.layout_mode, &self.session_grid.threads);
            self.session_grid.layout_mode = GridLayoutMode::FreeSplit;
        }
        self.session_grid.ensure_split_tree();
        if !self.session_grid.threads.contains(&incoming) {
            self.session_grid.threads.push(incoming.clone());
            self.maybe_add_to_source_group(&incoming);
        }
        if let Some(tree) = self.session_grid.split_tree.as_mut() {
            tree.split_leaf(target, incoming.clone(), edge);
        }
        self.session_grid.active_key = Some(incoming.clone());
        self.ensure_grid_tiles(cx);
        if self.session_grid.input_mode == GridInputMode::SharedComposer {
            self.select_key_for_grid(&incoming);
        }
        self.persist_grid_prefs();
        self.sync_grid_tiles(cx);
        self.focus_grid_active(None, cx);
        cx.notify();
    }

    pub(in crate::root) fn apply_grid_swap_or_add(
        &mut self,
        target: &ThreadKey,
        incoming: ThreadKey,
        cx: &mut Context<Self>,
    ) {
        if !self.session_grid.open || target == &incoming || !self.conversation_exists(&incoming) {
            return;
        }
        if let (Some(from), Some(to)) = (
            self.session_grid.threads.iter().position(|k| k == &incoming),
            self.session_grid.threads.iter().position(|k| k == target),
        ) {
            self.session_grid.threads.swap(from, to);
            if let Some(tree) = self.session_grid.split_tree.as_mut() {
                tree.swap_leaves(target, &incoming);
            }
        } else {
            let insert_at = self
                .session_grid
                .threads
                .iter()
                .position(|k| k == target)
                .map_or(self.session_grid.threads.len(), |i| i + 1);
            self.session_grid.threads.insert(insert_at, incoming.clone());
            self.maybe_add_to_source_group(&incoming);
            if self.session_grid.layout_mode == GridLayoutMode::FreeSplit {
                if let Some(tree) = self.session_grid.split_tree.as_mut() {
                    tree.split_leaf(target, incoming.clone(), DropEdge::Right);
                } else {
                    self.session_grid.ensure_split_tree();
                }
            } else if let Some(tree) = self.session_grid.split_tree.take() {
                self.session_grid.split_tree = tree.reconcile(&self.session_grid.threads);
            }
        }
        self.session_grid.active_key = Some(incoming.clone());
        self.ensure_grid_tiles(cx);
        if self.session_grid.input_mode == GridInputMode::SharedComposer {
            self.select_key_for_grid(&incoming);
        }
        self.persist_grid_prefs();
        self.sync_grid_tiles(cx);
        cx.notify();
    }

    pub(in crate::root) fn add_thread_to_grid(&mut self, incoming: ThreadKey, cx: &mut Context<Self>) {
        if !self.session_grid.open || !self.conversation_exists(&incoming) {
            return;
        }
        if !self.session_grid.threads.contains(&incoming) {
            self.session_grid.threads.push(incoming.clone());
            self.maybe_add_to_source_group(&incoming);
            if let Some(tree) = self.session_grid.split_tree.take() {
                self.session_grid.split_tree = tree.reconcile(&self.session_grid.threads);
            }
            if self.session_grid.layout_mode == GridLayoutMode::FreeSplit {
                self.session_grid.ensure_split_tree();
            }
        }
        self.session_grid.active_key = Some(incoming.clone());
        self.ensure_grid_tiles(cx);
        if self.session_grid.input_mode == GridInputMode::SharedComposer {
            self.select_key_for_grid(&incoming);
        }
        self.persist_grid_prefs();
        self.sync_grid_tiles(cx);
        cx.notify();
    }

    fn maybe_add_to_source_group(&mut self, key: &ThreadKey) {
        if let Some(GridSource::Group(group_id)) = self.session_grid.source.clone() {
            if !self
                .session_groups
                .get(&group_id)
                .is_some_and(|group| group.threads.contains(key))
            {
                let _ = self.add_thread_to_session_group(&group_id, key);
            }
        }
    }

    pub(in crate::root) fn remove_tile_from_grid(&mut self, key: &ThreadKey, cx: &mut Context<Self>) {
        if !self.session_grid.open {
            return;
        }
        if let Some(tile) = self.session_grid.tiles.remove(key) {
            self.save_unshared_pane_draft(&tile, cx);
        }
        self.session_grid.threads.retain(|k| k != key);
        if let Some(tree) = self.session_grid.split_tree.take() {
            self.session_grid.split_tree = tree.remove_leaf(key);
        }
        if self.session_grid.threads.is_empty() {
            self.persist_thread_drafts();
            self.persist_grid_prefs();
            self.session_grid.open = false;
            self.session_grid.source = None;
            self.session_grid.active_key = None;
            self.session_grid.drag_splitter = None;
            self.session_grid.pick_target = None;
            cx.notify();
            return;
        }
        if self.session_grid.active_key.as_ref() == Some(key) {
            let next = self.session_grid.threads.first().cloned();
            self.session_grid.active_key = next.clone();
            if self.session_grid.input_mode == GridInputMode::SharedComposer
                && !self.displaying_hermes()
                && !self.displaying_web_plugin()
            {
                if let Some(next) = next {
                    self.select_key_for_grid(&next);
                }
            }
        }
        self.persist_grid_prefs();
        self.sync_grid_tiles(cx);
        cx.notify();
    }

    pub(in crate::root) fn drag_grid_splitter(&mut self, event: &gpui::MouseMoveEvent) -> bool {
        let Some(drag) = self.session_grid.drag_splitter.clone() else {
            return false;
        };
        let delta = match drag.axis {
            SplitAxis::Horizontal => f32::from(event.position.x - drag.start_pos),
            SplitAxis::Vertical => f32::from(event.position.y - drag.start_pos),
        };
        let next_ratio = clamp_ratio(drag.start_ratio + delta / drag.container_span.max(1.));
        if let Some(tree) = self.session_grid.split_tree.as_mut() {
            tree.set_ratio(drag.split_id, next_ratio);
            return true;
        }
        false
    }

    pub(in crate::root) fn finish_grid_splitter_drag(&mut self, cx: &mut Context<Self>) {
        if self.session_grid.drag_splitter.take().is_some() {
            self.persist_grid_prefs();
            self.sync_grid_tiles(cx);
            cx.notify();
        }
    }

    pub(in crate::root) fn reset_grid_splitter(&mut self, split_id: u64, cx: &mut Context<Self>) {
        if let Some(tree) = self.session_grid.split_tree.as_mut() {
            if tree.set_ratio(split_id, hisyocode_core::project::session_groups::DEFAULT_SPLIT_RATIO) {
                self.persist_grid_prefs();
                self.sync_grid_tiles(cx);
                cx.notify();
            }
        }
    }

    pub(in crate::root) fn drop_missing_grid_tiles(&mut self, cx: &mut Context<Self>) {
        if !self.session_grid.open {
            return;
        }
        let missing: Vec<ThreadKey> = self
            .session_grid
            .threads
            .iter()
            .filter(|key| !self.conversation_exists(key))
            .cloned()
            .collect();
        for key in missing {
            self.remove_tile_from_grid(&key, cx);
        }
    }

    pub(in crate::root) fn open_grid_thread_picker(&mut self, target: GridPickTarget) {
        self.conversations.cancel_pick();
        self.session_grid.pick_target = Some(target);
        let _ = self.dispatch_inner("palette.searchThreads");
    }

    pub(in crate::root) fn pick_grid_conversation(&mut self, key: &ThreadKey) -> bool {
        let Some(target) = self.session_grid.pick_target.take() else {
            return false;
        };
        self.session_grid
            .requests
            .push(GridRequest::Picked {
                target,
                key: key.clone(),
            });
        true
    }

    pub(in crate::root) fn promote_single_to_grid(
        &mut self,
        incoming: ThreadKey,
        edge: DropEdge,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(primary) = self.displayed_key() else {
            return;
        };
        if primary == incoming || !self.conversation_exists(&incoming) {
            return;
        }
        let mut tree = SplitNode::leaf(primary.clone());
        if !tree.split_leaf(&primary, incoming.clone(), edge) {
            return;
        }
        let threads = tree.leaves();
        self.open_adhoc_grid(
            threads,
            GridLayoutMode::FreeSplit,
            Some(tree),
            Some(incoming),
            Some(window),
            cx,
        );
    }

    pub(in crate::root) fn promote_pair_to_grid(
        &mut self,
        target: ThreadKey,
        incoming: ThreadKey,
        edge: DropEdge,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let (Some(primary), Some(secondary)) = (
            self.displayed_key(),
            self.conversations.split_key.clone(),
        ) else {
            return;
        };
        if incoming == primary || incoming == secondary || !self.conversation_exists(&incoming) {
            return;
        }
        let ratio = clamp_ratio(self.conversations.left_width(1000.) / 1000.);
        let (first, second) = if self.conversations.primary_on_right {
            (secondary, primary)
        } else {
            (primary, secondary)
        };
        let mut tree = SplitNode::Split {
            id: 1,
            axis: SplitAxis::Horizontal,
            ratio,
            first: Box::new(SplitNode::leaf(first)),
            second: Box::new(SplitNode::leaf(second)),
        };
        if !tree.split_leaf(&target, incoming.clone(), edge) {
            return;
        }
        let threads = tree.leaves();
        self.open_adhoc_grid(
            threads,
            GridLayoutMode::FreeSplit,
            Some(tree),
            Some(incoming),
            Some(window),
            cx,
        );
    }

    pub(in crate::root) fn run_grid_requests(&mut self, window: &Window, cx: &mut Context<Self>) {
        if !self.displaying_hermes() && !self.displaying_web_plugin() {
            self.sync_session_grid_source(cx);
            self.drop_missing_grid_tiles(cx);
        }
        if self.session_grid.requests.is_empty() {
            return;
        }
        let handle = window.window_handle();
        let owner = cx.weak_entity();
        let requests = std::mem::take(&mut self.session_grid.requests);
        cx.defer(move |cx| {
            let _ = owner.update(cx, |root, _| {
                root.conversations.main_window = Some(handle);
            });
            for req in requests {
                match req {
                    GridRequest::OpenGroup {
                        group_id,
                        focus_key,
                    } => {
                        let _ = handle.update(cx, |_, window, cx| {
                            let _ = owner.update(cx, |root, cx| {
                                root.open_session_group_grid(&group_id, focus_key, window, cx);
                            });
                        });
                    }
                    GridRequest::Activate(key) => {
                        let _ = owner.update(cx, |root, cx| {
                            root.activate_grid_tile(&key, None, cx);
                        });
                    }
                    GridRequest::Close => {
                        let _ = owner.update(cx, |root, cx| {
                            root.close_session_grid_inner(false, cx);
                        });
                    }
                    GridRequest::CloseAndSelect(key) => {
                        let _ = owner.update(cx, |root, cx| {
                            root.close_session_grid_inner(false, cx);
                            root.select_key(&key);
                            root.focus = Focus::List;
                        });
                    }
                    GridRequest::SyncSource => {
                        let _ = owner.update(cx, |root, cx| {
                            root.sync_session_grid_source(cx);
                        });
                    }
                    GridRequest::OpenFind => {
                        let _ = handle.update(cx, |_, window, cx| {
                            let _ = owner.update(cx, |root, cx| {
                                let _ = root.open_active_grid_tile_find(Some(window), cx);
                                cx.notify();
                            });
                        });
                    }
                    GridRequest::SetLayoutMode(mode) => {
                        let _ = owner.update(cx, |root, cx| {
                            root.set_grid_layout_mode(mode, cx);
                        });
                    }
                    GridRequest::ToggleInputMode => {
                        let _ = handle.update(cx, |_, window, cx| {
                            let _ = owner.update(cx, |root, cx| {
                                root.toggle_grid_input_mode(Some(window), cx);
                            });
                        });
                    }
                    GridRequest::Picked { target, key } => {
                        let _ = owner.update(cx, |root, cx| match target {
                            GridPickTarget::Add => root.add_thread_to_grid(key, cx),
                            GridPickTarget::Split { target, edge } => {
                                root.apply_grid_split(&target, key, edge, cx)
                            }
                        });
                    }
                    GridRequest::Split {
                        target,
                        incoming,
                        edge,
                    } => {
                        let _ = owner.update(cx, |root, cx| {
                            root.apply_grid_split(&target, incoming, edge, cx);
                        });
                    }
                    GridRequest::SwapOrAdd { target, incoming } => {
                        let _ = owner.update(cx, |root, cx| {
                            root.apply_grid_swap_or_add(&target, incoming, cx);
                        });
                    }
                    GridRequest::PromoteSingle { incoming, edge } => {
                        let _ = handle.update(cx, |_, window, cx| {
                            let _ = owner.update(cx, |root, cx| {
                                root.promote_single_to_grid(incoming, edge, window, cx);
                            });
                        });
                    }
                    GridRequest::PromotePair {
                        target,
                        incoming,
                        edge,
                    } => {
                        let _ = handle.update(cx, |_, window, cx| {
                            let _ = owner.update(cx, |root, cx| {
                                root.promote_pair_to_grid(target, incoming, edge, window, cx);
                            });
                        });
                    }
                }
            }
            let _ = owner.update(cx, |_, cx| cx.notify());
        });
    }

    pub(in crate::root) fn queue_grid_drop_on_tile(
        &mut self,
        target: ThreadKey,
        incoming: ThreadKey,
        edge: Option<DropEdge>,
    ) {
        if target == incoming {
            return;
        }
        match edge {
            Some(edge) => self.session_grid.requests.push(GridRequest::Split {
                target,
                incoming,
                edge,
            }),
            None => self
                .session_grid
                .requests
                .push(GridRequest::SwapOrAdd { target, incoming }),
        }
    }

    pub(in crate::root) fn render_edge_promotion_overlay(
        &self,
        target: Option<ThreadKey>,
        existing_keys: Vec<ThreadKey>,
        theme: Theme,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        if !cx.has_active_drag() {
            return Vec::new();
        }
        let edges = [
            DropEdge::Top,
            DropEdge::Bottom,
            DropEdge::Left,
            DropEdge::Right,
        ];
        edges
            .into_iter()
            .map(|edge| {
                let existing = existing_keys.clone();
                let target = target.clone();
                let zone_key = target
                    .as_ref()
                    .map(|k| k.0.as_str())
                    .unwrap_or("single");
                let selector = format!("promote-drop-{zone_key}-{edge:?}");
                let tint = ring_tint(theme);
                let base = div()
                    .id(SharedString::from(selector.clone()))
                    .debug_selector(move || selector)
                    .absolute();
                let positioned = match edge {
                    DropEdge::Top => base.top_0().left_0().right_0().h(gpui::relative(DROP_PROMOTE_BAND)),
                    DropEdge::Bottom => base.bottom_0().left_0().right_0().h(gpui::relative(DROP_PROMOTE_BAND)),
                    DropEdge::Left => base
                        .top(gpui::relative(DROP_PROMOTE_BAND))
                        .bottom(gpui::relative(DROP_PROMOTE_BAND))
                        .left_0()
                        .w(gpui::relative(DROP_PROMOTE_BAND)),
                    DropEdge::Right => base
                        .top(gpui::relative(DROP_PROMOTE_BAND))
                        .bottom(gpui::relative(DROP_PROMOTE_BAND))
                        .right_0()
                        .w(gpui::relative(DROP_PROMOTE_BAND)),
                };
                let existing_for_drop = existing.clone();
                positioned
                    .can_drop(move |source, _, _| {
                        source
                            .downcast_ref::<SidebarItem>()
                            .is_some_and(|item| match item {
                                SidebarItem::Thread(key) => !existing_for_drop.contains(key),
                                _ => false,
                            })
                    })
                    .drag_over::<SidebarItem>(move |style, _, _, _| {
                        style.border_2().border_color(rgb(theme.ring)).bg(tint)
                    })
                    .on_drop(cx.listener(move |root, source: &SidebarItem, _, cx| {
                        let SidebarItem::Thread(incoming) = source else {
                            return;
                        };
                        if existing.contains(incoming) {
                            return;
                        }
                        if let Some(target_key) = target.clone() {
                            root.session_grid.requests.push(GridRequest::PromotePair {
                                target: target_key,
                                incoming: incoming.clone(),
                                edge,
                            });
                        } else {
                            root.session_grid
                                .requests
                                .push(GridRequest::PromoteSingle {
                                    incoming: incoming.clone(),
                                    edge,
                                });
                        }
                        cx.notify();
                    }))
                    .into_any_element()
            })
            .collect()
    }

    pub(in crate::root) fn render_session_grid(
        &mut self,
        widths: &WindowWidths,
        viewport_height: Pixels,
        views: &super::root_regions::WindowRegions,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = Theme::current();
        self.ensure_grid_tiles(cx);
        let input_mode = self.session_grid.input_mode;
        let min_h = self.session_grid.min_tile_height();
        let measured = self.session_grid.measured.get();
        let avail_w = if f32::from(measured.width) > 1. {
            f32::from(measured.width)
        } else {
            widths.conversation.max(MIN_TILE_W)
        };
        let header_h = f32::from(theme::TOPBAR_H.to_pixels(window.rem_size()));
        let shared_composer_est = if input_mode == GridInputMode::SharedComposer {
            160.
        } else {
            0.
        };
        let avail_h = if f32::from(measured.height) > 1. {
            f32::from(measured.height)
        } else {
            (f32::from(viewport_height) - header_h - shared_composer_est).max(min_h)
        };
        self.session_grid.last_avail.set((avail_w, avail_h));

        let sizes = compute_tile_widths(
            self.session_grid.layout_mode,
            &self.session_grid.threads,
            self.session_grid.split_tree.as_ref(),
            avail_w,
            avail_h,
            min_h,
        );
        self.sync_grid_tiles_with_sizes(&sizes, None, cx);

        let header = self.render_grid_header(theme, cx);
        let measured_cell = self.session_grid.measured.clone();
        let measure_canvas = canvas(
            |bounds, _, _| bounds.size,
            move |_, size, _, _| {
                if f32::from(size.width) > 1. && f32::from(size.height) > 1. {
                    measured_cell.set(size);
                }
            },
        )
        .absolute()
        .inset_0();

        let body = if self.session_grid.threads.is_empty() {
            div()
                .flex_1()
                .flex()
                .items_center()
                .justify_center()
                .child(ui::empty_message(
                    Some(self.label("追加できるスレッドがありません").into()),
                    theme,
                ))
                .into_any_element()
        } else {
            match self.session_grid.layout_mode {
                GridLayoutMode::AutoGrid => {
                    let n = self.session_grid.threads.len();
                    let (cols, rows) = auto_grid_dims(n, avail_w, MIN_TILE_W);
                    let visible_rows = rows.min(3).max(1);
                    let row_h = ((avail_h - GRID_DIVIDER * visible_rows.saturating_sub(1) as f32)
                        / visible_rows as f32)
                        .max(min_h);
                    let threads = self.session_grid.threads.clone();
                    let mut col_div = div().flex().flex_col().w_full().min_w_0();
                    for (row_idx, chunk) in threads.chunks(cols.max(1)).enumerate() {
                        if row_idx > 0 {
                            col_div = col_div.child(div().h(px(GRID_DIVIDER)).w_full().flex_shrink_0());
                        }
                        let k = chunk.len();
                        let tile_w = ((avail_w - GRID_DIVIDER * k.saturating_sub(1) as f32) / k as f32)
                            .max(MIN_TILE_W);
                        let mut row_div = div().flex().flex_row().h(px(row_h)).flex_shrink_0();
                        for (col_idx, key) in chunk.iter().enumerate() {
                            if col_idx > 0 {
                                row_div = row_div.child(div().w(px(GRID_DIVIDER)).h_full().flex_shrink_0());
                            }
                            row_div = row_div.child(self.render_grid_tile(key, tile_w, row_h, theme, cx));
                        }
                        col_div = col_div.child(row_div);
                    }
                    div()
                        .id("session-grid-scroll")
                        .flex_1()
                        .min_w_0()
                        .min_h_0()
                        .overflow_scroll()
                        .track_scroll(&self.session_grid.scroll)
                        .child(col_div)
                        .into_any_element()
                }
                GridLayoutMode::Horizontal => {
                    let n = self.session_grid.threads.len();
                    let tile_w = ((avail_w - GRID_DIVIDER * n.saturating_sub(1) as f32) / n as f32)
                        .max(MIN_TILE_W);
                    let tile_h = avail_h.max(min_h);
                    let threads = self.session_grid.threads.clone();
                    let mut row_div = div().flex().flex_row().h(px(tile_h)).flex_shrink_0();
                    for (idx, key) in threads.iter().enumerate() {
                        if idx > 0 {
                            row_div = row_div.child(div().w(px(GRID_DIVIDER)).h_full().flex_shrink_0());
                        }
                        row_div = row_div.child(self.render_grid_tile(key, tile_w, tile_h, theme, cx));
                    }
                    div()
                        .id("session-grid-scroll")
                        .flex_1()
                        .min_w_0()
                        .min_h_0()
                        .overflow_x_scroll()
                        .track_scroll(&self.session_grid.scroll)
                        .child(row_div)
                        .into_any_element()
                }
                GridLayoutMode::Vertical => {
                    let n = self.session_grid.threads.len();
                    let tile_w = avail_w.max(MIN_TILE_W);
                    let tile_h = ((avail_h - GRID_DIVIDER * n.saturating_sub(1) as f32) / n as f32)
                        .max(min_h);
                    let threads = self.session_grid.threads.clone();
                    let mut col_div = div().flex().flex_col().w(px(tile_w)).flex_shrink_0();
                    for (idx, key) in threads.iter().enumerate() {
                        if idx > 0 {
                            col_div = col_div.child(div().h(px(GRID_DIVIDER)).w_full().flex_shrink_0());
                        }
                        col_div = col_div.child(self.render_grid_tile(key, tile_w, tile_h, theme, cx));
                    }
                    div()
                        .id("session-grid-scroll")
                        .flex_1()
                        .min_w_0()
                        .min_h_0()
                        .overflow_y_scroll()
                        .track_scroll(&self.session_grid.scroll)
                        .child(col_div)
                        .into_any_element()
                }
                GridLayoutMode::FreeSplit => {
                    self.session_grid.ensure_split_tree();
                    let tree = self.session_grid.split_tree.clone().unwrap();
                    let req_w = avail_w.max(
                        tree.min_cols() as f32 * MIN_TILE_W
                            + tree.min_cols().saturating_sub(1) as f32 * GRID_DIVIDER,
                    );
                    let req_h = avail_h.max(
                        tree.min_rows() as f32 * min_h
                            + tree.min_rows().saturating_sub(1) as f32 * GRID_DIVIDER,
                    );
                    let root_node = self.render_split_node(&tree, req_w, req_h, min_h, theme, cx);
                    div()
                        .id("session-grid-scroll")
                        .flex_1()
                        .min_w_0()
                        .min_h_0()
                        .overflow_scroll()
                        .track_scroll(&self.session_grid.scroll)
                        .child(root_node)
                        .into_any_element()
                }
            }
        };

        let shared_composer = if input_mode == GridInputMode::SharedComposer {
            if let Some(active) = self.session_grid.active_key.clone() {
                let anchor = self.provider_switch.store.resolve_anchor(&active);
                if self.conversation_exists(&anchor) && self.displayed_key().as_ref() != Some(&anchor)
                {
                    self.select_key_for_grid(&anchor);
                }
                Some(self.render_shared_grid_composer(
                    widths,
                    viewport_height,
                    views,
                    theme,
                    window,
                    cx,
                ))
            } else {
                None
            }
        } else {
            None
        };

        div()
            .id("session-grid")
            .debug_selector(|| "session-grid".into())
            .flex()
            .flex_col()
            .flex_1()
            .min_w_0()
            .min_h_0()
            .h_full()
            .bg(rgb(theme.bg[1]))
            .child(header)
            .child(
                div()
                    .relative()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_w_0()
                    .min_h_0()
                    .overflow_hidden()
                    .child(measure_canvas)
                    .child(body),
            )
            .children(shared_composer)
            .into_any_element()
    }

    fn render_grid_header(&self, theme: Theme, cx: &mut Context<Self>) -> AnyElement {
        let title = match &self.session_grid.source {
            Some(GridSource::Group(id)) => self
                .session_groups
                .get(id)
                .map(|group| group.name.clone())
                .unwrap_or_else(|| self.label("グループ表示").to_owned()),
            Some(GridSource::Project(id)) => self
                .agent_projects
                .entries
                .iter()
                .find(|project| project.id.to_string() == *id)
                .map(|project| project.name.clone())
                .unwrap_or_else(|| self.label("グループ表示").to_owned()),
            Some(GridSource::AdHoc) | None => self.label("グループ表示").to_owned(),
        };
        let count = self.session_grid.threads.len();
        let active_mode = self.session_grid.layout_mode;
        let active_input = self.session_grid.input_mode;
        let can_save_as_group = matches!(
            self.session_grid.source,
            Some(GridSource::AdHoc | GridSource::Project(_))
        );
        let group_id_for_add = match &self.session_grid.source {
            Some(GridSource::Group(id)) => Some(id.clone()),
            _ => None,
        };

        let mode_buttons = GridLayoutMode::ALL.into_iter().map(|mode| {
            let selector = format!("grid-mode-{mode:?}");
            let active = active_mode == mode;
            ui::compact_button(
                SharedString::from(selector.clone()),
                self.label(mode.label()),
                if active {
                    ButtonVariant::Primary
                } else {
                    ButtonVariant::Ghost
                },
                false,
                true,
                theme,
            )
            .debug_selector(move || selector)
            .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                root.set_grid_layout_mode(mode, cx);
            }))
        });

        let input_buttons = [GridInputMode::PerTile, GridInputMode::SharedComposer]
            .into_iter()
            .map(|mode| {
                let selector = format!("grid-input-{mode:?}");
                let active = active_input == mode;
                ui::compact_button(
                    SharedString::from(selector.clone()),
                    self.label(mode.label()),
                    if active {
                        ButtonVariant::Secondary
                    } else {
                        ButtonVariant::Ghost
                    },
                    false,
                    true,
                    theme,
                )
                .debug_selector(move || selector)
                .on_click(cx.listener(move |root, _: &ClickEvent, window, cx| {
                    root.set_grid_input_mode(mode, Some(window), cx);
                }))
            });

        div()
            .id("session-grid-header")
            .debug_selector(|| "session-grid-header".into())
            .flex()
            .items_center()
            .gap_2()
            .flex_shrink_0()
            .w_full()
            .min_w_0()
            .h(theme::TOPBAR_H)
            .px(theme::SP_3)
            .border_b_1()
            .border_color(rgb(theme.line))
            .bg(rgb(theme.bg[0]))
            .child(
                theme::single_line(title)
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .flex_shrink_0(),
            )
            .child(
                div()
                    .flex_shrink_0()
                    .text_size(theme::TEXT_XS)
                    .text_color(rgb(theme.fg[1]))
                    .child(format!("{count}")),
            )
            .child(div().flex_1().min_w_0())
            .child(div().flex().items_center().gap_1().flex_shrink_0().children(mode_buttons))
            .child(div().w(px(1.)).h(px(16.)).flex_shrink_0().bg(rgb(theme.line)))
            .child(div().flex().items_center().gap_1().flex_shrink_0().children(input_buttons))
            .child(
                ui::icon_button(
                    "grid-add-thread",
                    Icon::Plus,
                    self.label("スレッドを追加"),
                    ButtonVariant::Ghost,
                    false,
                    true,
                    theme,
                )
                .debug_selector(|| "grid-add-thread".into())
                .on_click(cx.listener(move |root, _: &ClickEvent, window, cx| {
                    if let Some(id) = group_id_for_add.clone() {
                        root.open_session_group_picker(id);
                        root.ensure_focus(cx).focus(window);
                    } else {
                        root.open_grid_thread_picker(GridPickTarget::Add);
                        root.ensure_focus(cx).focus(window);
                    }
                    cx.notify();
                })),
            )
            .when(can_save_as_group, |header| {
                header.child(
                    ui::compact_button(
                        "grid-save-as-group",
                        self.label("グループとして保存"),
                        ButtonVariant::Secondary,
                        false,
                        true,
                        theme,
                    )
                    .debug_selector(|| "grid-save-as-group".into())
                    .on_click(cx.listener(|root, _: &ClickEvent, window, cx| {
                        let threads = root.session_grid.threads.clone();
                        root.open_session_group_creator_with_threads(threads, true);
                        root.ensure_focus(cx).focus(window);
                        cx.notify();
                    })),
                )
            })
            .child(
                ui::compact_button(
                    "grid-close",
                    self.label("単一表示へ"),
                    ButtonVariant::Ghost,
                    false,
                    true,
                    theme,
                )
                .debug_selector(|| "grid-close".into())
                .on_click(cx.listener(|root, _: &ClickEvent, _, cx| {
                    root.close_session_grid(cx);
                })),
            )
            .into_any_element()
    }

    fn render_split_node(
        &self,
        node: &SplitNode,
        w: f32,
        h: f32,
        min_h: f32,
        theme: Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        match node {
            SplitNode::Leaf { thread } => self.render_grid_tile(thread, w, h, theme, cx),
            SplitNode::Split {
                id,
                axis,
                ratio,
                first,
                second,
            } => {
                let (fw, fh, sw, sh, usable) = split_spans(*axis, *ratio, first, second, w, h, min_h);
                let first_el = self.render_split_node(first, fw, fh, min_h, theme, cx);
                let second_el = self.render_split_node(second, sw, sh, min_h, theme, cx);
                let split_id = *id;
                let axis = *axis;
                let start_ratio = match axis {
                    SplitAxis::Horizontal => fw / usable.max(1.),
                    SplitAxis::Vertical => fh / usable.max(1.),
                };
                let selector = format!("grid-splitter-{split_id}");
                let splitter = div()
                    .id(SharedString::from(selector.clone()))
                    .debug_selector(move || selector)
                    .flex_shrink_0()
                    .flex()
                    .items_center()
                    .justify_center()
                    .cursor(match axis {
                        SplitAxis::Horizontal => CursorStyle::ResizeLeftRight,
                        SplitAxis::Vertical => CursorStyle::ResizeUpDown,
                    })
                    .tooltip(theme::tooltip(self.label("分割幅を調整")))
                    .when(axis == SplitAxis::Horizontal, |bar| {
                        bar.w(px(GRID_DIVIDER))
                            .h(px(h))
                            .child(div().w(px(1.)).h_full().bg(rgb(theme.line)))
                    })
                    .when(axis == SplitAxis::Vertical, |bar| {
                        bar.h(px(GRID_DIVIDER))
                            .w(px(w))
                            .child(div().h(px(1.)).w_full().bg(rgb(theme.line)))
                    })
                    .on_mouse_down(
                        gpui::MouseButton::Left,
                        cx.listener(move |root, event: &gpui::MouseDownEvent, _, cx| {
                            if event.click_count >= 2 {
                                root.reset_grid_splitter(split_id, cx);
                                cx.stop_propagation();
                                return;
                            }
                            let start_pos = match axis {
                                SplitAxis::Horizontal => event.position.x,
                                SplitAxis::Vertical => event.position.y,
                            };
                            root.session_grid.drag_splitter = Some(GridSplitterDrag {
                                split_id,
                                axis,
                                start_pos,
                                start_ratio,
                                container_span: usable.max(1.),
                            });
                            cx.stop_propagation();
                        }),
                    );
                match axis {
                    SplitAxis::Horizontal => div()
                        .flex()
                        .flex_row()
                        .w(px(w))
                        .h(px(h))
                        .flex_shrink_0()
                        .child(first_el)
                        .child(splitter)
                        .child(second_el)
                        .into_any_element(),
                    SplitAxis::Vertical => div()
                        .flex()
                        .flex_col()
                        .w(px(w))
                        .h(px(h))
                        .flex_shrink_0()
                        .child(first_el)
                        .child(splitter)
                        .child(second_el)
                        .into_any_element(),
                }
            }
        }
    }

    fn render_grid_tile(
        &self,
        key: &ThreadKey,
        tile_w: f32,
        tile_h: f32,
        theme: Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let active = self.session_grid.active_key.as_ref() == Some(key);
        let selector = format!("grid-tile-{}", key.0);
        let inner_w = (tile_w - 2.).max(0.);
        let inner_h = (tile_h - 2.).max(0.);
        let content = if let Some(tile) = self.session_grid.tiles.get(key) {
            let style = div()
                .w(px(inner_w))
                .h(px(inner_h))
                .flex_shrink_0()
                .style()
                .clone();
            gpui::AnyView::from(tile.clone()).cached(style).into_any_element()
        } else {
            div().w(px(inner_w)).h(px(inner_h)).into_any_element()
        };

        let drop_zones = if cx.has_active_drag() {
            self.render_tile_drop_zones(key, theme, cx)
        } else {
            Vec::new()
        };

        div()
            .id(SharedString::from(selector.clone()))
            .debug_selector(move || selector)
            .relative()
            .w(px(tile_w))
            .h(px(tile_h))
            .flex_shrink_0()
            .overflow_hidden()
            .border_1()
            .border_color(rgb(if active { theme.ring } else { theme.line }))
            .child(content)
            .children(drop_zones)
            .into_any_element()
    }

    fn render_tile_drop_zones(
        &self,
        target: &ThreadKey,
        theme: Theme,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        let zones: [(Option<DropEdge>, &str); 5] = [
            (Some(DropEdge::Top), "top"),
            (Some(DropEdge::Bottom), "bottom"),
            (Some(DropEdge::Left), "left"),
            (Some(DropEdge::Right), "right"),
            (None, "center"),
        ];
        zones
            .into_iter()
            .map(|(edge, name)| {
                let target_key = target.clone();
                let target_for_tile = target.clone();
                let target_for_sidebar = target.clone();
                let target_for_can_tile = target.clone();
                let selector = format!("grid-drop-{}-{name}", target.0);
                let tint = ring_tint(theme);
                let base = div()
                    .id(SharedString::from(selector.clone()))
                    .debug_selector(move || selector)
                    .absolute();
                let positioned = match edge {
                    Some(DropEdge::Top) => {
                        base.top_0().left_0().right_0().h(gpui::relative(DROP_EDGE_BAND))
                    }
                    Some(DropEdge::Bottom) => {
                        base.bottom_0().left_0().right_0().h(gpui::relative(DROP_EDGE_BAND))
                    }
                    Some(DropEdge::Left) => base
                        .top(gpui::relative(DROP_EDGE_BAND))
                        .bottom(gpui::relative(DROP_EDGE_BAND))
                        .left_0()
                        .w(gpui::relative(DROP_EDGE_BAND)),
                    Some(DropEdge::Right) => base
                        .top(gpui::relative(DROP_EDGE_BAND))
                        .bottom(gpui::relative(DROP_EDGE_BAND))
                        .right_0()
                        .w(gpui::relative(DROP_EDGE_BAND)),
                    None => base
                        .top(gpui::relative(DROP_EDGE_BAND))
                        .bottom(gpui::relative(DROP_EDGE_BAND))
                        .left(gpui::relative(DROP_EDGE_BAND))
                        .right(gpui::relative(DROP_EDGE_BAND)),
                };
                positioned
                    .can_drop(move |source, _, _| {
                        if let Some(GridDragItem::Tile(k)) = source.downcast_ref::<GridDragItem>() {
                            return *k != target_for_can_tile;
                        }
                        if let Some(SidebarItem::Thread(k)) = source.downcast_ref::<SidebarItem>() {
                            return *k != target_key;
                        }
                        false
                    })
                    .drag_over::<GridDragItem>(move |style, _, _, _| {
                        style.border_2().border_color(rgb(theme.ring)).bg(tint)
                    })
                    .drag_over::<SidebarItem>(move |style, _, _, _| {
                        style.border_2().border_color(rgb(theme.ring)).bg(tint)
                    })
                    .on_drop(cx.listener(move |root, source: &GridDragItem, _, cx| {
                        let GridDragItem::Tile(incoming) = source;
                        root.queue_grid_drop_on_tile(target_for_tile.clone(), incoming.clone(), edge);
                        cx.notify();
                    }))
                    .on_drop(cx.listener(move |root, source: &SidebarItem, _, cx| {
                        let SidebarItem::Thread(incoming) = source else {
                            return;
                        };
                        root.queue_grid_drop_on_tile(
                            target_for_sidebar.clone(),
                            incoming.clone(),
                            edge,
                        );
                        cx.notify();
                    }))
                    .into_any_element()
            })
            .collect()
    }

    fn render_shared_grid_composer(
        &mut self,
        widths: &WindowWidths,
        viewport_height: Pixels,
        views: &super::root_regions::WindowRegions,
        theme: Theme,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let content_width = widths.content.min(widths.conversation - f32::from(theme::SP_4) * 2.).max(0.);
        let target_title = self
            .session_grid
            .active_key
            .as_ref()
            .map(|key| {
                if let Some((remote, thread)) = self.remote_conversation(key) {
                    remote
                        .session(thread)
                        .map(|session| self.presented_title(session).to_owned())
                        .or_else(|| {
                            remote
                                .panel
                                .threads
                                .iter()
                                .find(|info| info.thread_id == *thread)
                                .and_then(|info| info.prompt_title.clone())
                        })
                        .unwrap_or_else(|| thread.0.clone())
                } else if let Some(session) = self.sidebar_session(key) {
                    self.presented_title(session).to_owned()
                } else {
                    key.0.clone()
                }
            })
            .unwrap_or_default();
        let composer_popups = self.render_composer_popups(px(content_width), viewport_height, window, cx);
        let target_pill = div()
            .id("grid-shared-target")
            .debug_selector(|| "grid-shared-target".into())
            .flex()
            .items_center()
            .gap_1()
            .px(theme::SP_2)
            .py(theme::SP_HALF)
            .rounded(theme::R_SM)
            .border_1()
            .border_color(rgb(theme.line))
            .bg(rgb(theme.card))
            .text_size(theme::TEXT_XS)
            .text_color(rgb(theme.fg[1]))
            .child(self.label("入力先"))
            .child(
                theme::single_line(target_title)
                    .text_color(rgb(theme.fg[0]))
                    .font_weight(gpui::FontWeight::MEDIUM),
            );
        div()
            .id("grid-shared-composer")
            .debug_selector(|| "grid-shared-composer".into())
            .flex()
            .flex_col()
            .flex_shrink_0()
            .w_full()
            .border_t_1()
            .border_color(rgb(theme.line))
            .bg(rgb(theme.bg[1]))
            .pt(theme::SP_2)
            .pb(theme::SP_4)
            .child(
                div()
                    .relative()
                    .flex()
                    .flex_col()
                    .w(px(content_width))
                    .min_w_0()
                    .mx_auto()
                    .children(composer_popups)
                    .child(div().flex().items_center().pb(theme::SP_1).child(target_pill))
                    .child(
                        div()
                            .id("composer-dock")
                            .flex()
                            .flex_col()
                            .min_h_0()
                            .overflow_y_scroll()
                            .child(
                                div()
                                    .id("composer-context")
                                    .flex()
                                    .flex_col()
                                    .flex_shrink_0()
                                    .max_h(viewport_height * 0.16)
                                    .overflow_y_scroll()
                                    .child(ui::animated_height(
                                        "composer-queue-height",
                                        px(content_width),
                                        self.render_queue(cx),
                                        theme::MOTION_BASE,
                                    ))
                                    .child(self.render_guest_replies(theme, cx))
                                    .child(self.render_context_chips(cx)),
                            )
                            .child(self.render_composer_notices(px(content_width), cx))
                            .child(ui::animated_height(
                                "approval-dock-height",
                                px(content_width),
                                self.render_approval_dock(cx),
                                theme::MOTION_BASE,
                            )),
                    )
                    .child(views.composer.clone()),
            )
            .into_any_element()
    }
}

#[cfg(test)]
mod tests;
