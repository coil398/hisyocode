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

mod composer_markdown;

mod edit;
mod ime;
mod keys_mouse;
mod selection;

use ime::{CARET_INTERVAL, TEXT_HISTORY_LIMIT, native_ime_edit};
#[cfg(any(windows, test))]
use ime::{ComposerImeState, ime_text_profile};
#[cfg(test)]
use ime::{IME_DISPATCH, ImeDispatch, ImeDispatchGuard};
#[cfg(windows)]
use ime::windows_ime;
use selection::{
    byte_range, next_char, paragraph_at, previous_char, replace_range, utf16_range, word_left, word_right,
    Caret, Composition, PaintedInput, ReadonlySelection, Selection, SelectionDrag, SelectionUnit,
    TextRows,
};
#[cfg(test)]
use selection::byte_offset;
pub(crate) use selection::{SelectableSpan, SelectableText, TextRegion};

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
    AgentMcp(crate::settings::agent_mcp_settings::Field),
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
    SessionGroupName,
    SessionGroupQuery,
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
    settings_filter_field_with_hint(input, id, committed, "モデルを絞り込む", cx)
}

pub(crate) fn settings_filter_field_with_hint(
    input: &TextInput,
    id: &str,
    committed: &str,
    hint: &str,
    cx: &mut Context<RootView>,
) -> Stateful<Div> {
    input_field_with_id(
        input,
        InputField::SettingsFilter,
        Some(id),
        Some(id),
        committed,
        hint,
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
    matches!(field, InputField::FinishArchiveKey | InputField::AgentMcp(crate::settings::agent_mcp_settings::Field::SecretValue))
}

#[test]
fn agent_mcp_secret_rendering_masks_every_byte() {
    let field = InputField::AgentMcp(crate::settings::agent_mcp_settings::Field::SecretValue);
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
                    let Some(focus) = root.focused_input_handle(window) else {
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

#[cfg(test)]
mod tests;
