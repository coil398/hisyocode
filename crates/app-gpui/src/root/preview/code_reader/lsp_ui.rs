//! Code reader LSP UI state, query dispatch, hover Markdown, popovers, and status badge.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use gpui::prelude::*;
use gpui::{
    AnyElement, ClickEvent, Context, FontStyle, FontWeight, HighlightStyle, MouseButton,
    SharedString, StyledText, div, px, rgb, uniform_list,
};
use hisyocode_core::agent::location::Location;
use hisyocode_core::lsp::{
    CancelToken, LspError, LspHover, LspLocation, LspSymbol, ServerAction, ServerSourceKind,
    ServerSpec, ServerState, catalog, fallback_symbol_search,
};
use hisyocode_core::ui_prefs::{LspPrefs, LspStartMode};

use crate::remote::{LspInstallAction, RemoteAgent};
use crate::root::panel::right_panel::lsp_panel::{
    LspBackend, server_state_label, server_state_tone,
};
use crate::theme::{self, Theme};
use crate::transcript::markdown::{self, Block};
use crate::ui::{self, ButtonVariant, Icon};

use super::highlight;
use super::store::{CodeReaderStore, PaneId, line_token_highlights};

pub(in crate::root) const HOVER_DEBOUNCE: Duration = Duration::from_millis(180);
const LOCATION_ROW_H: f32 = 40.;
const SYMBOL_ROW_H: f32 = 26.;
const POPOVER_LIST_MAX_H: f32 = 252.;

/// Height of a virtualized popover list: grows with its rows up to `POPOVER_LIST_MAX_H`.
fn popover_list_height(count: usize, row_h: f32) -> f32 {
    (count as f32 * row_h + 8.).min(POPOVER_LIST_MAX_H)
}
const CHORD_TIMEOUT: Duration = Duration::from_millis(600);

#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::root) struct LspBadgeInfo {
    pub(in crate::root) server_id: String,
    pub(in crate::root) display_name: String,
    pub(in crate::root) state: ServerState,
    pub(in crate::root) progress_percent: Option<u32>,
    pub(in crate::root) installed: bool,
    pub(in crate::root) can_install: bool,
    pub(in crate::root) source: ServerSourceKind,
    pub(in crate::root) last_error: Option<String>,
    pub(in crate::root) stderr_tail: Vec<String>,
    pub(in crate::root) skip_reason: Option<String>,
    pub(in crate::root) project_command_unapproved: bool,
    pub(in crate::root) project_command: Option<String>,
    pub(in crate::root) approval_root: Option<PathBuf>,
}

impl LspBadgeInfo {
    pub(in crate::root) fn glyph(&self) -> &'static str {
        if self.project_command_unapproved || self.state == ServerState::Failed {
            return "▲";
        }
        match self.state {
            ServerState::Ready => "●",
            ServerState::Installing | ServerState::Indexing | ServerState::Starting => "◐",
            ServerState::Failed => "▲",
            ServerState::Stopped => "○",
        }
    }

    pub(in crate::root) fn label(&self) -> String {
        if self.project_command_unapproved {
            return format!("{} 承認待ち", self.display_name);
        }
        match self.state {
            ServerState::Ready => self.display_name.clone(),
            ServerState::Installing => match self.progress_percent {
                Some(pct) => format!("{} 導入中 {pct}%", self.display_name),
                None => format!("{} 導入中", self.display_name),
            },
            ServerState::Indexing | ServerState::Starting => match self.progress_percent {
                Some(pct) => format!("{} 読込中 {pct}%", self.display_name),
                None => format!("{} 読込中", self.display_name),
            },
            ServerState::Failed => format!("{} 失敗", self.display_name),
            ServerState::Stopped => {
                if self.installed {
                    format!("{} 待機", self.display_name)
                } else if let Some(reason) = &self.skip_reason {
                    format!("{} 未導入 · {reason}", self.display_name)
                } else {
                    format!("{} 未導入", self.display_name)
                }
            }
        }
    }
}

/// Catalog and project-command facts resolved off the UI thread for one project root.
/// Render paths only read this snapshot; `compute` touches the filesystem and must run on a
/// background executor.
#[derive(Clone, Debug, Default)]
pub(in crate::root) struct LspCatalogCache {
    pub(in crate::root) root: Option<PathBuf>,
    pub(in crate::root) specs: Arc<[ServerSpec]>,
    /// Server ids whose `root_markers` exist directly under `root`.
    pub(in crate::root) matched_server_ids: HashSet<String>,
    /// `server_id -> command` for `.hisyocode/lsp.toml` command overrides not yet approved.
    pub(in crate::root) unapproved_commands: HashMap<String, String>,
}

impl LspCatalogCache {
    pub(in crate::root) fn compute(home: &Path, root: Option<&Path>, prefs: &LspPrefs) -> Self {
        let specs = catalog::load_catalog(home, root);
        let mut matched_server_ids = HashSet::new();
        let mut unapproved_commands = HashMap::new();
        if let Some(root) = root {
            for spec in &specs {
                if spec.root_markers.iter().any(|marker| root.join(marker).exists()) {
                    matched_server_ids.insert(spec.id.clone());
                }
                if let Some(cmd) = catalog::project_command_override(root, &spec.id) {
                    let key = catalog::project_command_approval_key(&spec.id, &cmd);
                    let approved = prefs
                        .approved_project_commands
                        .get(root.to_string_lossy().as_ref())
                        .is_some_and(|list| list.iter().any(|entry| entry == &key));
                    if !approved {
                        unapproved_commands.insert(spec.id.clone(), cmd);
                    }
                }
            }
        }
        Self {
            root: root.map(Path::to_path_buf),
            specs: specs.into(),
            matched_server_ids,
            unapproved_commands,
        }
    }

    pub(in crate::root) fn is_for_root(&self, root: Option<&Path>) -> bool {
        self.root.as_deref() == root
    }

    /// First catalog server for `path` by extension (pure in-memory lookup).
    pub(in crate::root) fn spec_for_path(&self, path: &Path) -> Option<&ServerSpec> {
        let ext = path.extension()?.to_str()?;
        self.specs
            .iter()
            .find(|spec| spec.extensions.iter().any(|e| e.eq_ignore_ascii_case(ext)))
    }

    /// First enabled catalog server for `path` plus its language id (pure in-memory lookup).
    pub(in crate::root) fn enabled_server_for_path(
        &self,
        path: &Path,
        prefs: &LspPrefs,
    ) -> Option<(&ServerSpec, String)> {
        let ext = path.extension()?.to_str()?;
        let project_disabled = self
            .root
            .as_deref()
            .and_then(|root| prefs.disabled_project_servers.get(root.to_string_lossy().as_ref()));
        let spec = self.specs.iter().find(|spec| {
            spec.extensions.iter().any(|e| e.eq_ignore_ascii_case(ext))
                && !prefs.disabled_servers.contains(&spec.id)
                && !project_disabled.is_some_and(|list| list.iter().any(|id| id == &spec.id))
        })?;
        let language_id = catalog::language_id_for_path(path, std::slice::from_ref(spec))?;
        Some((spec, language_id))
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::root) struct FlatSymbol {
    pub(in crate::root) name: String,
    pub(in crate::root) kind: String,
    pub(in crate::root) detail: Option<String>,
    pub(in crate::root) line: u32,
    pub(in crate::root) character: u32,
    pub(in crate::root) depth: usize,
}

pub(in crate::root) fn flatten_symbols(symbols: &[LspSymbol]) -> Vec<FlatSymbol> {
    fn walk(items: &[LspSymbol], depth: usize, out: &mut Vec<FlatSymbol>) {
        for sym in items {
            out.push(FlatSymbol {
                name: sym.name.clone(),
                kind: sym.kind.clone(),
                detail: sym.detail.clone(),
                line: sym.line,
                character: sym.character,
                depth,
            });
            walk(&sym.children, depth + 1, out);
        }
    }
    let mut out = Vec::new();
    walk(symbols, 0, &mut out);
    out
}

/// Test hook injected into `CodeReaderStore` so UI tests can exercise LSP popovers and cancellation
/// deterministically without spawning real language servers.
#[cfg(test)]
pub(in crate::root) trait LspMockProvider: Send + Sync {
    fn definition(
        &self,
        _path: &Path,
        _line: u32,
        _byte_col: u32,
        _symbol: Option<&str>,
        _cancel: CancelToken,
    ) -> Result<Vec<LspLocation>, String> {
        Ok(Vec::new())
    }

    fn references(
        &self,
        _path: &Path,
        _line: u32,
        _byte_col: u32,
        _symbol: Option<&str>,
        _cancel: CancelToken,
    ) -> Result<Vec<LspLocation>, String> {
        Ok(Vec::new())
    }

    fn hover(
        &self,
        _path: &Path,
        _line: u32,
        _byte_col: u32,
        _cancel: CancelToken,
    ) -> Result<Option<LspHover>, String> {
        Ok(None)
    }

