//! Independent code reader state: split layout, tabs, JumpStack, line selection, and async highlight cache.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use gpui::{
    Context, FocusHandle, HighlightStyle, Pixels, ScrollHandle, ScrollStrategy,
    UniformListScrollHandle,
};
use hisyocode_core::context_chips;
use hisyocode_core::text::file_view::{self, Kind};
use hisyocode_core::ui_prefs::{SplitAxisPref, clamp_split_ratio};

use crate::theme::Theme;

use super::highlight::{self, HighlightedLines, TokenKind};
use super::lsp_ui::FlatSymbol;

pub(in crate::root) const MAX_JUMP_STACK: usize = 64;

/// Longest line prefix (in UTF-8 bytes) that is shaped and painted; the rest is elided with `…`.
pub(in crate::root) const MAX_DISPLAY_LINE_BYTES: usize = 4_096;

/// Cut `line` to at most `MAX_DISPLAY_LINE_BYTES` on a UTF-8 boundary.
/// Returns the visible source prefix and whether anything was cut.
pub(in crate::root) fn display_prefix(line: &str) -> (&str, bool) {
    if line.len() <= MAX_DISPLAY_LINE_BYTES {
        return (line, false);
    }
    (&line[..line.floor_char_boundary(MAX_DISPLAY_LINE_BYTES)], true)
}

/// Display string for one source line: tabs expanded to 4 spaces, long lines elided with `…`.
/// Returns the source prefix that the display string covers (for token and hit-test mapping).
pub(in crate::root) fn display_line(line: &str) -> (&str, String) {
    let (shown, cut) = display_prefix(line);
    let mut display = shown.replace('\t', "    ");
    if cut {
        display.push('…');
    }
    (shown, display)
}

/// Display width units used to pick the widest row, measured over the displayed prefix only.
pub(in crate::root) fn display_width(line: &str) -> usize {
    let (shown, cut) = display_prefix(line);
    shown
        .chars()
        .map(|ch| {
            if ch == '\t' {
                4
            } else if ch.is_ascii() {
                1
            } else {
                2
            }
        })
        .sum::<usize>()
        + usize::from(cut)
}

/// Map line-relative byte token spans from `original` (where `\t` is 1 byte)
/// into `display` byte offsets (where each `\t` is expanded to 4 spaces).
/// Tokens are expected in ascending order; a single forward cursor counts tabs.
pub(in crate::root) fn line_token_highlights(
    original: &str,
    tokens: &[(Range<u32>, TokenKind)],
    theme: &Theme,
) -> Vec<(Range<usize>, HighlightStyle)> {
    if tokens.is_empty() {
        return Vec::new();
    }
    let bytes = original.as_bytes();
    let mut pos = 0usize;
    let mut tabs = 0usize;
    let mut tabs_before = |target: usize| -> usize {
        if target < pos {
            pos = 0;
            tabs = 0;
        }
        tabs += bytes[pos..target].iter().filter(|&&b| b == b'\t').count();
        pos = target;
        tabs
    };
    let mut out = Vec::with_capacity(tokens.len());
    for (range, kind) in tokens {
        let start = range.start as usize;
        let end = range.end as usize;
        if start >= end
            || end > original.len()
            || !original.is_char_boundary(start)
            || !original.is_char_boundary(end)
        {
            continue;
        }
        let d_start = start + tabs_before(start) * 3;
        let d_end = end + tabs_before(end) * 3;
        out.push((d_start..d_end, highlight::token_highlight_style(*kind, theme)));
    }
    out
}

