//! GPUI の入力メソッドと各入力欄の確定済みテキストをつなぐ。

use std::ops::Range;
use std::time::Duration;

use gpui::prelude::*;
use gpui::{
    canvas, div, fill, px, rgb, size, Bounds, Context, Div, ElementInputHandler,
    EntityInputHandler, HighlightStyle, MouseButton, Pixels, Point, SharedString, StyledText, Task, TextLayout,
    TextStyle, UTF16Selection, UnderlineStyle, WhiteSpace, Window,
};

use super::{Focus, RootView, Theme};

const CARET_INTERVAL: Duration = Duration::from_millis(530);
#[cfg(any(windows, test))]
const IME_ENTER_GRACE: Duration = Duration::from_millis(80);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum InputField {
    Composer,
    Palette,
    SettingsSearch,
    SettingsFilter,
    HermesHost,
    HermesProfile,
    Find,
    Model,
    Folder,
    WorkspaceName,
    FileFilter,
    BrowserAddress,
    IssueSearch,
    Terminal,
}

struct Composition {
    field: InputField,
    text: String,
    marked: Range<usize>,
    selection: Range<usize>,
}

struct PaintedInput {
    field: InputField,
    text: SharedString,
    layout: TextLayout,
    style: TextStyle,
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

#[derive(Default)]
pub(crate) struct TextInput {
    composition: Option<Composition>,
    #[cfg(any(windows, test))]
    composition_ended: Option<(InputField, std::time::Instant)>,
    painted: Option<PaintedInput>,
    caret: CaretBlink,
    caret_timer: Option<Task<()>>,
}

pub(crate) fn input_field(
    input: &TextInput,
    field: InputField,
    committed: &str,
    hint: &str,
    cx: &mut Context<RootView>,
) -> Div {
    let composition = input
        .composition
        .as_ref()
        .filter(|value| value.field == field);
    let visible = composition.map_or(committed, |value| &value.text);
    let empty = visible.is_empty();
    let theme = Theme::current();
    let color = rgb(if empty { theme.fg[2] } else { theme.fg[0] });
    let visible = SharedString::from(visible.to_owned());
    let mut text = StyledText::new(if empty {
        hint.to_owned().into()
    } else {
        visible.clone()
    });
    if let Some(value) = composition {
        text = text.with_highlights([(
            value.marked.clone(),
            HighlightStyle {
                underline: Some(UnderlineStyle {
                    color: Some(color.into()),
                    thickness: px(1.),
                    wavy: false,
                }),
                ..Default::default()
            },
        )]);
    }
    let layout = text.layout().clone();
    let caret = composition.map_or(committed.len(), |value| value.selection.end);
    let entity = cx.entity();
    div()
        .relative()
        .min_w_0()
        .pr(px(2.))
        .cursor_text()
        .text_color(color)
        .when(
            !matches!(field, InputField::Composer | InputField::Terminal),
            |input| input.whitespace_nowrap().overflow_hidden(),
        )
        .on_mouse_down(MouseButton::Left, cx.listener(|root, _, _, cx| {
            root.reset_text_caret();
            cx.notify();
        }))
        .child(text)
        .child(
            canvas(
                |_, _, _| (),
                move |bounds, (), window, cx| {
                    let root = entity.read(cx);
                    let Some(focus) = root
                        .focus_handle
                        .as_ref()
                        .filter(|focus| focus.is_focused(window))
                    else {
                        return;
                    };
                    if root.input_target() != Some(field) {
                        return;
                    }
                    window.handle_input(
                        focus,
                        ElementInputHandler::new(bounds, entity.clone()),
                        cx,
                    );
                    if root.text_input.caret.visible(field, window.is_window_active()) {
                        let position = layout.position_for_index(caret)
                            .unwrap_or(bounds.origin);
                        window.paint_quad(fill(
                            Bounds::new(position, size(px(2.), layout.line_height())),
                            rgb(theme.accent),
                        ));
                    }
                    let style = window.text_style();
                    entity.update(cx, |root, _| {
                        root.text_input.painted = Some(PaintedInput {
                            field,
                            text: visible,
                            layout,
                            style,
                        });
                    });
                },
            )
            .absolute()
            .inset_0(),
        )
}

impl RootView {
    pub(super) fn input_target(&self) -> Option<InputField> {
        if self.palette.open {
            Some(InputField::Palette)
        } else if self.settings.open {
            if self.focus == Focus::LoginTerminal && self.active_login_terminal_ref().is_some() {
                Some(InputField::Terminal)
            } else if self.settings.focused_filter.is_some() {
                Some(InputField::SettingsFilter)
            } else if self.settings.search_focused {
                Some(InputField::SettingsSearch)
            } else {
                self.hermes.editing
            }
        } else if self.displaying_hermes() && !self.hermes.can_compose() {
            None
        } else if self.composer_menu.is_some() {
            self.picker_input_field()
        } else if self.workspace_editor.is_some() {
            Some(InputField::WorkspaceName)
        } else if self.find.open && self.focus == Focus::Find && !self.new_thread.open {
            Some(InputField::Find)
        } else if self.focus == Focus::IssueSearch {
            Some(InputField::IssueSearch)
        } else if self.focus == Focus::BrowserAddress {
            Some(InputField::BrowserAddress)
        } else if self.focus == Focus::FileFilter {
            Some(InputField::FileFilter)
        } else if self.focus == Focus::Files {
            None
        } else if (self.focus == Focus::Terminal && self.project_terminal_open())
            || (self.focus == Focus::LoginTerminal && self.active_login_terminal_ref().is_some()) {
            Some(InputField::Terminal)
        } else {
            Some(InputField::Composer)
        }
    }