    fn symbols(&self, _path: &Path, _cancel: CancelToken) -> Result<Vec<LspSymbol>, String> {
        Ok(Vec::new())
    }
}

#[derive(Clone)]
pub(in crate::root) struct LspQueryContext {
    pub(in crate::root) backend: LspBackend,
    pub(in crate::root) root: PathBuf,
    pub(in crate::root) location: Location,
    pub(in crate::root) remote: Option<(RemoteAgent, String)>,
    #[cfg(test)]
    pub(in crate::root) mock: Option<std::sync::Arc<dyn LspMockProvider>>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::root) enum LspPopover {
    Locations {
        pane_id: PaneId,
        title: String,
        fallback: bool,
        split: bool,
        items: Arc<[LspLocation]>,
        selected: usize,
    },
    Hover {
        pane_id: PaneId,
        symbol: String,
        markdown: String,
        /// `markdown` parsed once when the hover arrives; rendering reuses it every frame.
        doc: HoverDoc,
        line: usize,
    },
    Symbols {
        pane_id: PaneId,
        fallback: bool,
        items: Arc<[FlatSymbol]>,
        selected: usize,
    },
    StatusMenu {
        pane_id: PaneId,
        badge: LspBadgeInfo,
    },
}

/// Parsed hover Markdown shared between frames (compared by identity).
#[derive(Clone)]
pub(in crate::root) struct HoverDoc(pub(in crate::root) Arc<markdown::Document>);

impl HoverDoc {
    pub(in crate::root) fn parse(raw: &str) -> Self {
        Self(Arc::new(markdown::parse(raw)))
    }
}

impl PartialEq for HoverDoc {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

impl Eq for HoverDoc {}

impl std::fmt::Debug for HoverDoc {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HoverDoc")
            .field("blocks", &self.0.blocks.len())
            .finish()
    }
}

impl LspPopover {
    pub(in crate::root) fn pane_id(&self) -> PaneId {
        match self {
            Self::Locations { pane_id, .. }
            | Self::Hover { pane_id, .. }
            | Self::Symbols { pane_id, .. }
            | Self::StatusMenu { pane_id, .. } => *pane_id,
        }
    }
}

#[derive(Default)]
pub(in crate::root) struct LspUiState {
    pub(in crate::root) popover: Option<LspPopover>,
    pub(in crate::root) badges: BTreeMap<String, LspBadgeInfo>,
    pub(in crate::root) hover_cancel: Option<CancelToken>,
    pub(in crate::root) hover_generation: u64,
    pub(in crate::root) hover_debounce: Option<gpui::Task<()>>,
    /// `(pane, line, word start byte)` of the pending or shown hover.
    pub(in crate::root) hover_target: Option<(PaneId, usize, usize)>,
    pub(in crate::root) query_cancel: Option<CancelToken>,
    pub(in crate::root) query_generation: u64,
    pub(in crate::root) pending_g: Option<(PaneId, Instant)>,
    pub(in crate::root) notice: Option<String>,
    pub(in crate::root) cursor_by_pane: BTreeMap<usize, (usize, usize)>,
    /// Scroll position of the Locations / Symbols popover list.
    pub(in crate::root) popover_scroll: gpui::UniformListScrollHandle,
}

impl LspUiState {
    pub(in crate::root) fn hover_target_is(&self, pane_id: PaneId, line: usize, start_col: usize) -> bool {
        self.hover_target == Some((pane_id, line, start_col))
    }

    pub(in crate::root) fn cancel_hover(&mut self) {
        self.hover_generation = self.hover_generation.wrapping_add(1);
        self.hover_debounce = None;
        self.hover_target = None;
        if let Some(token) = self.hover_cancel.take() {
            token.cancel();
        }
    }

    pub(in crate::root) fn cancel_query(&mut self) {
        self.query_generation = self.query_generation.wrapping_add(1);
        if let Some(token) = self.query_cancel.take() {
            token.cancel();
        }
    }
}

/// Convert a UTF-8 byte offset inside `display` (tabs expanded to 4 spaces)
/// back to a UTF-8 byte offset inside `original`.
pub(in crate::root) fn display_byte_to_original_byte(original: &str, display_idx: usize) -> usize {
    let mut disp = 0usize;
    for (orig_idx, ch) in original.char_indices() {
        let step = if ch == '\t' { 4 } else { ch.len_utf8() };
        if disp + step > display_idx {
            return orig_idx;
        }
        disp += step;
    }
    original.len()
}

fn is_ident_char(ch: char) -> bool {
    ch.is_alphanumeric() || ch == '_'
}

/// Longest identifier (in bytes) that hover / Ctrl+Click will look up.
pub(in crate::root) const MAX_WORD_BYTES: usize = 256;

/// Byte range of the identifier enclosing `byte_col` in `line`.
/// Scans at most `MAX_WORD_BYTES` in each direction; longer runs are not treated as words.
pub(in crate::root) fn word_range_at_byte(line: &str, byte_col: usize) -> Option<Range<usize>> {
    if line.is_empty() {
        return None;
    }
    let mut idx = byte_col.min(line.len());
    while idx > 0 && !line.is_char_boundary(idx) {
        idx -= 1;
    }
    let probe = if idx < line.len()
        && line[idx..].chars().next().is_some_and(is_ident_char)
    {
        idx
    } else if idx > 0 {
        let prev = line[..idx].chars().next_back()?;
        if is_ident_char(prev) {
            idx - prev.len_utf8()
        } else {
            return None;
        }
    } else {
        return None;
    };
    let mut start = probe;
    for (i, ch) in line[..probe].char_indices().rev() {
        if !is_ident_char(ch) {
            break;
        }
        if probe - i > MAX_WORD_BYTES {
            return None;
        }
        start = i;
    }
    let mut end = probe;
    for (i, ch) in line[probe..].char_indices() {
        if !is_ident_char(ch) {
            break;
        }
        end = probe + i + ch.len_utf8();
        if end - start > MAX_WORD_BYTES {
            return None;
        }
    }
    (start < end).then_some(start..end)
}

/// Extract the identifier word enclosing `byte_col` in `line`, returning `(word, start_byte)`.
pub(in crate::root) fn word_at_byte(line: &str, byte_col: usize) -> Option<(String, usize)> {
    let range = word_range_at_byte(line, byte_col)?;
    Some((line[range.clone()].to_owned(), range.start))
}

fn relative_or_name(path: &Path, root: Option<&Path>) -> String {
    if let Some(root) = root {
        if let Ok(rel) = path.strip_prefix(root) {
            return rel.display().to_string();
        }
    }
    path.file_name()
        .map_or_else(|| path.display().to_string(), |n| n.to_string_lossy().into_owned())
}

/// Preview text for a location row. Only the server/search-provided snippet is used so that
/// rendering never touches the filesystem.
pub(in crate::root) fn location_preview(loc: &LspLocation) -> Option<&str> {
    loc.preview.as_deref().map(str::trim).filter(|s| !s.is_empty())
}

/// Resolve `(server_root, server_id, language_id)` for `path`.
/// Uses the in-memory catalog snapshot when it matches; otherwise loads the catalog, so callers
/// must run this on a background executor.
fn resolve_server_for_path(
    ctx: &LspQueryContext,
    path: &Path,
) -> Option<(PathBuf, String, String)> {
    let prefs = ctx.backend.current_prefs();
    if let Some(cache) = ctx.backend.catalog_cache(Some(&ctx.root)) {
        let (spec, language_id) = cache.enabled_server_for_path(path, &prefs)?;
        return Some((ctx.root.clone(), spec.id.clone(), language_id));
    }
    let home = ctx.backend.resolved_home();
    let specs = catalog::load_catalog(&home, Some(&ctx.root));
    let root_key = ctx.root.to_string_lossy();
    let project_disabled = prefs.disabled_project_servers.get(root_key.as_ref());
    let spec = catalog::candidates_for_path(path, &specs)
        .into_iter()
        .find(|s| {
            !prefs.disabled_servers.contains(&s.id)
                && !project_disabled.is_some_and(|list| list.iter().any(|id| id == &s.id))
        })?;
    let language_id = catalog::language_id_for_path(path, std::slice::from_ref(&spec))?;
    Some((ctx.root.clone(), spec.id, language_id))
}

/// `didOpen` `text` unless the document is already open in a live client (no full-text resend).
async fn ensure_document_open(
    pool: &hisyocode_core::lsp::LspPool,
    root: &Path,
    location: &Location,
    server_id: &str,
    path: &Path,
    text: &Arc<str>,
    language_id: &str,
) -> Result<(), LspError> {
    if pool.is_document_open(root, location, server_id, path) {
        return Ok(());
    }
    pool.ensure_open_arc(root, location, server_id, path, text.clone(), language_id)
        .await
        .map(|_| ())
}

pub(super) fn relative_remote_path(root: &Path, path: &Path) -> String {
    path.strip_prefix(root)
        .map(|rel| rel.to_string_lossy().replace('\\', "/"))
        .unwrap_or_else(|_| path.to_string_lossy().into_owned())
}

pub(in crate::root) fn render_lsp_badge(
    id: impl Into<gpui::ElementId>,
    selector: String,
    badge: &LspBadgeInfo,
    theme: Theme,
) -> gpui::Stateful<gpui::Div> {
    let tone = if badge.project_command_unapproved {
        theme::StatusTone::Watching
    } else {
        server_state_tone(badge.state, badge.installed)
    };
    let glyph = badge.glyph();
    let label = badge.label();
    let tip = if badge.project_command_unapproved {
        match &badge.project_command {
            Some(cmd) => format!(
                ".hisyocode/lsp.toml のカスタムコマンド {cmd} の実行確認が必要です"
            ),
            None => ".hisyocode/lsp.toml のカスタムコマンドの実行確認が必要です".into(),
        }
    } else if !badge.installed {
        match &badge.skip_reason {
            Some(reason) => format!("{} — 未導入 ({reason})", badge.display_name),
            None => format!("{} — 未導入", badge.display_name),
        }
    } else {
        format!(
            "{} — {}",
            badge.display_name,
            server_state_label(badge.state, badge.progress_percent, badge.installed)
        )
    };
    let text_color = if badge.state == ServerState::Failed {
        theme.danger
    } else if badge.project_command_unapproved {
        theme.warn
    } else {
        theme.fg[1]
    };
    ui::button_shell(id, ButtonVariant::Ghost, false, true, theme)
        .debug_selector(move || selector.clone())
        .h(theme::CONTROL_SM_H)
        .px(theme::SP_1_5)
        .gap(theme::SP_1)
        .flex_shrink_0()
        .tooltip(theme::tooltip(tip))
        .child(
            div()
                .flex_shrink_0()
                .text_size(theme::TEXT_MICRO)
                .text_color(rgb(theme.status_bar(tone)))
                .child(glyph),
        )
        .child(
            theme::single_line(label)
                .text_size(theme::TEXT_MICRO)
                .text_color(rgb(text_color)),
        )
}

fn render_markdown_inline(line: &markdown::Line, theme: Theme) -> StyledText {
    let spans: Vec<_> = line
        .styles
        .iter()
        .filter_map(|(range, style)| {
            if range.start >= range.end || range.end > line.text.len() {
                return None;
            }
            let hs = HighlightStyle {
                color: style.code.then(|| rgb(theme.accent).into()),
                font_weight: style.bold.then_some(FontWeight::SEMIBOLD),
                font_style: style.italic.then_some(FontStyle::Italic),
                background_color: style.code.then(|| rgb(theme.bg[2]).into()),
                ..Default::default()
            };
            Some((range.clone(), hs))
        })
        .collect();
    StyledText::new(line.text.clone()).with_highlights(spans)
}

fn render_markdown_block(block: &Block, theme: Theme) -> AnyElement {
    match block {
        Block::Code { language, text, .. } => {
            let ext = language.as_deref().unwrap_or("txt");
            let fake_path = PathBuf::from(format!("hover.{ext}"));
            let lines: Vec<_> = text
                .lines()
                .map(|raw| {
                    let display = raw.replace('\t', "    ");
                    let tokens = highlight::fast_fallback_line(&fake_path, raw);
                    let spans = line_token_highlights(raw, &tokens, &theme);
                    div()
                        .font_family(theme::font_mono())
                        .text_size(theme::TEXT_MICRO)
                        .whitespace_nowrap()
                        .child(StyledText::new(display).with_highlights(spans))
                })
                .collect();
            div()
                .w_full()
                .min_w_0()
                .p(theme::SP_2)
                .rounded(theme::R_MD)
                .bg(rgb(theme.log))
                .border_1()
                .border_color(rgb(theme.line))
                .overflow_x_hidden()
                .children(lines)
                .into_any_element()
        }
        Block::Text { heading, lines } => {
            let col = div()
                .flex()
                .flex_col()
                .gap(theme::SP_HALF)
                .min_w_0()
                .when(*heading > 0, |el| {
                    el.font_weight(FontWeight::SEMIBOLD).text_color(rgb(theme.fg[0]))
                })
                .when(*heading == 0, |el| el.text_color(rgb(theme.fg[1])))
                .children(lines.iter().map(|line| {
                    div()
                        .min_w_0()
                        .text_size(theme::TEXT_XS)
                        .child(render_markdown_inline(line, theme))
                }));
            col.into_any_element()
        }
        Block::Quote(inner) => div()
            .flex()
            .flex_col()
            .gap(theme::SP_1)
            .pl(theme::SP_2)
            .text_color(rgb(theme.fg[1]))
            .children(inner.iter().map(|b| render_markdown_block(b, theme)))
            .into_any_element(),
        Block::List(items) => div()
            .flex()
            .flex_col()
            .gap(theme::SP_HALF)
            .children(items.iter().map(|item| {
                div()
                    .flex()
                    .gap(theme::SP_1)
                    .min_w_0()
                    .child(
                        div()
                            .flex_shrink_0()
                            .text_size(theme::TEXT_XS)
                            .text_color(rgb(theme.fg[2]))
                            .child(item.marker.clone()),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .flex_1()
                            .min_w_0()
                            .children(item.blocks.iter().map(|b| render_markdown_block(b, theme))),
                    )
            }))
            .into_any_element(),
        Block::Rule => div()
            .w_full()
            .h(px(1.))
            .bg(rgb(theme.line))
            .into_any_element(),
        Block::Math { text, .. } => div()
            .font_family(theme::font_mono())
            .text_size(theme::TEXT_MICRO)
            .text_color(rgb(theme.fg[1]))
            .child(text.clone())
            .into_any_element(),
        Block::Table { .. } | Block::Images(_) => div().into_any_element(),
    }
}

pub(in crate::root) fn render_hover_markdown(doc: &HoverDoc, raw: &str, theme: Theme) -> AnyElement {
    if doc.0.blocks.is_empty() {
        return div()
            .text_size(theme::TEXT_XS)
            .text_color(rgb(theme.fg[1]))
            .child(raw.to_owned())
            .into_any_element();
    }
    div()
        .flex()
        .flex_col()
        .gap(theme::SP_1_5)
        .min_w_0()
        .children(doc.0.blocks.iter().map(|b| render_markdown_block(b, theme)))
        .into_any_element()
}

impl CodeReaderStore {
    pub(in crate::root) fn set_lsp_context(&mut self, ctx: Option<LspQueryContext>) {
        self.lsp_ctx = ctx;
    }