pub(in crate::root) fn compute_line_ranges(text: &str) -> (Vec<Range<usize>>, usize) {
    let mut ranges = Vec::new();
    let mut widest = 0usize;
    let mut max_width = 0usize;
    let mut start = 0usize;
    for line in text.split('\n') {
        let end = start + line.trim_end_matches('\r').len();
        let width = display_width(line);
        if width > max_width {
            max_width = width;
            widest = ranges.len();
        }
        ranges.push(start..end);
        start += line.len() + 1;
    }
    if ranges.is_empty() {
        ranges.push(0..0);
    }
    (ranges, widest)
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub(in crate::root) struct PaneId(pub(in crate::root) usize);

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(in crate::root) enum SplitAxis {
    #[default]
    Horizontal,
    Vertical,
}

impl SplitAxis {
    pub(in crate::root) fn toggle(self) -> Self {
        match self {
            Self::Horizontal => Self::Vertical,
            Self::Vertical => Self::Horizontal,
        }
    }
}

impl From<SplitAxisPref> for SplitAxis {
    fn from(pref: SplitAxisPref) -> Self {
        match pref {
            SplitAxisPref::Horizontal => Self::Horizontal,
            SplitAxisPref::Vertical => Self::Vertical,
        }
    }
}

impl From<SplitAxis> for SplitAxisPref {
    fn from(axis: SplitAxis) -> Self {
        match axis {
            SplitAxis::Horizontal => Self::Horizontal,
            SplitAxis::Vertical => Self::Vertical,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub(in crate::root) enum ReaderLayout {
    Single(PaneId),
    Split {
        axis: SplitAxis,
        ratio: f32,
        primary: PaneId,
        secondary: PaneId,
    },
}

impl ReaderLayout {
    pub(in crate::root) fn primary(&self) -> PaneId {
        match self {
            Self::Single(id) | Self::Split { primary: id, .. } => *id,
        }
    }

    #[cfg(test)]
    pub(in crate::root) fn is_split(&self) -> bool {
        matches!(self, Self::Split { .. })
    }

    pub(in crate::root) fn split_axis(&self) -> Option<SplitAxis> {
        match self {
            Self::Single(_) => None,
            Self::Split { axis, .. } => Some(*axis),
        }
    }

    #[cfg(test)]
    pub(in crate::root) fn split_ratio(&self) -> Option<f32> {
        match self {
            Self::Single(_) => None,
            Self::Split { ratio, .. } => Some(*ratio),
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(in crate::root) struct JumpStack {
    entries: Vec<(PathBuf, usize, usize)>,
    index: Option<usize>,
}

impl JumpStack {
    pub(in crate::root) fn new() -> Self {
        Self::default()
    }

    pub(in crate::root) fn push(&mut self, path: PathBuf, line: usize, col: usize) {
        let entry = (path, line, col);
        if let Some(idx) = self.index {
            if self.entries.get(idx) == Some(&entry) {
                return;
            }
            self.entries.truncate(idx + 1);
        }
        self.entries.push(entry);
        if self.entries.len() > MAX_JUMP_STACK {
            let overflow = self.entries.len() - MAX_JUMP_STACK;
            self.entries.drain(0..overflow);
        }
        self.index = Some(self.entries.len() - 1);
    }

    pub(in crate::root) fn go_back(&mut self) -> Option<&(PathBuf, usize, usize)> {
        let idx = self.index?;
        if idx == 0 {
            return None;
        }
        let next = idx - 1;
        self.index = Some(next);
        self.entries.get(next)
    }

    pub(in crate::root) fn go_forward(&mut self) -> Option<&(PathBuf, usize, usize)> {
        let idx = self.index?;
        if idx + 1 >= self.entries.len() {
            return None;
        }
        let next = idx + 1;
        self.index = Some(next);
        self.entries.get(next)
    }

    pub(in crate::root) fn can_go_back(&self) -> bool {
        self.index.is_some_and(|idx| idx > 0)
    }

    pub(in crate::root) fn can_go_forward(&self) -> bool {
        self.index
            .is_some_and(|idx| idx + 1 < self.entries.len())
    }

    #[cfg(test)]
    pub(in crate::root) fn current(&self) -> Option<&(PathBuf, usize, usize)> {
        self.index.and_then(|idx| self.entries.get(idx))
    }

    #[cfg(test)]
    pub(in crate::root) fn len(&self) -> usize {
        self.entries.len()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::root) struct LineRangeSelection {
    pub(in crate::root) anchor: usize,
    pub(in crate::root) head: usize,
}

impl LineRangeSelection {
    pub(in crate::root) fn single(line: usize) -> Self {
        Self {
            anchor: line,
            head: line,
        }
    }

    /// Inclusive 0-based `(start, end)`.
    pub(in crate::root) fn bounds(&self) -> (usize, usize) {
        if self.anchor <= self.head {
            (self.anchor, self.head)
        } else {
            (self.head, self.anchor)
        }
    }

    pub(in crate::root) fn contains(&self, line: usize) -> bool {
        let (start, end) = self.bounds();
        line >= start && line <= end
    }

    /// Inclusive 1-based `(start_line, end_line)`.
    pub(in crate::root) fn one_based_bounds(&self) -> (usize, usize) {
        let (start, end) = self.bounds();
        (start + 1, end + 1)
    }
}

#[derive(Clone)]
pub(in crate::root) struct ReaderTab {
    pub(in crate::root) path: Arc<Path>,
    pub(in crate::root) text: Arc<str>,
    pub(in crate::root) line_ranges: Arc<[Range<usize>]>,
    pub(in crate::root) widest_line: usize,
    pub(in crate::root) scroll: UniformListScrollHandle,
    pub(in crate::root) target: Option<usize>,
    pub(in crate::root) target_col: Option<usize>,
    pub(in crate::root) highlights: Option<HighlightedLines>,
    pub(in crate::root) highlight_generation: u64,
    pub(in crate::root) remote: bool,
    pub(in crate::root) snapshot_label: Option<&'static str>,
    pub(in crate::root) kind: Kind,
    pub(in crate::root) editable: bool,
    /// Syntax-tree symbols computed once when the language server has none to offer.
    pub(in crate::root) fallback_symbols: Option<Arc<[FlatSymbol]>>,
}

impl ReaderTab {
    pub(in crate::root) fn from_text(
        path: impl Into<Arc<Path>>,
        text: Arc<str>,
        kind: Kind,
        editable: bool,
        remote: bool,
        snapshot_label: Option<&'static str>,
    ) -> Self {
        let (line_ranges, widest_line) = compute_line_ranges(&text);
        Self::with_line_index(path, text, line_ranges.into(), widest_line, kind, editable, remote, snapshot_label)
    }

    /// Build a tab from an already computed line index (no rescan of `text`).
    #[allow(clippy::too_many_arguments)]
    pub(in crate::root) fn with_line_index(
        path: impl Into<Arc<Path>>,
        text: Arc<str>,
        line_ranges: Arc<[Range<usize>]>,
        widest_line: usize,
        kind: Kind,
        editable: bool,
        remote: bool,
        snapshot_label: Option<&'static str>,
    ) -> Self {
        Self {
            path: path.into(),
            text,
            line_ranges,
            widest_line,
            scroll: UniformListScrollHandle::default(),
            target: None,
            target_col: None,
            highlights: None,
            highlight_generation: 0,
            remote,
            snapshot_label,
            kind,
            editable,
            fallback_symbols: None,
        }
    }

    /// Source text of line `index` (0-based), excluding the line terminator.
    pub(in crate::root) fn line_text(&self, index: usize) -> Option<&str> {
        self.text.get(self.line_ranges.get(index)?.clone())
    }

    pub(in crate::root) fn duplicate_for_split(&self) -> Self {
        Self {
            path: self.path.clone(),
            text: self.text.clone(),
            line_ranges: self.line_ranges.clone(),
            widest_line: self.widest_line,
            scroll: UniformListScrollHandle::default(),
            target: self.target,
            target_col: self.target_col,
            highlights: self.highlights.clone(),
            highlight_generation: self.highlight_generation,
            remote: self.remote,
            snapshot_label: self.snapshot_label,
            kind: self.kind,
            editable: self.editable,
            fallback_symbols: self.fallback_symbols.clone(),
        }
    }

    pub(in crate::root) fn scroll_to_line(&mut self, line: Option<usize>, col: Option<usize>) {
        let max_index = self.line_ranges.len().saturating_sub(1);
        self.target = line.map(|line| line.saturating_sub(1).min(max_index));
        self.target_col = col.filter(|&c| c > 0);
        if let Some(index) = self.target {
            self.scroll
                .scroll_to_item_strict(index, ScrollStrategy::Center);
        }
    }
}

pub(in crate::root) struct ReaderPane {
    pub(in crate::root) tabs: Vec<ReaderTab>,
    pub(in crate::root) active: Option<usize>,
    pub(in crate::root) tab_scroll: ScrollHandle,
    pub(in crate::root) jump_stack: JumpStack,
    pub(in crate::root) selection: Option<LineRangeSelection>,
    pub(in crate::root) selection_dragging: bool,
    pub(in crate::root) load_generation: u64,
    pub(in crate::root) last_error: Option<String>,
    pub(in crate::root) focus_handle: Option<FocusHandle>,
    /// Latest highlight job generation for this pane; background jobs skip when superseded.
    pub(in crate::root) highlight_latest: Arc<AtomicU64>,
}

impl ReaderPane {
    fn new(_id: PaneId) -> Self {
        Self {
            tabs: Vec::new(),
            active: None,
            tab_scroll: ScrollHandle::new(),
            jump_stack: JumpStack::new(),
            selection: None,
            selection_dragging: false,
            load_generation: 0,
            last_error: None,
            focus_handle: None,
            highlight_latest: Arc::new(AtomicU64::new(0)),
        }
    }

    pub(in crate::root) fn active_tab(&self) -> Option<&ReaderTab> {
        self.active.and_then(|index| self.tabs.get(index))
    }

    pub(in crate::root) fn active_tab_mut(&mut self) -> Option<&mut ReaderTab> {
        self.active.and_then(|index| self.tabs.get_mut(index))
    }

    pub(in crate::root) fn select_tab(&mut self, index: Option<usize>) {
        let next = index.filter(|&i| i < self.tabs.len());
        if self.active != next {
            self.selection = None;
            self.selection_dragging = false;
        }
        self.active = next;
        if let Some(i) = next {
            self.tab_scroll.scroll_to_item(i);
        }
    }

    pub(in crate::root) fn close_tab(&mut self, index: usize) {
        if index >= self.tabs.len() {
            return;
        }
        self.tabs.remove(index);
        let next = match self.active {
            Some(active) if active == index => {
                self.tabs.len().checked_sub(1).map(|last| index.min(last))
            }
            Some(active) if active > index => Some(active - 1),
            active => active,
        };
        self.selection = None;
        self.selection_dragging = false;
        self.active = next;
        if let Some(i) = next {
            self.tab_scroll.scroll_to_item(i);
        }
    }

    pub(in crate::root) fn active_location(&self) -> Option<(PathBuf, Option<usize>, Option<usize>)> {
        let tab = self.active_tab()?;
        let line = self
            .selection
            .map(|sel| sel.one_based_bounds().0)
            .or_else(|| tab.target.map(|idx| idx + 1));
        let col = if self.selection.is_some() {
            Some(1)
        } else {
            tab.target_col
        };
        Some((tab.path.to_path_buf(), line, col))
    }

    pub(in crate::root) fn current_jump_position(&self) -> Option<(PathBuf, usize, usize)> {
        let tab = self.active_tab()?;
        let line = self
            .selection
            .map(|sel| sel.one_based_bounds().0)
            .or_else(|| tab.target.map(|idx| idx + 1))
            .unwrap_or(1);
        let col = tab.target_col.unwrap_or(1);
        Some((tab.path.to_path_buf(), line, col))
    }
}

pub(in crate::root) type ActiveLocationSlot =
    Rc<RefCell<Option<(PathBuf, Option<usize>, Option<usize>)>>>;

/// RootView-independent store for detached code reading and split panes.
pub(in crate::root) struct CodeReaderStore {
    pub(in crate::root) layout: ReaderLayout,
    pub(in crate::root) panes: BTreeMap<usize, ReaderPane>,
    pub(in crate::root) active_pane: PaneId,
    next_pane_id: usize,
    next_highlight_gen: u64,
    next_load_gen: u64,
    pub(in crate::root) preferred_split_axis: SplitAxis,
    pub(in crate::root) preferred_split_ratio: f32,
    pub(in crate::root) divider_drag: Option<(Pixels, f32, f32)>,
    pub(in crate::root) last_divider_extent: std::cell::Cell<f32>,
    pub(in crate::root) active_location: ActiveLocationSlot,
    pub(in crate::root) on_send_context: Option<Rc<dyn Fn(String, &mut gpui::App)>>,
    pub(in crate::root) on_layout_change:
        Option<Rc<dyn Fn(bool, SplitAxis, f32, &mut gpui::App)>>,
    pub(in crate::root) on_open_editor:
        Option<Rc<dyn Fn(PathBuf, Option<usize>, Option<usize>, &mut gpui::App)>>,
    pub(in crate::root) on_open_lsp_panel: Option<Rc<dyn Fn(&mut gpui::App)>>,
    pub(in crate::root) on_lsp_installed: Option<Rc<dyn Fn(&mut gpui::App)>>,
    pub(in crate::root) on_approve_project_command:
        Option<Rc<dyn Fn(PathBuf, String, String, &mut gpui::App)>>,
    pub(in crate::root) lsp_ctx: Option<super::lsp_ui::LspQueryContext>,
    pub(in crate::root) lsp_state: super::lsp_ui::LspUiState,
}

impl Default for CodeReaderStore {
    fn default() -> Self {
        Self::new(SplitAxis::Horizontal, 0.5)
    }
}

impl CodeReaderStore {
    pub(in crate::root) fn new(preferred_axis: SplitAxis, preferred_ratio: f32) -> Self {
        let primary = PaneId(0);
        let mut panes = BTreeMap::new();
        panes.insert(primary.0, ReaderPane::new(primary));
        Self {
            layout: ReaderLayout::Single(primary),
            panes,
            active_pane: primary,
            next_pane_id: 1,
            next_highlight_gen: 0,
            next_load_gen: 0,
            preferred_split_axis: preferred_axis,
            preferred_split_ratio: clamp_split_ratio(preferred_ratio),
            divider_drag: None,
            last_divider_extent: std::cell::Cell::new(800.),
            active_location: Rc::new(RefCell::new(None)),
            on_send_context: None,
            on_layout_change: None,
            on_open_editor: None,
            on_open_lsp_panel: None,
            on_lsp_installed: None,
            on_approve_project_command: None,
            lsp_ctx: None,
            lsp_state: super::lsp_ui::LspUiState::default(),
        }
    }

    pub(in crate::root) fn pane(&self, id: PaneId) -> Option<&ReaderPane> {
        self.panes.get(&id.0)
    }

    pub(in crate::root) fn primary_pane(&self) -> &ReaderPane {
        self.panes
            .get(&self.layout.primary().0)
            .expect("primary pane exists")
    }

    #[cfg(test)]
    pub(in crate::root) fn primary_pane_mut(&mut self) -> &mut ReaderPane {
        let id = self.layout.primary();
        self.panes.get_mut(&id.0).expect("primary pane exists")
    }

    pub(in crate::root) fn active_file_location(
        &self,
    ) -> Option<(PathBuf, Option<usize>, Option<usize>)> {
        self.pane(self.active_pane)
            .or_else(|| self.pane(self.layout.primary()))
            .and_then(ReaderPane::active_location)
    }

    pub(in crate::root) fn sync_active_location(&self) {
        *self.active_location.borrow_mut() = self.active_file_location();
    }

    fn emit_layout_change(&self, cx: &mut Context<Self>) {
        let Some(callback) = self.on_layout_change.clone() else {
            return;
        };
        let (split_open, axis, ratio) = match self.layout {
            ReaderLayout::Single(_) => (
                false,
                self.preferred_split_axis,
                self.preferred_split_ratio,
            ),
            ReaderLayout::Split { axis, ratio, .. } => (true, axis, ratio),
        };
        cx.defer(move |cx| callback(split_open, axis, ratio, cx));
    }

    pub(in crate::root) fn set_active_pane(&mut self, pane_id: PaneId, cx: &mut Context<Self>) {
        if self.panes.contains_key(&pane_id.0) && self.active_pane != pane_id {
            self.active_pane = pane_id;
            self.sync_active_location();
            cx.notify();
        }
    }

    pub(in crate::root) fn split_right(&mut self, cx: &mut Context<Self>) -> PaneId {
        self.split_with_axis(SplitAxis::Horizontal, cx)
    }

    pub(in crate::root) fn split_with_axis(
        &mut self,
        axis: SplitAxis,
        cx: &mut Context<Self>,
    ) -> PaneId {
        self.preferred_split_axis = axis;
        match self.layout {
            ReaderLayout::Split {
                primary,
                secondary,
                ratio,
                ..
            } => {
                self.layout = ReaderLayout::Split {
                    axis,
                    ratio,
                    primary,
                    secondary,
                };
                self.emit_layout_change(cx);
                cx.notify();
                secondary
            }
            ReaderLayout::Single(primary) => {
                let secondary = PaneId(self.next_pane_id);
                self.next_pane_id += 1;
                let mut pane = ReaderPane::new(secondary);
                if let Some(source) = self.panes.get(&primary.0).and_then(ReaderPane::active_tab) {
                    let dup = source.duplicate_for_split();
                    if let Some((path, line, col)) = self
                        .panes
                        .get(&primary.0)
                        .and_then(ReaderPane::current_jump_position)
                    {
                        pane.jump_stack.push(path, line, col);
                    }
                    pane.tabs.push(dup);
                    pane.active = Some(0);
                }
                self.panes.insert(secondary.0, pane);
                let ratio = clamp_split_ratio(self.preferred_split_ratio);
                self.preferred_split_ratio = ratio;
                self.layout = ReaderLayout::Split {
                    axis,
                    ratio,
                    primary,
                    secondary,
                };
                self.active_pane = secondary;
                self.sync_active_location();
                self.emit_layout_change(cx);
                cx.notify();
                secondary
            }
        }
    }

    pub(in crate::root) fn toggle_split_axis(&mut self, cx: &mut Context<Self>) {
        if let ReaderLayout::Split {
            axis,
            ratio,
            primary,
            secondary,
        } = self.layout
        {
            let next = axis.toggle();
            self.preferred_split_axis = next;
            self.layout = ReaderLayout::Split {
                axis: next,
                ratio,
                primary,
                secondary,
            };
            self.emit_layout_change(cx);
            cx.notify();
        }
    }

    pub(in crate::root) fn set_split_ratio(&mut self, ratio: f32, cx: &mut Context<Self>) {
        let clamped = clamp_split_ratio(ratio);
        self.preferred_split_ratio = clamped;
        if let ReaderLayout::Split {
            axis,
            primary,
            secondary,
            ..
        } = self.layout
        {
            self.layout = ReaderLayout::Split {
                axis,
                ratio: clamped,
                primary,
                secondary,
            };
            cx.notify();
        }
    }

    pub(in crate::root) fn commit_split_ratio(&mut self, cx: &mut Context<Self>) {
        self.divider_drag = None;
        self.emit_layout_change(cx);
    }

    pub(in crate::root) fn close_split(&mut self, cx: &mut Context<Self>) {
        if let ReaderLayout::Split {
            primary, secondary, ..
        } = self.layout
        {
            let closed = self.panes.remove(&secondary.0);
            self.layout = ReaderLayout::Single(primary);
            self.active_pane = primary;
            self.divider_drag = None;
            self.sync_active_location();
            self.emit_layout_change(cx);
            if let Some(pane) = closed {
                self.close_documents_not_shown(pane.tabs, cx);
            }
            cx.notify();
        }
    }

    /// True when any pane still shows a local, non-snapshot tab for `path`.
    fn local_path_shown(&self, path: &Path) -> bool {
        self.panes.values().any(|pane| {
            pane.tabs
                .iter()
                .any(|tab| !tab.remote && tab.snapshot_label.is_none() && *tab.path == *path)
        })
    }

    /// Closed local text tabs whose path no remaining pane shows (deduplicated).
    pub(in crate::root) fn paths_to_close(
        &self,
        closed: impl IntoIterator<Item = ReaderTab>,
    ) -> Vec<Arc<Path>> {
        let mut out: Vec<Arc<Path>> = Vec::new();
        for tab in closed {
            if tab.remote || tab.snapshot_label.is_some() || tab.kind != Kind::Text {
                continue;
            }
            if self.local_path_shown(&tab.path) || out.iter().any(|p| *p == tab.path) {
                continue;
            }
            out.push(tab.path);
        }
        out
    }

    /// Send `didClose` for closed local tabs whose path no other pane shows.
    pub(in crate::root) fn close_documents_not_shown(
        &self,
        closed: impl IntoIterator<Item = ReaderTab>,
        cx: &mut Context<Self>,
    ) {
        let Some(ctx) = self.lsp_ctx.as_ref().filter(|ctx| ctx.remote.is_none()) else {
            return;
        };
        let Some(pool) = ctx.backend.pool_if_running().cloned() else {
            return;
        };
        let Some(catalog) = ctx.backend.catalog_cache(Some(&ctx.root)) else {
            return;
        };
        let targets: Vec<(String, Arc<Path>)> = self
            .paths_to_close(closed)
            .into_iter()
            .filter_map(|path| Some((catalog.spec_for_path(&path)?.id.clone(), path)))
            .collect();
        if targets.is_empty() {
            return;
        }
        let root = ctx.root.clone();
        let location = ctx.location.clone();
        cx.background_executor()
            .spawn(async move {
                for (server_id, path) in targets {
                    pool.close_document(&root, &location, &server_id, &path);
                }
            })
            .detach();
    }

    /// After docking back to the main window: the main window owns the tabs and `prefs.popout`
    /// owns the split layout, so drop this store's tab copies (and their highlight caches).
    pub(in crate::root) fn release_tabs_after_dock(&mut self) {
        for pane in self.panes.values_mut() {
            pane.tabs.clear();
            pane.active = None;
            pane.selection = None;
            pane.selection_dragging = false;
            pane.highlight_latest.fetch_add(1, Ordering::AcqRel);
        }
        self.lsp_state.popover = None;
        self.lsp_state.cancel_hover();
        self.lsp_state.cancel_query();
        self.lsp_state.cursor_by_pane.clear();
        self.sync_active_location();
    }

    /// When the split is open but the secondary pane is empty (after `release_tabs_after_dock`),
    /// mirror the primary pane's active tab into it.
    pub(in crate::root) fn refill_empty_secondary(&mut self) {
        let ReaderLayout::Split {
            primary, secondary, ..
        } = self.layout
        else {
            return;
        };
        if self.panes.get(&secondary.0).is_some_and(|pane| !pane.tabs.is_empty()) {
            return;
        }
        let Some(dup) = self
            .panes
            .get(&primary.0)
            .and_then(ReaderPane::active_tab)
            .map(ReaderTab::duplicate_for_split)
        else {
            return;
        };
        if let Some(pane) = self.panes.get_mut(&secondary.0) {
            pane.tabs.push(dup);
            pane.active = Some(0);
        }
    }

    #[cfg(test)]
    pub(in crate::root) fn other_pane(&self, current: PaneId) -> Option<PaneId> {
        match self.layout {
            ReaderLayout::Single(_) => None,
            ReaderLayout::Split {
                primary, secondary, ..
            } => Some(if current == primary {
                secondary
            } else {
                primary
            }),
        }
    }

    pub(in crate::root) fn open_in_other_pane(
        &mut self,
        path: PathBuf,
        line: Option<usize>,
        col: Option<usize>,
        cx: &mut Context<Self>,
    ) {
        let target = match self.layout {
            ReaderLayout::Single(_) => self.split_right(cx),
            ReaderLayout::Split {
                primary, secondary, ..
            } => {
                if self.active_pane == primary {
                    secondary
                } else {
                    primary
                }
            }
        };
        self.active_pane = target;
        self.open_file_in_pane(target, path, line, col, true, cx);
    }

    pub(in crate::root) fn open_tab_immediate(
        &mut self,
        pane_id: PaneId,
        mut tab: ReaderTab,
        line: Option<usize>,
        col: Option<usize>,
        record_jump: bool,
        cx: &mut Context<Self>,
    ) {
        if !self.panes.contains_key(&pane_id.0) {
            return;
        }
        let target_path = tab.path.clone();
        let target_line = line.or_else(|| tab.target.map(|i| i + 1)).unwrap_or(1);
        let target_col = col.or(tab.target_col).unwrap_or(1);

        let needs_highlight = tab.kind == Kind::Text && tab.highlights.is_none();
        let highlight_gen = if needs_highlight {
            self.next_highlight_gen = self.next_highlight_gen.wrapping_add(1);
            tab.highlight_generation = self.next_highlight_gen;
            Some(self.next_highlight_gen)
        } else {
            None
        };

        let highlight_args = highlight_gen.map(|generation| {
            (
                tab.path.clone(),
                tab.text.clone(),
                tab.line_ranges.clone(),
                generation,
            )
        });

        let pane = self.panes.get_mut(&pane_id.0).expect("pane exists");
        if record_jump {
            if let Some((prev_path, prev_line, prev_col)) = pane.current_jump_position() {
                pane.jump_stack.push(prev_path, prev_line, prev_col);
            }
        }
        pane.last_error = None;
        pane.selection = None;
        pane.selection_dragging = false;

        if line.is_some() || col.is_some() {
            tab.scroll_to_line(line, col);
        }

        let existing = pane.tabs.iter().position(|existing| {
            existing.remote == tab.remote
                && existing.snapshot_label == tab.snapshot_label
                && existing.path == tab.path
        });
        let notify_open = (!tab.remote && tab.snapshot_label.is_none() && tab.kind == Kind::Text)
            .then(|| (tab.path.clone(), tab.text.clone()));
        let index = match existing {
            Some(idx) => {
                pane.tabs[idx] = tab;
                idx
            }
            None => {
                let idx = pane.tabs.len();
                pane.tabs.push(tab);
                idx
            }
        };
        pane.active = Some(index);
        pane.tab_scroll.scroll_to_item(index);

        if record_jump {
            pane.jump_stack.push(target_path.to_path_buf(), target_line, target_col);
        }

        self.active_pane = pane_id;
        self.sync_active_location();
        if let Some((path, text, ranges, generation)) = highlight_args {
            self.spawn_highlight_for_tab(pane_id, path, text, ranges, generation, cx);
        }
        if let Some((path, text)) = notify_open {
            self.maybe_notify_on_open(path, text, cx);
        }
        cx.notify();
    }

    pub(in crate::root) fn open_file_in_pane(
        &mut self,
        pane_id: PaneId,
        path: PathBuf,
        line: Option<usize>,
        col: Option<usize>,
        record_jump: bool,
        cx: &mut Context<Self>,
    ) {
        let remote_ctx = self.lsp_ctx.as_ref().and_then(|c| {
            c.remote
                .as_ref()
                .map(|(agent, thread_id)| (agent.clone(), thread_id.clone(), c.root.clone()))
        });
        let is_remote = remote_ctx.is_some();
        let Some(pane) = self.panes.get_mut(&pane_id.0) else {
            return;
        };
        if let Some(existing_idx) = pane.tabs.iter().position(|tab| {
            tab.remote == is_remote && tab.snapshot_label.is_none() && *tab.path == *path
        }) {
            if record_jump {
                if let Some((prev_path, prev_line, prev_col)) = pane.current_jump_position() {
                    pane.jump_stack.push(prev_path, prev_line, prev_col);
                }
            }
            pane.select_tab(Some(existing_idx));
            if line.is_some() || col.is_some() {
                pane.tabs[existing_idx].scroll_to_line(line, col);
            }
            let jump_line = line
                .or_else(|| pane.tabs[existing_idx].target.map(|i| i + 1))
                .unwrap_or(1);
            let jump_col = col.or(pane.tabs[existing_idx].target_col).unwrap_or(1);
            if record_jump {
                pane.jump_stack.push(path, jump_line, jump_col);
            }
            pane.last_error = None;
            self.active_pane = pane_id;
            self.sync_active_location();
            self.ensure_active_highlights(cx);
            cx.notify();
            return;
        }

        self.next_load_gen = self.next_load_gen.wrapping_add(1);
        let load_gen = self.next_load_gen;
        pane.load_generation = load_gen;
        cx.spawn(async move |store, cx| {
            let load_path = path.clone();
            let loaded: Result<(PathBuf, String, Kind, bool, bool), String> = cx
                .background_executor()
                .spawn(async move {
                    if let Some((agent, thread_id, root)) = remote_ctx {
                        let rel = super::lsp_ui::relative_remote_path(&root, &load_path);
                        let file = agent.project_file(
                            &hisyocode_core::agent::ThreadId(thread_id),
                            &rel,
                        )?;
                        let kind = if file.html { Kind::Html } else { Kind::Text };
                        Ok((file.path, file.text, kind, false, true))
                    } else {
                        let file = file_view::load(&load_path)?;
                        let editable = file.kind.editable();
                        let kind = file.kind;
                        let text = file.source_text().to_owned();
                        Ok((file.path, text, kind, editable, false))
                    }
                })
                .await;
            let _ = store.update(cx, |store, cx| {
                let Some(pane) = store.panes.get_mut(&pane_id.0) else {
                    return;
                };
                if pane.load_generation != load_gen {
                    return;
                }
                match loaded {
                    Ok((file_path, text, kind, editable, remote)) => {
                        let tab = ReaderTab::from_text(
                            file_path,
                            Arc::from(text),
                            kind,
                            editable,
                            remote,
                            None,
                        );
                        store.open_tab_immediate(pane_id, tab, line, col, record_jump, cx);
                    }
                    Err(error) => {
                        pane.last_error = Some(error);
                        cx.notify();
                    }
                }
            });
        })
        .detach();
    }

    pub(in crate::root) fn spawn_highlight_for_tab(
        &mut self,
        pane_id: PaneId,
        path: Arc<Path>,
        text: Arc<str>,
        line_ranges: Arc<[Range<usize>]>,
        generation: u64,
        cx: &mut Context<Self>,
    ) {
        let Some(latest) = self
            .panes
            .get(&pane_id.0)
            .map(|pane| pane.highlight_latest.clone())
        else {
            return;
        };
        latest.store(generation, Ordering::Release);
        cx.spawn(async move |store, cx| {
            let hl_path = path.clone();
            let highlighted = cx
                .background_executor()
                .spawn(async move {
                    // A newer job for this pane supersedes this one: skip the parse entirely.
                    (latest.load(Ordering::Acquire) == generation)
                        .then(|| highlight::highlight_document(&hl_path, &text, &line_ranges))
                })
                .await;
            let _ = store.update(cx, |store, cx| {
                let mut applied = false;
                for pane in store.panes.values_mut() {
                    for tab in pane
                        .tabs
                        .iter_mut()
                        .filter(|tab| tab.path == path && tab.highlight_generation == generation)
                    {
                        match &highlighted {
                            Some(lines) => {
                                tab.highlights = Some(lines.clone());
                                applied = true;
                            }
                            // Skipped: let `ensure_active_highlights` retry when it is shown again.
                            None => tab.highlight_generation = 0,
                        }
                    }
                }
                if applied {
                    cx.notify();
                }
            });
        })
        .detach();
    }

    pub(in crate::root) fn ensure_active_highlights(&mut self, cx: &mut Context<Self>) {
        let mut pending = Vec::new();
        for (&id, pane) in &mut self.panes {
            if let Some(tab) = pane.active_tab_mut() {
                if tab.kind == Kind::Text
                    && tab.highlights.is_none()
                    && tab.highlight_generation == 0
                {
                    self.next_highlight_gen = self.next_highlight_gen.wrapping_add(1);
                    let generation = self.next_highlight_gen;
                    tab.highlight_generation = generation;
                    pending.push((
                        PaneId(id),
                        tab.path.clone(),
                        tab.text.clone(),
                        tab.line_ranges.clone(),
                        generation,
                    ));
                }
            }
        }
        for (pane_id, path, text, ranges, generation) in pending {
            self.spawn_highlight_for_tab(pane_id, path, text, ranges, generation, cx);
        }
    }

    pub(in crate::root) fn go_back(&mut self, pane_id: PaneId, cx: &mut Context<Self>) {
        let target = self
            .panes
            .get_mut(&pane_id.0)
            .and_then(|pane| pane.jump_stack.go_back().cloned());
        if let Some((path, line, col)) = target {
            self.open_file_in_pane(pane_id, path, Some(line), Some(col), false, cx);
        }
    }

    pub(in crate::root) fn go_forward(&mut self, pane_id: PaneId, cx: &mut Context<Self>) {
        let target = self
            .panes
            .get_mut(&pane_id.0)
            .and_then(|pane| pane.jump_stack.go_forward().cloned());
        if let Some((path, line, col)) = target {
            self.open_file_in_pane(pane_id, path, Some(line), Some(col), false, cx);
        }
    }

    pub(in crate::root) fn select_tab_in_pane(
        &mut self,
        pane_id: PaneId,
        index: usize,
        cx: &mut Context<Self>,
    ) {
        if let Some(pane) = self.panes.get_mut(&pane_id.0) {
            pane.select_tab(Some(index));
            self.lsp_state.cancel_hover();
            if self
                .lsp_state
                .popover
                .as_ref()
                .is_some_and(|p| p.pane_id() == pane_id)
            {
                self.lsp_state.popover = None;
            }
            self.active_pane = pane_id;
            self.sync_active_location();
            self.ensure_active_highlights(cx);
            cx.notify();
        }
    }

    pub(in crate::root) fn close_tab_in_pane(
        &mut self,
        pane_id: PaneId,
        index: usize,
        cx: &mut Context<Self>,
    ) {
        if let Some(pane) = self.panes.get_mut(&pane_id.0) {
            let closed = pane.tabs.get(index).cloned();
            pane.close_tab(index);
            self.lsp_state.cancel_hover();
            if self
                .lsp_state
                .popover
                .as_ref()
                .is_some_and(|p| p.pane_id() == pane_id)
            {
                self.lsp_state.popover = None;
            }
            self.sync_active_location();
            self.ensure_active_highlights(cx);
            self.close_documents_not_shown(closed, cx);
            cx.notify();
        }
    }

    pub(in crate::root) fn select_line(
        &mut self,
        pane_id: PaneId,
        line: usize,
        extend: bool,
        cx: &mut Context<Self>,
    ) {
        let Some(pane) = self.panes.get_mut(&pane_id.0) else {
            return;
        };
        let Some(tab) = pane.active_tab() else {
            return;
        };
        let clamped = line.min(tab.line_ranges.len().saturating_sub(1));
        pane.selection = Some(match (extend, pane.selection) {
            (true, Some(existing)) => LineRangeSelection {
                anchor: existing.anchor,
                head: clamped,
            },
            _ => LineRangeSelection::single(clamped),
        });
        self.active_pane = pane_id;
        self.sync_active_location();
        cx.notify();
    }

    pub(in crate::root) fn begin_line_drag(
        &mut self,
        pane_id: PaneId,
        line: usize,
        extend: bool,
        cx: &mut Context<Self>,
    ) {
        self.select_line(pane_id, line, extend, cx);
        if let Some(pane) = self.panes.get_mut(&pane_id.0) {
            pane.selection_dragging = true;
        }
    }

    pub(in crate::root) fn extend_line_drag(
        &mut self,
        pane_id: PaneId,
        line: usize,
        cx: &mut Context<Self>,
    ) {
        let Some(pane) = self.panes.get_mut(&pane_id.0) else {
            return;
        };
        if !pane.selection_dragging {
            return;
        }
        let Some(tab) = pane.active_tab() else {
            return;
        };
        let clamped = line.min(tab.line_ranges.len().saturating_sub(1));
        let Some(selection) = pane.selection.as_mut() else {
            return;
        };
        if selection.head != clamped {
            selection.head = clamped;
            self.sync_active_location();
            cx.notify();
        }
    }

    pub(in crate::root) fn finish_line_drag(&mut self) {
        for pane in self.panes.values_mut() {
            pane.selection_dragging = false;
        }
    }

    pub(in crate::root) fn clear_line_selection(&mut self, pane_id: PaneId, cx: &mut Context<Self>) {
        if let Some(pane) = self.panes.get_mut(&pane_id.0) {
            if pane.selection.take().is_some() {
                pane.selection_dragging = false;
                self.sync_active_location();
                cx.notify();
            }
        }
    }

    pub(in crate::root) fn selection_context_chip(
        &self,
        pane_id: PaneId,
        ask_ai: bool,
    ) -> Option<String> {
        let pane = self.panes.get(&pane_id.0)?;
        let tab = pane.active_tab()?;
        let selection = pane.selection?;
        let (start, end) = selection.bounds();
        let start_1 = start + 1;
        let end_1 = end + 1;
        let location = if start_1 == end_1 {
            format!("{}:{start_1}", tab.path.display())
        } else {
            format!("{}:{start_1}-{end_1}", tab.path.display())
        };
        let quoted: Vec<String> = (start..=end)
            .filter_map(|idx| tab.line_text(idx))
            .map(|line| format!("> {line}"))
            .collect();
        let quote_block = quoted.join("\n");
        let note = if ask_ai {
            if quote_block.is_empty() {
                "次の箇所について説明・修正案を教えてください。".to_owned()
            } else {
                format!("次の箇所について説明・修正案を教えてください。\n{quote_block}")
            }
        } else {
            quote_block
        };
        let chip = context_chips::preview_note(&location, &note);
        (!chip.is_empty()).then_some(chip)
    }

    pub(in crate::root) fn send_selection_to_composer(
        &self,
        pane_id: PaneId,
        ask_ai: bool,
        cx: &mut Context<Self>,
    ) -> Option<String> {
        let chip = self.selection_context_chip(pane_id, ask_ai)?;
        if let Some(callback) = self.on_send_context.clone() {
            let send = chip.clone();
            cx.defer(move |cx| callback(send, cx));
        }
        Some(chip)
    }

    pub(in crate::root) fn open_pane_in_editor(
        &self,
        pane_id: PaneId,
        cx: &mut Context<Self>,
    ) {
        let Some((path, line, col)) = self
            .panes
            .get(&pane_id.0)
            .and_then(ReaderPane::active_location)
        else {
            return;
        };
        if let Some(callback) = self.on_open_editor.clone() {
            cx.defer(move |cx| callback(path, line, col, cx));
        }
    }

    pub(in crate::root) fn copy_from_file_tabs(
        &mut self,
        tabs: Vec<ReaderTab>,
        active: Option<usize>,
        cx: &mut Context<Self>,
    ) {
        let primary_id = self.layout.primary();
        if let Some(pane) = self.panes.get_mut(&primary_id.0) {
            pane.tabs = tabs;
            pane.active = active.filter(|&i| i < pane.tabs.len());
            if let Some((path, line, col)) = pane.current_jump_position() {
                pane.jump_stack.push(path, line, col);
            }
        }
        self.active_pane = primary_id;
        self.sync_active_location();
        self.ensure_active_highlights(cx);
    }

    pub(in crate::root) fn restore_split_from_prefs(
        &mut self,
        split_open: bool,
        axis: SplitAxis,
        ratio: f32,
        cx: &mut Context<Self>,
    ) {
        self.preferred_split_axis = axis;
        self.preferred_split_ratio = clamp_split_ratio(ratio);
        if split_open {
            let secondary = self.split_with_axis(axis, cx);
            if let ReaderLayout::Split {
                primary,
                axis,
                ..
            } = self.layout
            {
                self.layout = ReaderLayout::Split {
                    axis,
                    ratio: self.preferred_split_ratio,
                    primary,
                    secondary,
                };
            }
            self.active_pane = self.layout.primary();
            self.sync_active_location();
        }
    }
}