    fn platform_input_target(&self, window: &Window) -> Option<InputField> {
        let focus = self.focus_handle.as_ref()?;
        if !focus.is_focused(window) {
            return None;
        }
        self.input_target()
    }

    pub(super) fn sync_text_input(&mut self, window: &Window, cx: &mut Context<Self>) {
        let target = self.platform_input_target(window);
        if self
            .text_input
            .composition
            .as_ref()
            .is_some_and(|value| Some(value.field) != target)
        {
            self.text_input.composition = None;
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
        if input.caret.sync(caret_target, window.is_window_active()) {
            input.caret_timer = None;
        }
        if input.caret.field.is_some() && input.caret_timer.is_none() {
            input.caret_timer = Some(cx.spawn(async move |view, cx| {
                cx.background_executor().timer(CARET_INTERVAL).await;
                let _ = view.update(cx, |root, cx| {
                    root.text_input.caret_timer = None;
                    root.text_input.caret.tick();
                    cx.notify();
                });
            }));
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
        #[cfg(any(windows, test))]
        {
            // GPUI maps VK_PROCESSKEY to the original key. The commit callback can
            // clear the marked range before that key reaches the window listener.
            let target = self.input_target();
            self.text_input.composition_ended.take().is_some_and(|(field, at)| {
                key == "enter" && target == Some(field)
                    && cx.background_executor().now().saturating_duration_since(at) < IME_ENTER_GRACE
            })
        }
        #[cfg(not(any(windows, test)))]
        {
            let _ = (key, cx);
            false
        }
    }

    pub(super) fn ime_key_up(&mut self) {
        #[cfg(any(windows, test))]
        {
            self.text_input.composition_ended = None;
        }
    }

    fn note_composition_end(&mut self, field: InputField, cx: &Context<Self>) {
        #[cfg(any(windows, test))]
        {
            self.text_input.composition_ended = Some((field, cx.background_executor().now()));
        }
        #[cfg(not(any(windows, test)))]
        let _ = (field, cx);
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
            InputField::Palette => &self.palette.query,
            InputField::SettingsSearch => &self.settings.query,
            InputField::SettingsFilter => self.settings.filter_text(),
            InputField::HermesHost => &self.hermes.host,
            InputField::HermesProfile => &self.hermes.profile,
            InputField::Find => &self.find.query,
            InputField::FileFilter => self.project_file_query(),
            InputField::IssueSearch => &self.github.search,
            InputField::BrowserAddress => &self.right_panel.address,
            InputField::Folder | InputField::Model => &self.picker.query,
            InputField::WorkspaceName => self.workspace_editor.as_ref().map_or("", |editor| editor.draft.name.as_str()),
            InputField::Terminal => "",
        }
    }

    fn current_input(&self, field: InputField) -> (&str, Range<usize>, Option<Range<usize>>) {
        if let Some(value) = self.composition_for(Some(field)) {
            return (
                &value.text,
                value.selection.clone(),
                Some(value.marked.clone()),
            );
        }
        let text = self.committed_input(field);
        let all =
            (matches!(field, InputField::Folder | InputField::Model) && self.picker.selected_all)
                || (field == InputField::WorkspaceName && self.workspace_editor.as_ref().is_some_and(|editor| editor.selected_name));
        (
            text,
            if all {
                0..text.len()
            } else {
                text.len()..text.len()
            },
            None,
        )
    }

    fn edit_input(
        &self,
        field: InputField,
        utf16: Option<Range<usize>>,
        text: &str,
    ) -> (String, usize) {
        let (current, selected, marked) = self.current_input(field);
        let range = utf16
            .map(|range| byte_range(current, range))
            .or(marked)
            .unwrap_or(selected);
        let start = range.start;
        let mut value = current.to_owned();
        value.replace_range(range, text);
        (value, start)
    }

    pub fn type_text(&mut self, text: &str) {
        if let Some(field) = self.input_target() {
            let (value, _) = self.edit_input(field, None, text);
            self.commit_input(field, value);
        }
    }

    fn commit_input(&mut self, field: InputField, text: String) {
        self.reset_text_caret();
        self.text_input.composition = None;
        match field {
            InputField::Composer => {
                self.composer.set_draft(text);
                self.focus = Focus::Composer;
            }
            InputField::Palette => {
                self.palette.set_query(
                    text,
                    &self.list.sessions,
                    self.sidebar.now_ms,
                    Some(&self.sidebar.store),
                );
                self.palette_scroll.scroll_to_item(0);
            }
            InputField::SettingsSearch => self.settings.set_query(text),
            InputField::SettingsFilter => self.settings.set_filter_text(text),
            InputField::HermesHost => self.hermes.host = text,
            InputField::HermesProfile => self.hermes.profile = text,
            InputField::Find => self.find.set_query(text, self.list.selected_session()),
            InputField::FileFilter => self.set_project_file_query(text),
            InputField::BrowserAddress => self.right_panel.address = text,
            InputField::IssueSearch => self.github.search = text,
            InputField::Folder | InputField::Model => self.set_picker_query(text),
            InputField::WorkspaceName => {
                if let Some(editor) = &mut self.workspace_editor {
                    editor.draft.name = text;
                    editor.selected_name = false;
                }
            }
            InputField::Terminal if !text.is_empty() => {
                self.write_terminal_input(text.as_bytes());
            }
            InputField::Terminal => {}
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
        let (text, _, _) = self.current_input(self.platform_input_target(window)?);
        let bytes = byte_range(text, range);
        *actual = Some(utf16_range(text, bytes.clone()));
        Some(text[bytes].to_owned())
    }

    fn selected_text_range(
        &mut self,
        _: bool,
        window: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<UTF16Selection> {
        let (text, selection, _) = self.current_input(self.platform_input_target(window)?);
        Some(UTF16Selection {
            range: utf16_range(text, selection),
            reversed: false,
        })
    }

    fn marked_text_range(
        &self,
        window: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<Range<usize>> {
        let value = self.composition_for(self.platform_input_target(window))?;
        Some(utf16_range(&value.text, value.marked.clone()))
    }

    fn unmark_text(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let target = self.platform_input_target(window);
        if let Some(value) = self
            .text_input
            .composition
            .take()
            .filter(|value| Some(value.field) == target)
        {
            self.note_composition_end(value.field, cx);
            self.commit_input(value.field, value.text);
            cx.notify();
        }
    }

    fn replace_text_in_range(
        &mut self,
        range: Option<Range<usize>>,
        text: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(field) = self.platform_input_target(window) {
            let composition = self.composition_for(Some(field));
            // A platform can clear preedit with an empty replacement.
            if range.is_none() && text.is_empty() && composition.is_none() {
                return;
            }
            if composition.is_some() {
                self.note_composition_end(field, cx);
            }
            let (value, _) = self.edit_input(field, range, text);
            self.commit_input(field, value);
            cx.notify();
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
        let Some(field) = self.platform_input_target(window) else {
            return;
        };
        self.reset_text_caret();
        if text.is_empty() {
            if self.composition_for(Some(field)).is_some() {
                self.note_composition_end(field, cx);
            }
            self.text_input.composition = None;
        } else {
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
        }
        cx.notify();
    }

    fn bounds_for_range(
        &mut self,
        range: Range<usize>,
        bounds: Bounds<Pixels>,
        window: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<Bounds<Pixels>> {
        let field = self.platform_input_target(window)?;
        let painted = self
            .text_input
            .painted
            .as_ref()
            .filter(|value| value.field == field)?;
        let (text, _, _) = self.current_input(field);
        let bytes = byte_range(text, range);
        let line_height = painted.layout.line_height();
        let (start, end) = if painted.text.as_ref() == text {
            (
                painted.layout.position_for_index(bytes.start),
                painted.layout.position_for_index(bytes.end),
            )
        } else {
            // XIM asks for candidate geometry immediately after delivering preedit.
            let style = &painted.style;
            let lines = window
                .text_system()
                .shape_text(
                    text.to_owned().into(),
                    style.font_size.to_pixels(window.rem_size()),
                    &[style.to_run(text.len())],
                    (style.white_space == WhiteSpace::Normal).then_some(bounds.size.width),
                    style.line_clamp,
                )
                .ok()?;
            let position_for = |mut offset| {
                let mut origin = painted.layout.bounds().origin;
                for line in &lines {
                    if offset <= line.len() {
                        return line
                            .position_for_index(offset, line_height)
                            .map(|position| origin + position);
                    }
                    offset -= line.len() + 1;
                    origin.y += line.size(line_height).height;
                }
                None
            };
            (position_for(bytes.start), position_for(bytes.end))
        };
        let start = start.unwrap_or(bounds.origin);
        let end = end.filter(|end| end.y == start.y).unwrap_or(start);
        Some(Bounds::new(
            start,
            size((end.x - start.x).max(px(1.)), line_height),
        ))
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
        if painted.text.as_ref() != text {
            return None;
        }
        let byte = painted.layout.index_for_position(position).ok()?;
        text.get(..byte).map(|prefix| prefix.encode_utf16().count())
    }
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
                        _ => unreachable!(),
                    }
                    cx.notify();
                });
                window.draw(cx).clear();
            });
            cx.simulate_keystrokes("x");
            view.read_with(cx, |root, _| {
                assert_eq!(root.committed_input(field), "x");
                assert!(root.composer.draft.is_empty());
            });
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
}
