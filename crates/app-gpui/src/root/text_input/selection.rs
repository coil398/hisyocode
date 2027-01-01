use super::*;

pub(super) struct Composition {
    pub(super) field: InputField,
    pub(super) text: String,
    pub(super) marked: Range<usize>,
    pub(super) selection: Range<usize>,
}

#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub(super) struct Caret {
    pub(super) byte: usize,
    // At a soft wrap, the same byte can be at the end of one row or the start of the next.
    pub(super) upstream: bool,
}

impl From<usize> for Caret {
    fn from(byte: usize) -> Self {
        Self { byte, upstream: false }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Selection {
    pub(super) anchor: usize,
    pub(super) head: Caret,
}

impl Selection {
    pub(super) fn at(caret: Caret) -> Self {
        Self { anchor: caret.byte, head: caret }
    }

    pub(super) fn all(text: &str) -> Self {
        Self { anchor: 0, head: text.len().into() }
    }

    pub(super) fn clamped(self, text: &str) -> Self {
        let byte = text.floor_char_boundary(self.head.byte);
        Self {
            anchor: text.floor_char_boundary(self.anchor),
            head: Caret { byte, upstream: self.head.upstream && byte == self.head.byte },
        }
    }

    pub(super) fn range(self) -> Range<usize> {
        self.anchor.min(self.head.byte)..self.anchor.max(self.head.byte)
    }

    pub(super) fn to(self, caret: Caret, extend: bool) -> Self {
        if extend {
            Self { head: caret, ..self }
        } else {
            Self::at(caret)
        }
    }
}

#[derive(Clone, Copy)]
pub(super) enum SelectionUnit {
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

    pub(super) fn range(self, text: &str, byte: usize) -> Range<usize> {
        match self {
            Self::Character => byte..byte,
            Self::Word => word_at(text, byte),
            Self::Paragraph => paragraph_at(text, byte),
        }
    }
}

pub(super) struct SelectionDrag {
    pub(super) origin: Range<usize>,
    pub(super) unit: SelectionUnit,
}

impl SelectionDrag {
    pub(super) fn start(text: &str, previous: Selection, hit: Caret, count: usize, extend: bool) -> (Self, Selection) {
        let unit = if extend { SelectionUnit::Character } else { SelectionUnit::for_click(count) };
        let origin = if extend { previous.anchor..previous.anchor } else { unit.range(text, hit.byte) };
        let drag = Self { origin, unit };
        let selection = drag.selection(text, hit);
        (drag, selection)
    }

    pub(super) fn selection(&self, text: &str, hit: Caret) -> Selection {
        let range = self.unit.range(text, hit.byte);
        match self.unit {
            SelectionUnit::Character => Selection { anchor: self.origin.start, head: hit },
            _ if range.start < self.origin.start => Selection { anchor: self.origin.end, head: range.start.into() },
            _ => Selection { anchor: self.origin.start, head: range.end.into() },
        }
    }
}

pub(super) struct TextRow {
    pub(super) range: Range<usize>,
    pub(super) origin: Point<Pixels>,
    pub(super) layout: RowLayout,
    pub(super) line_start: usize,
    pub(super) soft_end: bool,
}

pub(super) enum RowLayout {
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
    pub(super) fn x(&self, byte: usize) -> Pixels {
        self.origin.x + self.layout.x_for_index(byte - self.line_start)
            - self.layout.x_for_index(self.range.start - self.line_start)
    }

    pub(super) fn hit(&self, x: Pixels, closest: bool) -> Caret {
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

pub(super) struct TextRows {
    pub(super) rows: Vec<TextRow>,
    pub(super) height: Pixels,
}

impl TextRows {
    pub(super) fn from_layout(text: &str, layout: &TextLayout) -> Self {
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

    pub(super) fn row_at(&self, caret: Caret) -> Option<usize> {
        self.rows.iter().position(|row| {
            row.range.start <= caret.byte
                && (caret.byte < row.range.end
                    || caret.byte == row.range.end && (!row.soft_end || caret.upstream))
        })
    }

    pub(super) fn position(&self, caret: Caret) -> Option<Point<Pixels>> {
        let row = &self.rows[self.row_at(caret)?];
        Some(point(row.x(caret.byte), row.origin.y))
    }

    pub(super) fn hit(&self, position: Point<Pixels>, closest: bool) -> Caret {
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

    pub(super) fn paint_selection(&self, selection: Range<usize>, tint: gpui::Rgba, window: &mut Window) {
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

pub(super) struct SelectableLayout {
    pub(super) text: Arc<str>,
    pub(super) markdown: Option<Arc<str>>,
    pub(super) parts: Vec<SelectablePart>,
    pub(super) links: Vec<(Range<usize>, LinkItem)>,
    pub(super) code: Vec<(Range<usize>, Arc<str>)>,
}

pub(super) struct SelectablePart {
    pub(super) range: Range<usize>,
    pub(super) bounds: Bounds<Pixels>,
    pub(super) rows: Option<TextRows>,
    pub(super) tabs: Vec<usize>,
}

impl SelectablePart {
    pub(super) fn display_offset(&self, byte: usize) -> usize {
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
    pub(super) fn hit(&self, point: Point<Pixels>, closest: bool) -> Option<Caret> {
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

    pub(super) fn menu_at(&self, selection: Selection) -> Option<(MenuTarget, Point<Pixels>)> {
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
    pub(super) region: TextRegion,
    pub(super) entity: Entity<RootView>,
    pub(super) layout: Rc<RefCell<SelectableLayout>>,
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

    pub(in crate::root) fn refresh_on_paint(&self, body: Div) -> Div {
        body.relative().child(Self::refresh_layout(self.entity.clone(), self.region.clone(), self.layout.clone()))
    }

    pub(super) fn open_menu(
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
    pub(super) target: SelectableText,
    pub(super) range: Range<usize>,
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

    pub(in crate::root) fn file_line(self, original: &str, display: String, highlights: Vec<(Range<usize>, HighlightStyle)>) -> Div {
        let tabs = original.match_indices('\t').map(|(index, _)| index).collect::<Vec<_>>();
        // Truncated display lines append a 3-byte `'…'` past `original`; clamp row byte ranges to
        // the displayed slice of `original` so clicks on `'…'` or trailing whitespace never map
        // past `original.len()` or into a multi-byte UTF-8 character boundary.
        let shown_display_len = original.len() + tabs.len() * 3;
        let text = StyledText::new(display.clone()).with_highlights(highlights);
        let layout = text.layout().clone();
        div().relative().whitespace_nowrap().child(text)
            .child(canvas(|_, _, _| (), move |_, (), window, cx| {
                let mut rows = TextRows::from_layout(&display, &layout);
                for row in &mut rows.rows {
                    row.range.start = row.range.start.min(shown_display_len);
                    row.range.end = row.range.end.min(shown_display_len);
                }
                self.paint(layout.bounds(), Some(rows), tabs, window, cx);
            }).absolute().inset_0())
    }

    pub(super) fn paint(&self, bounds: Bounds<Pixels>, rows: Option<TextRows>, tabs: Vec<usize>, window: &mut Window, cx: &mut App) {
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

pub(super) struct ReadonlySelection {
    pub(super) region: TextRegion,
    pub(super) layout: Rc<RefCell<SelectableLayout>>,
    pub(super) selection: Selection,
    pub(super) drag: Option<SelectionDrag>,
}

pub(super) struct PaintedInput {
    pub(super) field: InputField,
    pub(super) text: SharedString,
    pub(super) layout: TextLayout,
    pub(super) rows: TextRows,
    pub(super) style: TextStyle,
    pub(super) width: Pixels,
    pub(super) markdown_theme: Option<Theme>,
    #[cfg(test)]
    pub(super) caret_bounds: Option<Bounds<Pixels>>,
}

impl PaintedInput {
    pub(super) fn shape_rows(&self, text: &str, input: &TextInput, window: &Window) -> Option<TextRows> {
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

pub(super) fn replace_range(text: &str, range: Range<usize>, replacement: &str) -> (String, usize) {
    let start = range.start;
    let mut value = text.to_owned();
    value.replace_range(range, replacement);
    (value, start)
}

pub(super) fn previous_char(text: &str, at: usize) -> usize {
    text[..at].char_indices().next_back().map_or(0, |(index, _)| index)
}

pub(super) fn next_char(text: &str, at: usize) -> usize {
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

pub(super) fn word_left(text: &str, at: usize) -> usize {
    let left = text[..at].trim_end_matches(char::is_whitespace);
    if left.is_empty() { 0 } else { word_at(text, previous_char(text, left.len())).start }
}

pub(super) fn word_right(text: &str, at: usize) -> usize {
    if at == text.len() { return at }
    let end = if text[at..].starts_with(char::is_whitespace) { at } else { word_at(text, at).end };
    text.len() - text[end..].trim_start_matches(char::is_whitespace).len()
}

pub(super) fn paragraph_at(text: &str, at: usize) -> Range<usize> {
    let start = text[..at].rfind('\n').map_or(0, |i| i + 1);
    let end = text[at..].find('\n').map_or(text.len(), |i| at + i + 1);
    start..end
}

pub(super) fn byte_range(text: &str, range: Range<usize>) -> Range<usize> {
    byte_offset(text, range.start)..byte_offset(text, range.end.max(range.start))
}

pub(super) fn byte_offset(text: &str, offset: usize) -> usize {
    let mut units = 0;
    for (index, ch) in text.char_indices() {
        if units >= offset {
            return index;
        }
        units += ch.len_utf16();
    }
    text.len()
}

pub(super) fn utf16_range(text: &str, bytes: Range<usize>) -> Range<usize> {
    let start = text.floor_char_boundary(bytes.start);
    let end = text.floor_char_boundary(bytes.end.max(bytes.start));
    text[..start].encode_utf16().count()..text[..end].encode_utf16().count()
}