    pub(in crate::root) fn set_lsp_badges(
        &mut self,
        badges: BTreeMap<String, LspBadgeInfo>,
        cx: &mut Context<Self>,
    ) {
        if self.lsp_state.badges != badges {
            self.lsp_state.badges = badges;
            cx.notify();
        }
    }

    /// Badge for `path` from in-memory state only (catalog snapshot + pushed badges).
    /// Returns `None` until the background catalog refresh for the current root lands.
    pub(in crate::root) fn lsp_badge_for_path(&self, path: &Path) -> Option<LspBadgeInfo> {
        let ctx = self.lsp_ctx.as_ref()?;
        let cache = ctx.backend.catalog_cache(Some(&ctx.root))?;
        let spec = cache.spec_for_path(path)?;
        if let Some(info) = self.lsp_state.badges.get(&spec.id) {
            return Some(info.clone());
        }
        let project_command = cache.unapproved_commands.get(&spec.id).cloned();
        let project_command_unapproved = project_command.is_some();
        Some(LspBadgeInfo {
            server_id: spec.id.clone(),
            display_name: spec.display_name.clone(),
            state: ServerState::Stopped,
            progress_percent: None,
            installed: false,
            can_install: !matches!(spec.install, hisyocode_core::lsp::InstallRecipe::SystemOnly),
            source: ServerSourceKind::NotFound,
            last_error: None,
            stderr_tail: Vec::new(),
            skip_reason: None,
            project_command_unapproved,
            project_command,
            approval_root: project_command_unapproved.then(|| ctx.root.clone()),
        })
    }

    /// True when the language server for `path` is already `Ready` (in-memory badge state).
    /// Automatic hover uses this so mouse movement never starts or installs a server.
    pub(in crate::root) fn lsp_ready_for_path(&self, path: &Path) -> bool {
        let Some(ctx) = self.lsp_ctx.as_ref() else {
            return false;
        };
        let Some(cache) = ctx.backend.catalog_cache(Some(&ctx.root)) else {
            return false;
        };
        cache
            .spec_for_path(path)
            .and_then(|spec| self.lsp_state.badges.get(&spec.id))
            .is_some_and(|badge| badge.state == ServerState::Ready)
    }

    pub(in crate::root) fn set_cursor_position(&mut self, pane_id: PaneId, line: usize, byte_col: usize) {
        self.lsp_state.cursor_by_pane.insert(pane_id.0, (line, byte_col));
    }

    /// `(path, text, line, byte_col, line_range)` for the pane cursor; the line range comes from
    /// the tab's line index (O(1), no rescan of the text).
    fn active_cursor_for_pane(
        &self,
        pane_id: PaneId,
    ) -> Option<(PathBuf, Arc<str>, usize, usize, Range<usize>)> {
        let pane = self.pane(pane_id)?;
        let tab = pane.active_tab()?;
        let (line, col) = self
            .lsp_state
            .cursor_by_pane
            .get(&pane_id.0)
            .copied()
            .unwrap_or_else(|| {
                let l = pane
                    .selection
                    .map(|s| s.one_based_bounds().0.saturating_sub(1))
                    .or(tab.target)
                    .unwrap_or(0);
                let c = tab.target_col.unwrap_or(1).saturating_sub(1);
                (l, c)
            });
        let range = tab.line_ranges.get(line).cloned().unwrap_or(0..0);
        Some((tab.path.to_path_buf(), tab.text.clone(), line, col, range))
    }

    pub(in crate::root) fn close_lsp_popover(&mut self, cx: &mut Context<Self>) -> bool {
        self.lsp_state.cancel_hover();
        self.lsp_state.cancel_query();
        self.lsp_state.pending_g = None;
        if self.lsp_state.popover.take().is_some() {
            cx.notify();
            true
        } else {
            false
        }
    }

