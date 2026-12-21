//! GPUI の入力メソッドと各入力欄の確定済みテキストをつなぐ。

use std::{borrow::Cow, cell::RefCell, collections::HashMap, ops::Range, rc::Rc, sync::Arc};
use std::time::Duration;

use gpui::prelude::*;
use gpui::{
    canvas, div, fill, point, px, rgb, rgba, size, Bounds, ClipboardItem,
    App, Context, DispatchPhase, Div, ElementInputHandler, Entity, EntityInputHandler, FocusHandle, HighlightStyle,
    LineLayout, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, Pixels, Point, ScrollHandle,
    ShapedLine, SharedString, Stateful, StyledText, Task, TextLayout, TextStyle, UTF16Selection, UnderlineStyle, WhiteSpace,
    Window, WrappedLineLayout,
};

use super::{ComposerMenu, Focus, LinkItem, RootView, Theme};
use super::link_menu::MenuTarget;
use crate::webview::FocusReason;
use hisyocode_core::threads::ThreadKey;

#[path = "composer_markdown.rs"]
mod composer_markdown;

const CARET_INTERVAL: Duration = Duration::from_millis(530);
/// macOS は確定の押下を IME が処理して返すか、同じイベントの中ですぐアプリへ渡す。
/// あとから届く Enter は送信のための押下なので、ガードはこの間だけ効かせる。
#[cfg(target_os = "macos")]
const MAC_IME_KEY_WINDOW: Duration = Duration::from_millis(50);
const TEXT_HISTORY_LIMIT: usize = 64;

#[cfg(any(windows, test))]
#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum ImeDispatch {
    #[default]
    Idle,
    Native,
    AppEnding,
}

#[cfg(any(windows, test))]
impl ImeDispatch {
    fn forwards_text(self) -> bool {
        self != Self::AppEnding
    }
}

#[cfg(any(windows, test))]
struct ImeDispatchGuard<'a> {
    state: &'a std::cell::Cell<ImeDispatch>,
    previous: ImeDispatch,
}

#[cfg(any(windows, test))]
impl<'a> ImeDispatchGuard<'a> {
    fn native(state: &'a std::cell::Cell<ImeDispatch>) -> Option<Self> {
        state.get().forwards_text().then(|| Self { state, previous: state.replace(ImeDispatch::Native) })
    }

    fn app_end(state: &'a std::cell::Cell<ImeDispatch>) -> Option<Self> {
        (state.get() == ImeDispatch::Idle).then(|| Self { state, previous: state.replace(ImeDispatch::AppEnding) })
    }
}

#[cfg(any(windows, test))]
impl Drop for ImeDispatchGuard<'_> {
    fn drop(&mut self) {
        self.state.set(self.previous);
    }
}

#[cfg(any(windows, test))]
thread_local! {
    static IME_DISPATCH: std::cell::Cell<ImeDispatch> = const { std::cell::Cell::new(ImeDispatch::Idle) };
}

fn native_ime_edit() -> bool {
    #[cfg(any(windows, test))]
    {
        IME_DISPATCH.get() == ImeDispatch::Native
    }
    #[cfg(not(any(windows, test)))]
    {
        false
    }
}

#[cfg(any(windows, test))]
fn ime_text_profile(text: &str) -> (String, Option<&str>) {
    let mut classes = [false; 7];
    for ch in text.chars() {
        let class = match ch {
            ch if ch.is_ascii_alphanumeric() => 0,
            '・' | 'ー' | '･' | 'ｰ' => 6,
            '\u{3040}'..='\u{30ff}' | '\u{31f0}'..='\u{31ff}' | '\u{ff66}'..='\u{ff9f}'
            | '\u{1aff0}'..='\u{1b16f}' => 1,
            '々' | '〇' | '〻' | '\u{3400}'..='\u{4dbf}' | '\u{4e00}'..='\u{9fff}'
            | '\u{f900}'..='\u{faff}' | '\u{20000}'..='\u{2ffff}' | '\u{30000}'..='\u{3347f}' => 2,
            ch if ch.is_alphanumeric() => 3,
            ch if ch.is_control() => 4,
            ch if ch.is_whitespace() => 5,
            _ => 6,
        };
        classes[class] = true;
    }
    let symbols = (classes == [false, false, false, false, false, false, true]).then_some(text);
    let names = ["ascii_alnum", "kana", "kanji", "other_alnum", "control", "space", "symbol"];
    let names = names.into_iter().zip(classes)
        .filter_map(|(name, present)| present.then_some(name))
        .collect::<Vec<_>>().join(",");
    (names, symbols)
}

#[cfg(any(windows, test))]
#[derive(Default)]
struct ComposerImeState {
    focused: bool,
    draft: String,
    has_attachments: bool,
}

#[cfg(any(windows, test))]
impl ComposerImeState {
    fn sync(
        &mut self,
        focused: bool,
        accepts_input: bool,
        draft: &str,
        has_attachments: bool,
    ) -> Option<&'static str> {
        let blurred = self.focused && !focused;
        let draft_changed = self.draft != draft
            || (draft.is_empty() && self.has_attachments && !has_attachments);
        self.focused = focused;
        if self.draft != draft {
            draft.clone_into(&mut self.draft);
        }
        self.has_attachments = has_attachments;
        if blurred {
            Some("composer_blur")
        } else if accepts_input && draft_changed {
            Some(if draft.is_empty() { "draft_cleared" } else { "draft_changed" })
        } else {
            None
        }
    }
}

#[cfg(windows)]
mod windows_ime {
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    use windows_sys::Win32::{
        Foundation::{HWND, LPARAM, LRESULT, WPARAM},
        UI::{
            Input::{
                Ime::{
                    ImmGetContext, ImmGetVirtualKey, ImmNotifyIME, ImmReleaseContext, CPS_CANCEL, CPS_COMPLETE,
                    IMN_CHANGECANDIDATE, IMN_CLOSECANDIDATE, IMN_OPENCANDIDATE,
                    IMN_SETCONVERSIONMODE, IMN_SETOPENSTATUS, NI_CLOSECANDIDATE, NI_COMPOSITIONSTR,
                },
                KeyboardAndMouse::*,
            },
            Shell::{DefSubclassProc, GetWindowSubclass, RemoveWindowSubclass, SetWindowSubclass},
            WindowsAndMessaging::{
                WM_CHAR, WM_DEADCHAR, WM_IME_CHAR, WM_IME_COMPOSITION, WM_IME_ENDCOMPOSITION,
                WM_IME_KEYDOWN, WM_IME_KEYUP, WM_IME_NOTIFY, WM_IME_STARTCOMPOSITION,
                WM_KEYDOWN, WM_KEYUP, WM_NCDESTROY, WM_SYSKEYDOWN, WM_SYSKEYUP,
            },
        },
    };

    use super::{CompositionEndKind, ImeDispatchGuard, Window, IME_DISPATCH};

    pub(super) fn install(window: &Window) -> Option<HWND> {
        let RawWindowHandle::Win32(handle) = HasWindowHandle::window_handle(window).ok()?.as_raw() else {
            return None;
        };
        let hwnd = handle.hwnd.get() as HWND;
        // Subclass data is the bitmask of candidate lists reported open by the IME.
        (unsafe { SetWindowSubclass(hwnd, Some(ime_window_proc), 0, 0) } != 0).then_some(hwnd)
    }

    pub(super) fn end(hwnd: HWND, kind: Option<CompositionEndKind>, reason: &str) {
        IME_DISPATCH.with(|state| {
            let Some(_guard) = ImeDispatchGuard::app_end(state) else { return };
            let mut candidates = 0;
            unsafe { GetWindowSubclass(hwnd, Some(ime_window_proc), 0, &mut candidates) };
            if kind.is_none() && candidates == 0 {
                return;
            }
            let action = match kind {
                Some(CompositionEndKind::Commit) => "complete",
                Some(CompositionEndKind::Cancel) => "cancel",
                None => "close_candidates",
            };
            // IMM can call the subclass synchronously. The app owns this edit.
            unsafe {
                let context = ImmGetContext(hwnd);
                if context.is_null() {
                    hisyocode_core::dlog::kv("ime.app_end", &[
                        ("reason", reason), ("action", action), ("context", "missing"),
                    ]);
                    return;
                }
                let composition = kind.map(|kind| {
                    let index = match kind {
                        CompositionEndKind::Commit => CPS_COMPLETE,
                        CompositionEndKind::Cancel => CPS_CANCEL,
                    };
                    ImmNotifyIME(context, NI_COMPOSITIONSTR, index, 0) != 0
                });
                // Completion can open predictions. Include the default list even if the IME
                // did not announce it through IMN_OPENCANDIDATE.
                if kind.is_some() {
                    GetWindowSubclass(hwnd, Some(ime_window_proc), 0, &mut candidates);
                    // Include list zero even if the IME did not announce it.
                    candidates |= 1;
                }
                let mut closed = 0;
                while candidates != 0 {
                    let index = candidates.trailing_zeros();
                    candidates &= candidates - 1;
                    if ImmNotifyIME(context, NI_CLOSECANDIDATE, index, 0) != 0 {
                        closed |= 1usize << index;
                    }
                }
                ImmReleaseContext(hwnd, context);
                hisyocode_core::dlog::kv("ime.app_end", &[
                    ("reason", reason), ("action", action),
                    ("composition", composition.map_or("none", |ok| if ok { "ok" } else { "failed" })),
                    ("closed", &format!("{closed:#x}")),
                ]);
            }
        });
    }

    fn log_message(name: &str, flags: LPARAM) {
        hisyocode_core::dlog::kv("ime.msg", &[("message", name), ("flags", &format!("{flags:#x}"))]);
    }