    pub(in crate::root) fn move_popover_selection(&mut self, delta: isize, cx: &mut Context<Self>) -> bool {
        let Some(popover) = self.lsp_state.popover.as_mut() else {
            return false;
        };
        let (selected, len) = match popover {
            LspPopover::Locations { selected, items, .. } => (selected, items.len()),
            LspPopover::Symbols { selected, items, .. } => (selected, items.len()),
            _ => return false,
        };
        if len == 0 {
            return true;
        }
        let next = if delta < 0 {
            selected.saturating_sub(delta.unsigned_abs())
        } else {
            selected.saturating_add(delta as usize).min(len - 1)
        };
        if *selected != next {
            *selected = next;
            self.lsp_state.popover_scroll.scroll_to_item(next, gpui::ScrollStrategy::Top);
            cx.notify();
        }
        true
    }

    pub(in crate::root) fn confirm_popover_selection(&mut self, cx: &mut Context<Self>) -> bool {
        let action = match &self.lsp_state.popover {
            Some(LspPopover::Locations {
                pane_id,
                items,
                selected,
                split,
                ..
            }) => items
                .get(*selected)
                .map(|loc| (*pane_id, loc.path.clone(), loc.line as usize + 1, loc.character as usize + 1, *split)),
            Some(LspPopover::Symbols {
                pane_id,
                items,
                selected,
                ..
            }) => {
                let path = self.pane(*pane_id).and_then(|p| p.active_tab()).map(|t| t.path.to_path_buf());
                items
                    .get(*selected)
                    .zip(path)
                    .map(|(sym, path)| (*pane_id, path, sym.line as usize + 1, sym.character as usize + 1, false))
            }
            _ => None,
        };
        let Some((pane_id, path, line, col, split)) = action else {
            return false;
        };
        self.lsp_state.popover = None;
        self.jump_to_location(pane_id, path, line, col, split, cx);
        true
    }

    pub(in crate::root) fn jump_to_location(
        &mut self,
        pane_id: PaneId,
        path: PathBuf,
        line: usize,
        col: usize,
        split: bool,
        cx: &mut Context<Self>,
    ) {
        self.active_pane = pane_id;
        if split {
            self.open_in_other_pane(path, Some(line), Some(col), cx);
        } else {
            self.open_file_in_pane(pane_id, path, Some(line), Some(col), true, cx);
        }
    }

    pub(in crate::root) fn maybe_notify_on_open(
        &self,
        path: Arc<Path>,
        text: Arc<str>,
        cx: &mut Context<Self>,
    ) {
        let Some(ctx) = self.lsp_ctx.clone() else {
            return;
        };
        if ctx.remote.is_some() {
            return;
        }
        if ctx.backend.current_prefs().start_mode != LspStartMode::OnOpen {
            return;
        }
        cx.background_executor()
            .spawn(async move {
                let Some((server_root, server_id, language_id)) =
                    resolve_server_for_path(&ctx, &path)
                else {
                    return;
                };
                let pool = ctx.backend.get_or_init_pool();
                let _ = ensure_document_open(
                    &pool,
                    &server_root,
                    &ctx.location,
                    &server_id,
                    &path,
                    &text,
                    &language_id,
                )
                .await;
            })
            .detach();
    }

    pub(in crate::root) fn handle_reader_lsp_key(
        &mut self,
        pane_id: PaneId,
        key: &str,
        modifiers: gpui::Modifiers,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.lsp_state.popover.is_some() {
            match key {
                "escape" => {
                    self.close_lsp_popover(cx);
                    return true;
                }
                "down" => return self.move_popover_selection(1, cx),
                "up" => return self.move_popover_selection(-1, cx),
                "enter" => return self.confirm_popover_selection(cx),
                _ => {}
            }
        }
        if key == "f12" && !modifiers.control && !modifiers.alt && !modifiers.platform {
            if modifiers.shift {
                self.find_references(pane_id, cx);
            } else {
                self.goto_definition(pane_id, false, cx);
            }
            return true;
        }
        if (modifiers.control || modifiers.platform)
            && modifiers.shift
            && !modifiers.alt
            && key == "r"
        {
            self.open_symbols(pane_id, cx);
            return true;
        }
        if !modifiers.control && !modifiers.alt && !modifiers.platform {
            if modifiers.shift && key == "k" {
                self.lsp_state.pending_g = None;
                self.request_hover(pane_id, cx);
                return true;
            }
            if !modifiers.shift && key == "g" {
                self.lsp_state.pending_g = Some((pane_id, Instant::now()));
                return true;
            }
            if !modifiers.shift {
                if let Some((prev_pane, at)) = self.lsp_state.pending_g.take() {
                    if prev_pane == pane_id && at.elapsed() <= CHORD_TIMEOUT {
                        match key {
                            "d" => {
                                self.goto_definition(pane_id, false, cx);
                                return true;
                            }
                            "r" => {
                                self.find_references(pane_id, cx);
                                return true;
                            }
                            _ => {}
                        }
                    }
                }
            }
        }
        false
    }

    pub(in crate::root) fn goto_definition(
        &mut self,
        pane_id: PaneId,
        split: bool,
        cx: &mut Context<Self>,
    ) {
        let Some((path, text, line, col, line_range)) = self.active_cursor_for_pane(pane_id) else {
            return;
        };
        let line_text = text.get(line_range).unwrap_or("");
        let (symbol, start_col) = word_at_byte(line_text, col)
            .map(|(w, s)| (Some(w), s))
            .unwrap_or((None, col));
        self.goto_definition_at(pane_id, path, line, start_col, symbol, split, cx);
    }

    pub(in crate::root) fn goto_definition_at(
        &mut self,
        pane_id: PaneId,
        path: PathBuf,
        line: usize,
        byte_col: usize,
        symbol: Option<String>,
        split: bool,
        cx: &mut Context<Self>,
    ) {
        self.lsp_state.cancel_query();
        self.lsp_state.cancel_hover();
        let generation = self.lsp_state.query_generation;
        let cancel = CancelToken::new();
        self.lsp_state.query_cancel = Some(cancel.clone());
        let ctx = self.lsp_ctx.clone();
        let root_hint = ctx.as_ref().map(|c| c.root.clone()).or_else(|| path.parent().map(Path::to_path_buf));
        let location_hint = ctx
            .as_ref()
            .map(|c| c.location.clone())
            .unwrap_or(Location::Native);
        let tab_text = self
            .pane(pane_id)
            .and_then(|p| p.active_tab())
            .map(|t| t.text.clone());

        cx.spawn(async move |store, cx| {
            let result: (Vec<LspLocation>, bool, Option<(PathBuf, String, String)>) = cx
                .background_executor()
                .spawn(async move {
                    if let Some(ctx) = ctx {
                        #[cfg(test)]
                        if let Some(mock) = &ctx.mock {
                            match mock.definition(&path, line as u32, byte_col as u32, symbol.as_deref(), cancel.clone()) {
                                Ok(locs) if !locs.is_empty() => return (locs, false, None),
                                Ok(_) => {}
                                Err(_) => {}
                            }
                            if let (Some(root), Some(sym)) = (&root_hint, symbol.as_deref()) {
                                let fallback = fallback_symbol_search(root, sym, &location_hint);
                                return (fallback, true, None);
                            }
                            return (Vec::new(), false, None);
                        }
                        if let Some((agent, thread_id)) = ctx.remote.as_ref() {
                            let rel = relative_remote_path(&ctx.root, &path);
                            let lang_id = resolve_server_for_path(&ctx, &path).map(|(_, _, l)| l);
                            if let Ok(res) = agent.lsp_definition(
                                &ctx.root,
                                &ctx.location,
                                Some(thread_id.as_str()),
                                &rel,
                                line as u32,
                                byte_col as u32,
                                symbol.as_deref(),
                                lang_id.as_deref(),
                            ) {
                                return (res.locations, res.fallback, None);
                            }
                            return (Vec::new(), false, None);
                        }
                        if let Some((server_root, server_id, language_id)) =
                            resolve_server_for_path(&ctx, &path)
                        {
                            let pool = ctx.backend.get_or_init_pool();
                            if let Some(text) = tab_text.as_ref() {
                                if let Err(LspError::ApprovalRequired {
                                    project_root,
                                    server_id,
                                    command,
                                }) = ensure_document_open(
                                    &pool,
                                    &server_root,
                                    &ctx.location,
                                    &server_id,
                                    &path,
                                    text,
                                    &language_id,
                                )
                                .await
                                {
                                    return (Vec::new(), false, Some((project_root, server_id, command)));
                                }
                            }
                            match pool
                                .definition(
                                    &server_root,
                                    &ctx.location,
                                    &server_id,
                                    &path,
                                    line as u32,
                                    byte_col as u32,
                                    Some(cancel.clone()),
                                )
                                .await
                            {
                                Ok(locs) if !locs.is_empty() => return (locs, false, None),
                                Ok(_) => return (Vec::new(), false, None),
                                Err(LspError::ApprovalRequired {
                                    project_root,
                                    server_id,
                                    command,
                                }) => {
                                    return (Vec::new(), false, Some((project_root, server_id, command)));
                                }
                                Err(_) => {}
                            }
                        }
                    }
                    if let (Some(root), Some(sym)) = (&root_hint, symbol.as_deref()) {
                        return (fallback_symbol_search(root, sym, &location_hint), true, None);
                    }
                    (Vec::new(), false, None)
                })
                .await;
            let _ = store.update(cx, |store, cx| {
                if store.lsp_state.query_generation != generation {
                    return;
                }
                store.lsp_state.query_cancel = None;
                let (items, fallback, approval) = result;
                if let Some((project_root, server_id, command)) = approval {
                    store.show_project_command_approval(pane_id, project_root, server_id, command, cx);
                    return;
                }
                if items.is_empty() {
                    store.lsp_state.notice = Some("定義が見つかりませんでした".into());
                    cx.notify();
                } else if items.len() == 1 && !fallback {
                    let loc = &items[0];
                    store.lsp_state.popover = None;
                    store.lsp_state.notice = None;
                    store.jump_to_location(
                        pane_id,
                        loc.path.clone(),
                        loc.line as usize + 1,
                        loc.character as usize + 1,
                        split,
                        cx,
                    );
                } else {
                    store.lsp_state.notice = None;
                    store.lsp_state.popover_scroll = Default::default();
                    store.lsp_state.popover = Some(LspPopover::Locations {
                        pane_id,
                        title: if fallback { "検索候補".into() } else { "定義候補".into() },
                        fallback,
                        split,
                        items: items.into(),
                        selected: 0,
                    });
                    cx.notify();
                }
            });
        })
        .detach();
    }

    pub(in crate::root) fn find_references(&mut self, pane_id: PaneId, cx: &mut Context<Self>) {
        let Some((path, text, line, col, line_range)) = self.active_cursor_for_pane(pane_id) else {
            return;
        };
        let line_text = text.get(line_range).unwrap_or("");
        let (symbol, byte_col) = word_at_byte(line_text, col)
            .map(|(w, s)| (Some(w), s))
            .unwrap_or((None, col));
        self.lsp_state.cancel_query();
        self.lsp_state.cancel_hover();
        let generation = self.lsp_state.query_generation;
        let cancel = CancelToken::new();
        self.lsp_state.query_cancel = Some(cancel.clone());
        let ctx = self.lsp_ctx.clone();
        let root_hint = ctx.as_ref().map(|c| c.root.clone()).or_else(|| path.parent().map(Path::to_path_buf));
        let location_hint = ctx
            .as_ref()
            .map(|c| c.location.clone())
            .unwrap_or(Location::Native);
        let tab_text = Some(text);

        cx.spawn(async move |store, cx| {
            let result: (Vec<LspLocation>, bool, Option<(PathBuf, String, String)>) = cx
                .background_executor()
                .spawn(async move {
                    if let Some(ctx) = ctx {
                        #[cfg(test)]
                        if let Some(mock) = &ctx.mock {
                            match mock.references(&path, line as u32, byte_col as u32, symbol.as_deref(), cancel.clone()) {
                                Ok(locs) if !locs.is_empty() => return (locs, false, None),
                                Ok(_) => return (Vec::new(), false, None),
                                Err(_) => {}
                            }
                            if let (Some(root), Some(sym)) = (&root_hint, symbol.as_deref()) {
                                return (fallback_symbol_search(root, sym, &location_hint), true, None);
                            }
                            return (Vec::new(), false, None);
                        }
                        if let Some((agent, thread_id)) = ctx.remote.as_ref() {
                            let rel = relative_remote_path(&ctx.root, &path);
                            if let Ok(res) = agent.lsp_references(
                                &ctx.root,
                                &ctx.location,
                                Some(thread_id.as_str()),
                                &rel,
                                line as u32,
                                byte_col as u32,
                                true,
                                symbol.as_deref(),
                            ) {
                                return (res.locations, res.fallback, None);
                            }
                            return (Vec::new(), false, None);
                        }
                        if let Some((server_root, server_id, language_id)) =
                            resolve_server_for_path(&ctx, &path)
                        {
                            let pool = ctx.backend.get_or_init_pool();
                            if let Some(text) = tab_text.as_ref() {
                                if let Err(LspError::ApprovalRequired {
                                    project_root,
                                    server_id,
                                    command,
                                }) = ensure_document_open(
                                    &pool,
                                    &server_root,
                                    &ctx.location,
                                    &server_id,
                                    &path,
                                    text,
                                    &language_id,
                                )
                                .await
                                {
                                    return (Vec::new(), false, Some((project_root, server_id, command)));
                                }
                            }
                            match pool
                                .references(
                                    &server_root,
                                    &ctx.location,
                                    &server_id,
                                    &path,
                                    line as u32,
                                    byte_col as u32,
                                    true,
                                    Some(cancel.clone()),
                                )
                                .await
                            {
                                Ok(locs) if !locs.is_empty() => return (locs, false, None),
                                Ok(_) => return (Vec::new(), false, None),
                                Err(LspError::ApprovalRequired {
                                    project_root,
                                    server_id,
                                    command,
                                }) => {
                                    return (Vec::new(), false, Some((project_root, server_id, command)));
                                }
                                Err(_) => {}
                            }
                        }
                    }
                    if let (Some(root), Some(sym)) = (&root_hint, symbol.as_deref()) {
                        return (fallback_symbol_search(root, sym, &location_hint), true, None);
                    }
                    (Vec::new(), false, None)
                })
                .await;
            let _ = store.update(cx, |store, cx| {
                if store.lsp_state.query_generation != generation {
                    return;
                }
                store.lsp_state.query_cancel = None;
                let (items, fallback, approval) = result;
                if let Some((project_root, server_id, command)) = approval {
                    store.show_project_command_approval(pane_id, project_root, server_id, command, cx);
                    return;
                }
                if items.is_empty() {
                    store.lsp_state.notice = Some("参照が見つかりませんでした".into());
                } else {
                    store.lsp_state.notice = None;
                    store.lsp_state.popover_scroll = Default::default();
                    store.lsp_state.popover = Some(LspPopover::Locations {
                        pane_id,
                        title: if fallback { "検索候補".into() } else { "参照".into() },
                        fallback,
                        split: false,
                        items: items.into(),
                        selected: 0,
                    });
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(in crate::root) fn request_hover(&mut self, pane_id: PaneId, cx: &mut Context<Self>) {
        let Some((path, text, line, col, line_range)) = self.active_cursor_for_pane(pane_id) else {
            return;
        };
        let line_text = text.get(line_range).unwrap_or("");
        let (symbol, byte_col) = word_at_byte(line_text, col)
            .map(|(w, s)| (w, s))
            .unwrap_or_else(|| (String::new(), col));
        self.request_hover_at(pane_id, path, line, byte_col, symbol, false, cx);
    }

    /// Automatic (mouse-move) hover. Fires only when the file's language server is already
    /// `Ready`; starting or installing a server is left to explicit actions (K, F12, gd, gr, ...).
    pub(in crate::root) fn schedule_hover_at(
        &mut self,
        pane_id: PaneId,
        path: PathBuf,
        line: usize,
        byte_col: usize,
        symbol: String,
        cx: &mut Context<Self>,
    ) {
        if self.lsp_state.hover_target_is(pane_id, line, byte_col) {
            return;
        }
        if !self.lsp_ready_for_path(&path) {
            self.lsp_state.cancel_hover();
            return;
        }
        self.request_hover_at(pane_id, path, line, byte_col, symbol, true, cx);
    }

    fn request_hover_at(
        &mut self,
        pane_id: PaneId,
        path: PathBuf,
        line: usize,
        byte_col: usize,
        symbol: String,
        debounced: bool,
        cx: &mut Context<Self>,
    ) {
        self.lsp_state.cancel_hover();
        self.lsp_state.hover_target = Some((pane_id, line, byte_col));
        let generation = self.lsp_state.hover_generation;
        let cancel = CancelToken::new();
        self.lsp_state.hover_cancel = Some(cancel.clone());
        let ctx = self.lsp_ctx.clone();
        let tab_text = self
            .pane(pane_id)
            .and_then(|p| p.active_tab())
            .map(|t| t.text.clone());

        let task = cx.spawn(async move |store, cx| {
            if debounced {
                cx.background_executor().timer(HOVER_DEBOUNCE).await;
                if cancel.is_cancelled() {
                    return;
                }
            }
            let hover: Option<LspHover> = cx
                .background_executor()
                .spawn(async move {
                    let ctx = ctx?;
                    #[cfg(test)]
                    if let Some(mock) = &ctx.mock {
                        return mock.hover(&path, line as u32, byte_col as u32, cancel.clone()).ok().flatten();
                    }
                    if let Some((agent, thread_id)) = ctx.remote.as_ref() {
                        let rel = relative_remote_path(&ctx.root, &path);
                        return agent
                            .lsp_hover(
                                &ctx.root,
                                &ctx.location,
                                Some(thread_id.as_str()),
                                &rel,
                                line as u32,
                                byte_col as u32,
                            )
                            .ok()
                            .flatten();
                    }
                    let (server_root, server_id, language_id) =
                        resolve_server_for_path(&ctx, &path)?;
                    let pool = ctx.backend.get_or_init_pool();
                    if let Some(text) = tab_text.as_ref() {
                        let _ = ensure_document_open(
                            &pool,
                            &server_root,
                            &ctx.location,
                            &server_id,
                            &path,
                            text,
                            &language_id,
                        )
                        .await;
                    }
                    pool.hover(
                        &server_root,
                        &ctx.location,
                        &server_id,
                        &path,
                        line as u32,
                        byte_col as u32,
                        Some(cancel),
                    )
                    .await
                    .ok()
                    .flatten()
                })
                .await;
            let _ = store.update(cx, |store, cx| {
                if store.lsp_state.hover_generation != generation {
                    return;
                }
                store.lsp_state.hover_cancel = None;
                if let Some(h) = hover {
                    let doc = HoverDoc::parse(&h.markdown);
                    store.lsp_state.popover = Some(LspPopover::Hover {
                        pane_id,
                        symbol,
                        markdown: h.markdown,
                        doc,
                        line,
                    });
                    cx.notify();
                } else if !debounced {
                    store.lsp_state.notice = Some("型情報を取得できませんでした".into());
                    cx.notify();
                }
            });
        });
        if debounced {
            self.lsp_state.hover_debounce = Some(task);
        } else {
            task.detach();
        }
    }

    pub(in crate::root) fn open_symbols(&mut self, pane_id: PaneId, cx: &mut Context<Self>) {
        let Some(tab) = self.pane(pane_id).and_then(|p| p.active_tab()) else {
            return;
        };
        let path = tab.path.to_path_buf();
        let text = tab.text.clone();
        let cached_fallback = tab.fallback_symbols.clone();
        self.lsp_state.cancel_query();
        self.lsp_state.cancel_hover();
        // Without a ready language server the answer is the syntax fallback: reuse it.
        if let Some(items) = cached_fallback.filter(|_| !self.lsp_ready_for_path(&path)) {
            self.show_symbols(pane_id, true, items, cx);
            return;
        }
        let generation = self.lsp_state.query_generation;
        let cancel = CancelToken::new();
        self.lsp_state.query_cancel = Some(cancel.clone());
        let ctx = self.lsp_ctx.clone();
        let symbol_text = text.clone();

        cx.spawn(async move |store, cx| {
            let (symbols, fallback): (Vec<LspSymbol>, bool) = cx
                .background_executor()
                .spawn(async move {
                    if let Some(ctx) = ctx {
                        #[cfg(test)]
                        if let Some(mock) = &ctx.mock {
                            if let Ok(syms) = mock.symbols(&path, cancel.clone()) {
                                if !syms.is_empty() {
                                    return (syms, false);
                                }
                            }
                            return (highlight::extract_document_symbols(&path, &text), true);
                        }
                        if let Some((agent, thread_id)) = ctx.remote.as_ref() {
                            let rel = relative_remote_path(&ctx.root, &path);
                            if let Ok(syms) = agent.lsp_symbols(
                                &ctx.root,
                                &ctx.location,
                                Some(thread_id.as_str()),
                                &rel,
                            ) {
                                if !syms.is_empty() {
                                    return (syms, false);
                                }
                            }
                        } else if let Some((server_root, server_id, language_id)) =
                            resolve_server_for_path(&ctx, &path)
                        {
                            let pool = ctx.backend.get_or_init_pool();
                            let _ = ensure_document_open(
                                &pool,
                                &server_root,
                                &ctx.location,
                                &server_id,
                                &path,
                                &text,
                                &language_id,
                            )
                            .await;
                            if let Ok(syms) = pool
                                .document_symbol(
                                    &server_root,
                                    &ctx.location,
                                    &server_id,
                                    &path,
                                    Some(cancel),
                                )
                                .await
                            {
                                if !syms.is_empty() {
                                    return (syms, false);
                                }
                            }
                        }
                    }
                    (highlight::extract_document_symbols(&path, &text), true)
                })
                .await;
            let _ = store.update(cx, |store, cx| {
                if store.lsp_state.query_generation != generation {
                    return;
                }
                store.lsp_state.query_cancel = None;
                let items: Arc<[FlatSymbol]> = flatten_symbols(&symbols).into();
                if fallback {
                    if let Some(tab) = store
                        .panes
                        .get_mut(&pane_id.0)
                        .and_then(|pane| pane.active_tab_mut())
                        .filter(|tab| Arc::ptr_eq(&tab.text, &symbol_text))
                    {
                        tab.fallback_symbols = Some(items.clone());
                    }
                }
                store.show_symbols(pane_id, fallback, items, cx);
            });
        })
        .detach();
    }

    fn show_symbols(
        &mut self,
        pane_id: PaneId,
        fallback: bool,
        items: Arc<[FlatSymbol]>,
        cx: &mut Context<Self>,
    ) {
        if items.is_empty() {
            self.lsp_state.notice = Some("シンボルが見つかりませんでした".into());
        } else {
            self.lsp_state.notice = None;
            self.lsp_state.popover_scroll = Default::default();
            self.lsp_state.popover = Some(LspPopover::Symbols {
                pane_id,
                fallback,
                items,
                selected: 0,
            });
        }
        cx.notify();
    }

    pub(in crate::root) fn toggle_status_menu(
        &mut self,
        pane_id: PaneId,
        badge: LspBadgeInfo,
        cx: &mut Context<Self>,
    ) {
        if matches!(
            &self.lsp_state.popover,
            Some(LspPopover::StatusMenu { pane_id: p, badge: b })
                if *p == pane_id && b.server_id == badge.server_id
        ) {
            self.lsp_state.popover = None;
        } else {
            self.lsp_state.popover = Some(LspPopover::StatusMenu { pane_id, badge });
        }
        cx.notify();
    }

    fn show_project_command_approval(
        &mut self,
        pane_id: PaneId,
        project_root: PathBuf,
        server_id: String,
        command: String,
        cx: &mut Context<Self>,
    ) {
        let badge = LspBadgeInfo {
            server_id: server_id.clone(),
            display_name: server_id.clone(),
            state: ServerState::Stopped,
            progress_percent: None,
            installed: true,
            can_install: false,
            source: ServerSourceKind::ProjectLocal,
            last_error: None,
            stderr_tail: Vec::new(),
            skip_reason: None,
            project_command_unapproved: true,
            project_command: Some(command),
            approval_root: Some(project_root),
        };
        self.lsp_state.badges.insert(server_id, badge.clone());
        self.lsp_state.popover = Some(LspPopover::StatusMenu { pane_id, badge });
        cx.notify();
    }

    fn control_from_badge(
        &mut self,
        server_id: String,
        action: ServerAction,
        cx: &mut Context<Self>,
    ) {
        self.lsp_state.popover = None;
        let Some(ctx) = self.lsp_ctx.clone() else {
            return;
        };
        let label = match action {
            ServerAction::Start => "起動",
            ServerAction::Restart => "再起動",
            ServerAction::Stop => "停止",
            ServerAction::StopAll => "すべて停止",
        };
        cx.spawn(async move |store, cx| {
            let sid = server_id.clone();
            let res = cx
                .background_executor()
                .spawn(async move {
                    if let Some((agent, thread_id)) = ctx.remote.as_ref() {
                        agent
                            .lsp_control(
                                &ctx.root,
                                &ctx.location,
                                Some(thread_id.as_str()),
                                &sid,
                                action,
                            )
                            .map(|_| ())
                    } else if action == ServerAction::StopAll {
                        if let Some(pool) = ctx.backend.pool_if_running() {
                            pool.stop_all().await;
                        }
                        Ok(())
                    } else {
                        let pool = if action == ServerAction::Stop {
                            match ctx.backend.pool_if_running() {
                                Some(p) => p.clone(),
                                None => return Ok(()),
                            }
                        } else {
                            ctx.backend.get_or_init_pool()
                        };
                        pool.control(ctx.root, ctx.location, sid, action)
                            .await
                            .map_err(|e| e.to_string())
                    }
                })
                .await;
            let _ = store.update(cx, |store, cx| {
                store.lsp_state.notice = Some(match res {
                    Ok(()) if action == ServerAction::StopAll => {
                        "言語サーバーをすべて停止しました".into()
                    }
                    Ok(()) => format!("{server_id} を{label}しました"),
                    Err(err) => format!("{server_id} を{label}できませんでした: {err}"),
                });
                cx.notify();
            });
        })
        .detach();
    }

    fn cancel_install_from_badge(&mut self, server_id: String, cx: &mut Context<Self>) {
        self.lsp_state.popover = None;
        if let Some(ctx) = self.lsp_ctx.as_ref() {
            if let Some(pool) = ctx.backend.pool_if_running() {
                pool.cancel_install(&ctx.location, &server_id);
            }
        }
        self.lsp_state.notice = Some(format!("{server_id} の導入を中止しました"));
        cx.notify();
    }

    fn install_from_badge(&mut self, server_id: String, cx: &mut Context<Self>) {
        self.lsp_state.popover = None;
        let Some(ctx) = self.lsp_ctx.clone() else {
            return;
        };
        cx.spawn(async move |store, cx| {
            let sid = server_id.clone();
            let res = cx
                .background_executor()
                .spawn(async move {
                    if let Some((agent, _)) = ctx.remote.as_ref() {
                        agent.lsp_install(&ctx.location, &sid, LspInstallAction::Install)
                    } else {
                        if let Some(pool) = ctx.backend.pool_if_running() {
                            pool.clear_install_failure(&ctx.location, &sid);
                        }
                        let home = ctx.backend.resolved_home();
                        hisyocode_core::lsp::manager::install_server(&sid, &home, &ctx.location)
                            .map(|p| format!("{sid} を導入しました ({})", p.display()))
                            .map_err(|e| e.to_string())
                    }
                })
                .await;
            let _ = store.update(cx, |store, cx| {
                let succeeded = res.is_ok();
                store.lsp_state.notice = Some(match res {
                    Ok(msg) => msg,
                    Err(err) => format!("{server_id} を導入できませんでした: {err}"),
                });
                if succeeded {
                    if let Some(cb) = store.on_lsp_installed.clone() {
                        cx.defer(move |cx| cb(cx));
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(in crate::root) fn render_lsp_popover(
        &self,
        pane_id: PaneId,
        theme: Theme,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let popover = self.lsp_state.popover.as_ref()?;
        if popover.pane_id() != pane_id {
            return None;
        }
        let root_path = self.lsp_ctx.as_ref().map(|c| c.root.as_path());
        let body: AnyElement = match popover {
            LspPopover::Locations {
                title,
                fallback,
                split,
                items,
                selected,
                ..
            } => {
                let split = *split;
                let selected = *selected;
                let title_text = if *fallback {
                    format!("{title}（テキスト検索）")
                } else {
                    title.clone()
                };
                ui::popover_surface(theme)
                    .id(("code-reader-lsp-popover", pane_id.0))
                    .debug_selector(move || format!("code-reader-lsp-popover-{}", pane_id.0))
                    .w(px(440.))
                    .max_h(px(300.))
                    .flex()
                    .flex_col()
                    .overflow_hidden()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .px(theme::SP_2)
                            .py(theme::SP_1_5)
                            .border_b_1()
                            .border_color(rgb(theme.line))
                            .child(
                                div()
                                    .text_size(theme::TEXT_XS)
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(rgb(theme.fg[1]))
                                    .child(title_text),
                            )
                            .child(
                                ui::icon_close_button(
                                    ("code-reader-lsp-close", pane_id.0),
                                    "閉じる",
                                    theme,
                                )
                                .on_click(cx.listener(|store, _, _, cx| {
                                    store.close_lsp_popover(cx);
                                })),
                            ),
                    )
                    .child({
                        let entity = cx.entity();
                        let items = items.clone();
                        let root_path = root_path.map(Path::to_path_buf);
                        let count = items.len();
                        uniform_list(("code-reader-lsp-list", pane_id.0), count, move |range, _, _| {
                            range
                                .filter_map(|idx| {
                                    let loc = items.get(idx)?;
                                    let label = format!(
                                        "{}:{}",
                                        relative_or_name(&loc.path, root_path.as_deref()),
                                        loc.line + 1
                                    );
                                    let preview = location_preview(loc).map(str::to_owned);
                                    let target_path = loc.path.clone();
                                    let line = loc.line as usize + 1;
                                    let col = loc.character as usize + 1;
                                    let entity = entity.clone();
                                    Some(
                                        ui::menu_row_shell(
                                            ("code-reader-lsp-item", pane_id.0 * 1024 + idx),
                                            true,
                                            theme,
                                        )
                                        .debug_selector(move || {
                                            format!("code-reader-lsp-item-{}-{idx}", pane_id.0)
                                        })
                                        .h(px(LOCATION_ROW_H))
                                        .px(theme::SP_2)
                                        .flex_col()
                                        .items_start()
                                        .justify_center()
                                        .gap(theme::SP_HALF)
                                        .when(idx == selected, |r| r.bg(rgb(theme.bg[2])))
                                        .child(
                                            theme::single_line(label)
                                                .text_size(theme::TEXT_XS)
                                                .text_color(rgb(theme.fg[0])),
                                        )
                                        .when_some(preview, |r, p| {
                                            r.child(
                                                theme::single_line(p)
                                                    .font_family(theme::font_mono())
                                                    .text_size(theme::TEXT_MICRO)
                                                    .text_color(rgb(theme.fg[2])),
                                            )
                                        })
                                        .on_click(move |_, _, cx| {
                                            let target_path = target_path.clone();
                                            entity.update(cx, |store, cx| {
                                                store.lsp_state.popover = None;
                                                store.jump_to_location(
                                                    pane_id,
                                                    target_path,
                                                    line,
                                                    col,
                                                    split,
                                                    cx,
                                                );
                                            });
                                        }),
                                    )
                                })
                                .collect()
                        })
                        .track_scroll(self.lsp_state.popover_scroll.clone())
                        .w_full()
                        .h(px(popover_list_height(count, LOCATION_ROW_H)))
                    })
                    .into_any_element()
            }
            LspPopover::Hover {
                symbol, markdown, doc, ..
            } => ui::popover_surface(theme)
                .id(("code-reader-lsp-hover", pane_id.0))
                .debug_selector(move || format!("code-reader-lsp-hover-{}", pane_id.0))
                .w(px(460.))
                .max_h(px(300.))
                .flex()
                .flex_col()
                .overflow_hidden()
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .px(theme::SP_2)
                        .py(theme::SP_1_5)
                        .border_b_1()
                        .border_color(rgb(theme.line))
                        .child(
                            theme::single_line(if symbol.is_empty() {
                                "型情報".into()
                            } else {
                                symbol.clone()
                            })
                            .font_family(theme::font_mono())
                            .text_size(theme::TEXT_XS)
                            .text_color(rgb(theme.fg[1])),
                        )
                        .child(
                            ui::icon_close_button(
                                ("code-reader-lsp-hover-close", pane_id.0),
                                "閉じる",
                                theme,
                            )
                            .on_click(cx.listener(|store, _, _, cx| {
                                store.close_lsp_popover(cx);
                            })),
                        ),
                )
                .child(
                    div()
                        .id(("code-reader-lsp-hover-body", pane_id.0))
                        .p(theme::SP_2)
                        .overflow_y_scroll()
                        .child(render_hover_markdown(doc, markdown, theme)),
                )
                .into_any_element(),
            LspPopover::Symbols {
                fallback,
                items,
                selected,
                ..
            } => {
                let selected = *selected;
                let active_path = self
                    .pane(pane_id)
                    .and_then(|p| p.active_tab())
                    .map(|t| t.path.to_path_buf());
                ui::popover_surface(theme)
                    .id(("code-reader-lsp-symbols", pane_id.0))
                    .debug_selector(move || format!("code-reader-lsp-symbols-{}", pane_id.0))
                    .w(px(420.))
                    .max_h(px(320.))
                    .flex()
                    .flex_col()
                    .overflow_hidden()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .px(theme::SP_2)
                            .py(theme::SP_1_5)
                            .border_b_1()
                            .border_color(rgb(theme.line))
                            .child(
                                div()
                                    .text_size(theme::TEXT_XS)
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(rgb(theme.fg[1]))
                                    .child(if *fallback {
                                        "シンボル（構文解析）"
                                    } else {
                                        "シンボル"
                                    }),
                            )
                            .child(
                                ui::icon_close_button(
                                    ("code-reader-lsp-sym-close", pane_id.0),
                                    "閉じる",
                                    theme,
                                )
                                .on_click(cx.listener(|store, _, _, cx| {
                                    store.close_lsp_popover(cx);
                                })),
                            ),
                    )
                    .child({
                        let entity = cx.entity();
                        let items = items.clone();
                        let count = items.len();
                        uniform_list(("code-reader-lsp-sym-list", pane_id.0), count, move |range, _, _| {
                            range
                                .filter_map(|idx| {
                                    let sym = items.get(idx)?;
                                    let target_path = active_path.clone();
                                    let line = sym.line as usize + 1;
                                    let col = sym.character as usize + 1;
                                    let entity = entity.clone();
                                    Some(
                                        ui::menu_row_shell(
                                            ("code-reader-lsp-sym", pane_id.0 * 1024 + idx),
                                            true,
                                            theme,
                                        )
                                        .debug_selector(move || {
                                            format!("code-reader-lsp-sym-{}-{idx}", pane_id.0)
                                        })
                                        .h(px(SYMBOL_ROW_H))
                                        .px(theme::SP_2)
                                        .pl(px(8. + (sym.depth.min(4) as f32) * 12.))
                                        .gap(theme::SP_2)
                                        .when(idx == selected, |r| r.bg(rgb(theme.bg[2])))
                                        .child(
                                            div()
                                                .flex_shrink_0()
                                                .text_size(theme::TEXT_MICRO)
                                                .text_color(rgb(theme.accent))
                                                .child(sym.kind.clone()),
                                        )
                                        .child(
                                            theme::single_line(sym.name.clone())
                                                .flex_1()
                                                .min_w_0()
                                                .text_size(theme::TEXT_XS)
                                                .text_color(rgb(theme.fg[0])),
                                        )
                                        .child(
                                            div()
                                                .flex_shrink_0()
                                                .text_size(theme::TEXT_MICRO)
                                                .text_color(rgb(theme.fg[2]))
                                                .child(format!(":{line}")),
                                        )
                                        .on_click(move |_, _, cx| {
                                            let Some(path) = target_path.clone() else {
                                                return;
                                            };
                                            entity.update(cx, |store, cx| {
                                                store.lsp_state.popover = None;
                                                store.jump_to_location(pane_id, path, line, col, false, cx);
                                            });
                                        }),
                                    )
                                })
                                .collect()
                        })
                        .track_scroll(self.lsp_state.popover_scroll.clone())
                        .w_full()
                        .h(px(popover_list_height(count, SYMBOL_ROW_H)))
                    })
                    .into_any_element()
            }
            LspPopover::StatusMenu { badge, .. } => {
                let running = matches!(
                    badge.state,
                    ServerState::Starting | ServerState::Indexing | ServerState::Ready
                );
                let installing = badge.state == ServerState::Installing;
                let failed = badge.state == ServerState::Failed;
                let sid = badge.server_id.clone();
                let open_panel = self.on_open_lsp_panel.clone();
                let approve_cb = self.on_approve_project_command.clone();
                let approval_root = badge
                    .approval_root
                    .clone()
                    .or_else(|| self.lsp_ctx.as_ref().map(|c| c.root.clone()));
                let approval_cmd = badge.project_command.clone();
                let tone = if badge.project_command_unapproved {
                    theme::StatusTone::Watching
                } else {
                    server_state_tone(badge.state, badge.installed)
                };
                let mut log_lines = Vec::new();
                if let Some(err) = &badge.last_error {
                    log_lines.push(err.clone());
                }
                log_lines.extend(badge.stderr_tail.iter().cloned());
                ui::popover_surface(theme)
                    .id(("code-reader-lsp-status-menu", pane_id.0))
                    .debug_selector(move || format!("code-reader-lsp-status-menu-{}", pane_id.0))
                    .w(px(if badge.project_command_unapproved || (failed && !log_lines.is_empty()) {
                        340.
                    } else {
                        240.
                    }))
                    .p(theme::SP_1)
                    .flex()
                    .flex_col()
                    .gap(theme::SP_HALF)
                    .child(
                        div()
                            .px(theme::SP_2)
                            .py(theme::SP_1)
                            .flex()
                            .items_center()
                            .gap(theme::SP_1_5)
                            .child(
                                div()
                                    .text_size(theme::TEXT_MICRO)
                                    .text_color(rgb(theme.status_bar(tone)))
                                    .child(badge.glyph()),
                            )
                            .child(
                                theme::single_line(badge.label())
                                    .text_size(theme::TEXT_XS)
                                    .text_color(rgb(theme.fg[0])),
                            ),
                    )
                    .when(badge.project_command_unapproved, |menu| {
                        let cmd_text = approval_cmd.clone().unwrap_or_default();
                        let root_for_click = approval_root.clone();
                        let sid_for_click = sid.clone();
                        let cmd_for_click = cmd_text.clone();
                        let approve_cb = approve_cb.clone();
                        menu.child(
                            div()
                                .px(theme::SP_2)
                                .py(theme::SP_1)
                                .flex()
                                .flex_col()
                                .gap(theme::SP_1_5)
                                .child(
                                    div()
                                        .text_size(theme::TEXT_XS)
                                        .text_color(rgb(theme.fg[1]))
                                        .child(format!(
                                            ".hisyocode/lsp.toml のカスタムコマンド `{cmd_text}` の実行確認"
                                        )),
                                )
                                .when_some(root_for_click.zip(approve_cb), |box_el, (root_path, cb)| {
                                    box_el.child(
                                        ui::compact_button(
                                            ("code-reader-lsp-approve", pane_id.0),
                                            "許可して起動",
                                            ButtonVariant::Primary,
                                            false,
                                            !cmd_for_click.is_empty(),
                                            theme,
                                        )
                                        .debug_selector(move || {
                                            format!("code-reader-lsp-approve-{}", pane_id.0)
                                        })
                                        .on_click(cx.listener(move |store, _: &ClickEvent, _, cx| {
                                            store.lsp_state.popover = None;
                                            let mut next = store.lsp_state.badges.get(&sid_for_click).cloned();
                                            if let Some(b) = next.as_mut() {
                                                b.project_command_unapproved = false;
                                                store.lsp_state.badges.insert(sid_for_click.clone(), b.clone());
                                            }
                                            cx.notify();
                                            let root_path = root_path.clone();
                                            let sid = sid_for_click.clone();
                                            let cmd = cmd_for_click.clone();
                                            let cb = cb.clone();
                                            cx.defer(move |cx| cb(root_path, sid, cmd, cx));
                                        })),
                                    )
                                }),
                        )
                    })
                    .when(failed && !log_lines.is_empty(), |menu| {
                        menu.child(
                            div()
                                .id(("code-reader-lsp-stderr", pane_id.0))
                                .mx(theme::SP_1)
                                .p(theme::SP_1_5)
                                .max_h(px(140.))
                                .overflow_y_scroll()
                                .rounded(theme::R_MD)
                                .bg(rgb(theme.bg[2]))
                                .font_family(theme::font_mono())
                                .text_size(theme::TEXT_MICRO)
                                .text_color(rgb(theme.fg[1]))
                                .children(log_lines.into_iter().map(|line| div().min_w_0().child(line))),
                        )
                    })
                    .when(!badge.installed && badge.skip_reason.is_some(), |menu| {
                        let reason = badge.skip_reason.clone().unwrap_or_default();
                        menu.child(
                            div()
                                .px(theme::SP_2)
                                .py(theme::SP_1)
                                .text_size(theme::TEXT_XS)
                                .text_color(rgb(theme.fg[1]))
                                .child(reason),
                        )
                    })
                    .when(installing, |menu| {
                        let s = sid.clone();
                        menu.child(
                            ui::menu_row(
                                ("code-reader-lsp-cancel-install", pane_id.0),
                                Some(Icon::CircleStop),
                                "中止",
                                false,
                                true,
                                theme,
                            )
                            .on_click(cx.listener(move |store, _: &ClickEvent, _, cx| {
                                store.cancel_install_from_badge(s.clone(), cx);
                            })),
                        )
                    })
                    .when(running && !badge.project_command_unapproved, |menu| {
                        let s1 = sid.clone();
                        let s2 = sid.clone();
                        menu.child(
                            ui::menu_row(
                                ("code-reader-lsp-restart", pane_id.0),
                                Some(Icon::RefreshCw),
                                "再起動",
                                false,
                                true,
                                theme,
                            )
                            .on_click(cx.listener(move |store, _: &ClickEvent, _, cx| {
                                store.control_from_badge(s1.clone(), ServerAction::Restart, cx);
                            })),
                        )
                        .child(
                            ui::menu_row(
                                ("code-reader-lsp-stop", pane_id.0),
                                Some(Icon::CircleStop),
                                "停止",
                                false,
                                true,
                                theme,
                            )
                            .on_click(cx.listener(move |store, _: &ClickEvent, _, cx| {
                                store.control_from_badge(s2.clone(), ServerAction::Stop, cx);
                            })),
                        )
                    })
                    .when(failed && !badge.project_command_unapproved, |menu| {
                        let s = sid.clone();
                        menu.child(
                            ui::menu_row(
                                ("code-reader-lsp-retry", pane_id.0),
                                Some(Icon::RefreshCw),
                                "再起動",
                                false,
                                true,
                                theme,
                            )
                            .on_click(cx.listener(move |store, _: &ClickEvent, _, cx| {
                                store.control_from_badge(s.clone(), ServerAction::Restart, cx);
                            })),
                        )
                    })
                    .when(!running && !installing && !failed && badge.installed && !badge.project_command_unapproved, |menu| {
                        let s = sid.clone();
                        menu.child(
                            ui::menu_row(
                                ("code-reader-lsp-start", pane_id.0),
                                Some(Icon::Activity),
                                "起動",
                                false,
                                true,
                                theme,
                            )
                            .on_click(cx.listener(move |store, _: &ClickEvent, _, cx| {
                                store.control_from_badge(s.clone(), ServerAction::Start, cx);
                            })),
                        )
                    })
                    .when(!badge.installed && !installing && badge.can_install, |menu| {
                        let s = sid.clone();
                        menu.child(
                            ui::menu_row(
                                ("code-reader-lsp-install", pane_id.0),
                                Some(Icon::Download),
                                "導入",
                                false,
                                true,
                                theme,
                            )
                            .on_click(cx.listener(move |store, _: &ClickEvent, _, cx| {
                                store.install_from_badge(s.clone(), cx);
                            })),
                        )
                    })
                    .when_some(open_panel, |menu, cb| {
                        menu.child(
                            ui::menu_row(
                                ("code-reader-lsp-open-panel", pane_id.0),
                                Some(Icon::PanelRight),
                                "LSP パネルを開く",
                                false,
                                true,
                                theme,
                            )
                            .on_click(cx.listener(move |store, _: &ClickEvent, _, cx| {
                                store.lsp_state.popover = None;
                                cx.notify();
                                let cb = cb.clone();
                                cx.defer(move |cx| cb(cx));
                            })),
                        )
                    })
                    .into_any_element()
            }
        };

        Some(
            div()
                .absolute()
                .top(theme::TOPBAR_H)
                .right(theme::SP_2)
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .child(body)
                .into_any_element(),
        )
    }

    pub(in crate::root) fn lsp_notice_banner(&self, theme: Theme, cx: &mut Context<Self>) -> Option<AnyElement> {
        let notice = self.lsp_state.notice.clone()?;
        Some(
            div()
                .flex()
                .items_center()
                .justify_between()
                .gap(theme::SP_2)
                .px(theme::SP_2)
                .py(theme::SP_1)
                .flex_shrink_0()
                .bg(rgb(theme.bg[2]))
                .border_b_1()
                .border_color(rgb(theme.line))
                .child(
                    theme::single_line(notice)
                        .flex_1()
                        .min_w_0()
                        .text_size(theme::TEXT_XS)
                        .text_color(rgb(theme.fg[1])),
                )
                .child(
                    ui::icon_close_button("code-reader-lsp-notice-close", "閉じる", theme)
                        .on_click(cx.listener(|store, _, _, cx| {
                            store.lsp_state.notice = None;
                            cx.notify();
                        })),
                )
                .into_any_element(),
        )
    }
}

#[allow(dead_code)]
fn _touch_shared_string(_: SharedString) {}