    fn key_label(vk: u16) -> &'static str {
        match vk {
            VK_RETURN => "enter",
            VK_ESCAPE => "escape",
            VK_TAB => "tab",
            VK_BACK => "backspace",
            VK_DELETE => "delete",
            VK_SPACE => "space",
            VK_UP => "up",
            VK_DOWN => "down",
            VK_LEFT => "left",
            VK_RIGHT => "right",
            VK_HOME => "home",
            VK_END => "end",
            VK_PRIOR => "pageup",
            VK_NEXT => "pagedown",
            VK_SHIFT | VK_CONTROL | VK_MENU | VK_LSHIFT | VK_RSHIFT | VK_LCONTROL
            | VK_RCONTROL | VK_LMENU | VK_RMENU | VK_LWIN | VK_RWIN => "modifier",
            VK_PROCESSKEY => "ime_processed",
            VK_PACKET => "packet",
            0x30..=0x39 | 0x60..=0x69 => "digit",
            0x41..=0x5a => "letter",
            _ => "other",
        }
    }

    fn log_key(hwnd: HWND, message: u32, wparam: WPARAM, lparam: LPARAM, candidates: usize) {
        let name = match message {
            WM_KEYDOWN => "WM_KEYDOWN",
            WM_KEYUP => "WM_KEYUP",
            WM_SYSKEYDOWN => "WM_SYSKEYDOWN",
            WM_SYSKEYUP => "WM_SYSKEYUP",
            WM_IME_KEYDOWN => "WM_IME_KEYDOWN",
            WM_IME_KEYUP => "WM_IME_KEYUP",
            _ => unreachable!(),
        };
        let vk = wparam as u16;
        let original = if vk == VK_PROCESSKEY && matches!(message, WM_KEYDOWN | WM_SYSKEYDOWN) {
            key_label(unsafe { ImmGetVirtualKey(hwnd) } as u16)
        } else {
            ""
        };
        hisyocode_core::dlog::kv("ime.key", &[
            ("message", name), ("event", key_label(vk)), ("original", original),
            ("held", if lparam & (1 << 30) != 0 { "1" } else { "0" }),
            ("candidates", &format!("{candidates:#x}")),
        ]);
    }

    unsafe extern "system" fn ime_window_proc(
        hwnd: HWND, message: u32, wparam: WPARAM, lparam: LPARAM, id: usize, candidates: usize,
    ) -> LRESULT {
        unsafe {
            match message {
                WM_NCDESTROY => {
                    RemoveWindowSubclass(hwnd, Some(ime_window_proc), id);
                }
                WM_IME_STARTCOMPOSITION => {
                    log_message("WM_IME_STARTCOMPOSITION", lparam);
                    if !IME_DISPATCH.get().forwards_text() {
                        return 0;
                    }
                }
                WM_IME_NOTIFY => {
                    let mask = lparam as u32 as usize;
                    let (name, open) = match wparam as u32 {
                        IMN_OPENCANDIDATE => ("IMN_OPENCANDIDATE", candidates | mask),
                        IMN_CHANGECANDIDATE => ("IMN_CHANGECANDIDATE", candidates | mask),
                        IMN_CLOSECANDIDATE => ("IMN_CLOSECANDIDATE", candidates & !mask),
                        IMN_SETCONVERSIONMODE => ("IMN_SETCONVERSIONMODE", candidates),
                        IMN_SETOPENSTATUS => ("IMN_SETOPENSTATUS", candidates),
                        _ => ("", candidates),
                    };
                    if open != candidates {
                        SetWindowSubclass(hwnd, Some(ime_window_proc), id, open);
                    }
                    if !name.is_empty() {
                        hisyocode_core::dlog::kv("ime.msg", &[
                            ("message", "WM_IME_NOTIFY"),
                            ("command", name),
                            ("flags", &format!("{lparam:#x}")),
                        ]);
                    }
                }
                WM_IME_COMPOSITION | WM_IME_CHAR | WM_CHAR | WM_DEADCHAR => {
                    let name = match message {
                        WM_IME_COMPOSITION => "WM_IME_COMPOSITION",
                        WM_IME_CHAR => "WM_IME_CHAR",
                        WM_CHAR => "WM_CHAR",
                        _ => "WM_DEADCHAR",
                    };
                    log_message(name, if message == WM_IME_COMPOSITION { lparam } else { 0 });
                    return IME_DISPATCH.with(|state| {
                        let Some(_guard) = ImeDispatchGuard::native(state) else { return 0 };
                        DefSubclassProc(hwnd, message, wparam, lparam)
                    });
                }
                WM_IME_ENDCOMPOSITION => {
                    log_message("WM_IME_ENDCOMPOSITION", lparam);
                    return IME_DISPATCH.with(|state| {
                        let native = ImeDispatchGuard::native(state);
                        let result = DefSubclassProc(hwnd, message, wparam, lparam);
                        if native.is_some() {
                            // GPUI 0.2.2 clears preedit on empty WM_IME_COMPOSITION.
                            DefSubclassProc(hwnd, WM_IME_COMPOSITION, 0, 0);
                        }
                        result
                    });
                }
                WM_KEYDOWN | WM_KEYUP | WM_SYSKEYDOWN | WM_SYSKEYUP | WM_IME_KEYDOWN | WM_IME_KEYUP => {
                    log_key(hwnd, message, wparam, lparam, candidates);
                }
                _ => {}
            }
            DefSubclassProc(hwnd, message, wparam, lparam)
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum InputField {
    Composer,
    ChildFollowUp,
    ChildApprovalAnswer,
    Palette,
    TerminalHistory,
    SettingsSearch,
    SettingsFilter,
    FinishArchiveKey,
    ProviderAccountName,
    AgentMcp(crate::agent_mcp_settings::Field),
    HermesHost,
    HermesProfile,
    PluginSettingsUrl,
    BundleSource,
    NativePlugin(&'static str, &'static str),
    CustomPluginName,
    CustomPluginUrl,
    PluginPageUrl,
    PluginBookmarkTitle,
    PluginBookmarkUrl,
    Find,
    Model,
    Folder,
    WorkspaceName,
    AgentProject(super::projects::Field),
    ProjectMemory(super::project_memory::Field),
    ProjectRoleName(usize),
    ProjectRoleModelQuery,
    ProjectThreadQuery,
    FileFilter,
    DiffSearch,
    CommitMessage,
    PlanEditor,
    FileEditor,
    FileRevision,
    BrowserAddress,
    Preview(super::right_panel::PreviewField),
    DeviceText,
    IssueSearch,
    GithubDraft(&'static str),
    SidebarFilter,
    ThreadRename,
    ForkBranch,
    Schedule(super::schedule_ui::ScheduleField),
    ProviderConfig(super::provider_config::Field),
    Automation(super::automation_ui::Field),
    Transfer(super::transfer_ui::TransferField),
    Delegate(super::delegate_ui::DelegateField),
    WorkSplit(super::work_split_ui::Field),
    Side,
    Terminal,
    TerminalSearch,
}

struct Composition {
    field: InputField,
    text: String,
    marked: Range<usize>,
    selection: Range<usize>,
}

#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
struct Caret {
    byte: usize,
    // At a soft wrap, the same byte can be at the end of one row or the start of the next.
    upstream: bool,
}

impl From<usize> for Caret {
    fn from(byte: usize) -> Self {
        Self { byte, upstream: false }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Selection {
    anchor: usize,
    head: Caret,
}

impl Selection {
    fn at(caret: Caret) -> Self {
        Self { anchor: caret.byte, head: caret }
    }

    fn all(text: &str) -> Self {
        Self { anchor: 0, head: text.len().into() }
    }

    fn range(self) -> Range<usize> {
        self.anchor.min(self.head.byte)..self.anchor.max(self.head.byte)
    }

    fn to(self, caret: Caret, extend: bool) -> Self {
        if extend {
            Self { head: caret, ..self }
        } else {
            Self::at(caret)
        }
    }
}

#[derive(Clone, Copy)]
enum SelectionUnit {
    Character,
    Word,
    Paragraph,
}

impl SelectionUnit {
    fn for_click(count: usize) -> Self {
        match count {
            0 | 1 => Self::Character,
            2 => Self::Word,
            _ => Self::Paragraph,
        }
    }

    fn range(self, text: &str, byte: usize) -> Range<usize> {
        match self {
            Self::Character => byte..byte,
            Self::Word => word_at(text, byte),
            Self::Paragraph => paragraph_at(text, byte),
        }
    }
}

struct SelectionDrag {
    origin: Range<usize>,
    unit: SelectionUnit,
}

impl SelectionDrag {
    fn start(text: &str, previous: Selection, hit: Caret, count: usize, extend: bool) -> (Self, Selection) {
        let unit = if extend { SelectionUnit::Character } else { SelectionUnit::for_click(count) };
        let origin = if extend { previous.anchor..previous.anchor } else { unit.range(text, hit.byte) };
        let drag = Self { origin, unit };
        let selection = drag.selection(text, hit);
        (drag, selection)
    }

    fn selection(&self, text: &str, hit: Caret) -> Selection {
        let range = self.unit.range(text, hit.byte);
        match self.unit {
            SelectionUnit::Character => Selection { anchor: self.origin.start, head: hit },
            _ if range.start < self.origin.start => Selection { anchor: self.origin.end, head: range.start.into() },
            _ => Selection { anchor: self.origin.start, head: range.end.into() },
        }
    }
}

struct TextRow {
    range: Range<usize>,
    origin: Point<Pixels>,
    layout: RowLayout,
    line_start: usize,
    soft_end: bool,
}

enum RowLayout {
    Wrapped(Arc<LineLayout>),
    Prose(ShapedLine),
}

impl std::ops::Deref for RowLayout {
    type Target = LineLayout;

    fn deref(&self) -> &LineLayout {
        match self {
            Self::Wrapped(line) => line,
            Self::Prose(line) => line,
        }
    }
}

impl TextRow {
    fn x(&self, byte: usize) -> Pixels {
        self.origin.x + self.layout.x_for_index(byte - self.line_start)
            - self.layout.x_for_index(self.range.start - self.line_start)
    }

    fn hit(&self, x: Pixels, closest: bool) -> Caret {
        let start_x = self.layout.x_for_index(self.range.start - self.line_start);
        let x = x - self.origin.x + start_x;
        let floor = self.layout.index_for_x(x).unwrap_or(self.layout.len);
        let index = if closest {
            let nearest = self.layout.closest_index_for_x(x);
            if nearest == self.layout.len && x - self.layout.x_for_index(floor) <= self.layout.width - x {
                floor
            } else {
                nearest
            }
        } else {
            floor
        };
        let byte = (self.line_start + index).clamp(self.range.start, self.range.end);
        Caret { byte, upstream: byte == self.range.end && self.soft_end }
    }
}

struct TextRows {
    rows: Vec<TextRow>,
    height: Pixels,
}

impl TextRows {
    fn from_layout(text: &str, layout: &TextLayout) -> Self {
        let mut result = Self { rows: Vec::new(), height: layout.line_height() };
        let mut origin = layout.bounds().origin;
        let mut line_start = 0;
        for (line, shaped) in text.split('\n').zip(layout.wrapped_lines().iter()) {
            let line_end = line_start + line.len();
            result.push_wrapped_line(line_start..line_end, shaped, &mut origin);
            line_start = line_end + 1;
        }
        result
    }

    fn push_wrapped_line(&mut self, range: Range<usize>, layout: &WrappedLineLayout, origin: &mut Point<Pixels>) {
        let mut start = range.start;
        let ends = layout.wrap_boundaries().iter().map(|boundary| {
            range.start + layout.runs()[boundary.run_ix].glyphs[boundary.glyph_ix].index
        });
        for end in ends.take_while(|end| *end < range.end).chain([range.end]) {
            self.rows.push(TextRow {
                range: start..end,
                origin: *origin,
                layout: RowLayout::Wrapped(layout.unwrapped_layout.clone()),
                line_start: range.start,
                soft_end: end < range.end,
            });
            origin.y += self.height;
            start = end;
        }
    }

    fn row_at(&self, caret: Caret) -> Option<usize> {
        self.rows.iter().position(|row| {
            row.range.start <= caret.byte
                && (caret.byte < row.range.end
                    || caret.byte == row.range.end && (!row.soft_end || caret.upstream))
        })
    }

    fn position(&self, caret: Caret) -> Option<Point<Pixels>> {
        let row = &self.rows[self.row_at(caret)?];
        Some(point(row.x(caret.byte), row.origin.y))
    }

    fn hit(&self, position: Point<Pixels>, closest: bool) -> Caret {
        let Some(first) = self.rows.first() else { return 0.into() };
        if position.y < first.origin.y {
            return first.range.start.into();
        }
        let index = ((position.y - first.origin.y) / self.height) as usize;
        match self.rows.get(index) {
            Some(row) => row.hit(position.x, closest),
            None => self.rows.last().unwrap().range.end.into(),
        }
    }

    fn paint_selection(&self, selection: Range<usize>, tint: gpui::Rgba, window: &mut Window) {
        if selection.is_empty() {
            return;
        }
        for row in &self.rows {
            let start = selection.start.max(row.range.start);
            let end = selection.end.min(row.range.end);
            let newline = !row.soft_end && end == row.range.end && end < selection.end;
            if start < end || (start == end && newline) {
                let left = row.x(start);
                let right = row.x(end) + if newline { px(5.) } else { px(0.) };
                window.paint_quad(fill(
                    Bounds::new(point(left.min(right), row.origin.y), size((right - left).abs(), self.height)),
                    tint,
                ));
            }
        }
    }
}

#[derive(Clone, PartialEq, Eq)]
pub(crate) enum TextRegion {
    Message(ThreadKey, u32, usize),
    Queue(ThreadKey, Arc<str>),
    ThreadInfo(&'static str),
    File(Arc<std::path::Path>),
    FileName(Arc<std::path::Path>),
    Panel(Arc<str>),
}

struct SelectableLayout {
    text: Arc<str>,
    markdown: Option<Arc<str>>,
    parts: Vec<SelectablePart>,
    links: Vec<(Range<usize>, LinkItem)>,
    code: Vec<(Range<usize>, Arc<str>)>,
}

struct SelectablePart {
    range: Range<usize>,
    bounds: Bounds<Pixels>,
    rows: Option<TextRows>,
    tabs: Vec<usize>,
}

impl SelectablePart {
    fn display_offset(&self, byte: usize) -> usize {
        byte + 3 * self.tabs.partition_point(|&tab| tab < byte)
    }

    fn text_offset(&self, byte: usize) -> usize {
        let mut offset = byte;
        for &tab in &self.tabs {
            if offset <= tab {
                break;
            }
            // A tab takes four columns in the preview.
            offset = offset.saturating_sub(3).max(tab);
        }
        offset
    }
}

impl SelectableLayout {
    fn hit(&self, point: Point<Pixels>, closest: bool) -> Option<Caret> {
        let part = self.parts.iter().min_by_key(|part| {
            let bounds = part.bounds;
            let vertical = (bounds.top() - point.y).max(point.y - bounds.bottom()).max(px(0.));
            let horizontal = (bounds.left() - point.x).max(point.x - bounds.right()).max(px(0.));
            (vertical, horizontal)
        })?;
        if point.y < self.parts.iter().map(|part| part.bounds.top()).min()? {
            return Some(0.into());
        }
        if point.y > self.parts.iter().map(|part| part.bounds.bottom()).max()? {
            return Some(self.text.len().into());
        }
        if let Some(rows) = &part.rows {
            let local = rows.hit(point, closest);
            Some(Caret { byte: part.range.start + part.text_offset(local.byte), ..local })
        } else {
            let byte = if closest && point.x > part.bounds.left() + part.bounds.size.width / 2. {
                part.range.end
            } else {
                part.range.start
            };
            Some(byte.into())
        }
    }

    fn menu_position(&self, selection: Selection) -> Option<Point<Pixels>> {
        let head = selection.head;
        let range = selection.range();
        let part = self.parts.iter().find(|part| part.range.contains(&head.byte))
            .or_else(|| self.parts.iter().find(|part| part.range.end == head.byte))
            .or_else(|| self.parts.iter().find(|part| part.range.start < range.end && range.start < part.range.end))
            .or_else(|| self.parts.first())?;
        let local = head.byte.clamp(part.range.start, part.range.end) - part.range.start;
        let position = part.rows.as_ref().and_then(|rows| {
            rows.position(Caret { byte: part.display_offset(local), ..head })
                .map(|origin| origin + point(px(0.), rows.height))
        }).unwrap_or_else(|| part.bounds.bottom_left());
        Some(point(
            position.x.clamp(part.bounds.left(), part.bounds.right()),
            position.y.clamp(part.bounds.top(), part.bounds.bottom()),
        ))
    }

    fn menu_at(&self, selection: Selection) -> Option<(MenuTarget, Point<Pixels>)> {
        fn at<T: Clone>(regions: &[(Range<usize>, T)], byte: usize) -> Option<T> {
            regions.iter().find(|(range, _)| range.start <= byte && byte <= range.end)
                .map(|(_, value)| value.clone())
        }

        let byte = selection.head.byte;
        let target = MenuTarget::ReadOnly { link: at(&self.links, byte), code: at(&self.code, byte) };
        Some((target, self.menu_position(selection)?))
    }
}

#[derive(Clone)]
pub(crate) struct SelectableText {
    region: TextRegion,
    entity: Entity<RootView>,
    layout: Rc<RefCell<SelectableLayout>>,
}

impl SelectableText {
    pub(crate) fn region(&self) -> &TextRegion { &self.region }

    pub(crate) fn new(region: TextRegion, text: Arc<str>, markdown: Option<Arc<str>>, cx: &Context<RootView>) -> Self {
        Self {
            region,
            entity: cx.entity(),
            layout: Rc::new(RefCell::new(SelectableLayout {
                text, markdown, parts: Vec::new(), links: Vec::new(), code: Vec::new(),
            })),
        }
    }

    pub(crate) fn span(&self, range: Range<usize>) -> SelectableSpan {
        SelectableSpan { target: self.clone(), range }
    }

    pub(crate) fn with_context_menu<E: Styled + InteractiveElement + ParentElement>(
        &self, body: E, code: Option<Arc<str>>,
    ) -> E {
        let target = self.clone();
        body.relative().on_mouse_down(MouseButton::Right, move |event, window, cx| {
            target.entity.update(cx, |root, cx| {
                target.open_menu(root, event.position, None, code.clone(), window, cx);
            });
        }).child(Self::refresh_layout(self.entity.clone(), self.region.clone(), self.layout.clone()))
    }

    pub(super) fn refresh_on_paint(&self, body: Div) -> Div {
        body.relative().child(Self::refresh_layout(self.entity.clone(), self.region.clone(), self.layout.clone()))
    }

    fn open_menu(
        &self, root: &mut RootView, position: Point<Pixels>, link: Option<LinkItem>,
        code: Option<Arc<str>>, window: &mut Window, cx: &mut Context<RootView>,
    ) {
        let layout = self.layout.borrow();
        let selection = root.readonly_selection(&self.region, &layout.text).unwrap_or_else(|| {
            match self.region {
                TextRegion::Queue(..) | TextRegion::ThreadInfo(_) | TextRegion::FileName(_) => Selection::all(&layout.text),
                _ => Selection::at(layout.hit(position, true).unwrap_or_else(|| 0.into())),
            }
        });
        root.focus_readonly(window, cx);
        root.text_input.readonly = Some(ReadonlySelection {
            region: self.region.clone(),
            layout: self.layout.clone(),
            selection,
            drag: None,
        });
        root.open_context_menu(MenuTarget::ReadOnly { link, code }, position);
        cx.stop_propagation();
        cx.notify();
    }

    pub(crate) fn wrap<E: Styled + InteractiveElement>(&self, body: E, cx: &mut Context<RootView>) -> E {
        let Self { region, layout, .. } = self.clone();
        body.cursor_text()
            .on_mouse_down(MouseButton::Left, cx.listener(move |root, event: &MouseDownEvent, window, cx| {
                let snapshot = layout.borrow();
                let Some(hit) = snapshot.hit(event.position, event.click_count < 2 || event.modifiers.shift) else { return };
                let previous = root.readonly_selection(&region, &snapshot.text)
                    .unwrap_or_else(|| Selection::at(hit));
                let (drag, selection) = SelectionDrag::start(&snapshot.text, previous, hit, event.click_count, event.modifiers.shift);
                root.focus_readonly(window, cx);
                root.text_input.readonly = Some(ReadonlySelection {
                    region: region.clone(),
                    layout: layout.clone(),
                    selection,
                    drag: Some(drag),
                });
                cx.stop_propagation();
                cx.notify();
            }))
    }

    fn refresh_layout(
        entity: Entity<RootView>, region: TextRegion, layout: Rc<RefCell<SelectableLayout>>,
    ) -> impl IntoElement {
        canvas(|_, _, _| (), move |_, (), _, cx| {
            entity.update(cx, |root, _| {
                if let Some(state) = &mut root.text_input.readonly {
                    if state.region == region && state.layout.borrow().text == layout.borrow().text {
                        state.layout = layout;
                    }
                }
            });
        }).absolute().inset_0()
    }
}

#[derive(Clone)]
pub(crate) struct SelectableSpan {
    target: SelectableText,
    range: Range<usize>,
}

impl SelectableSpan {
    pub(crate) fn paint_prose(&self, bounds: Bounds<Pixels>, lines: &[ShapedLine], height: Pixels, window: &mut Window, cx: &mut App) {
        if !bounds.intersects(&window.content_mask().bounds) {
            return;
        }
        let mut offset = 0;
        let rows = lines.iter().enumerate().map(|(index, line)| {
            let start = offset;
            offset += line.len().min(self.range.len() - offset);
            TextRow {
                range: start..offset,
                origin: bounds.origin + point(px(0.), height * index),
                layout: RowLayout::Prose(line.clone()),
                line_start: start,
                soft_end: index + 1 < lines.len(),
            }
        }).collect();
        self.paint(bounds, Some(TextRows { rows, height }), Vec::new(), window, cx);
    }

    pub(crate) fn paint_single_line(
        &self,
        bounds: Bounds<Pixels>,
        line: &ShapedLine,
        visible_len: usize,
        window: &mut Window,
        cx: &mut App,
    ) {
        let rows = TextRows {
            rows: vec![TextRow {
                range: 0..visible_len,
                origin: bounds.origin,
                layout: RowLayout::Prose(line.clone()),
                line_start: 0,
                soft_end: false,
            }],
            height: window.line_height(),
        };
        self.paint(bounds, Some(rows), Vec::new(), window, cx);
    }

    pub(crate) fn id_key(&self) -> Option<(u32, usize)> {
        match self.target.region {
            TextRegion::Message(_, turn, item) => Some((turn, item)),
            _ => None,
        }
    }

    pub(crate) fn open_link_menu(
        &self, position: Point<Pixels>, link: LinkItem, code: Option<Arc<str>>,
        window: &mut Window, cx: &mut App,
    ) {
        self.target.entity.update(cx, |root, cx| self.target.open_menu(root, position, Some(link), code, window, cx));
    }

    pub(crate) fn record_link(&self, range: &Range<usize>, link: LinkItem) {
        let start = self.range.start;
        self.target.layout.borrow_mut().links.push((start + range.start..start + range.end, link));
    }

    pub(crate) fn record_code(&self, code: Arc<str>) {
        self.target.layout.borrow_mut().code.push((self.range.clone(), code));
    }

    pub(crate) fn clear_selection(&self, cx: &mut App) {
        self.target.entity.update(cx, |root, cx| {
            root.clear_readonly_selection();
            root.context_menu = None;
            cx.notify();
        });
    }

    pub(crate) fn has_selection(&self, cx: &App) -> bool {
        self.target.entity.read(cx).readonly_selection(&self.target.region, &self.target.layout.borrow().text)
            .is_some_and(|selection| !selection.range().is_empty())
    }

    pub(crate) fn atom(self, child: Div) -> Div {
        child.relative().child(canvas(|_, _, _| (), move |bounds, (), window, cx| {
            self.paint(bounds, None, Vec::new(), window, cx);
        }).absolute().inset_0())
    }

    pub(super) fn file_line(self, original: &str, display: String, highlights: Vec<(Range<usize>, HighlightStyle)>) -> Div {
        let tabs = original.match_indices('\t').map(|(index, _)| index).collect::<Vec<_>>();
        let text = StyledText::new(display.clone()).with_highlights(highlights);
        let layout = text.layout().clone();
        div().relative().whitespace_nowrap().child(text)
            .child(canvas(|_, _, _| (), move |_, (), window, cx| {
                let rows = TextRows::from_layout(&display, &layout);
                self.paint(layout.bounds(), Some(rows), tabs, window, cx);
            }).absolute().inset_0())
    }

    fn paint(&self, bounds: Bounds<Pixels>, rows: Option<TextRows>, tabs: Vec<usize>, window: &mut Window, cx: &mut App) {
        let target = &self.target;
        let hit_bounds = bounds.intersect(&window.content_mask().bounds);
        let part = SelectablePart { range: self.range.clone(), bounds: hit_bounds, rows, tabs };
        let root = target.entity.read(cx);
        let selection = root.readonly_selection(&target.region, &target.layout.borrow().text)
            .filter(|_| window.is_window_active()
                && root.text_input.readonly_focus.as_ref().is_some_and(|focus| focus.is_focused(window)));
        if let Some(selection) = selection {
            let range = selection.range();
            let start = range.start.max(self.range.start);
            let end = range.end.min(self.range.end);
            if start < end {
                let tint = rgba((Theme::current().accent << 8) | 0x59);
                if let Some(rows) = &part.rows {
                    rows.paint_selection(part.display_offset(start - self.range.start)..part.display_offset(end - self.range.start), tint, window);
                } else {
                    window.paint_quad(fill(bounds, tint));
                }
            }
        }
        if bounds.intersects(&window.content_mask().bounds) {
            target.layout.borrow_mut().parts.push(part);
        }
    }
}

struct ReadonlySelection {
    region: TextRegion,
    layout: Rc<RefCell<SelectableLayout>>,
    selection: Selection,
    drag: Option<SelectionDrag>,
}

struct PaintedInput {
    field: InputField,
    text: SharedString,
    layout: TextLayout,
    rows: TextRows,
    style: TextStyle,
    width: Pixels,
    markdown_theme: Option<Theme>,
    #[cfg(test)]
    caret_bounds: Option<Bounds<Pixels>>,
}

impl PaintedInput {
    fn shape_rows(&self, text: &str, input: &TextInput, window: &Window) -> Option<TextRows> {
        let text: SharedString = input.display(self.field, text).into_owned().into();
        let runs = if let Some(theme) = self.markdown_theme {
            let composition = input.composition.as_ref().filter(|value| value.field == self.field);
            let ime = composition.map_or_else(Vec::new, |value| {
                composition_highlights(value, theme, self.style.color.into())
            });
            composer_markdown::text_runs(text.len(), &self.style, theme, &input.markdown_for(&text), &ime)
        } else {
            vec![self.style.to_run(text.len())]
        };
        let lines = window.text_system().shape_text(
            text,
            self.style.font_size.to_pixels(window.rem_size()),
            &runs,
            (self.style.white_space == WhiteSpace::Normal).then_some(self.width),
            self.style.line_clamp,
        ).ok()?;
        let mut rows = TextRows { rows: Vec::new(), height: self.rows.height };
        let mut origin = self.layout.bounds().origin;
        let mut start = 0;
        for line in lines {
            let end = start + line.len();
            rows.push_wrapped_line(start..end, &line, &mut origin);
            start = end + 1;
        }
        Some(rows)
    }
}

#[derive(IntoElement)]
struct FormattedInput {
    text: StyledText,
    len: usize,
    theme: Theme,
    markdown: Rc<composer_markdown::MarkdownHighlights>,
    ime: Vec<(Range<usize>, HighlightStyle)>,
}

impl gpui::RenderOnce for FormattedInput {
    fn render(self, window: &mut Window, _: &mut App) -> impl IntoElement {
        self.text.with_runs(composer_markdown::text_runs(
            self.len, &window.text_style(), self.theme, &self.markdown, &self.ime,
        ))
    }
}

struct InputSelection {
    field: InputField,
    text: String,
    selection: Selection,
    vertical_x: Option<Pixels>,
}

#[derive(Clone, Copy)]
pub(super) enum EditMenuAction {
    Cut,
    Copy,
    Paste,
    /// 長くても入力欄へそのまま貼る。
    PasteText,
    SelectAll,
}

#[derive(Default)]
struct CaretBlink {
    field: Option<InputField>,
    visible: bool,
}

impl CaretBlink {
    fn sync(&mut self, target: Option<InputField>, active: bool) -> bool {
        let field = target.filter(|_| active);
        if self.field == field {
            return false;
        }
        self.field = field;
        self.reset();
        true
    }

    fn reset(&mut self) {
        self.visible = self.field.is_some();
    }

    fn tick(&mut self) {
        self.visible = self.field.is_some() && !self.visible;
    }

    fn visible(&self, field: InputField, active: bool) -> bool {
        active && self.field == Some(field) && self.visible
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CompositionEndKind {
    Commit,
    Cancel,
}

#[derive(Clone, Copy)]
struct CompositionEnd {
    field: InputField,
    focus: Focus,
    kind: CompositionEndKind,
    at: std::time::Instant,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct TextSnapshot {
    text: String,
    caret: usize,
}

#[derive(Default, Clone)]
struct FieldHistory {
    undo: Vec<TextSnapshot>,
    redo: Vec<TextSnapshot>,
    last_committed: Option<String>,
}

fn composition_highlights(
    value: &Composition,
    theme: Theme,
    base_color: gpui::Rgba,
) -> Vec<(Range<usize>, HighlightStyle)> {
    let len = value.text.len();
    let marked = value.marked.start.min(len)..value.marked.end.min(len);
    if marked.is_empty() {
        return Vec::new();
    }
    let sel_start = value.selection.start.clamp(marked.start, marked.end);
    let sel_end = value.selection.end.clamp(sel_start, marked.end);
    let seg_style = HighlightStyle {
        underline: Some(UnderlineStyle {
            color: Some(base_color.into()),
            thickness: px(1.),
            wavy: false,
        }),
        ..Default::default()
    };
    let mut highlights = Vec::new();
    if marked.start < sel_start {
        highlights.push((marked.start..sel_start, seg_style));
    }
    if sel_start < sel_end {
        highlights.push((
            sel_start..sel_end,
            HighlightStyle {
                background_color: Some(rgba((theme.accent << 8) | 0x38).into()),
                underline: Some(UnderlineStyle {
                    color: Some(rgb(theme.accent).into()),
                    thickness: px(2.),
                    wavy: false,
                }),
                ..Default::default()
            },
        ));
    }
    if sel_end < marked.end {
        highlights.push((sel_end..marked.end, seg_style));
    }
    highlights
}

#[derive(Default)]
pub(crate) struct TextInput {
    composition: Option<Composition>,
    composition_ended: Option<CompositionEnd>,
    #[cfg(windows)]
    ime_window: Option<windows_sys::Win32::Foundation::HWND>,
    #[cfg(windows)]
    composer_ime: ComposerImeState,
    painted: Option<PaintedInput>,
    markdown: RefCell<Option<(SharedString, Rc<composer_markdown::MarkdownHighlights>)>>,
    readonly: Option<ReadonlySelection>,
    readonly_focus: Option<FocusHandle>,
    selection: Option<InputSelection>,
    composer_popup_selection: Option<InputSelection>,
    history: HashMap<(InputField, Option<String>), FieldHistory>,
    drag: Option<(InputField, SelectionDrag)>,
    single_scroll: ScrollHandle,
    composer_scroll: ScrollHandle,
    commit_scroll: ScrollHandle,
    plan_scroll: ScrollHandle,
    file_scroll: ScrollHandle,
    provider_config_scroll: ScrollHandle,
    project_instructions_scroll: ScrollHandle,
    project_memory_scroll: ScrollHandle,
    reveal_caret: bool,
    target: Option<InputField>,
    filter: Option<String>,
    caret: CaretBlink,
    caret_timer: Option<Task<()>>,
    /// 秘密の値を聞かれている間、送信欄を伏せ字で出す。描画のたびに root が決める。
    pub(super) composer_secret: std::cell::Cell<bool>,
    child_answer_secret: std::cell::Cell<bool>,
    palette_secret: std::cell::Cell<bool>,
}

impl TextInput {
    fn display<'a>(&self, field: InputField, text: &'a str) -> Cow<'a, str> {
        field_display_text(field, text, match field {
            InputField::Composer => self.composer_secret.get(),
            InputField::ChildApprovalAnswer => self.child_answer_secret.get(),
            InputField::Palette => self.palette_secret.get(),
            _ => false,
        })
    }

    fn markdown_for(&self, text: &SharedString) -> Rc<composer_markdown::MarkdownHighlights> {
        let mut cache = self.markdown.borrow_mut();
        if let Some((cached_text, highlights)) = cache.as_ref() {
            if cached_text == text {
                return highlights.clone();
            }
        }
        let highlights = Rc::new(composer_markdown::highlights(text));
        *cache = Some((text.clone(), highlights.clone()));
        highlights
    }

    fn notify_ime_end(&self, kind: Option<CompositionEndKind>, reason: &str) {
        #[cfg(windows)]
        if let Some(hwnd) = self.ime_window {
            windows_ime::end(hwnd, kind, reason);
        }
        #[cfg(not(windows))]
        let _ = (kind, reason);
    }

    fn end_composition(&mut self, kind: CompositionEndKind, reason: &str) {
        if self.composition.take().is_some() {
            self.notify_ime_end(Some(kind), reason);
        }
    }
}

pub(crate) fn input_field(
    input: &TextInput,
    field: InputField,
    committed: &str,
    hint: &str,
    cx: &mut Context<RootView>,
) -> Stateful<Div> {
    input_field_with_id(input, field, None, None, committed, hint, false, false, cx)
}

pub(crate) fn palette_input_field(
    input: &TextInput, draft: &str, hint: &str, secret: bool, cx: &mut Context<RootView>,
) -> Stateful<Div> {
    input.palette_secret.set(secret);
    input_field_with_id(input, InputField::Palette, None, None, draft, hint, false, secret, cx)
}

pub(super) fn child_answer_field(
    input: &TextInput, draft: &str, secret: bool, cx: &mut Context<RootView>,
) -> Stateful<Div> {
    input.child_answer_secret.set(secret);
    input_field_with_id(input, InputField::ChildApprovalAnswer, None, None, draft, "回答", false, secret, cx)
}

pub(crate) fn composer_input_field(
    input: &TextInput,
    committed: &str,
    placeholder: &str,
    wysiwyg: bool,
    cx: &mut Context<RootView>,
) -> Stateful<Div> {
    let secret = input.composer_secret.get();
    input_field_with_id(
        input, InputField::Composer, None, None, committed,
        if secret { "秘密の値" } else { placeholder }, wysiwyg && !secret, secret, cx,
    )
}

pub(crate) fn terminal_input_field(
    input: &TextInput,
    slot: &str,
    cx: &mut Context<RootView>,
) -> Stateful<Div> {
    input_field_with_id(input, InputField::Terminal, None, Some(slot), "", "", false, false, cx)
}

pub(crate) fn settings_filter_field(
    input: &TextInput,
    id: &str,
    committed: &str,
    cx: &mut Context<RootView>,
) -> Stateful<Div> {
    input_field_with_id(
        input,
        InputField::SettingsFilter,
        Some(id),
        Some(id),
        committed,
        "モデルを絞り込む",
        false,
        false,
        cx,
    )
}

pub(crate) fn plugin_url_field(
    input: &TextInput,
    id: &str,
    committed: &str,
    hint: &str,
    cx: &mut Context<RootView>,
) -> Stateful<Div> {
    input_field_with_id(
        input,
        InputField::PluginSettingsUrl,
        Some(id),
        Some(id),
        committed,
        hint,
        false,
        false,
        cx,
    )
}

fn private_settings_field(field: InputField) -> bool {
    matches!(field, InputField::FinishArchiveKey | InputField::AgentMcp(crate::agent_mcp_settings::Field::SecretValue))
}

#[test]
fn agent_mcp_secret_rendering_masks_every_byte() {
    let field = InputField::AgentMcp(crate::agent_mcp_settings::Field::SecretValue);
    let value = "fixture-秘密";
    assert_eq!(field_display_text(field, value, false), "*".repeat(value.len()));
}

fn field_display_text(field: InputField, text: &str, secret: bool) -> Cow<'_, str> {
    let secret = secret || private_settings_field(field)
        || match field {
            InputField::NativePlugin(id, key) => super::plugin_host::native_plugin(id).is_some_and(|plugin| plugin.secret_field(key)),
            InputField::GithubDraft(key) => key == "svc-secret",
            InputField::Automation(super::automation_ui::Field::Secret) => true,
            _ => false,
        };
    if secret {
        // Keep the layout's byte offsets aligned with the underlying selection.
        return Cow::Owned("*".repeat(text.len()));
    }
    Cow::Borrowed(text)
}

fn input_field_with_id(
    input: &TextInput,
    field: InputField,
    filter: Option<&str>,
    id_tag: Option<&str>,
    committed: &str,
    hint: &str,
    wysiwyg: bool,
    secret: bool,
    cx: &mut Context<RootView>,
) -> Stateful<Div> {
    let active = input.target == Some(field) && (filter.is_none() || filter == input.filter.as_deref());
    let composition = input
        .composition
        .as_ref()
        .filter(|value| value.field == field && active);
    let visible = composition.map_or(committed, |value| &value.text);
    let empty = visible.is_empty();
    let theme = Theme::current();
    let base_color = rgb(if empty { theme.fg[2] } else { theme.fg[0] });
    let visible = SharedString::from(field_display_text(field, visible, secret).into_owned());
    let text = StyledText::new(if empty {
        hint.to_owned().into()
    } else {
        visible.clone()
    });
    let layout = text.layout().clone();
    let ime = composition.map_or_else(Vec::new, |value| composition_highlights(value, theme, base_color));
    let text = if wysiwyg && !empty {
        FormattedInput { text, len: visible.len(), theme, markdown: input.markdown_for(&visible), ime }
            .into_any_element()
    } else if ime.is_empty() {
        text.into_any_element()
    } else {
        text.with_highlights(ime).into_any_element()
    };
    let left_layout = layout.clone();
    let right_layout = layout.clone();
    let left_text = visible.clone();
    let right_text = visible.clone();
    let left_filter = filter.map(str::to_owned);
    let right_filter = left_filter.clone();
    let entity = cx.entity();
    let single_line = !matches!(field, InputField::ProviderConfig(field) if field.multiline()) && !matches!(field, InputField::WorkSplit(field) if field.multiline()) && !matches!(field, InputField::Composer | InputField::ChildFollowUp | InputField::ChildApprovalAnswer | InputField::AgentProject(super::projects::Field::Instructions) | InputField::ProjectMemory(super::project_memory::Field::Body) | InputField::CommitMessage | InputField::PlanEditor | InputField::FileEditor | InputField::FileRevision | InputField::Side | InputField::Schedule(super::schedule_ui::ScheduleField::Prompt) | InputField::Automation(super::automation_ui::Field::Prompt(_)) | InputField::Delegate(super::delegate_ui::DelegateField::Task) | InputField::GithubDraft("pr-body" | "review-body" | "review-line"));
    let input_scroll = input.single_scroll.clone();
    let elem_id: SharedString = match filter.or(id_tag) {
        Some(tag) => format!("text-input-{field:?}-{tag}").into(),
        None => format!("text-input-{field:?}").into(),
    };
    div()
        .id(elem_id)
        .relative()
        .min_w_0()
        .pr(px(3.))
        .cursor_text()
        .text_color(base_color)
        .when(single_line, |input| {
            input.w_full().flex().whitespace_nowrap().overflow_x_scroll()
                .when(active, |input| input.track_scroll(&input_scroll))
        })
        .when(field == InputField::Composer, |element| {
            element.min_h(crate::theme::ROW_MIN_H).max_h(crate::theme::text_units(112.)).overflow_y_scroll()
                .track_scroll(&input.composer_scroll)
        })
        .when(field == InputField::PlanEditor, |element| {
            element.flex_1().min_h_0().overflow_y_scroll().track_scroll(&input.plan_scroll)
        })
        .when(field == InputField::FileEditor, |element| {
            element.flex_1().min_h_0().overflow_y_scroll().track_scroll(&input.file_scroll)
        })
        .when(field == InputField::FileRevision, |element| {
            element.min_h(crate::theme::CONTROL_H).max_h(crate::theme::CONTROL_H * 3.)
                .overflow_y_scroll().track_scroll(&input.file_scroll)
        })
        .when(matches!(field, InputField::ProviderConfig(field) if field.multiline()), |element| {
            let rows = if field == InputField::ProviderConfig(super::provider_config::Field::Text) { 9. } else { 3. };
            element.min_h(crate::theme::CONTROL_H * rows / 2.).max_h(crate::theme::CONTROL_H * rows)
                .overflow_y_scroll().track_scroll(&input.provider_config_scroll)
        })
        .when(field == InputField::AgentProject(super::projects::Field::Instructions), |element| {
            element.h(crate::theme::CONTROL_H * 4.).overflow_y_scroll()
                .track_scroll(&input.project_instructions_scroll)
        })
        .when(field == InputField::ProjectMemory(super::project_memory::Field::Body), |element| {
            element.h(crate::theme::CONTROL_H * 4.).overflow_y_scroll()
                .track_scroll(&input.project_memory_scroll)
        })
        .when(field == InputField::CommitMessage, |element| {
            element.min_h(crate::theme::CONTROL_H).max_h(crate::theme::CONTROL_H * 3.).overflow_y_scroll()
                .track_scroll(&input.commit_scroll)
        })
        .when(field != InputField::Terminal, |element| {
            element
                .on_mouse_down(MouseButton::Left, cx.listener(move |root, event, window, cx| {
                    root.press_text_field(field, left_filter.as_deref(), (&left_text, &left_layout), event, window, cx);
                }))
                .on_mouse_down(MouseButton::Right, cx.listener(move |root, event, window, cx| {
                    root.press_text_field(field, right_filter.as_deref(), (&right_text, &right_layout), event, window, cx);
                }))
        })
        .child(if single_line {
            div().flex_shrink_0().pr(px(3.)).child(text)
        } else {
            div().min_w_0().child(text)
        })
        .child(
            canvas(
                |_, _, _| (),
                move |bounds, (), window, cx| {
                    if !active {
                        return;
                    }
                    let root = entity.read(cx);
                    let Some(focus) = root.focus_handle.as_ref().filter(|focus| focus.is_focused(window)) else {
                        return;
                    };
                    window.handle_input(focus, ElementInputHandler::new(bounds, entity.clone()), cx);
                    let (_, selection, _) = root.current_input(field);
                    let rows = TextRows::from_layout(&visible, &layout);
                    let caret_position = rows.position(selection.head).unwrap_or(layout.bounds().origin);
                    if window.is_window_active() {
                        rows.paint_selection(selection.range(), rgba((theme.accent << 8) | 0x59), window);
                    }
                    let caret_bounds = (selection.range().is_empty()
                        && root.text_input.caret.visible(field, window.is_window_active()))
                        .then(|| Bounds::new(caret_position, size(px(2.), layout.line_height())));
                    if let Some(bounds) = caret_bounds {
                        window.paint_quad(fill(bounds, rgb(theme.accent)));
                    }
                    let style = window.text_style();
                    entity.update(cx, |root, cx| {
                        let input_view = root.input_view_id(Some(field), cx);
                        let input = &mut root.text_input;
                        if std::mem::take(&mut input.reveal_caret) {
                            let scroll = if single_line { &input.single_scroll } else if field == InputField::CommitMessage {
                                &input.commit_scroll
                            } else if field == InputField::PlanEditor {
                                &input.plan_scroll
                            } else if matches!(field, InputField::FileEditor | InputField::FileRevision) {
                                &input.file_scroll
                            } else if matches!(field, InputField::ProviderConfig(_)) {
                                &input.provider_config_scroll
                            } else if field == InputField::AgentProject(super::projects::Field::Instructions) {
                                &input.project_instructions_scroll
                            } else if field == InputField::ProjectMemory(super::project_memory::Field::Body) {
                                &input.project_memory_scroll
                            } else { &input.composer_scroll };
                            let viewport = scroll.bounds();
                            let offset = scroll.offset();
                            let mut next = offset;
                            if single_line && viewport.size.width > px(0.) {
                                next.x += (viewport.right() - caret_position.x - px(3.)).min(px(0.))
                                    + (viewport.left() - caret_position.x).max(px(0.));
                                let content_w = layout.bounds().size.width + px(6.);
                                let min_x = (viewport.size.width - content_w).min(px(0.));
                                next.x = next.x.clamp(min_x, px(0.));
                            } else if matches!(field, InputField::Composer | InputField::AgentProject(super::projects::Field::Instructions) | InputField::ProjectMemory(super::project_memory::Field::Body) | InputField::CommitMessage | InputField::PlanEditor | InputField::FileEditor | InputField::FileRevision | InputField::ProviderConfig(_)) && viewport.size.height > px(0.) {
                                next.y += (viewport.bottom() - caret_position.y - layout.line_height()).min(px(0.))
                                    + (viewport.top() - caret_position.y).max(px(0.));
                                next.y = next.y.clamp(-scroll.max_offset().height, px(0.));
                            }
                            if next != offset {
                                scroll.set_offset(next);
                                // Paint already uses the offset captured in prepaint.
                                cx.defer(move |cx| cx.notify(input_view));
                            }
                        }
                        input.painted = Some(PaintedInput {
                            field, text: visible, layout, rows, style, width: bounds.size.width,
                            markdown_theme: wysiwyg.then_some(theme),
                            #[cfg(test)]
                            caret_bounds,
                        });
                    });
                },
            )
            .absolute()
            .inset_0(),
        )
}

impl RootView {
    pub(crate) fn input_target(&self) -> Option<InputField> {
        if self.terminal_history.is_some() {
            Some(InputField::TerminalHistory)
        } else if self.automation_open() && self.pending_confirm.is_none() {
            self.automation_ui.field.map(InputField::Automation)
        } else if self.provider_config.is_some() {
            self.provider_config_field().map(InputField::ProviderConfig)
        } else if self.schedule_ui.dialog.is_some() {
            self.schedule_ui.field.map(InputField::Schedule)
        } else if let Some(editor) = &self.work_splits.editor {
            Some(InputField::WorkSplit(editor.field))
        } else if let Some(dialog) = &self.delegate_dialog {
            Some(InputField::Delegate(dialog.field))
        } else if let Some(dialog) = &self.transfer_dialog {
            Some(InputField::Transfer(dialog.field))
        } else if self.rollback_dialog.is_some() {
            None
        } else if self.fork_dialog.as_ref().is_some_and(|dialog| dialog.use_worktree) {
            Some(InputField::ForkBranch)
        } else if self.fork_dialog.is_some() {
            None
        } else if self.palette.open {
            Some(InputField::Palette)
        } else if self.settings.open {
            if self.focus == Focus::LoginTerminal && self.login_terminal_visible() && self.active_login_terminal_ref().is_some() {
                Some(InputField::Terminal)
            } else if self.settings.focused_filter.is_some() {
                Some(InputField::SettingsFilter)
            } else if self.settings.search_focused {
                Some(InputField::SettingsSearch)
            } else if let Some(field) = self.settings.agent_mcp.focused
                .filter(|_| self.settings.page() == crate::settings::Page::Mcp)
            {
                Some(InputField::AgentMcp(field))
            } else if self.settings.account_form.is_some() {
                Some(InputField::ProviderAccountName)
            } else if let Some((field, _)) = self.plugins.settings_editing {
                Some(field)
            } else {
                self.hermes.editing
            }
        } else if let Some(dialog) = &self.project_thread_picker {
            dialog.input_target()
        } else if self.project_board.is_some() {
            None
        } else if let Some(dialog) = &self.project_assignments {
            dialog.field()
        } else if let Some(dialog) = &self.project_memory {
            dialog.field().filter(|_| self.pending_confirm.is_none()).map(InputField::ProjectMemory)
        } else if self.usage_page.open {
            None
        } else if self.composer_menu.is_some() {
            self.picker_input_field()
        } else if let Some(editor) = &self.project_editor {
            (self.pending_confirm.is_none() && !editor.confirm_tasks_focused && !editor.assignments_focused).then_some(InputField::AgentProject(editor.field))
        } else if self.workspace_editor.is_some() {
            Some(InputField::WorkspaceName)
        } else if self.side.open && self.focus == Focus::Side {
            Some(InputField::Side)
        } else if self.find.open && self.focus == Focus::Find && !self.new_thread.open {
            Some(InputField::Find)
        } else if self.focus == Focus::ChildFollowUp {
            self.child_followup_open().then_some(InputField::ChildFollowUp)
        } else if self.focus == Focus::ChildApprovalAnswer {
            self.child_answer_open().then_some(InputField::ChildApprovalAnswer)
        } else if self.focus == Focus::SidebarFilter {
            Some(InputField::SidebarFilter)
        } else if self.focus == Focus::ThreadRename && self.thread_rename.is_some() {
            Some(InputField::ThreadRename)
        } else if self.focus == Focus::TerminalSearch && self.project_terminals.search.is_some() && self.project_terminal_open() {
            Some(InputField::TerminalSearch)
        } else if self.focus == Focus::IssueSearch && self.panel_tab() == Some(super::PanelTab::Issue) {
            Some(InputField::IssueSearch)
        } else if self.focus == Focus::DeviceText && self.panel_tab() == Some(super::PanelTab::Devices) {
            Some(InputField::DeviceText)
        } else if self.focus == Focus::GithubDraft && self.github.editing.is_some() {
            self.github.editing.map(InputField::GithubDraft)
        } else if let Focus::PreviewField(field) = self.focus {
            (self.preview_visible() && self.right_panel.preview.has_field(field)).then_some(InputField::Preview(field))
        } else if self.focus == Focus::BrowserAddress {
            Some(InputField::BrowserAddress)
        } else if self.focus == Focus::DiffSearch {
            self.diff_search_open().then_some(InputField::DiffSearch)
        } else if self.focus == Focus::FileDocument {
            self.file_document_input()
        } else if self.focus == Focus::PlanEditor {
            (self.panel_tab() == Some(super::PanelTab::Plan) && !self.plan.preview && self.plan.key.is_some())
                .then_some(InputField::PlanEditor)
        } else if self.focus == Focus::CommitMessage {
            self.commit_message_open().then_some(InputField::CommitMessage)
        } else if self.focus == Focus::FileFilter {
            Some(InputField::FileFilter)
        } else if self.focus == Focus::Files || self.child_input_returned_to_list() {
            None
        } else if self.focus == Focus::HermesPanel && self.panel_tab() == Some(super::PanelTab::Hermes) {
            self.hermes.editing
        } else if self.focus == Focus::Terminal && self.project_terminal_open() {
            Some(InputField::Terminal)
        } else if self.displaying_web_plugin() {
            self.plugins.page_editing
        } else if self.displaying_hermes() && !self.hermes.can_compose() {
            None
        } else {
            Some(InputField::Composer)
        }
    }

    pub(super) fn platform_input_target(&self, window: &Window) -> Option<InputField> {
        let focus = self.focus_handle.as_ref()?;
        if !focus.is_focused(window) {
            return None;
        }
        self.input_target().filter(|&field| self.input_editable(field))
    }

    pub(super) fn sync_text_input(&mut self, window: &Window, cx: &mut Context<Self>) {
        let target = self.platform_input_target(window);
        let active = window.is_window_active();
        #[cfg(windows)]
        self.sync_windows_ime(window, target);
        let filter = match target {
            Some(InputField::SettingsFilter) => self.settings.focused_filter.as_deref(),
            Some(InputField::PluginSettingsUrl) => self.plugins.settings_url_filter(),
            _ => None,
        };
        let filter_changed = self.text_input.filter.as_deref() != filter;
        if target.is_some() && (self.text_input.target != target || filter_changed) {
            self.focus_webview_parent(FocusReason::TextInput, window, cx);
        }
        if self.text_input.composition_ended.is_some_and(|end| {
            !active || Some(end.field) != target || end.focus != self.focus || filter_changed
        }) {
            self.text_input.composition_ended = None;
        }
        if self.text_input.target != target || filter_changed {
            let composer_popup = target == Some(InputField::Palette)
                || self.composer_menu == Some(ComposerMenu::Actions);
            self.text_input.target = target;
            self.text_input.filter = filter.map(str::to_owned);
            self.text_input.single_scroll.set_offset(Point::default());
            if self.text_input.selection.as_ref().is_some_and(|state| Some(state.field) != target) {
                let previous = self.text_input.selection.take();
                if composer_popup && previous.as_ref().is_some_and(|state| state.field == InputField::Composer) {
                    self.text_input.composer_popup_selection = previous;
                }
            }
            if !composer_popup {
                self.text_input.composer_popup_selection = None;
            }
            if self.context_menu.as_ref().is_some_and(|menu| {
                matches!(menu.target, MenuTarget::Input(field) if Some(field) != target)
            }) {
                self.context_menu = None;
            }
        }
        if self
            .text_input
            .composition
            .as_ref()
            .is_some_and(|value| Some(value.field) != target)
        {
            self.text_input.end_composition(CompositionEndKind::Cancel, "field_changed");
        }
        if self
            .text_input
            .painted
            .as_ref()
            .is_some_and(|value| Some(value.field) != target)
        {
            self.text_input.painted = None;
        }
        let caret_target = target.filter(|field| match field {
            InputField::Composer => self.focus == Focus::Composer && self.pending_confirm.is_none(),
            InputField::Terminal => self.composition_for(target).is_some(),
            _ => true,
        });
        let input = &mut self.text_input;
        if input.caret.sync(caret_target, active) {
            input.caret_timer = None;
        }
        if input.caret.field.is_some() && input.caret_timer.is_none() {
            input.caret_timer = Some(cx.spawn(async move |view, cx| {
                cx.background_executor().timer(CARET_INTERVAL).await;
                let _ = view.update(cx, |root, cx| {
                    root.text_input.caret_timer = None;
                    root.text_input.caret.tick();
                    root.notify_text_input(root.text_input.caret.field, cx);
                });
            }));
        }
    }

    #[cfg(windows)]
    fn sync_windows_ime(&mut self, window: &Window, target: Option<InputField>) {
        let input = &mut self.text_input;
        if input.ime_window.is_none() {
            input.ime_window = windows_ime::install(window);
        }
        let composer_focused = target == Some(InputField::Composer) && self.focus == Focus::Composer
            && self.pending_confirm.is_none() && window.is_window_active();
        // Send, queue edits and other direct draft mutations bypass the input handler.
        let reason = input.composer_ime.sync(
            composer_focused,
            target == Some(InputField::Composer) && input.target == target,
            &self.composer.draft,
            !self.composer.attachments.is_empty(),
        );
        if let Some(reason) = reason {
            if input.composition.as_ref().is_some_and(|value| {
                value.field != InputField::Composer && Some(value.field) == target
            }) {
                return;
            }
            input.composition = None;
            input.notify_ime_end(Some(CompositionEndKind::Cancel), reason);
        }
    }

    /// 送信欄の下書きを差し替えたあと、前の文の選択・変換中の文字・取り消し履歴を持ち越さない。
    pub(super) fn reset_composer_input(&mut self) {
        let input = &mut self.text_input;
        input.composer_popup_selection = None;
        if input.selection.as_ref().is_some_and(|state| state.field == InputField::Composer) {
            input.selection = None;
        }
        if input.composition.as_ref().is_some_and(|value| value.field == InputField::Composer) {
            input.end_composition(CompositionEndKind::Cancel, "draft_switched");
        }
        input.history.remove(&(InputField::Composer, None));
        input.composer_scroll.set_offset(Point::default());
    }

    pub(super) fn reset_commit_input(&mut self) {
        let input = &mut self.text_input;
        if input.selection.as_ref().is_some_and(|state| state.field == InputField::CommitMessage) {
            input.selection = None;
        }
        if input.composition.as_ref().is_some_and(|value| value.field == InputField::CommitMessage) {
            input.end_composition(CompositionEndKind::Cancel, "draft_switched");
        }
        input.history.remove(&(InputField::CommitMessage, None));
        input.commit_scroll.set_offset(Point::default());
    }

    pub(crate) fn restore_composer_popup_selection(&mut self) {
        if let Some(selection) = self.text_input.composer_popup_selection.take() {
            self.text_input.selection = Some(selection);
            self.text_input.reveal_caret = true;
        }
    }

    pub(super) fn reset_text_caret(&mut self) {
        self.text_input.caret.reset();
        self.text_input.caret_timer = None;
    }

    pub(super) fn is_composing(&self) -> bool {
        self.composition_for(self.input_target()).is_some()
    }

    pub(super) fn ime_commit_key(&mut self, key: &str, cx: &Context<Self>) -> bool {
        let ended = self.text_input.composition_ended;
        let swallowed = self.ime_commit_key_inner(key, cx.background_executor().now());
        if key == "enter" && self.input_target() == Some(InputField::Composer) {
            let since = ended.map_or_else(|| "none".to_string(), |end| format!(
                "{:?}:{}ms", end.kind,
                cx.background_executor().now().saturating_duration_since(end.at).as_millis()));
            hisyocode_core::dlog::kv("ime.enter", &[
                ("composing", if self.is_composing() { "1" } else { "0" }),
                ("ended", &since),
                ("swallowed", if swallowed { "1" } else { "0" }),
            ]);
        }
        swallowed
    }

    fn ime_commit_key_inner(&mut self, key: &str, _now: std::time::Instant) -> bool {
        // Windows では確定の Enter の押下が解放よりあとに届くことがある。
        // 遅延時間にかかわらず、次の非修飾キー押下でガードを使い切る。
        if matches!(key, "shift" | "control" | "alt" | "super" | "meta") {
            return false;
        }
        let Some(end) = self.text_input.composition_ended.take() else {
            return false;
        };
        #[cfg(target_os = "macos")]
        if _now.saturating_duration_since(end.at) > MAC_IME_KEY_WINDOW {
            return false;
        }
        if self.input_target() != Some(end.field) || self.focus != end.focus {
            return false;
        }
        match end.kind {
            CompositionEndKind::Commit => key == "enter",
            CompositionEndKind::Cancel => matches!(key, "enter" | "escape"),
        }
    }

    pub(super) fn ime_cancel_key_up(&mut self) {
        if self.text_input.composition_ended.is_some_and(|end| end.kind == CompositionEndKind::Cancel) {
            self.text_input.composition_ended = None;
        }
    }

    fn note_composition_end(&mut self, field: InputField, kind: CompositionEndKind, cx: &Context<Self>) {
        let native = native_ime_edit();
        if field == InputField::Composer {
            hisyocode_core::dlog::kv("ime.end", &[
                ("end", &format!("{kind:?}")), ("native", if native { "1" } else { "0" }),
            ]);
        }
        // Windows GPUI filters VK_PROCESSKEY before dispatching command keys.
        // A native result can also come from a click or a different typing key.
        self.text_input.composition_ended = (!native).then(|| CompositionEnd {
            field,
            focus: self.focus,
            kind,
            at: cx.background_executor().now(),
        });
    }

    fn recent_composition_end(&self, field: InputField) -> bool {
        self.text_input.composition_ended.is_some_and(|end| end.field == field)
    }

    fn cancel_composition(&mut self, field: InputField, cx: &mut Context<Self>) {
        if self.composition_for(Some(field)).is_some() {
            self.text_input.end_composition(CompositionEndKind::Cancel, "cancel_composition");
            self.note_composition_end(field, CompositionEndKind::Cancel, cx);
            self.text_input.reveal_caret = true;
            self.reset_text_caret();
            self.notify_text_input(Some(field), cx);
        }
    }

    fn composition_for(&self, field: Option<InputField>) -> Option<&Composition> {
        self.text_input
            .composition
            .as_ref()
            .filter(|value| Some(value.field) == field)
    }

    fn committed_input(&self, field: InputField) -> &str {
        match field {
            InputField::Composer => &self.composer.draft,
            InputField::ChildFollowUp => &self.child_controls.followup_draft,
            InputField::ChildApprovalAnswer => &self.child_controls.answer_draft,
            InputField::Palette => &self.palette.query,
            InputField::TerminalHistory => self.terminal_history.as_ref().map_or("", |dialog| &dialog.query),
            InputField::SettingsSearch => &self.settings.query,
            InputField::SettingsFilter => self.settings.filter_text(),
            InputField::FinishArchiveKey => &self.settings.finish_archive_key,
            InputField::AgentMcp(field) => self.settings.agent_mcp.text(field),
            InputField::ProviderAccountName => self.settings.account_form.as_ref().map_or("", |form| &form.name),
            InputField::HermesHost => &self.hermes.host,
            InputField::HermesProfile => &self.hermes.profile,
            InputField::PluginSettingsUrl => self.plugins.editing_url_text(),
            InputField::BundleSource => &self.settings.bundles.text,
            InputField::NativePlugin(id, key) => super::plugin_host::native_plugin(id)
                .map_or("", |plugin| plugin.field_text(self, key)),
            InputField::CustomPluginName => &self.plugins.custom_name,
            InputField::CustomPluginUrl => &self.plugins.custom_url,
            InputField::PluginPageUrl => &self.plugins.page_url_draft,
            InputField::PluginBookmarkTitle => &self.plugins.bookmark_title,
            InputField::PluginBookmarkUrl => &self.plugins.bookmark_url,
            InputField::Find => &self.find.query,
            InputField::FileFilter => self.project_file_query(),
            InputField::DiffSearch => self.diff_search_query(),
            InputField::CommitMessage => self.commit_message(),
            InputField::PlanEditor => &self.plan.draft,
            InputField::FileEditor | InputField::FileRevision => self.file_document_text(field),
            InputField::IssueSearch => &self.github.search,
            InputField::GithubDraft(key) => self.github.draft(key),
            InputField::SidebarFilter => &self.sidebar_filter.text,
            InputField::ThreadRename => self.thread_rename.as_ref().map_or("", |rename| rename.text.as_str()),
            InputField::Schedule(field) => self.schedule_text(field),
            InputField::ProviderConfig(field) => self.provider_config_text(field),
            InputField::Automation(field) => self.automation_text(field),
            InputField::WorkSplit(field) => self.work_splits.editor.as_ref().map_or("", |editor| editor.text(field)),
            InputField::Delegate(field) => self.delegate_dialog.as_ref().map_or("", |dialog| dialog.text(field)),
            InputField::Transfer(field) => self.transfer_dialog.as_ref().map_or("", |dialog| dialog.text(field)),
            InputField::ForkBranch => self.fork_dialog.as_ref().map_or("", |dialog| dialog.branch.as_str()),
            InputField::TerminalSearch => self.project_terminals.search.as_ref().map_or("", |search| search.query.as_str()),
            InputField::Side => &self.side.draft,
            InputField::BrowserAddress => &self.right_panel.address,
            InputField::Preview(field) => self.right_panel.preview.text(field),
            InputField::DeviceText => self.right_panel.device_text(),
            InputField::Folder | InputField::Model => &self.picker.query,
            InputField::AgentProject(field) => self.project_editor.as_ref().map_or("", |editor| editor.text(field)),
            InputField::ProjectMemory(field) => self.project_memory.as_ref().map_or("", |dialog| dialog.text(field)),
            InputField::ProjectRoleName(index) => self.project_assignments.as_ref().map_or("", |dialog| dialog.name(index)),
            InputField::ProjectRoleModelQuery => self.project_assignments.as_ref().map_or("", |dialog| dialog.model_query()),
            InputField::ProjectThreadQuery => self.project_thread_picker.as_ref().map_or("", |dialog| &dialog.query),
            InputField::WorkspaceName => self.workspace_editor.as_ref().map_or("", |editor| editor.draft.name.as_str()),
            InputField::Terminal => "",
        }
    }

    /// 入力欄のキャレットのバイト位置。
    pub(super) fn composer_caret(&self) -> usize {
        self.current_input(InputField::Composer).1.head.byte
    }

    fn current_input(&self, field: InputField) -> (&str, Selection, Option<Range<usize>>) {
        if let Some(value) = self.composition_for(Some(field)) {
            return (
                &value.text,
                Selection { anchor: value.selection.start, head: value.selection.end.into() },
                Some(value.marked.clone()),
            );
        }
        let text = self.committed_input(field);
        let initial_all = matches!(field, InputField::Folder | InputField::Model) && self.picker.selected_all;
        let selection = if initial_all {
            Selection::all(text)
        } else {
            self.text_input.selection.as_ref()
                .filter(|state| state.field == field && state.text == text)
                .map_or_else(|| Selection::at(text.len().into()), |state| state.selection)
        };
        (text, selection, None)
    }

    fn set_input_selection(&mut self, field: InputField, selection: Selection, vertical_x: Option<Pixels>) {
        if matches!(field, InputField::Folder | InputField::Model) {
            self.picker.selected_all = false;
        }
        let text = self.committed_input(field);
        if self.text_input.selection.as_ref().is_some_and(|state| state.field == field && state.text == text) {
            let state = self.text_input.selection.as_mut().unwrap();
            state.selection = selection;
            state.vertical_x = vertical_x;
        } else {
            self.text_input.selection = Some(InputSelection { field, text: text.to_owned(), selection, vertical_x });
        }
        self.text_input.reveal_caret = true;
        self.reset_text_caret();
    }

    fn edit_input(&self, field: InputField, utf16: Option<Range<usize>>, text: &str) -> (String, usize) {
        let (current, selected, marked) = self.current_input(field);
        let range = utf16.map(|range| byte_range(current, range)).or(marked).unwrap_or_else(|| selected.range());
        replace_range(current, range, text)
    }

    #[cfg(windows)]
    fn log_ime_edit(
        &self, call: &str, target: Option<InputField>, range: Option<&Range<usize>>,
        selected: Option<&Range<usize>>, inserted: &str,
    ) {
        let (selection, marked) = target.map_or((None, None), |field| {
            let (text, selection, marked) = self.current_input(field);
            (Some(utf16_range(text, selection.range())), marked.map(|range| utf16_range(text, range)))
        });
        if target.is_some_and(|field| self.private_input(field)) { return; }
        let (classes, symbols) = ime_text_profile(inserted);
        let target = format!("{target:?}");
        let range = format!("{range:?}");
        let selected = format!("{selected:?}");
        let marked = format!("{marked:?}");
        let selection = format!("{selection:?}");
        let bytes = inserted.len().to_string();
        let units = inserted.encode_utf16().count().to_string();
        let mut fields = vec![
            ("call", call), ("field", &target), ("range_utf16", &range),
            ("new_selection_utf16", &selected), ("marked_utf16", &marked),
            ("selection_utf16", &selection), ("inserted_bytes", &bytes),
            ("inserted_utf16", &units), ("classes", &classes),
            ("native", if native_ime_edit() { "1" } else { "0" }),
        ];
        if let Some(symbols) = symbols {
            fields.push(("symbols", symbols));
        }
        hisyocode_core::dlog::kv("ime.input", &fields);
    }

    #[cfg(windows)]
    pub(super) fn log_ime_key(
        &self, event: &str, keystroke: &gpui::Keystroke, held: bool, window: &Window,
    ) {
        let Some(field) = self.platform_input_target(window) else { return };
        // Only command-key names go in the log.
        let label = match keystroke.key.as_str() {
            key @ ("enter" | "escape" | "tab" | "backspace" | "delete" | "space"
                | "up" | "down" | "left" | "right" | "home" | "end" | "pageup" | "pagedown") => key,
            _ => "other",
        };
        hisyocode_core::dlog::kv("ime.key", &[
            ("message", event), ("event", label), ("field", &format!("{field:?}")),
            ("held", if held { "1" } else { "0" }),
            ("modifiers", &format!("{:?}", keystroke.modifiers)),
            ("composing", if self.is_composing() { "1" } else { "0" }),
        ]);
    }

    pub fn type_text(&mut self, text: &str) {
        if let Some(field) = self.input_target() {
            self.insert_input(field, text);
        }
    }

    fn input_editable(&self, field: InputField) -> bool {
        !matches!(field, InputField::WorkSplit(_))
            || self.work_splits.editor.as_ref().is_some_and(|editor| editor.editable())
    }

    pub(super) fn reset_work_split_input(&mut self) {
        let input = &mut self.text_input;
        let split_field = |field| matches!(field, InputField::WorkSplit(_));
        if input.selection.as_ref().is_some_and(|state| split_field(state.field)) {
            input.selection = None;
        }
        if input.composition.as_ref().is_some_and(|state| split_field(state.field)) {
            input.end_composition(CompositionEndKind::Cancel, "work_split_changed");
        }
        if input.composition_ended.is_some_and(|state| split_field(state.field)) {
            input.composition_ended = None;
        }
        if input.drag.as_ref().is_some_and(|(field, _)| split_field(*field)) {
            input.drag = None;
        }
    }

    pub(super) fn insert_input(&mut self, field: InputField, text: &str) {
        if !self.input_editable(field) {
            return;
        }
        let (value, start) = self.edit_input(field, None, text);
        self.commit_input(field, value, start + text.len());
    }

    pub(super) fn reset_provider_config_input(&mut self) {
        let input = &mut self.text_input;
        let is_config = |field| matches!(field, InputField::ProviderConfig(_));
        input.history.retain(|(field, _), _| !is_config(*field));
        if input.selection.as_ref().is_some_and(|state| is_config(state.field)) { input.selection = None; }
        if input.composition.as_ref().is_some_and(|state| is_config(state.field)) {
            input.end_composition(CompositionEndKind::Cancel, "provider_config_changed");
        }
        if input.composition_ended.as_ref().is_some_and(|state| is_config(state.field)) { input.composition_ended = None; }
        if input.drag.as_ref().is_some_and(|(field, _)| is_config(*field)) { input.drag = None; }
        input.provider_config_scroll.set_offset(gpui::Point::default());
    }

    pub(super) fn reset_agent_project_input(&mut self) {
        self.reset_project_inputs(|field| matches!(field, InputField::AgentProject(_)));
        self.text_input.project_instructions_scroll.set_offset(gpui::Point::default());
    }

    pub(super) fn reset_project_memory_input(&mut self) {
        self.reset_project_inputs(|field| matches!(field, InputField::ProjectMemory(_)));
        self.text_input.project_memory_scroll.set_offset(gpui::Point::default());
        self.text_input.single_scroll.set_offset(gpui::Point::default());
    }

    pub(super) fn reset_project_thread_query(&mut self) {
        self.reset_project_inputs(|field| field == InputField::ProjectThreadQuery);
        self.text_input.single_scroll.set_offset(gpui::Point::default());
    }

    pub(super) fn reset_project_role_inputs(&mut self) {
        self.reset_project_inputs(|field| matches!(field, InputField::ProjectRoleName(_)));
        self.reset_project_role_query();
    }

    pub(super) fn reset_project_role_query(&mut self) {
        self.reset_project_inputs(|field| field == InputField::ProjectRoleModelQuery);
        self.text_input.single_scroll.set_offset(gpui::Point::default());
    }

    fn reset_project_inputs(&mut self, is_project: impl Fn(InputField) -> bool) {
        let input = &mut self.text_input;
        input.history.retain(|(field, _), _| !is_project(*field));
        if input.selection.as_ref().is_some_and(|state| is_project(state.field)) { input.selection = None; }
        if input.composition.as_ref().is_some_and(|state| is_project(state.field)) {
            input.end_composition(CompositionEndKind::Cancel, "agent_project_changed");
        }
        if input.composition_ended.is_some_and(|state| is_project(state.field)) { input.composition_ended = None; }
        if input.drag.as_ref().is_some_and(|(field, _)| is_project(*field)) { input.drag = None; }
    }

    pub(super) fn reset_automation_input(&mut self) {
        let is_automation = |field| matches!(field, InputField::Automation(_));
        let input = &mut self.text_input;
        if input.selection.as_ref().is_some_and(|state| is_automation(state.field)) {
            input.selection = None;
        }
        if input.composition.as_ref().is_some_and(|state| is_automation(state.field)) {
            input.end_composition(CompositionEndKind::Cancel, "automation_editor_changed");
        }
        if input.composition_ended.is_some_and(|state| is_automation(state.field)) {
            input.composition_ended = None;
        }
        if input.drag.as_ref().is_some_and(|(field, _)| is_automation(*field)) {
            input.drag = None;
        }
    }

    pub(crate) fn reset_mcp_input(&mut self) {
        let input = &mut self.text_input;
        let mcp = |field| matches!(field, InputField::AgentMcp(_));
        input.history.retain(|(field, _), _| !mcp(*field));
        if input.selection.as_ref().is_some_and(|state| mcp(state.field)) {
            input.selection = None;
        }
        if input.composition.as_ref().is_some_and(|state| mcp(state.field)) {
            input.end_composition(CompositionEndKind::Cancel, "mcp_editor_changed");
        }
        if input.composition_ended.is_some_and(|state| mcp(state.field)) {
            input.composition_ended = None;
        }
        if input.drag.as_ref().is_some_and(|(field, _)| mcp(*field)) {
            input.drag = None;
        }
    }

    pub(super) fn history_key(&self, field: InputField) -> (InputField, Option<String>) {
        use super::automation_ui::Field as AutomationField;
        let filter = match field {
            InputField::Automation(field) => self.automation_history_scope(field),
            InputField::ProviderConfig(_) => self.provider_config_scope(),
            InputField::WorkSplit(field) => self.work_splits.editor.as_ref().map(|editor| editor.history_scope(field)),
            InputField::AgentMcp(_) => self.settings.agent_mcp.editor_generation().map(|id| id.to_string()),
            InputField::SettingsFilter => self.settings.focused_filter.clone(),
            InputField::PluginSettingsUrl => {
                self.plugins.settings_url_filter().map(str::to_owned)
            }
            InputField::FileEditor | InputField::FileRevision => {
                let scope = serde_json::to_string(&self.file_tab_scope()).unwrap_or_default();
                let path = self.file_view().map(|file| file.path.to_string_lossy().into_owned()).unwrap_or_default();
                Some(format!("{scope}\0{path}"))
            }
            _ => None,
        };
        let field = match field {
            InputField::Automation(AutomationField::Model(_)) => InputField::Automation(AutomationField::Model(0)),
            InputField::Automation(AutomationField::Prompt(_)) => InputField::Automation(AutomationField::Prompt(0)),
            InputField::WorkSplit(field) => InputField::WorkSplit(field.history_kind()),
            field => field,
        };
        (field, filter)
    }

    fn private_input(&self, field: InputField) -> bool {
        private_settings_field(field) || (field == InputField::Palette && self.palette.secret_argument())
    }

    fn record_text_history(&mut self, field: InputField, old_text: String, old_caret: usize, new_text: &str) {
        if field == InputField::Terminal || self.private_input(field) || old_text == new_text
            || (field == InputField::Composer && self.composer_secret())
            || (field == InputField::ChildApprovalAnswer && self.child_answer_secret())
            || field == InputField::Automation(super::automation_ui::Field::Secret)
        {
            return;
        }
        let key = self.history_key(field);
        let entry = self.text_input.history.entry(key).or_default();
        if entry.last_committed.as_deref() != Some(old_text.as_str()) {
            entry.undo.clear();
            entry.redo.clear();
        }
        entry.undo.push(TextSnapshot { text: old_text, caret: old_caret });
        if entry.undo.len() > TEXT_HISTORY_LIMIT {
            entry.undo.remove(0);
        }
        entry.redo.clear();
        entry.last_committed = Some(new_text.to_owned());
    }

    pub(super) fn apply_text_history(&mut self, field: InputField, redo: bool) -> bool {
        if field == InputField::Terminal || self.private_input(field) || !self.input_editable(field) {
            return false;
        }
        let key = self.history_key(field);
        let current = self.committed_input(field).to_owned();
        let cur_caret = self
            .text_input
            .selection
            .as_ref()
            .filter(|state| state.field == field && state.text == current)
            .map_or(current.len(), |state| state.selection.head.byte);
        let Some(entry) = self.text_input.history.get_mut(&key) else {
            return false;
        };
        if entry.last_committed.as_deref() != Some(current.as_str()) {
            entry.undo.clear();
            entry.redo.clear();
            entry.last_committed = None;
            return false;
        }
        let next = if redo {
            entry.redo.pop()
        } else {
            entry.undo.pop()
        };
        let Some(target) = next else {
            return false;
        };
        let opposite = if redo { &mut entry.undo } else { &mut entry.redo };
        opposite.push(TextSnapshot { text: current, caret: cur_caret });
        if opposite.len() > TEXT_HISTORY_LIMIT {
            opposite.remove(0);
        }
        entry.last_committed = Some(target.text.clone());
        self.apply_committed_input(field, target.text, target.caret);
        true
    }

    pub(super) fn commit_input(&mut self, field: InputField, text: String, caret: usize) {
        if !self.input_editable(field) {
            return;
        }
        let (text, caret) = if field == InputField::FileEditor && text.contains("\r\n") {
            let removed = text[..caret].matches("\r\n").count();
            (text.replace("\r\n", "\n"), caret - removed)
        } else {
            (text, caret)
        };
        let old_text = self.committed_input(field).to_owned();
        let old_caret = self
            .text_input
            .selection
            .as_ref()
            .filter(|state| state.field == field && state.text == old_text)
            .map_or(old_text.len(), |state| state.selection.head.byte);
        self.record_text_history(field, old_text, old_caret, &text);
        self.apply_committed_input(field, text, caret);
    }

    fn commit_platform_input(
        &mut self, field: InputField, text: String, caret: usize, ended: Option<CompositionEndKind>,
        cx: &mut Context<Self>,
    ) {
        let focus = self.focus;
        self.commit_input(field, text, caret);
        if let Some(kind) = ended {
            self.note_composition_end(field, kind, cx);
        }
        self.notify_text_input((self.focus == focus).then_some(field), cx);
    }

    fn apply_committed_input(&mut self, field: InputField, text: String, caret: usize) {
        self.reset_text_caret();
        self.text_input.end_composition(CompositionEndKind::Cancel, "app_edit");
        match field {
            InputField::Composer => {
                if self.composer.draft != text {
                    self.hash_mention_dismissed = None;
                }
                self.composer.set_draft(text);
                #[cfg(windows)]
                self.text_input.composer_ime.draft.clone_from(&self.composer.draft);
                self.focus = Focus::Composer;
            }
            InputField::ChildFollowUp => self.child_controls.followup_draft = text,
            InputField::ChildApprovalAnswer => self.child_controls.answer_draft = text,
            InputField::Palette => {
                self.palette.edit_query(text);
                self.palette_scroll.scroll_to_item(0);
            }
            InputField::TerminalHistory => self.edit_terminal_history_query(text),
            InputField::SettingsSearch => self.settings.set_query(text),
            InputField::SettingsFilter => self.settings.set_filter_text(text),
            InputField::FinishArchiveKey => self.settings.finish_archive_key = text,
            InputField::AgentMcp(field) => self.settings.agent_mcp.set_text(field, text),
            InputField::ProviderAccountName => {
                if let Some(form) = &mut self.settings.account_form {
                    form.name = text;
                }
            }
            InputField::HermesHost => self.hermes.host = text,
            InputField::HermesProfile => self.hermes.profile = text,
            InputField::PluginSettingsUrl => self.plugins.set_editing_url_text(text),
            InputField::NativePlugin(id, key) => {
                if let Some(plugin) = super::plugin_host::native_plugin(id) {
                    plugin.set_field_text(self, key, text);
                }
            }
            InputField::BundleSource => self.settings.bundles.text = text,
            InputField::CustomPluginName => self.plugins.custom_name = text,
            InputField::CustomPluginUrl => self.plugins.custom_url = text,
            InputField::PluginPageUrl => self.plugins.page_url_draft = text,
            InputField::PluginBookmarkTitle => self.plugins.bookmark_title = text,
            InputField::PluginBookmarkUrl => self.plugins.bookmark_url = text,
            InputField::Find => self.set_find_query(text),
            InputField::FileFilter => self.set_project_file_query(text),
            InputField::DiffSearch => self.set_diff_search_query(text),
            InputField::CommitMessage => self.set_commit_message(text),
            InputField::PlanEditor => self.plan.draft = text,
            InputField::FileEditor | InputField::FileRevision => self.set_file_document_text(field, text),
            InputField::BrowserAddress => self.right_panel.address = text,
            InputField::Preview(field) => self.right_panel.preview.set_text(field, text),
            InputField::DeviceText => self.right_panel.set_device_text(text),
            InputField::IssueSearch => self.github.search = text,
            InputField::GithubDraft(key) => self.github.set_draft(key, text),
            InputField::SidebarFilter => self.set_sidebar_filter_text(text),
            InputField::ThreadRename => {
                if let Some(rename) = &mut self.thread_rename {
                    rename.text = text;
                }
            }
            InputField::Schedule(field) => self.set_schedule_text(field, text),
            InputField::ProviderConfig(field) => self.set_provider_config_text(field, text),
            InputField::Automation(field) => self.set_automation_text(field, text),
            InputField::Delegate(field) => {
                if let Some(dialog) = &mut self.delegate_dialog { dialog.set_text(field, text); }
            }
            InputField::WorkSplit(field) => {
                if let Some(editor) = &mut self.work_splits.editor { editor.set_text(field, text); }
            }
            InputField::Transfer(field) => {
                if let Some(dialog) = &mut self.transfer_dialog { dialog.set_text(field, text); }
            }
            InputField::ForkBranch => {
                if let Some(dialog) = &mut self.fork_dialog { dialog.branch = text; }
            }
            InputField::TerminalSearch => self.set_terminal_search_query(text),
            InputField::Side => self.side.draft = text,
            InputField::Folder | InputField::Model => self.set_picker_query(text),
            InputField::AgentProject(field) => {
                if let Some(editor) = &mut self.project_editor { editor.set_text(field, text); }
            }
            InputField::ProjectMemory(field) => {
                if let Some(dialog) = &mut self.project_memory { dialog.set_text(field, text); }
            }
            InputField::ProjectRoleName(index) => {
                if let Some(dialog) = &mut self.project_assignments { dialog.set_name(index, text); }
            }
            InputField::ProjectRoleModelQuery => {
                if let Some(dialog) = &mut self.project_assignments { dialog.set_model_query(text); }
            }
            InputField::ProjectThreadQuery => {
                if let Some(dialog) = &mut self.project_thread_picker { dialog.set_query(text); }
            }
            InputField::WorkspaceName => {
                if let Some(editor) = &mut self.workspace_editor {
                    editor.draft.name = text;
                }
            }
            InputField::Terminal if !text.is_empty() => {
                self.write_terminal_input(text.as_bytes());
            }
            InputField::Terminal => {}
        }
        if field != InputField::Terminal {
            self.set_input_selection(field, Selection::at(caret.into()), None);
        }
    }

    pub(super) fn reset_child_text_input(&mut self, field: InputField) {
        let input = &mut self.text_input;
        if input.selection.as_ref().is_some_and(|state| state.field == field) {
            input.selection = None;
        }
        if input.composition.as_ref().is_some_and(|state| state.field == field) {
            input.composition = None;
        }
        if input.composition_ended.is_some_and(|state| state.field == field) {
            input.composition_ended = None;
        }
        if input.drag.as_ref().is_some_and(|(drag, _)| *drag == field) {
            input.drag = None;
        }
        input.history.remove(&(field, None));
    }

    pub(super) fn reset_file_document_input(&mut self) {
        let input = &mut self.text_input;
        let file_field = |field| matches!(field, InputField::FileEditor | InputField::FileRevision);
        if input.selection.as_ref().is_some_and(|state| file_field(state.field)) {
            input.selection = None;
        }
        if input.composition.as_ref().is_some_and(|state| file_field(state.field)) {
            input.end_composition(CompositionEndKind::Cancel, "file_draft_switched");
        }
        input.history.retain(|(field, _), _| !file_field(*field));
        input.file_scroll.set_offset(Point::default());
    }

    pub(super) fn reset_plan_input(&mut self) {
        let input = &mut self.text_input;
        if input.selection.as_ref().is_some_and(|state| state.field == InputField::PlanEditor) {
            input.selection = None;
        }
        if input.composition.as_ref().is_some_and(|state| state.field == InputField::PlanEditor) {
            input.end_composition(CompositionEndKind::Cancel, "plan_changed");
        }
        input.history.remove(&(InputField::PlanEditor, None));
        input.plan_scroll.set_offset(Point::default());
    }

    pub(crate) fn focus_plugin_settings_input(&mut self, field: InputField, filter: Option<&str>) {
        self.focus = Focus::Settings;
        self.settings.search_focused = false;
        self.settings.focused_filter = None;
        self.hermes.editing = None;
        self.settings.agent_mcp.focused = None;
        self.plugins.settings_editing = Some((field, filter.map(str::to_owned)));
    }

    fn press_text_field(
        &mut self,
        field: InputField,
        filter: Option<&str>,
        (displayed, layout): (&str, &TextLayout),
        event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.pending_confirm.is_some() {
            return;
        }
        let current_filter = match field {
            InputField::SettingsFilter => self.settings.focused_filter.as_deref(),
            InputField::PluginSettingsUrl => self.plugins.settings_url_filter(),
            _ => None,
        };
        let same_field = self.input_target() == Some(field)
            && (filter.is_none() || current_filter == filter);
        match field {
            InputField::Composer => {
                self.clear_child_input_list_focus();
                self.yield_window_picker_keys();
                self.focus_composer();
            }
            InputField::ChildFollowUp => self.focus = Focus::ChildFollowUp,
            InputField::ChildApprovalAnswer => {
                self.sync_child_answer_target();
                self.focus = Focus::ChildApprovalAnswer;
            }
            InputField::Find => self.focus = Focus::Find,
            InputField::FileFilter => self.focus_file_filter(),
            InputField::DiffSearch => self.focus = Focus::DiffSearch,
            InputField::CommitMessage => self.focus = Focus::CommitMessage,
            InputField::PlanEditor => self.focus = Focus::PlanEditor,
            InputField::FileEditor | InputField::FileRevision => self.focus = Focus::FileDocument,
            InputField::IssueSearch => self.focus = Focus::IssueSearch,
            InputField::GithubDraft(key) => self.focus_github_draft(key),
            InputField::SidebarFilter => self.focus = Focus::SidebarFilter,
            InputField::ThreadRename => self.focus = Focus::ThreadRename,
            InputField::Schedule(field) => self.focus_schedule_field(field),
            InputField::ProviderConfig(field) => self.focus_provider_config_field(field),
            InputField::Automation(field) => self.focus_automation_field(field),
            InputField::Delegate(field) => {
                if let Some(dialog) = &mut self.delegate_dialog { dialog.field = field; }
            }
            InputField::WorkSplit(field) => {
                if let Some(editor) = &mut self.work_splits.editor { editor.field = field; }
            }
            InputField::Transfer(field) => {
                if let Some(dialog) = self.transfer_dialog.as_mut() { dialog.field = field; }
            }
            InputField::AgentProject(field) => {
                if let Some(editor) = &mut self.project_editor {
                    editor.field = field;
                    editor.confirm_tasks_focused = false;
                    editor.assignments_focused = false;
                }
            }
            InputField::ProjectRoleName(index) => {
                if let Some(dialog) = &mut self.project_assignments { dialog.focus_name(index); }
            }
            InputField::ProjectRoleModelQuery => {
                if let Some(dialog) = &mut self.project_assignments { dialog.focus_model_query(); }
            }
            InputField::ProjectThreadQuery => {
                if let Some(dialog) = &mut self.project_thread_picker { dialog.focus_query(); }
            }
            InputField::ProjectMemory(field) => {
                if let Some(dialog) = &mut self.project_memory { dialog.focus_field(field); }
            }
            InputField::ForkBranch => self.focus = Focus::ForkBranch,
            InputField::TerminalSearch => self.focus = Focus::TerminalSearch,
            InputField::Side => self.focus = Focus::Side,
            InputField::BrowserAddress => self.focus = Focus::BrowserAddress,
            InputField::Preview(field) => self.focus = Focus::PreviewField(field),
            InputField::DeviceText => self.focus = Focus::DeviceText,
            InputField::Model => self.focus_model_search(),
            InputField::PluginPageUrl | InputField::PluginBookmarkTitle | InputField::PluginBookmarkUrl => {
                self.focus_composer();
                self.plugins.page_editing = Some(field);
            }
            InputField::AgentMcp(field) => {
                self.focus = Focus::Settings;
                self.settings.search_focused = false;
                self.settings.focused_filter = None;
                self.plugins.settings_editing = None;
                self.hermes.editing = None;
                self.settings.agent_mcp.focused = Some(field);
            }
            InputField::ProviderAccountName => {
                self.focus = Focus::Settings;
                self.settings.search_focused = false;
                self.settings.focused_filter = None;
            }
            InputField::SettingsSearch | InputField::SettingsFilter => {
                self.focus = Focus::Settings;
                self.settings.search_focused = field == InputField::SettingsSearch;
                self.settings.focused_filter = filter.map(str::to_owned);
                self.hermes.editing = None;
                self.plugins.settings_editing = None;
            }
            InputField::HermesHost | InputField::HermesProfile => {
                self.focus = if self.settings.open {
                    Focus::Settings
                } else {
                    Focus::HermesPanel
                };
                self.settings.search_focused = false;
                self.settings.focused_filter = None;
                self.hermes.editing = Some(field);
                self.plugins.settings_editing = None;
            }
            InputField::PluginSettingsUrl
            | InputField::BundleSource
            | InputField::FinishArchiveKey
            | InputField::NativePlugin(..)
            | InputField::CustomPluginName
            | InputField::CustomPluginUrl => self.focus_plugin_settings_input(field, filter),
            _ => {}
        }
        if self.input_target() != Some(field) {
            return;
        }
        self.ensure_focus(cx).focus(window);
        if !same_field {
            self.text_input.composition_ended = None;
            self.text_input.selection = None;
            self.text_input.end_composition(CompositionEndKind::Cancel, "field_changed");
        }
        let (text, previous, marked) = self.current_input(field);
        let extend = same_field && event.modifiers.shift && event.button == MouseButton::Left;
        let count = if event.button == MouseButton::Right { 1 } else { event.click_count };
        let closest = count < 2 || extend;
        let mut hit = if self.text_input.display(field, text) == displayed {
            TextRows::from_layout(displayed, layout).hit(event.position, closest)
        } else {
            // A native IME edit can arrive between painting and dispatching this click.
            self.text_input.painted.as_ref().filter(|value| value.field == field)
                .and_then(|painted| painted.shape_rows(text, &self.text_input, window))
                .map_or(previous.head, |rows| rows.hit(event.position, closest))
        };
        hit.byte = text.floor_char_boundary(hit.byte);
        let (drag, selection) = SelectionDrag::start(text, previous, hit, count, extend);
        let select = if event.button == MouseButton::Right
            && !previous.range().is_empty() && (previous.range().contains(&hit.byte) || hit.byte == previous.range().end)
        {
            previous
        } else {
            selection
        };
        if marked.is_some() {
            let text = text.to_owned();
            self.text_input.end_composition(CompositionEndKind::Commit, "click_commit");
            self.commit_input(field, text, select.head.byte);
        }
        self.set_input_selection(field, select, None);
        self.clear_readonly_selection();
        if event.button == MouseButton::Right {
            self.open_context_menu(MenuTarget::Input(field), event.position);
            self.text_input.drag = None;
        } else {
            self.context_menu = None;
            self.text_input.drag = Some((field, drag));
        }
        cx.stop_propagation();
        cx.notify();
    }

    fn focus_readonly(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.focus = Focus::List;
        self.readonly_focus(cx).focus(window);
    }

    pub(super) fn readonly_focus(&mut self, cx: &mut Context<Self>) -> FocusHandle {
        self.text_input.readonly_focus.get_or_insert_with(|| cx.focus_handle()).clone()
    }

    pub(super) fn clear_readonly_selection(&mut self) -> bool {
        self.text_input.readonly.take().is_some()
    }

    pub(super) fn request_reveal_caret(&mut self) {
        self.text_input.reveal_caret = true;
    }

    #[cfg(test)]
    pub(super) fn has_transcript_selection(&self) -> bool {
        self.text_input.readonly.as_ref().is_some_and(|state| matches!(state.region, TextRegion::Message(..)))
    }

    fn readonly_selection(&self, region: &TextRegion, text: &str) -> Option<Selection> {
        self.text_input.readonly.as_ref()
            .filter(|state| &state.region == region && state.layout.borrow().text.as_ref() == text)
            .map(|state| state.selection)
    }

    pub(super) fn has_input_selection(&self, field: InputField) -> bool {
        !self.current_input(field).1.range().is_empty()
    }

    pub(super) fn has_readonly_selection(&self) -> bool {
        self.text_input.readonly.as_ref().is_some_and(|state| !state.selection.range().is_empty())
    }

    pub(super) fn selected_readonly_text(&self) -> Option<String> {
        let state = self.text_input.readonly.as_ref()?;
        let range = state.selection.range();
        (!range.is_empty()).then(|| state.layout.borrow().text[range].to_owned())
    }

    pub(super) fn select_all_readonly(&mut self) {
        if let Some(state) = &mut self.text_input.readonly {
            state.selection = Selection::all(&state.layout.borrow().text);
        }
    }

    pub(super) fn message_markdown(&self) -> Option<Arc<str>> {
        self.text_input.readonly.as_ref()?.layout.borrow().markdown.clone()
    }

    fn drag_readonly(&mut self, point: Point<Pixels>) -> bool {
        let Some(state) = &mut self.text_input.readonly else { return false };
        let Some(drag) = &state.drag else { return false };
        let layout = state.layout.borrow();
        let Some(hit) = layout.hit(point, matches!(drag.unit, SelectionUnit::Character)) else { return false };
        let selection = drag.selection(&layout.text, hit);
        if selection == state.selection {
            return false;
        }
        state.selection = selection;
        true
    }

    pub(super) fn text_mouse_capture(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let entity = cx.entity();
        canvas(|_, _, _| (), move |_, (), window, _| {
            if crate::webview::WebViewHost::supports_embedded() || cfg!(test) {
                let root = entity.downgrade();
                window.on_mouse_event(move |_: &MouseDownEvent, phase, window, cx| {
                    if phase == DispatchPhase::Capture {
                        let _ = root.update(cx, |root, cx| {
                            root.focus_webview_parent(FocusReason::MouseDown, window, cx);
                        });
                    }
                });
            }
            let moving = entity.clone();
            window.on_mouse_event(move |event: &MouseMoveEvent, phase, _, cx| {
                if phase == DispatchPhase::Capture
                    && event.pressed_button == Some(MouseButton::Left)
                    && !cx.has_active_drag()
                {
                    moving.update(cx, |root, cx| {
                        if root.drag_text_field(event.position) || root.drag_readonly(event.position) {
                            cx.notify();
                        }
                    });
                }
            });
            window.on_mouse_event(move |event: &MouseUpEvent, phase, _, cx| {
                if phase == DispatchPhase::Capture && event.button == MouseButton::Left {
                    entity.update(cx, |root, _| {
                        root.text_input.drag = None;
                        if let Some(state) = &mut root.text_input.readonly {
                            state.drag = None;
                        }
                    });
                }
            });
        }).absolute().inset_0()
    }

    fn drag_text_field(&mut self, point: Point<Pixels>) -> bool {
        let Some((field, drag)) = &self.text_input.drag else { return false };
        let (text, previous, _) = self.current_input(*field);
        let displayed = self.text_input.display(*field, text);
        let Some(painted) = self.text_input.painted.as_ref()
            .filter(|painted| painted.field == *field && painted.text.as_ref() == displayed) else { return false };
        let mut hit = painted.rows.hit(point, matches!(drag.unit, SelectionUnit::Character));
        hit.byte = text.floor_char_boundary(hit.byte);
        let next = drag.selection(text, hit);
        if next == previous {
            return false;
        }
        self.set_input_selection(*field, next, None);
        true
    }

    pub(super) fn on_text_edit_key(&mut self, stroke: &str, window: &Window, cx: &mut Context<Self>) -> bool {
        if matches!(stroke, "up" | "down")
            && self.platform_input_target(window) == Some(InputField::Composer)
            && self.move_slash_highlight(if stroke == "up" { -1 } else { 1 })
        {
            cx.notify();
            return true;
        }
        let context_key = matches!(stroke, "shift-f10" | "menu");
        if self.text_input.readonly_focus.as_ref().is_some_and(|focus| focus.is_focused(window)) {
            match stroke {
                "ctrl-c" | "cmd-c" => {
                    if let Some(text) = self.selected_readonly_text() {
                        cx.write_to_clipboard(ClipboardItem::new_string(text));
                        return true;
                    }
                }
                "ctrl-a" | "cmd-a" if self.text_input.readonly.is_some() => {
                    self.select_all_readonly();
                    return true;
                }
                _ if context_key => {
                    let menu = self.text_input.readonly.as_ref().and_then(|state| {
                        state.layout.borrow().menu_at(state.selection)
                    });
                    if let Some((target, position)) = menu {
                        self.open_context_menu(target, position);
                        return true;
                    }
                }
                _ => {}
            }
        }
        let Some(field) = self.platform_input_target(window).filter(|field| {
            self.pending_confirm.is_none() && *field != InputField::Terminal
                && (*field != InputField::Composer || self.focus == Focus::Composer
                    || matches!(stroke, "ctrl-v" | "cmd-v"))
        }) else { return false };
        if let Some(result) = self.child_input_key(stroke) {
            self.last_error = result.err();
            cx.notify();
            return true;
        }
        if field == InputField::FileEditor && matches!(stroke, "cmd-s" | "ctrl-s") {
            self.last_error = self.save_file_edit().err();
            cx.notify();
            return true;
        }
        if field == InputField::PlanEditor && matches!(stroke, "cmd-s" | "ctrl-s") {
            self.last_error = self.save_plan_draft().err();
            cx.notify();
            return true;
        }
        if (matches!(field, InputField::ProviderConfig(field) if field.multiline())
            || matches!(field, InputField::WorkSplit(field) if field.multiline())
            || matches!(field, InputField::AgentProject(super::projects::Field::Instructions) | InputField::ProjectMemory(super::project_memory::Field::Body) | InputField::CommitMessage | InputField::PlanEditor | InputField::FileEditor | InputField::FileRevision | InputField::Automation(super::automation_ui::Field::Prompt(_))))
            && matches!(stroke, "enter" | "shift-enter")
        {
            self.insert_input(field, "\n");
            return true;
        }
        if field == InputField::Composer && stroke == "right" && self.apply_next_suggestion() {
            cx.notify();
            return true;
        }
        if context_key {
            let (text, selection, _) = self.current_input(field);
            if let Some(input) = self.text_input.painted.as_ref().filter(|input| input.field == field && input.text.as_ref() == text) {
                if let Some(position) = input.rows.position(selection.head) {
                    self.open_context_menu(MenuTarget::Input(field), position + point(px(0.), input.rows.height));
                    return true;
                }
            }
            return false;
        }
        let action = match stroke {
            "ctrl-c" | "cmd-c" => Some(EditMenuAction::Copy),
            "ctrl-x" | "cmd-x" => Some(EditMenuAction::Cut),
            "ctrl-v" | "cmd-v" => Some(EditMenuAction::Paste),
            "ctrl-shift-v" | "cmd-shift-v" if field == InputField::Composer => Some(EditMenuAction::PasteText),
            "ctrl-a" | "cmd-a" => Some(EditMenuAction::SelectAll),
            _ => None,
        };
        if let Some(action) = action {
            self.context_menu = None;
            self.text_edit_action(field, action, cx);
            return true;
        }
        if matches!(stroke, "ctrl-z" | "cmd-z") {
            if self.apply_text_history(field, false) {
                self.context_menu = None;
                return true;
            }
            return false;
        }
        if matches!(stroke, "ctrl-shift-z" | "cmd-shift-z") {
            if self.apply_text_history(field, true) {
                self.context_menu = None;
            }
            return true;
        }
        let (text, selection, _) = self.current_input(field);
        let range = selection.range();
        if field == InputField::Folder && text.is_empty() && matches!(stroke, "left" | "right" | "backspace") {
            return false;
        }
        if matches!(stroke, "backspace" | "delete") {
            let range = if range.is_empty() {
                let at = selection.head.byte;
                match stroke {
                    "backspace" => previous_char(text, at)..at,
                    _ => at..next_char(text, at),
                }
            } else {
                range
            };
            if !range.is_empty() {
                let (value, at) = replace_range(text, range, "");
                self.commit_input(field, value, at);
            }
            return true;
        }
        let extend = stroke.split('-').any(|part| part == "shift");
        let (key, by_word) = match stroke {
            "left" | "shift-left" | "right" | "shift-right" => (stroke.rsplit('-').next().unwrap(), false),
            "ctrl-left" | "ctrl-shift-left" | "ctrl-right" | "ctrl-shift-right" => (stroke.rsplit('-').next().unwrap(), true),
            #[cfg(target_os = "macos")]
            "alt-left" | "alt-shift-left" | "alt-right" | "alt-shift-right" => (stroke.rsplit('-').next().unwrap(), true),
            "up" | "shift-up" | "down" | "shift-down" if matches!(field, InputField::ProviderConfig(field) if field.multiline()) || matches!(field, InputField::WorkSplit(field) if field.multiline()) || matches!(field, InputField::Composer | InputField::AgentProject(super::projects::Field::Instructions) | InputField::ProjectMemory(super::project_memory::Field::Body) | InputField::CommitMessage | InputField::PlanEditor | InputField::FileEditor | InputField::FileRevision | InputField::ChildFollowUp | InputField::ChildApprovalAnswer | InputField::Schedule(super::schedule_ui::ScheduleField::Prompt) | InputField::Automation(super::automation_ui::Field::Prompt(_)) | InputField::Delegate(super::delegate_ui::DelegateField::Task)) => (stroke.rsplit('-').next().unwrap(), false),
            #[cfg(target_os = "macos")]
            "cmd-left" | "cmd-shift-left" => ("home", false),
            #[cfg(target_os = "macos")]
            "cmd-right" | "cmd-shift-right" => ("end", false),
            "shift-up" => ("home", false),
            "shift-down" => ("end", false),
            "home" | "shift-home" | "end" | "shift-end" | "ctrl-home" | "ctrl-shift-home" | "ctrl-end" | "ctrl-shift-end" => (stroke.rsplit('-').next().unwrap(), false),
            _ => return false,
        };
        let at = selection.head.byte;
        let painted = self.text_input.painted.as_ref().filter(|value| value.field == field);
        let displayed = self.text_input.display(field, text);
        let updated_rows = painted.filter(|value| value.text.as_ref() != displayed)
            .and_then(|value| value.shape_rows(text, &self.text_input, window));
        let rows = updated_rows.as_ref().or_else(|| painted.filter(|value| value.text.as_ref() == displayed)
            .map(|value| &value.rows));
        let row_index = rows.and_then(|rows| rows.row_at(selection.head));
        let mut vertical_x = None;
        let caret = match key {
            "left" if !extend && !range.is_empty() => range.start.into(),
            "right" if !extend && !range.is_empty() => range.end.into(),
            "left" => if by_word { word_left(text, at) } else { previous_char(text, at) }.into(),
            "right" => {
                let byte = if by_word { word_right(text, at) } else { next_char(text, at) };
                let upstream = byte == at && selection.head.upstream || rows.zip(row_index)
                    .is_some_and(|(rows, index)| rows.rows[index].soft_end && rows.rows[index].range.end == byte);
                Caret { byte, upstream }
            }
            "home" if stroke.starts_with("ctrl-") => 0.into(),
            "end" if stroke.starts_with("ctrl-") => text.len().into(),
            "home" => rows.zip(row_index).map_or_else(
                || paragraph_at(text, at).start.into(),
                |(rows, index)| rows.rows[index].range.start.into()),
            "end" => rows.zip(row_index).map_or_else(
                || (at + text[at..].find('\n').unwrap_or(text.len() - at)).into(),
                |(rows, index)| {
                    let row = &rows.rows[index];
                    Caret { byte: row.range.end, upstream: row.soft_end }
                }),
            _ => {
                let Some((rows, index)) = rows.zip(row_index) else { return true };
                let up = key == "up";
                let adjacent = if up { index.checked_sub(1) } else { Some(index + 1) };
                let adjacent = adjacent.and_then(|index| rows.rows.get(index));
                if let Some(row) = adjacent {
                    let current = &rows.rows[index];
                    let x = self.text_input.selection.as_ref().and_then(|state| state.vertical_x)
                        .unwrap_or_else(|| current.x(at) - current.origin.x);
                    vertical_x = Some(x);
                    row.hit(row.origin.x + x, true)
                } else {
                    let boundary = if up { 0 } else { text.len() };
                    if field == InputField::Composer && !extend && range.is_empty() {
                        let recalled = if up { self.composer.recall_previous() } else { self.composer.recall_next() };
                        if recalled {
                            let end = self.composer.draft.len();
                            self.set_input_selection(field, Selection::at(end.into()), None);
                            return true;
                        }
                    }
                    boundary.into()
                }
            }
        };
        self.set_input_selection(field, selection.to(caret, extend), vertical_x);
        true
    }

    #[cfg(windows)]
    pub(super) fn paste_composer_text(&mut self, text: &str) {
        self.insert_input(InputField::Composer, &text.replace("\r\n", "\n").replace('\r', "\n"));
    }

    pub(super) fn text_edit_action(&mut self, field: InputField, action: EditMenuAction, cx: &mut Context<Self>) {
        if !self.input_editable(field) {
            return;
        }
        match action {
            EditMenuAction::SelectAll => self.set_input_selection(field, Selection::all(self.committed_input(field)), None),
            EditMenuAction::Copy | EditMenuAction::Cut => {
                if self.private_input(field) || (field == InputField::Composer && self.composer_secret())
                    || (field == InputField::ChildApprovalAnswer && self.child_answer_secret())
                    || field == InputField::Automation(super::automation_ui::Field::Secret)
                {
                    return;
                }
                let (text, selection, _) = self.current_input(field);
                let range = selection.range();
                if !range.is_empty() {
                    cx.write_to_clipboard(ClipboardItem::new_string(text[range.clone()].to_owned()));
                    if matches!(action, EditMenuAction::Cut) {
                        let (value, at) = replace_range(text, range, "");
                        self.commit_input(field, value, at);
                    }
                }
            }
            EditMenuAction::Paste | EditMenuAction::PasteText => {
                #[cfg(windows)]
                if field == InputField::Composer {
                    if let Some(image) = crate::windows_clipboard::capture_image() {
                        let fallback = matches!(&image, crate::windows_clipboard::RawImage::Dib(_))
                            .then(|| cx.read_from_clipboard().and_then(|item| item.text()))
                            .flatten();
                        self.attach_windows_clipboard_image(image, fallback, cx);
                        return;
                    }
                }
                let Some(item) = cx.read_from_clipboard() else { return };
                let text = item.text();
                if field == InputField::Composer && (self.composer_supports_images() || text.is_none()) {
                    if let Some(image) = item.into_entries().find_map(|entry| match entry {
                        gpui::ClipboardEntry::Image(image) => Some(image),
                        _ => None,
                    }) {
                        self.attach_clipboard_image(image, cx);
                        return;
                    }
                }
                if let Some(text) = text {
                    let text = text.replace("\r\n", "\n").replace('\r', "\n");
                    if field == InputField::Composer {
                        let secret = self.composer_secret();
                        let local = self.composer_remote().is_none() && !self.displaying_hermes() && !self.displaying_web_plugin();
                        if matches!(action, EditMenuAction::Paste) && local && !secret
                            && hisyocode_core::github::parse_link(text.trim()).is_some()
                        {
                            self.attach_link(text.trim().to_owned(), cx);
                            return;
                        }
                        if matches!(action, EditMenuAction::Paste) && local && !secret && crate::composer::is_long_paste(&text) {
                            self.attach_pasted_text(text, cx);
                            return;
                        }
                        self.insert_input(field, &text);
                    } else if matches!(field, InputField::ProviderConfig(field) if field.multiline()) || matches!(field, InputField::WorkSplit(field) if field.multiline()) || matches!(field, InputField::AgentProject(super::projects::Field::Instructions) | InputField::ProjectMemory(super::project_memory::Field::Body) | InputField::CommitMessage | InputField::PlanEditor | InputField::FileEditor | InputField::FileRevision | InputField::ChildFollowUp | InputField::ChildApprovalAnswer | InputField::Schedule(super::schedule_ui::ScheduleField::Prompt) | InputField::Automation(super::automation_ui::Field::Prompt(_)) | InputField::Delegate(super::delegate_ui::DelegateField::Task)) {
                        self.insert_input(field, &text);
                    } else {
                        self.insert_input(field, &text.replace('\n', " "));
                    }
                }
            }
        }
    }
}

impl EntityInputHandler for RootView {
    fn text_for_range(
        &mut self,
        range: Range<usize>,
        actual: &mut Option<Range<usize>>,
        window: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<String> {
        let target = self.platform_input_target(window);
        #[cfg(windows)]
        hisyocode_core::dlog::kv("ime.input", &[
            ("call", "text_for_range"), ("field", &format!("{target:?}")),
            ("range_utf16", &format!("{range:?}")),
        ]);
        let field = target?;
        let (text, _, _) = self.current_input(field);
        let bytes = byte_range(text, range);
        *actual = Some(utf16_range(text, bytes.clone()));
        if self.private_input(field) {
            return Some("*".repeat(text[bytes].encode_utf16().count()));
        }
        Some(text[bytes].to_owned())
    }

    fn selected_text_range(
        &mut self,
        _: bool,
        window: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<UTF16Selection> {
        let target = self.platform_input_target(window);
        let result = target.map(|field| {
            let (text, selection, _) = self.current_input(field);
            UTF16Selection {
                range: utf16_range(text, selection.range()),
                reversed: selection.head.byte < selection.anchor,
            }
        });
        #[cfg(windows)]
        hisyocode_core::dlog::kv("ime.input", &[
            ("call", "selected_text_range"), ("field", &format!("{target:?}")),
            ("range_utf16", &format!("{:?}", result.as_ref().map(|selection| &selection.range))),
            ("reversed", if result.as_ref().is_some_and(|selection| selection.reversed) { "1" } else { "0" }),
        ]);
        result
    }

    fn marked_text_range(
        &self,
        window: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<Range<usize>> {
        let target = self.platform_input_target(window);
        let result = self.composition_for(target).map(|value| utf16_range(&value.text, value.marked.clone()));
        #[cfg(windows)]
        hisyocode_core::dlog::kv("ime.input", &[
            ("call", "marked_text_range"), ("field", &format!("{target:?}")),
            ("range_utf16", &format!("{result:?}")),
        ]);
        result
    }

    fn unmark_text(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let target = self.platform_input_target(window);
        #[cfg(windows)]
        self.log_ime_edit("unmark_text", target, None, None, "");
        if let Some(value) = self.text_input.composition.take() {
            if Some(value.field) == target {
                self.text_input.notify_ime_end(Some(CompositionEndKind::Commit), "unmark_text");
                self.commit_platform_input(value.field, value.text, value.selection.end, Some(CompositionEndKind::Commit), cx);
            } else {
                self.text_input.notify_ime_end(Some(CompositionEndKind::Cancel), "unmark_unfocused");
            }
        }
    }

    fn replace_text_in_range(
        &mut self,
        range: Option<Range<usize>>,
        text: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let target = self.platform_input_target(window);
        #[cfg(windows)]
        self.log_ime_edit("replace_text_in_range", target, range.as_ref(), None, text);
        if let Some(field) = target {
            if range.is_none() && text.is_empty() {
                if self.composition_for(Some(field)).is_some() {
                    self.cancel_composition(field, cx);
                    return;
                }
                if native_ime_edit() {
                    // An IMM end/cancel with no preedit must leave ordinary selection alone.
                    return;
                }
                if self.recent_composition_end(field) || self.current_input(field).1.range().is_empty() {
                    return;
                }
            }
            let ended_composition = self.composition_for(Some(field)).is_some();
            let (value, start) = self.edit_input(field, range, text);
            if ended_composition {
                self.text_input.end_composition(CompositionEndKind::Commit, "replace_text");
            } else if field == InputField::Composer && !text.is_empty() {
                self.text_input.notify_ime_end(None, "replace_text");
            }
            self.commit_platform_input(field, value, start + text.len(), ended_composition.then_some(CompositionEndKind::Commit), cx);
        }
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        range: Option<Range<usize>>,
        text: &str,
        selected: Option<Range<usize>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let target = self.platform_input_target(window);
        #[cfg(windows)]
        self.log_ime_edit("replace_and_mark_text_in_range", target, range.as_ref(), selected.as_ref(), text);
        let Some(field) = target else {
            return;
        };
        if text.is_empty() {
            if let Some(range) = range {
                let (value, start) = self.edit_input(field, Some(range), "");
                self.text_input.end_composition(CompositionEndKind::Cancel, "empty_preedit");
                self.commit_platform_input(field, value, start, Some(CompositionEndKind::Cancel), cx);
            } else {
                self.cancel_composition(field, cx);
            }
            return;
        }
        if field == InputField::Composer && self.dismiss_next_sentence() {
            cx.notify();
        }
        if self.composition_for(Some(field)).is_none() {
            self.text_input.composition_ended = None;
            if self.text_input.composition.is_some() {
                self.text_input.end_composition(CompositionEndKind::Cancel, "field_changed");
            }
        }
        self.reset_text_caret();
        self.text_input.reveal_caret = true;
        let (value, start) = self.edit_input(field, range, text);
        let end = start + text.len();
        let selection = selected.map_or(end..end, |range| {
            let bytes = byte_range(text, range);
            start + bytes.start..start + bytes.end
        });
        self.text_input.composition = Some(Composition {
            field,
            text: value,
            marked: start..end,
            selection,
        });
        self.notify_text_input(Some(field), cx);
    }

    fn bounds_for_range(
        &mut self,
        range: Range<usize>,
        bounds: Bounds<Pixels>,
        window: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<Bounds<Pixels>> {
        let target = self.platform_input_target(window);
        #[cfg(windows)]
        hisyocode_core::dlog::kv("ime.input", &[
            ("call", "bounds_for_range"), ("field", &format!("{target:?}")),
            ("range_utf16", &format!("{range:?}")),
        ]);
        let field = target?;
        let painted = self
            .text_input
            .painted
            .as_ref()
            .filter(|value| value.field == field)?;
        let (text, selection, _) = self.current_input(field);
        let bytes = byte_range(text, range);
        let line_height = painted.layout.line_height();
        let updated_rows;
        let rows = if painted.text.as_ref() == self.text_input.display(field, text) {
            &painted.rows
        } else {
            // XIM asks for candidate geometry immediately after delivering preedit.
            updated_rows = painted.shape_rows(text, &self.text_input, window)?;
            &updated_rows
        };
        let position = |byte: usize| {
            let caret = if byte == selection.head.byte { selection.head } else { byte.into() };
            rows.position(caret)
        };
        let mut start = position(bytes.start).unwrap_or(bounds.origin);
        let mut end = position(bytes.end).filter(|end| end.y == start.y).unwrap_or(start);
        let viewport = if field == InputField::Composer {
            self.text_input.composer_scroll.bounds()
        } else {
            self.text_input.single_scroll.bounds()
        };
        if viewport.size.width > px(0.) && viewport.size.height > px(0.) && viewport.intersects(&bounds) {
            let max_x = (viewport.right() - px(1.)).max(viewport.left());
            let max_y = (viewport.bottom() - line_height).max(viewport.top());
            start.x = start.x.clamp(viewport.left(), max_x);
            start.y = start.y.clamp(viewport.top(), max_y);
            end.x = end.x.clamp(start.x, viewport.right());
            end.y = start.y;
        }
        let win = window.viewport_size();
        if win.width > px(0.) && win.height > px(0.) {
            start.x = start.x.clamp(px(0.), (win.width - px(1.)).max(px(0.)));
            start.y = start.y.clamp(px(0.), (win.height - line_height).max(px(0.)));
            end.x = end.x.clamp(start.x, win.width);
        }
        let result = Bounds::new(
            start,
            size((end.x - start.x).max(px(1.)), line_height),
        );
        #[cfg(windows)]
        hisyocode_core::dlog::kv("ime.bounds", &[
            ("bounds", &format!("{result:?}")), ("scale", &window.scale_factor().to_string()),
        ]);
        Some(result)
    }

    fn character_index_for_point(
        &mut self,
        position: Point<Pixels>,
        window: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<usize> {
        let field = self.platform_input_target(window)?;
        let painted = self
            .text_input
            .painted
            .as_ref()
            .filter(|value| value.field == field)?;
        let (text, _, _) = self.current_input(field);
        if painted.text.as_ref() != self.text_input.display(field, text) {
            return None;
        }
        let byte = text.floor_char_boundary(painted.rows.hit(position, true).byte);
        text.get(..byte).map(|prefix| prefix.encode_utf16().count())
    }
}

fn replace_range(text: &str, range: Range<usize>, replacement: &str) -> (String, usize) {
    let start = range.start;
    let mut value = text.to_owned();
    value.replace_range(range, replacement);
    (value, start)
}

fn previous_char(text: &str, at: usize) -> usize {
    text[..at].char_indices().next_back().map_or(0, |(index, _)| index)
}

fn next_char(text: &str, at: usize) -> usize {
    at + text[at..].chars().next().map_or(0, char::len_utf8)
}

#[derive(PartialEq, Eq)]
enum WordClass { Space, Letter, Han, Hiragana, Katakana, Hangul, Symbol }

fn word_class(ch: char) -> WordClass {
    match ch {
        '\u{3400}'..='\u{4dbf}' | '\u{4e00}'..='\u{9fff}' | '\u{f900}'..='\u{faff}' | '\u{20000}'..='\u{323af}' => WordClass::Han,
        '\u{3041}'..='\u{309f}' => WordClass::Hiragana,
        '\u{30a1}'..='\u{30fa}' | '\u{30fc}'..='\u{30ff}' | '\u{31f0}'..='\u{31ff}' | '\u{ff66}'..='\u{ff9f}' => WordClass::Katakana,
        '\u{1100}'..='\u{11ff}' | '\u{3130}'..='\u{318f}' | '\u{ac00}'..='\u{d7af}' => WordClass::Hangul,
        _ if ch.is_whitespace() => WordClass::Space,
        _ if ch.is_alphanumeric() || ch == '_' => WordClass::Letter,
        _ => WordClass::Symbol,
    }
}

fn word_at(text: &str, at: usize) -> Range<usize> {
    if text.is_empty() {
        return 0..0;
    }
    let at = if at == text.len() { previous_char(text, at) } else { at };
    let ch = text[at..].chars().next().unwrap();
    let class = word_class(ch);
    let end = at + ch.len_utf8();
    if matches!(class, WordClass::Symbol | WordClass::Space) {
        return at..end;
    }
    let start = text[..at].char_indices().rev().take_while(|&(_, ch)| word_class(ch) == class)
        .last().map_or(at, |(i, _)| i);
    let end = end + text[end..].chars().take_while(|&ch| word_class(ch) == class)
        .map(char::len_utf8).sum::<usize>();
    start..end
}

fn word_left(text: &str, at: usize) -> usize {
    let left = text[..at].trim_end_matches(char::is_whitespace);
    if left.is_empty() { 0 } else { word_at(text, previous_char(text, left.len())).start }
}

fn word_right(text: &str, at: usize) -> usize {
    if at == text.len() { return at }
    let end = if text[at..].starts_with(char::is_whitespace) { at } else { word_at(text, at).end };
    text.len() - text[end..].trim_start_matches(char::is_whitespace).len()
}

fn paragraph_at(text: &str, at: usize) -> Range<usize> {
    let start = text[..at].rfind('\n').map_or(0, |i| i + 1);
    let end = text[at..].find('\n').map_or(text.len(), |i| at + i + 1);
    start..end
}

fn byte_range(text: &str, range: Range<usize>) -> Range<usize> {
    byte_offset(text, range.start)..byte_offset(text, range.end.max(range.start))
}

fn byte_offset(text: &str, offset: usize) -> usize {
    let mut units = 0;
    for (index, ch) in text.char_indices() {
        if units >= offset {
            return index;
        }
        units += ch.len_utf16();
    }
    text.len()
}

fn utf16_range(text: &str, bytes: Range<usize>) -> Range<usize> {
    text[..bytes.start].encode_utf16().count()..text[..bytes.end].encode_utf16().count()
}

#[cfg(test)]
mod tests {
    use gpui::{InputHandler, TestAppContext};

    use super::*;

    #[test]
    fn notion_secret_fields_mask_the_text_and_keep_byte_offsets() {
        let text = "ntn_example文字";
        for field in ["token", "client_secret"] {
            let displayed = field_display_text(InputField::NativePlugin("notion", field), text, false);
            assert_eq!(displayed, "*".repeat(text.len()));
        }
        assert_eq!(field_display_text(InputField::NativePlugin("notion", "client_id"), text, false), text);
        assert_eq!(field_display_text(InputField::GithubDraft("svc-secret"), text, false), "*".repeat(text.len()));
        assert_eq!(field_display_text(InputField::GithubDraft("svc-client"), text, false), text);
    }

    #[test]
    fn app_ime_end_blocks_reentrant_result_and_end_messages() {
        let dispatch = std::cell::Cell::new(ImeDispatch::Idle);
        let mut draft = String::from("確定");
        {
            let _notify = ImeDispatchGuard::app_end(&dispatch).unwrap();
            if let Some(_result) = ImeDispatchGuard::native(&dispatch) {
                draft.push_str("確定");
            }
            assert!(!dispatch.get().forwards_text()); // WM_CHAR can also carry the result.
            assert!(ImeDispatchGuard::native(&dispatch).is_none()); // synthetic end
            assert!(ImeDispatchGuard::app_end(&dispatch).is_none());
        }
        assert_eq!(draft, "確定");
        assert!(ImeDispatchGuard::native(&dispatch).is_some());
    }

    #[test]
    fn native_ime_edits_do_not_notify_imm_again() {
        let dispatch = std::cell::Cell::new(ImeDispatch::Idle);
        {
            let _native = ImeDispatchGuard::native(&dispatch).unwrap();
            assert!(ImeDispatchGuard::native(&dispatch).is_some());
            assert!(ImeDispatchGuard::app_end(&dispatch).is_none());
        }
        assert!(ImeDispatchGuard::app_end(&dispatch).is_some());
    }

    #[test]
    fn composer_ime_detects_blur_and_draft_resets() {
        let mut state = ComposerImeState::default();
        assert_eq!(state.sync(true, false, "下書き", false), None);
        assert_eq!(state.sync(false, true, "下書き", false), Some("composer_blur"));
        assert_eq!(state.sync(false, true, "下書き", false), None);
        assert_eq!(state.sync(true, true, "", false), Some("draft_cleared"));
        assert_eq!(state.sync(true, true, "", true), None);
        assert_eq!(state.sync(true, true, "", false), Some("draft_cleared"));
        assert_eq!(state.sync(true, true, "編集中のキュー", false), Some("draft_changed"));
        assert_eq!(state.sync(false, false, "別の下書き", false), Some("composer_blur"));
        assert_eq!(state.sync(false, false, "", false), None);
    }

    #[test]
    fn ime_diagnostics_include_punctuation_but_redact_text() {
        let symbols = "？！、。「」（）・ー～『』【】🙂";
        assert_eq!(ime_text_profile(symbols), ("symbol".into(), Some(symbols)));
        for (text, classes) in [
            ("A？9", "ascii_alnum,symbol"),
            ("かなカナｶﾅ\u{3099}ー", "kana,symbol"),
            ("漢字𠮷。", "kanji,symbol"),
            ("Ａ９é", "other_alnum"),
            ("？ \n", "control,space,symbol"),
            ("", ""),
        ] {
            assert_eq!(ime_text_profile(text), (classes.into(), None));
        }
    }

    #[gpui::test]
    fn windows_ime_result_leaves_the_first_ordinary_enter_available(cx: &mut TestAppContext) {
        let (view, cx) = cx.add_window_view(|_, _| {
            let session = super::super::tests::session("ime-win-key", "IME", hisyocode_core::session::TurnStatus::Running);
            let mut root = RootView::with_sessions(vec![session]);
            root.list.select(0);
            root
        });
        cx.update(|window, _| window.activate_window());
        cx.run_until_parked();
        let mut input = ElementInputHandler::new(Bounds::default(), view.clone());
        for (index, (preedit, result, committed_by_key)) in [("？", "？", true), ("「", "『", false)].into_iter().enumerate() {
            cx.update(|window, cx| {
                window.draw(cx).clear();
                IME_DISPATCH.with(|state| {
                    let _native = ImeDispatchGuard::native(state).unwrap();
                    // GPUI: GCS_COMPSTR -> mark; GCS_RESULTSTR -> replace.
                    input.replace_and_mark_text_in_range(None, preedit, Some(1..1), window, cx);
                    input.replace_text_in_range(None, result, window, cx);
                    // END synthesizes an empty composition callback in the Windows subclass.
                    input.replace_text_in_range(None, "", window, cx);
                });
            });
            if committed_by_key {
                // VK_PROCESSKEY is translated by GPUI without dispatching a command.
                cx.simulate_event(gpui::KeyUpEvent { keystroke: gpui::Keystroke::parse("enter").unwrap() });
            }
            view.read_with(cx, |root, _| {
                assert_eq!(root.composer.draft, result);
                assert_eq!(root.queue_items().len(), index);
            });
            cx.simulate_keystrokes("enter");
            view.read_with(cx, |root, _| {
                assert_eq!(root.composer.draft, "");
                assert_eq!(root.queue_items().len(), index + 1);
                assert_eq!(root.queue_items()[index].text, result);
            });
        }
    }

    #[gpui::test]
    fn windows_ime_mixed_result_and_preedit_preserve_the_next_symbol_and_utf16_caret(cx: &mut TestAppContext) {
        use crate::windows_ime_composition::{dispatch_composition, CompositionEdit};

        let (view, cx) = cx.add_window_view(|_, _| {
            let mut root = RootView::with_sessions(Vec::new());
            root.composer.set_draft("🙂元尾");
            root.focus = Focus::Composer;
            root
        });
        cx.update(|window, _| window.activate_window());
        cx.run_until_parked();
        cx.update(|window, cx| {
            view.update(cx, |root, _| root.set_input_selection(InputField::Composer, Selection {
                anchor: "🙂元".len(), head: "🙂".len().into(),
            }, None));
            window.draw(cx).clear();
            let bounds = view.read(cx).text_input.painted.as_ref().unwrap().layout.bounds();
            let mut input = ElementInputHandler::new(bounds, view.clone());
            // START queries the selection, then its bounds, before COMPSTR arrives.
            let selection = input.selected_text_range(false, window, cx).unwrap();
            assert_eq!(selection.range, 2..3);
            assert!(selection.reversed);
            assert!(input.bounds_for_range(selection.range, window, cx).is_some());
            IME_DISPATCH.with(|state| {
                let _native = ImeDispatchGuard::native(state).unwrap();
                input.replace_and_mark_text_in_range(None, "「", Some(1..1), window, cx);
                assert_eq!(input.marked_text_range(window, cx), Some(2..3));
                input.replace_and_mark_text_in_range(None, "『", Some(1..1), window, cx);
                // A combined GCS_RESULTSTR | GCS_COMPSTR commits 「→『, then marks ）.
                assert_eq!(
                    dispatch_composition(Some("『".into()), Some(("）".into(), Some(0..0))), |edit| {
                        match edit {
                            CompositionEdit::Commit(text) => input.replace_text_in_range(None, &text, window, cx),
                            CompositionEdit::Mark(text, caret) => {
                                input.replace_and_mark_text_in_range(None, &text, caret, window, cx);
                            }
                        }
                    }),
                    Some(0),
                );
                assert_eq!(input.marked_text_range(window, cx), Some(3..4));
                assert_eq!(input.selected_text_range(false, window, cx).unwrap().range, 3..3);
                assert_eq!(view.read(cx).composer.draft, "🙂『尾");
                input.replace_text_in_range(None, "）", window, cx);
                input.replace_text_in_range(None, "", window, cx); // END
                // Direct WM_CHAR also calls replace, and identical physical inputs are retained.
                input.replace_text_in_range(None, "！", window, cx);
                input.replace_text_in_range(None, "！", window, cx);
            });
            assert_eq!(input.marked_text_range(window, cx), None);
            assert_eq!(input.selected_text_range(false, window, cx).unwrap().range, 6..6);
            assert_eq!(view.read(cx).composer.draft, "🙂『）！！尾");
        });
    }

    #[gpui::test]
    fn windows_ime_empty_end_preserves_selection_with_or_without_preedit(cx: &mut TestAppContext) {
        let (view, cx) = cx.add_window_view(|_, _| {
            let mut root = RootView::with_sessions(Vec::new());
            root.composer.set_draft("🙂元");
            root
        });
        cx.update(|window, _| window.activate_window());
        cx.run_until_parked();
        cx.update(|window, cx| {
            window.draw(cx).clear();
            view.update(cx, |root, _| root.set_input_selection(InputField::Composer, Selection {
                anchor: "🙂元".len(), head: "🙂".len().into(),
            }, None));
            let mut input = ElementInputHandler::new(Bounds::default(), view.clone());
            IME_DISPATCH.with(|state| {
                let _native = ImeDispatchGuard::native(state).unwrap();
                input.replace_text_in_range(None, "", window, cx);
                assert_eq!(input.selected_text_range(false, window, cx).unwrap().range, 2..3);
                input.replace_and_mark_text_in_range(None, "、", None, window, cx);
                input.replace_text_in_range(None, "", window, cx);
                assert_eq!(input.selected_text_range(false, window, cx).unwrap().range, 2..3);
                assert_eq!(view.read(cx).composer.draft, "🙂元");
                input.replace_text_in_range(None, "。", window, cx);
            });
            assert_eq!(view.read(cx).composer.draft, "🙂。");
        });
    }

    #[test]
    fn caret_blinks_resets_and_only_shows_in_the_active_field() {
        let mut caret = CaretBlink::default();
        assert!(!caret.visible(InputField::Composer, true));
        assert!(caret.sync(Some(InputField::Composer), true));
        assert!(caret.visible(InputField::Composer, true));
        assert!(!caret.visible(InputField::Composer, false));
        assert!(!caret.visible(InputField::Find, true));
        caret.tick();
        assert!(!caret.visible(InputField::Composer, true));
        assert!(!caret.sync(Some(InputField::Composer), true));
        caret.tick();
        assert!(caret.visible(InputField::Composer, true));
        caret.tick();
        caret.reset();
        assert!(caret.visible(InputField::Composer, true));

        assert!(caret.sync(Some(InputField::Find), true));
        assert!(!caret.visible(InputField::Composer, true));
        assert!(caret.visible(InputField::Find, true));
        assert!(caret.sync(Some(InputField::Find), false));
        caret.tick();
        assert!(!caret.visible(InputField::Find, true));
        assert!(caret.sync(Some(InputField::Find), true));
        assert!(caret.visible(InputField::Find, true));
        assert!(caret.sync(None, true));
        assert!(!caret.visible(InputField::Find, true));
    }

    #[test]
    fn click_drag_and_shift_click_keep_a_directed_selection() {
        let text = "alpha beta";
        let (drag, click) = SelectionDrag::start(text, Selection::at(0.into()), 6.into(), 1, false);
        assert_eq!(click.range(), 6..6);
        let backwards = drag.selection(text, 2.into());
        assert_eq!(backwards.range(), 2..6);
        assert_eq!(backwards.head.byte, 2);
        let (_, extend) = SelectionDrag::start(text, backwards, 10.into(), 1, true);
        assert_eq!(extend.range(), 6..10);
    }

    #[test]
    fn double_click_selects_a_word_by_script_and_triple_click_selects_a_paragraph() {
        let text = "alpha 日本語でテスト。\nbeta";
        let start = Selection::at(0.into());
        let (drag, word) = SelectionDrag::start(text, start, 9.into(), 2, false);
        assert_eq!(&text[word.range()], "日本語");
        assert_eq!(&text[drag.selection(text, 21.into()).range()], "日本語でテスト");
        assert_eq!(&text[drag.selection(text, 2.into()).range()], "alpha 日本語");
        let (_, line) = SelectionDrag::start(text, start, 18.into(), 3, false);
        assert_eq!(&text[line.range()], "alpha 日本語でテスト。\n");
    }

    #[gpui::test]
    fn mouse_selection_and_clipboard_use_the_active_field(cx: &mut TestAppContext) {
        let (view, cx) = cx.add_window_view(|_, _| {
            let mut root = RootView::with_sessions(Vec::new());
            root.composer.set_draft("alpha beta");
            root
        });
        cx.update(|window, cx| window.draw(cx).clear());
        let (start, end) = view.read_with(cx, |root, _| {
            let rows = &root.text_input.painted.as_ref().unwrap().rows;
            let mut start = rows.position(0.into()).unwrap();
            let mut end = rows.position(5.into()).unwrap();
            start.y += rows.height / 2.;
            end.y = start.y;
            (start, end)
        });
        cx.simulate_mouse_move(start, None, gpui::Modifiers::default());
        cx.simulate_mouse_down(start, MouseButton::Left, gpui::Modifiers::default());
        cx.simulate_mouse_move(end, MouseButton::Left, gpui::Modifiers::default());
        cx.simulate_mouse_up(end, MouseButton::Left, gpui::Modifiers::default());
        cx.simulate_keystrokes("ctrl-c");
        cx.update(|_, cx| {
            assert_eq!(cx.read_from_clipboard().and_then(|item| item.text()).as_deref(), Some("alpha"));
        });
        cx.simulate_keystrokes("ctrl-x");
        view.read_with(cx, |root, _| assert_eq!(root.composer.draft, " beta"));
        cx.simulate_keystrokes("end ctrl-v");
        view.read_with(cx, |root, _| assert_eq!(root.composer.draft, " betaalpha"));

        cx.simulate_keystrokes("ctrl-k");
        cx.update(|window, cx| window.draw(cx).clear());
        cx.simulate_keystrokes("ctrl-v home shift-end ctrl-x");
        view.read_with(cx, |root, _| {
            assert!(root.palette.open);
            assert!(root.palette.query.is_empty());
            assert_eq!(root.composer.draft, " betaalpha");
        });
        cx.update(|_, cx| {
            assert_eq!(cx.read_from_clipboard().and_then(|item| item.text()).as_deref(), Some("alpha"));
        });
    }

    #[gpui::test]
    fn keyboard_movement_and_selection_follow_visual_wraps(cx: &mut TestAppContext) {
        let draft = "alpha beta gamma delta ".repeat(10) + "\nlast line";
        let (view, cx) = cx.add_window_view(|_, _| {
            let mut root = RootView::with_sessions(Vec::new());
            root.composer.set_draft(draft.clone());
            root
        });
        cx.update(|window, cx| window.draw(cx).clear());
        let (first_end, second_start, third_start) = view.read_with(cx, |root, _| {
            let rows = &root.text_input.painted.as_ref().unwrap().rows.rows;
            assert!(rows[0].soft_end && rows[1].soft_end);
            (rows[0].range.end, rows[1].range.start, rows[2].range.start)
        });
        let read_selection = |cx: &_| view.read_with(cx, |root, _| root.current_input(InputField::Composer).1);

        cx.simulate_keystrokes("ctrl-home ctrl-right shift-right");
        assert_eq!(read_selection(cx).range(), 6..7);
        cx.simulate_keystrokes("left ctrl-left end");
        assert_eq!(read_selection(cx).head, Caret { byte: first_end, upstream: true });
        cx.simulate_keystrokes("home down shift-down");
        assert_eq!(read_selection(cx).range(), second_start..third_start);
        cx.simulate_keystrokes("shift-up");
        assert_eq!(read_selection(cx).head.byte, second_start);
        cx.simulate_keystrokes("ctrl-home shift-end delete");
        view.read_with(cx, |root, _| assert_eq!(root.composer.draft, draft[first_end..]));
    }

    #[gpui::test]
    fn transcript_copies_a_selection_across_markdown_blocks(cx: &mut TestAppContext) {
        use hisyocode_core::session::{TurnItem, TurnStatus};

        let (view, cx) = cx.add_window_view(|_, _| {
            let mut session = super::super::tests::session("selection", "Selection", TurnStatus::Completed);
            session.turns[0].items.push(TurnItem::AssistantMessage {
                text: "# Heading\n\nBody\n\n```sh\necho value\n```".into(),
            });
            let mut root = RootView::with_sessions(vec![session]);
            root.list.select(0);
            root
        });
        cx.simulate_resize(size(px(960.), px(720.)));
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        let code = cx.debug_bounds("transcript-code-text").unwrap();
        let start = point(code.left() + px(14.), code.top() + px(12.));
        cx.simulate_mouse_move(start, None, gpui::Modifiers::default());
        cx.simulate_mouse_down(start, MouseButton::Left, gpui::Modifiers::default());
        cx.simulate_mouse_move(point(code.left(), code.top() - px(180.)), MouseButton::Left, gpui::Modifiers::default());
        cx.simulate_mouse_up(start, MouseButton::Left, gpui::Modifiers::default());
        cx.simulate_keystrokes("ctrl-c");
        cx.update(|_, cx| {
            assert_eq!(cx.read_from_clipboard().and_then(|item| item.text()).as_deref(),
                Some("Heading\nBody\n"));
        });
        view.read_with(cx, |root, _| assert!(root.composer.draft.is_empty()));
    }

    #[gpui::test]
    fn ime_replaces_a_reversed_selection_and_leaves_caret_at_commit(cx: &mut TestAppContext) {
        let (view, cx) = cx.add_window_view(|_, _| {
            let mut root = RootView::with_sessions(Vec::new());
            root.composer.set_draft("a🙂z");
            root
        });
        cx.update(|window, cx| window.draw(cx).clear());
        cx.simulate_keystrokes("left shift-left");
        let mut input = ElementInputHandler::new(Bounds::default(), view.clone());
        cx.update(|window, cx| {
            let selection = input.selected_text_range(false, window, cx).unwrap();
            assert_eq!(selection.range, 1..3);
            assert!(selection.reversed);
            input.replace_and_mark_text_in_range(None, "に", Some(1..1), window, cx);
            assert_eq!(input.marked_text_range(window, cx), Some(1..2));
            input.replace_text_in_range(None, "日本", window, cx);
            assert_eq!(input.selected_text_range(false, window, cx).unwrap().range, 3..3);
            assert!(input.marked_text_range(window, cx).is_none());
            let mut actual = None;
            assert_eq!(input.text_for_range(0..4, &mut actual, window, cx).as_deref(), Some("a日本z"));
        });
        cx.simulate_keystrokes("b");
        view.read_with(cx, |root, _| assert_eq!(root.composer.draft, "a日本bz"));
        cx.update(|window, cx| {
            input.replace_text_in_range(Some(1..4), "🙂", window, cx);
            assert_eq!(input.selected_text_range(false, window, cx).unwrap().range, 3..3);
        });
        cx.simulate_keystrokes("ctrl-a");
        cx.update(|window, cx| {
            input.replace_text_in_range(None, "再", window, cx);
        });
        view.read_with(cx, |root, _| assert_eq!(root.composer.draft, "再"));
    }

    #[gpui::test]
    fn text_size_scales_sidebar_and_composer_ime(cx: &mut TestAppContext) {
        use hisyocode_core::{session::TurnStatus, ui_prefs::TextSize};

        let (view, cx) = cx.add_window_view(|_, _| {
            let session = super::super::tests::session("text-size", "会話", TurnStatus::Running);
            let mut root = RootView::with_sessions(vec![session]);
            root.list.select(0);
            root.fill.prefs.text_size = TextSize::Standard;
            root.fill.sidebar.width = 180;
            root.composer.set_draft("1 行目\n2 行目");
            root.focus = Focus::Composer;
            root
        });
        cx.simulate_resize(size(px(720.), px(480.)));
        let draw = |cx: &mut gpui::VisualTestContext| cx.update(|window, cx| window.draw(cx).clear());
        let measure = |cx: &mut gpui::VisualTestContext| {
            let mut input = ElementInputHandler::new(Bounds::default(), view.clone());
            cx.update(|window, cx| {
                input.replace_and_mark_text_in_range(None, "変換中", None, window, cx);
                assert!(input.marked_text_range(window, cx).is_some());
                window.draw(cx).clear();
            });
            let row = cx.debug_bounds("thread-codex/text-size").unwrap();
            let label = cx.debug_bounds("thread-title-codex/text-size").unwrap();
            assert!(row.top() <= label.top() && label.bottom() <= row.bottom(), "{row:?} {label:?}");
            assert!(row.left() <= label.left() && label.right() <= row.right());
            let composer = cx.debug_bounds("composer").unwrap();
            let send = cx.debug_bounds("composer-send").unwrap();
            let line_height = view.read_with(cx, |root, _| {
                let painted = root.text_input.painted.as_ref().unwrap();
                assert_eq!(painted.field, InputField::Composer);
                assert!(painted.text.contains("変換中"));
                let text = painted.layout.bounds();
                let viewport = root.text_input.composer_scroll.bounds();
                assert!(viewport.top() <= text.top() && text.bottom() <= viewport.bottom() + px(0.5));
                assert!(composer.top() <= viewport.top() && viewport.bottom() <= send.top());
                assert!(send.right() <= composer.right() && send.bottom() <= composer.bottom());
                painted.layout.line_height()
            });
            cx.update(|window, cx| input.replace_text_in_range(None, "", window, cx));
            (label.size.height, line_height)
        };

        draw(cx);
        let (label_height, input_height) = measure(cx);
        view.update(cx, |root, cx| {
            root.dispatch("settings.open").unwrap();
            cx.notify();
        });
        draw(cx);
        let small_button = cx.debug_bounds("settings-text-size-small").unwrap();
        cx.simulate_click(small_button.center(), gpui::Modifiers::default());
        view.update(cx, |root, cx| {
            assert_eq!(root.fill.prefs.text_size, TextSize::Small);
            root.dispatch("settings.close").unwrap();
            cx.notify();
        });
        draw(cx);
        let small = measure(cx);

        view.update(cx, |root, cx| {
            for expected in [TextSize::Standard, TextSize::Large] {
                root.dispatch("palette.open").unwrap();
                root.type_text("文字の大きさを切り替え");
                let items = crate::palette::collect_with(
                    &root.palette.query, &root.list.sessions, root.sidebar.now_ms, None, |_| None,
                );
                assert_eq!(items.first().unwrap().id, "settings.cycleTextSize");
                assert!(root.palette.apply(root.palette.generation, items));
                root.handle_key("enter").unwrap();
                assert_eq!(root.fill.prefs.text_size, expected);
            }
            cx.notify();
        });
        draw(cx);
        let large = measure(cx);

        for ((label, input), factor) in [(small, 0.9), (large, 1.1)] {
            assert!((label - label_height * factor).abs() <= px(1.), "label height {label:?}");
            assert!((input - input_height * factor).abs() <= px(0.5), "input line height {input:?}");
        }
        assert!(small.0 < label_height && label_height < large.0);
    }

    #[gpui::test]
    fn ime_marks_updates_and_commits_without_sending(cx: &mut TestAppContext) {
        let (view, cx) = cx.add_window_view(|_, _| {
            let session = super::super::tests::session("ime", "IME", hisyocode_core::session::TurnStatus::Running);
            let mut root = RootView::with_sessions(vec![session]);
            root.list.select(0);
            root.composer.set_draft("🙂 ");
            root.focus = Focus::Composer;
            root
        });
        cx.update(|window, _| window.activate_window());
        cx.run_until_parked();
        cx.update(|window, cx| window.draw(cx).clear());
        let bounds = view.read_with(cx, |root, _| {
            root.text_input.painted.as_ref().unwrap().layout.bounds()
        });
        let mut input = ElementInputHandler::new(bounds, view.clone());
        cx.update(|window, cx| {
            input.replace_and_mark_text_in_range(None, "に🙂ほん", Some(3..3), window, cx);
            assert_eq!(input.marked_text_range(window, cx), Some(3..8));
            assert_eq!(
                input.selected_text_range(false, window, cx).unwrap().range,
                6..6
            );
            let mut actual = None;
            assert_eq!(
                input
                    .text_for_range(4..6, &mut actual, window, cx)
                    .as_deref(),
                Some("🙂")
            );
            assert_eq!(actual, Some(4..6));
            input.replace_and_mark_text_in_range(None, "日本", None, window, cx);
            assert_eq!(input.marked_text_range(window, cx), Some(3..5));
            let before = input.bounds_for_range(3..3, window, cx).unwrap();
            let caret = input.bounds_for_range(5..5, window, cx).unwrap();
            assert!(caret.left() > before.left());
        });
        cx.update(|window, cx| window.draw(cx).clear());
        cx.update(|window, cx| {
            let before = input.bounds_for_range(3..3, window, cx).unwrap();
            let caret = input.bounds_for_range(5..5, window, cx).unwrap();
            assert!(caret.left() > before.left());
            assert_eq!(caret.top(), before.top());
        });

        cx.simulate_keystrokes("left up enter ctrl-enter");
        view.read_with(cx, |root, _| {
            assert!(root.is_composing());
            assert_eq!(root.composer.draft, "🙂 ");
            assert!(root.last_error.is_none());
        });
        cx.update(|window, cx| {
            input.replace_text_in_range(None, "日本語", window, cx);
            assert_eq!(input.marked_text_range(window, cx), None);
        });
        cx.simulate_keystrokes("enter");
        cx.simulate_event(gpui::KeyUpEvent {
            keystroke: gpui::Keystroke::parse("enter").unwrap(),
        });
        assert_eq!(
            view.read_with(cx, |root, _| root.composer.draft.clone()),
            "🙂 日本語"
        );
        view.read_with(cx, |root, _| {
            assert!(!root.is_fresh_thread());
            assert!(root.last_error.is_none());
            assert!(root.queue.threads.is_empty());
        });
        cx.simulate_keystrokes("shift-enter");
        assert_eq!(view.read_with(cx, |root, _| root.composer.draft.clone()), "🙂 日本語\n");
        cx.simulate_keystrokes("enter");
        view.read_with(cx, |root, _| {
            assert_eq!(root.queue_items().len(), 1);
            assert_eq!(root.queue_items()[0].text, "🙂 日本語");
        });
    }

    #[gpui::test]
    fn multiline_composer_keeps_the_caret_inside_the_viewport(cx: &mut TestAppContext) {
        let (view, cx) = cx.add_window_view(|_, _| RootView::with_sessions(Vec::new()));
        cx.simulate_resize(gpui::size(px(960.), px(480.)));
        cx.update(|window, _| window.activate_window());
        cx.run_until_parked();
        let check_caret = |cx: &mut gpui::VisualTestContext| {
            cx.run_until_parked();
            cx.update(|window, cx| window.draw(cx).clear());
            view.read_with(cx, |root, _| {
                let caret = root.text_input.painted.as_ref().unwrap().caret_bounds.unwrap();
                let scroll = &root.text_input.composer_scroll;
                let viewport = scroll.bounds();
                // GPUI rounds element bounds to pixels while shaped line heights are fractional.
                assert!(caret.top() >= viewport.top() - px(0.5), "{caret:?} above {viewport:?}");
                assert!(caret.bottom() <= viewport.bottom() + px(0.5), "{caret:?} below {viewport:?}");
                scroll.offset().y
            })
        };
        for _ in 0..12 {
            cx.simulate_keystrokes("a shift-enter");
            check_caret(cx);
        }
        assert!(check_caret(cx) < px(0.));
        for _ in 0..12 {
            cx.simulate_keystrokes("up");
            check_caret(cx);
        }
        assert_eq!(check_caret(cx), px(0.));
        for _ in 0..12 {
            cx.simulate_keystrokes("down");
            check_caret(cx);
        }
        assert!(check_caret(cx) < px(0.));

        cx.update(|_, cx| cx.write_to_clipboard(ClipboardItem::new_string("貼り付け\n".repeat(5))));
        cx.simulate_keystrokes("ctrl-v");
        assert!(view.read_with(cx, |root, _| root.composer.draft.ends_with("貼り付け\n")));
        let pasted = check_caret(cx);
        cx.update(|window, cx| {
            let mut input = ElementInputHandler::new(Bounds::default(), view.clone());
            input.replace_and_mark_text_in_range(None, "に", None, window, cx);
            input.replace_text_in_range(None, "日本語\n確定", window, cx);
        });
        assert!(view.read_with(cx, |root, _| root.composer.draft.ends_with("日本語\n確定")));
        assert!(check_caret(cx) < pasted);
    }

    #[gpui::test]
    fn long_paste_becomes_an_attachment_and_shift_paste_keeps_the_text(cx: &mut TestAppContext) {
        let home = std::env::temp_dir().join(format!("hisyocode-long-paste-{}", std::process::id()));
        let base = home.clone();
        let (view, cx) = cx.add_window_view(move |_, _| {
            let mut root = RootView::with_sessions(Vec::new());
            root.term_base = Some(base);
            root.focus = Focus::Composer;
            root
        });
        cx.update(|window, _| window.activate_window());
        let long = "長い行\n".repeat(60);
        cx.update(|_, cx| cx.write_to_clipboard(ClipboardItem::new_string(long.clone())));
        cx.simulate_keystrokes("ctrl-v");
        cx.run_until_parked();
        view.read_with(cx, |root, _| {
            assert_eq!(root.composer.draft, "");
            let [item] = root.composer.attachments.as_slice() else { panic!("{:?}", root.composer.attachments) };
            assert_eq!(std::fs::read_to_string(&item.path).unwrap(), long);
        });
        cx.simulate_keystrokes("ctrl-shift-v");
        view.read_with(cx, |root, _| assert_eq!(root.composer.draft, long));
        let _ = std::fs::remove_dir_all(&home);
    }

    #[gpui::test]
    fn composer_navigation_paints_the_caret_after_ime_commit(cx: &mut TestAppContext) {
        #[derive(Clone, Copy)]
        enum Commit { Insert, Replace, Unmark }

        let (view, cx) = cx.add_window_view(|_, _| RootView::with_sessions(Vec::new()));
        cx.update(|window, _| window.activate_window());
        cx.run_until_parked();
        let mut input = ElementInputHandler::new(Bounds::default(), view.clone());
        let cases = [Commit::Insert, Commit::Replace, Commit::Unmark].into_iter()
            .flat_map(|commit| [(commit, false), (commit, true)]);
        for (commit, trailing_enter) in cases {
            cx.update(|window, cx| {
                view.update(cx, |root, cx| {
                    root.composer.set_draft("甲乙\n丙丁");
                    cx.notify();
                });
                window.draw(cx).clear();
                let marked = if matches!(commit, Commit::Unmark) { "日本" } else { "に" };
                input.replace_and_mark_text_in_range(None, marked, None, window, cx);
                assert!(input.marked_text_range(window, cx).is_some());
                match commit {
                    Commit::Insert => input.replace_text_in_range(None, "日本", window, cx),
                    Commit::Replace => input.replace_text_in_range(Some(5..6), "日本", window, cx),
                    Commit::Unmark => input.unmark_text(window, cx),
                }
                assert!(input.marked_text_range(window, cx).is_none());
                // The native end notification can follow the result or be the last event.
                input.replace_text_in_range(None, "", window, cx);
            });
            if trailing_enter {
                cx.simulate_keystrokes("enter");
            }

            let check_caret = |cx: &mut gpui::VisualTestContext, utf16: usize| {
                cx.update(|window, cx| window.draw(cx).clear());
                view.read_with(cx, |root, _| {
                    assert_eq!(root.composer.draft, "甲乙\n丙丁日本");
                    let painted = root.text_input.painted.as_ref().unwrap();
                    let byte = byte_offset(&root.composer.draft, utf16);
                    let expected = painted.rows.position(byte.into()).unwrap();
                    let caret = painted.caret_bounds.unwrap();
                    assert_eq!(caret.origin, expected);
                    assert_eq!(root.current_input(InputField::Composer).1.range(), byte..byte);
                    caret.origin
                })
            };
            let committed = check_caret(cx, 7);
            cx.simulate_keystrokes("left");
            assert!(check_caret(cx, 6).x < committed.x);
            cx.simulate_keystrokes("right");
            assert_eq!(check_caret(cx, 7), committed);
            cx.simulate_keystrokes("home");
            let second_line = check_caret(cx, 3);
            cx.simulate_keystrokes("up");
            assert!(check_caret(cx, 0).y < second_line.y);
            cx.simulate_keystrokes("down");
            assert_eq!(check_caret(cx, 3), second_line);
            cx.simulate_keystrokes("end");
            assert_eq!(check_caret(cx, 7), committed);

            let click = view.read_with(cx, |root, _| {
                let rows = &root.text_input.painted.as_ref().unwrap().rows;
                rows.position("甲".len().into()).unwrap() + point(px(0.), rows.height / 2.)
            });
            cx.simulate_click(click, gpui::Modifiers::default());
            let clicked = check_caret(cx, 1);
            assert_eq!(clicked.x, click.x);
            assert!(clicked.y < committed.y);
        }
    }

    #[gpui::test]
    fn ime_end_restores_the_selection_and_click_uses_the_committed_layout(cx: &mut TestAppContext) {
        let (view, cx) = cx.add_window_view(|_, _| {
            let mut root = RootView::with_sessions(Vec::new());
            root.composer.set_draft("abcd");
            root
        });
        cx.update(|window, _| window.activate_window());
        cx.run_until_parked();
        cx.update(|window, cx| window.draw(cx).clear());
        cx.simulate_keystrokes("shift-left shift-left");
        let bounds = view.read_with(cx, |root, _| root.text_input.painted.as_ref().unwrap().layout.bounds());
        let mut input = ElementInputHandler::new(bounds, view.clone());
        cx.update(|window, cx| {
            input.replace_and_mark_text_in_range(None, "に", None, window, cx);
            input.replace_text_in_range(None, "", window, cx);
            input.replace_text_in_range(None, "", window, cx);
            assert!(input.marked_text_range(window, cx).is_none());
            let selection = input.selected_text_range(false, window, cx).unwrap();
            assert_eq!(selection.range, 2..4);
            assert!(selection.reversed);
        });
        view.read_with(cx, |root, _| assert_eq!(root.composer.draft, "abcd"));

        let position = cx.update(|window, cx| {
            input.replace_and_mark_text_in_range(None, "abcdefgh", None, window, cx);
            window.draw(cx).clear();
            input.replace_text_in_range(None, "日本語", window, cx);
            let caret = input.bounds_for_range(3..3, window, cx).unwrap();
            let position = caret.origin + point(px(0.), caret.size.height / 2.);
            view.read_with(cx, |root, _| {
                let painted = root.text_input.painted.as_ref().unwrap();
                assert_eq!(painted.text.as_ref(), "ababcdefgh");
                assert_ne!(painted.rows.hit(position, true).byte, "ab日".len());
            });
            view.update(cx, |root, cx| assert!(root.on_text_edit_key("up", window, cx)));
            assert_eq!(input.selected_text_range(false, window, cx).unwrap().range, 0..0);
            position
        });
        cx.simulate_click(position, gpui::Modifiers::default());
        cx.update(|window, cx| {
            assert_eq!(input.selected_text_range(false, window, cx).unwrap().range, 3..3);
            window.draw(cx).clear();
        });
        view.read_with(cx, |root, _| {
            let painted = root.text_input.painted.as_ref().unwrap();
            assert_eq!(painted.text.as_ref(), "ab日本語");
            assert_eq!(painted.caret_bounds.unwrap().origin, painted.rows.position("ab日".len().into()).unwrap());
        });
    }

    #[gpui::test]
    fn composer_arrows_recall_history_only_at_the_outer_rows(cx: &mut TestAppContext) {
        let draft = "最初\n中間\n最後";
        let (view, cx) = cx.add_window_view(|_, _| {
            let mut root = RootView::with_sessions(Vec::new());
            root.composer.set_draft("送信済み");
            root.composer.take_sent().unwrap();
            root.composer.set_draft(draft);
            root
        });
        cx.update(|window, cx| window.draw(cx).clear());
        let check = |cx: &gpui::VisualTestContext, text, byte| {
            view.read_with(cx, |root, _| {
                assert_eq!(root.composer.draft, text);
                assert_eq!(root.current_input(InputField::Composer).1.head.byte, byte);
            });
        };
        cx.simulate_keystrokes("ctrl-home down");
        check(cx, draft, "最初\n".len());
        cx.simulate_keystrokes("down");
        check(cx, draft, "最初\n中間\n".len());
        cx.simulate_keystrokes("up up shift-up");
        check(cx, draft, 0);
        cx.simulate_keystrokes("up");
        check(cx, "送信済み", "送信済み".len());
        cx.simulate_keystrokes("down");
        check(cx, draft, draft.len());
    }

    #[gpui::test]
    fn native_ascii_is_inserted_once_per_key(cx: &mut TestAppContext) {
        let (view, cx) = cx.add_window_view(|_, _| RootView::with_sessions(Vec::new()));
        cx.update(|window, cx| window.draw(cx).clear());
        cx.simulate_keystrokes("a b shift-c");
        view.read_with(cx, |root, _| {
            assert_eq!(root.focus, Focus::Composer);
            assert_eq!(root.composer.draft, "abC");
        });
    }

    #[gpui::test]
    fn native_text_follows_the_focused_field(cx: &mut TestAppContext) {
        let (view, cx) = cx.add_window_view(|_, _| RootView::with_sessions(Vec::new()));
        for field in [
            InputField::Palette,
            InputField::Find,
            InputField::Model,
            InputField::ForkBranch,
            InputField::Folder,
        ] {
            cx.update(|window, cx| {
                view.update(cx, |root, cx| {
                    match field {
                        InputField::Palette => root.dispatch("palette.open").unwrap(),
                        InputField::Find => root.dispatch("find.open").unwrap(),
                        InputField::Model => root.open_model_picker(),
                        InputField::Folder => {
                            root.new_thread.open = true;
                            root.new_thread.cwd = "/existing".into();
                            root.open_folder_picker();
                        }
                        InputField::ForkBranch => {
                            root.fork_dialog = Some(super::super::ForkDialog {
                                use_worktree: true, branch: String::new(), git_available: true,
                                current_branch: Some("main".into()), base_branch: Some("main".into()),
                                branches: vec!["main".into()],
                            });
                            root.focus = Focus::ForkBranch;
                            root.ensure_focus(cx).focus(window);
                        }
                        _ => unreachable!(),
                    }
                    cx.notify();
                });
                crate::ui_diagnostics::draw_for_bounds(window, cx);
            });
            cx.simulate_keystrokes("x");
            view.read_with(cx, |root, _| {
                assert_eq!(root.committed_input(field), "x");
                assert!(root.composer.draft.is_empty());
            });
            if field == InputField::ForkBranch {
                view.update(cx, |root, _| root.fork_dialog = None);
            }
        }
        let mut input = ElementInputHandler::new(Bounds::default(), view.clone());
        cx.update(|window, cx| {
            input.replace_and_mark_text_in_range(None, "横浜", None, window, cx);
            input.unmark_text(window, cx);
            assert_eq!(input.marked_text_range(window, cx), None);
        });
        assert_eq!(
            view.read_with(cx, |root, _| root.picker.query.clone()),
            "x横浜"
        );
    }

    #[test]
    fn composition_highlights_separates_selected_clause() {
        let value = Composition {
            field: InputField::Composer,
            text: "あいうえお".into(),
            marked: 3..12,
            selection: 6..9,
        };
        let theme = Theme::DARK;
        let hl = composition_highlights(&value, theme, rgb(theme.fg[0]));
        assert_eq!(hl.len(), 3);
        assert_eq!(hl[0].0, 3..6);
        assert!(hl[0].1.background_color.is_none());
        assert_eq!(hl[0].1.underline.as_ref().unwrap().thickness, px(1.));
        assert_eq!(hl[1].0, 6..9);
        assert!(hl[1].1.background_color.is_some());
        assert_eq!(hl[1].1.underline.as_ref().unwrap().thickness, px(2.));
        assert_eq!(hl[2].0, 9..12);
        assert!(hl[2].1.background_color.is_none());
        assert_eq!(hl[2].1.underline.as_ref().unwrap().thickness, px(1.));
    }

    #[test]
    fn composer_markdown_keeps_ime_underlines_and_selected_clause_color() {
        let value = Composition {
            field: InputField::Composer,
            text: "`日本語`".into(),
            marked: 1..10,
            selection: 4..7,
        };
        let theme = Theme::DARK;
        let markdown = composer_markdown::highlights(&value.text);
        let ime = composition_highlights(&value, theme, rgb(theme.fg[0]));
        let runs = composer_markdown::text_runs(
            value.text.len(), &TextStyle::default(), theme, &markdown, &ime,
        );
        assert_eq!(runs.iter().map(|run| run.len).collect::<Vec<_>>(), [1, 3, 3, 3, 1]);
        for (run, (_, ime)) in runs[1..4].iter().zip(ime) {
            assert_eq!(run.font.family, crate::theme::font_mono());
            assert_eq!(run.underline, ime.underline);
            assert_eq!(run.background_color, ime.background_color.or(Some(rgb(theme.log).into())));
        }
        assert_eq!(runs[0].color, rgb(theme.fg[2]).into());
    }

    #[gpui::test]
    fn composer_markdown_toggle_preserves_selection_and_sent_source(cx: &mut TestAppContext) {
        let source = "**太字** と `code`";
        let clock = cx.executor();
        let (view, cx) = cx.add_window_view(|_, _| {
            let mut root = RootView::with_sessions(Vec::new());
            root.fill.prefs.composer_wysiwyg = true;
            root.composer.set_draft(source);
            root
        });
        cx.simulate_resize(size(px(970.), px(560.)));
        let draw = |cx: &mut gpui::VisualTestContext| cx.update(|window, cx| window.draw(cx).clear());
        draw(cx);
        cx.simulate_keystrokes("ctrl-home shift-right shift-right");
        draw(cx);
        let selected = view.read_with(cx, |root, _| {
            let painted = root.text_input.painted.as_ref().unwrap();
            assert!(painted.markdown_theme.is_some());
            assert_eq!(painted.text, source);
            root.current_input(InputField::Composer).1.range()
        });
        assert_eq!(selected, 0..2);

        let check_mode = |cx: &mut gpui::VisualTestContext, enabled| {
            view.read_with(cx, |root, _| {
                assert_eq!(root.fill.prefs.composer_wysiwyg, enabled);
                let painted = root.text_input.painted.as_ref().unwrap();
                assert_eq!(painted.markdown_theme.is_some(), enabled);
                assert_eq!(painted.text, source);
                assert_eq!(root.current_input(InputField::Composer).1.range(), selected);
                assert_eq!(root.composer.message().unwrap(), source);
                let toast = root.sidebar.visible_toast().unwrap();
                assert_eq!(toast.message, if enabled {
                    "入力欄の書式表示をオンにしました"
                } else {
                    "入力欄の書式表示をオフにしました"
                });
                assert!(!toast.undoable);
            });
            assert!(cx.debug_bounds("undo-toast").is_some());
        };
        for enabled in [false, true] {
            let trigger = cx.debug_bounds("composer-actions").unwrap();
            cx.simulate_click(trigger.center(), gpui::Modifiers::default());
            draw(cx);
            let row = cx.debug_bounds("composer.toggleWysiwyg").unwrap();
            cx.simulate_click(row.center(), gpui::Modifiers::default());
            draw(cx);
            check_mode(cx, enabled);
        }
        for enabled in [false, true] {
            view.update(cx, |root, cx| {
                root.dispatch("palette.open").unwrap();
                root.palette.edit_query("入力欄の書式表示を切り替え".into());
                cx.notify();
            });
            draw(cx);
            cx.run_until_parked();
            clock.advance_clock(Duration::from_millis(40));
            cx.run_until_parked();
            view.read_with(cx, |root, _| {
                assert_eq!(root.palette.selected_item().unwrap().id, "composer.toggleWysiwyg");
            });
            cx.simulate_keystrokes("enter");
            draw(cx);
            check_mode(cx, enabled);
        }
        view.update(cx, |root, _| assert_eq!(root.composer.take_sent().unwrap(), source));
    }

    #[cfg(not(target_os = "macos"))]
    #[gpui::test]
    fn ime_question_mark_commit_swallows_a_keydown_delayed_past_keyup(cx: &mut TestAppContext) {
        let (view, cx) = cx.add_window_view(|_, _| {
            let session = super::super::tests::session("ime-question", "IME", hisyocode_core::session::TurnStatus::Running);
            let mut root = RootView::with_sessions(vec![session]);
            root.list.select(0);
            root
        });
        cx.update(|window, _| window.activate_window());
        cx.run_until_parked();
        cx.update(|window, cx| window.draw(cx).clear());
        let mut input = ElementInputHandler::new(Bounds::default(), view.clone());
        let enter_up = gpui::KeyUpEvent { keystroke: gpui::Keystroke::parse("enter").unwrap() };
        cx.update(|window, cx| {
            input.replace_and_mark_text_in_range(None, "？", None, window, cx);
        });
        // 予測候補が開き、最初の Enter で閉じる。IME が処理するので押下は届かない。
        cx.simulate_event(enter_up.clone());
        view.read_with(cx, |root, _| {
            assert!(root.is_composing());
            assert!(root.composer.draft.is_empty());
            assert!(root.queue_items().is_empty());
        });
        // 二度目の Enter で確定し、解放と遅れて届く押下を順に渡す。
        cx.update(|window, cx| {
            input.replace_text_in_range(None, "？", window, cx);
            input.replace_text_in_range(None, "", window, cx);
            assert!(input.marked_text_range(window, cx).is_none());
        });
        cx.simulate_event(enter_up);
        cx.executor().advance_clock(Duration::from_millis(300));
        cx.simulate_keystrokes("enter");
        view.read_with(cx, |root, _| {
            assert_eq!(root.composer.draft, "？");
            assert!(root.queue_items().is_empty());
        });
        cx.simulate_keystrokes("enter");
        view.read_with(cx, |root, _| {
            assert!(root.composer.draft.is_empty());
            assert_eq!(root.queue_items().len(), 1);
            assert_eq!(root.queue_items()[0].text, "？");
        });
    }

    #[cfg(target_os = "macos")]
    #[gpui::test]
    fn mac_ime_commit_guards_only_the_keydown_of_the_commit(cx: &mut TestAppContext) {
        let (view, cx) = cx.add_window_view(|_, _| {
            let session = super::super::tests::session("ime-mac", "IME", hisyocode_core::session::TurnStatus::Running);
            let mut root = RootView::with_sessions(vec![session]);
            root.list.select(0);
            root
        });
        cx.update(|window, _| window.activate_window());
        cx.run_until_parked();
        let mut input = ElementInputHandler::new(Bounds::default(), view.clone());
        // IME が確定の押下をアプリへ渡す場合は、同じイベントで届く押下だけを止める。
        cx.update(|window, cx| {
            window.draw(cx).clear();
            input.replace_and_mark_text_in_range(None, "にほん", None, window, cx);
            input.replace_text_in_range(None, "日本", window, cx);
        });
        cx.simulate_keystrokes("enter");
        view.read_with(cx, |root, _| {
            assert_eq!(root.composer.draft, "日本");
            assert!(root.queue_items().is_empty());
        });
        // 確定の押下を IME が処理した場合、あとから押した Enter はそのまま送る。
        cx.update(|window, cx| {
            window.draw(cx).clear();
            input.replace_and_mark_text_in_range(None, "ご", None, window, cx);
            input.replace_text_in_range(None, "語", window, cx);
        });
        cx.executor().advance_clock(Duration::from_millis(200));
        cx.simulate_keystrokes("enter");
        view.read_with(cx, |root, _| {
            assert!(root.composer.draft.is_empty());
            assert_eq!(root.queue_items().len(), 1);
            assert_eq!(root.queue_items()[0].text, "日本語");
        });
    }

    #[gpui::test]
    fn candidate_click_commit_guards_at_most_one_keydown(cx: &mut TestAppContext) {
        let (view, cx) = cx.add_window_view(|_, _| {
            let session = super::super::tests::session("ime-candidate", "IME", hisyocode_core::session::TurnStatus::Running);
            let mut root = RootView::with_sessions(vec![session]);
            root.list.select(0);
            root
        });
        cx.update(|window, _| window.activate_window());
        cx.run_until_parked();
        let mut input = ElementInputHandler::new(Bounds::default(), view.clone());
        for (index, preceding_key) in [None, Some("left")].into_iter().enumerate() {
            cx.update(|window, cx| {
                window.draw(cx).clear();
                // 候補のクリックは IME ウィンドウ内で処理され、アプリには確定だけが届く。
                input.replace_and_mark_text_in_range(None, "にほん", None, window, cx);
                input.replace_text_in_range(None, "日本", window, cx);
            });
            if let Some(key) = preceding_key {
                cx.simulate_keystrokes(key);
            } else {
                cx.simulate_keystrokes("enter");
                view.read_with(cx, |root, _| {
                    assert_eq!(root.composer.draft, "日本");
                    assert!(root.queue_items().is_empty());
                });
            }
            cx.simulate_keystrokes("enter");
            view.read_with(cx, |root, _| {
                assert!(root.composer.draft.is_empty());
                assert_eq!(root.queue_items().len(), index + 1);
                assert_eq!(root.queue_items()[index].text, "日本");
            });
        }
    }

    #[gpui::test]
    fn ime_commit_guard_clears_when_focus_leaves_the_composer(cx: &mut TestAppContext) {
        let (view, cx) = cx.add_window_view(|_, _| RootView::with_sessions(Vec::new()));
        cx.update(|window, _| window.activate_window());
        cx.run_until_parked();
        let mut input = ElementInputHandler::new(Bounds::default(), view.clone());
        cx.update(|window, cx| {
            view.update(cx, |root, _| root.focus = Focus::List);
            window.draw(cx).clear();
            input.replace_and_mark_text_in_range(None, "仮", None, window, cx);
            input.replace_text_in_range(None, "仮", window, cx);
            window.draw(cx).clear();
            view.read_with(cx, |root, _| {
                assert_eq!(root.focus, Focus::Composer);
                assert!(root.recent_composition_end(InputField::Composer));
            });
            view.update(cx, |root, _| root.focus = Focus::List);
            window.draw(cx).clear();
            view.update(cx, |root, _| root.focus = Focus::Composer);
            window.draw(cx).clear();
            assert!(!view.update(cx, |root, cx| root.ime_commit_key("enter", cx)));
        });
    }

    #[gpui::test]
    fn ime_cancel_guards_trailing_escape_and_range_empty_deletes_range(cx: &mut TestAppContext) {
        let (view, cx) = cx.add_window_view(|_, _| {
            let mut root = RootView::with_sessions(Vec::new());
            root.composer.set_draft("abcd");
            root
        });
        cx.update(|window, _| window.activate_window());
        cx.run_until_parked();
        cx.update(|window, cx| window.draw(cx).clear());
        let mut input = ElementInputHandler::new(Bounds::default(), view.clone());
        cx.update(|window, cx| {
            input.replace_and_mark_text_in_range(None, "仮", None, window, cx);
            input.replace_text_in_range(None, "", window, cx);
            assert!(input.marked_text_range(window, cx).is_none());
        });
        cx.update(|_, cx| {
            assert!(!view.update(cx, |root, cx| root.ime_commit_key("shift", cx)));
            assert!(view.update(cx, |root, cx| root.ime_commit_key("escape", cx)));
        });
        cx.update(|window, cx| {
            input.replace_and_mark_text_in_range(Some(1..3), "", None, window, cx);
            assert!(input.marked_text_range(window, cx).is_none());
        });
        view.read_with(cx, |root, _| assert_eq!(root.composer.draft, "ad"));
    }

    #[gpui::test]
    fn text_undo_and_redo_fall_back_to_thread_undo_when_empty(cx: &mut TestAppContext) {
        let (view, cx) = cx.add_window_view(|_, _| {
            let mut root = RootView::with_sessions(Vec::new());
            root.composer.set_draft("");
            root
        });
        cx.update(|window, cx| window.draw(cx).clear());
        cx.update(|window, cx| {
            assert!(!view.update(cx, |root, cx| root.on_text_edit_key("ctrl-z", window, cx)));
        });
        cx.simulate_keystrokes("a b c backspace");
        view.read_with(cx, |root, _| assert_eq!(root.composer.draft, "ab"));
        cx.simulate_keystrokes("ctrl-z");
        view.read_with(cx, |root, _| assert_eq!(root.composer.draft, "abc"));
        cx.simulate_keystrokes("ctrl-z");
        view.read_with(cx, |root, _| assert_eq!(root.composer.draft, "ab"));
        cx.simulate_keystrokes("ctrl-shift-z");
        view.read_with(cx, |root, _| assert_eq!(root.composer.draft, "abc"));
        cx.update(|window, cx| {
            view.update(cx, |root, _| {
                let _ = root.composer.take_sent();
            });
            assert!(!view.update(cx, |root, cx| root.on_text_edit_key("ctrl-z", window, cx)));
            assert!(view.update(cx, |root, cx| root.on_text_edit_key("ctrl-shift-z", window, cx)));
        });
    }
}
