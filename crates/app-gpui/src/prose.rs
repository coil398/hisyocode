//! Measured soft wrapping for prose. Ranges refer to the original UTF-8 text.

use std::{cell::RefCell, ops::Range, rc::Rc, sync::Arc};

use gpui::{
    point, px, size, App, AvailableSpace, Bounds, Element, ElementId, GlobalElementId,
    div, fill, rgb, AnyElement, ClickEvent, CursorStyle, DispatchPhase, FontStyle, FontWeight,
    HighlightStyle, Hitbox, HitboxBehavior, InspectorElementId, InteractiveElement, IntoElement,
    LayoutId, MouseButton, MouseDownEvent, MouseMoveEvent, Pixels, Point,
    ShapedLine, SharedString, StatefulInteractiveElement, StrikethroughStyle, Style, Styled,
    TextRun, TextStyle, UnderlineStyle, WhiteSpace, Window,
};

use crate::{theme::Theme, transcript_link::Target, transcript_markdown::Line};

const NO_START: &str =
    "、。，．・：；？！ー」』）】〕〉》ゝゞぁぃぅぇぉっゃゅょゎァィゥェォッャュョヮヵヶ";
const NO_END: &str = "「『（【〔〈《";

fn word(ch: char) -> bool {
    ch.is_ascii_alphanumeric()
        || matches!(ch, '_' | '-' | '\'' | '’')
        || ('\u{00c0}'..='\u{024f}').contains(&ch) && ch.is_alphabetic()
}

fn wrap(text: &str, clusters: &[(usize, Pixels)], limit: Pixels) -> Vec<Range<usize>> {
    if clusters.is_empty() {
        return vec![0..text.len()];
    }
    let starts: Vec<_> = clusters
        .iter()
        .map(|(i, _)| text[*i..].chars().next().unwrap())
        .collect();
    let mut long_words = vec![false; clusters.len()];
    let mut word_start = 0;
    while word_start < clusters.len() {
        if !word(starts[word_start]) {
            word_start += 1;
            continue;
        }
        let mut word_end = word_start;
        let mut word_width = px(0.);
        while word_end < clusters.len() && word(starts[word_end]) {
            word_width += clusters[word_end].1;
            word_end += 1;
        }
        if word_width > limit {
            long_words[word_start..word_end].fill(true);
        }
        word_start = word_end;
    }
    let mut ranges = Vec::new();
    let mut start = 0;
    while start < clusters.len() {
        let mut width = px(0.);
        let mut soft = None;
        let mut hard = None;
        let mut end = clusters.len();
        let mut previous_visible = starts[start];
        for i in start..clusters.len() {
            width += clusters[i].1;
            let Some(&next) = starts.get(i + 1) else {
                if width > limit && !starts[i].is_whitespace() {
                    end = soft.or(hard).unwrap_or(end);
                }
                break;
            };
            let prev = text[..clusters[i + 1].0].chars().next_back().unwrap();
            if !prev.is_whitespace() {
                previous_visible = prev;
            }
            let in_word = word(starts[i]) && word(next);
            let legal = !NO_END.contains(previous_visible)
                && !NO_START.contains(next)
                && !next.is_whitespace()
                && (!in_word || long_words[i]);
            if width > limit && !starts[i].is_whitespace() {
                if let Some(fit) = soft.or(hard) {
                    end = fit;
                    break;
                }
                if legal {
                    end = i + 1;
                    break;
                }
            }
            if legal {
                if in_word {
                    hard = Some(i + 1);
                } else {
                    soft = Some(i + 1);
                }
            }
        }
        ranges.push(clusters[start].0..clusters.get(end).map_or(text.len(), |next| next.0));
        start = end;
    }
    ranges
}

fn styled_runs(
    text: &str,
    style: &TextStyle,
    highlights: &[(Range<usize>, HighlightStyle)],
) -> Vec<TextRun> {
    let mut runs = Vec::new();
    let mut start = 0;
    for (range, highlight) in highlights {
        if start < range.start {
            runs.push(style.to_run(range.start - start));
        }
        runs.push(style.clone().highlight(*highlight).to_run(range.len()));
        start = range.end;
    }
    if start < text.len() {
        runs.push(style.to_run(text.len() - start));
    }
    runs
}

fn slice_runs(
    runs: &[TextRun],
    range: &Range<usize>,
    offset: &mut usize,
    index: &mut usize,
) -> Vec<TextRun> {
    let mut parts = Vec::new();
    while let Some(run) = runs.get(*index) {
        let end = *offset + run.len;
        let mut part = run.clone();
        part.len = end.min(range.end) - (*offset).max(range.start);
        parts.push(part);
        if end > range.end {
            break;
        }
        *offset = end;
        *index += 1;
        if end == range.end {
            break;
        }
    }
    parts
}

fn shape(
    window: &Window,
    text: &SharedString,
    font_size: Pixels,
    runs: &[TextRun],
    width: Option<Pixels>,
) -> Vec<ShapedLine> {
    let system = window.text_system();
    let line = system.shape_line(text.clone(), font_size, runs, None);
    let Some(width) = width.filter(|width| *width < line.width) else {
        return vec![line];
    };
    // Derive advances in visual order, then collect them by logical cluster.
    let mut glyphs = line.runs.iter().flat_map(|run| &run.glyphs).peekable();
    let mut clusters = Vec::new();
    while let Some(glyph) = glyphs.next() {
        let next_x = glyphs.peek().map_or(line.width, |next| next.position.x);
        clusters.push((glyph.index, next_x - glyph.position.x));
    }
    clusters.retain(|(index, _)| *index < text.len() && text.is_char_boundary(*index));
    clusters.sort_unstable_by_key(|(index, _)| *index);
    let mut unique: Vec<(usize, Pixels)> = vec![(0, px(0.))];
    for (index, advance) in clusters {
        let last = unique.last_mut().unwrap();
        if index == last.0 {
            last.1 += advance;
        } else {
            unique.push((index, advance));
        }
    }
    let (mut offset, mut index) = (0, 0);
    wrap(text, &unique, width)
        .into_iter()
        .map(|range| {
            let parts = slice_runs(runs, &range, &mut offset, &mut index);
            system.shape_line(text[range].to_owned().into(), font_size, &parts, None)
        })
        .collect()
}

#[derive(Default)]
pub(crate) struct Selection {
    current: Option<SelectedText>,
}

struct SelectedText {
    text: Arc<str>,
    anchor: usize,
    head: usize,
    dragging: bool,
}

impl SelectedText {
    fn range(&self) -> Range<usize> {
        self.anchor.min(self.head)..self.anchor.max(self.head)
    }
}

impl Selection {
    pub(crate) fn clear(&mut self) -> bool {
        self.current.take().is_some()
    }

    pub(crate) fn finish(&mut self) {
        if let Some(selection) = self.current.as_mut() {
            selection.dragging = false;
        }
    }

    pub(crate) fn copied_text(&self) -> Option<String> {
        let selection = self.current.as_ref()?;
        let range = selection.range();
        (!range.is_empty()).then(|| selection.text[range].to_owned())
    }
}

pub(crate) type SelectionHandle = Rc<RefCell<Selection>>;
pub(crate) type OpenLink = Rc<dyn Fn(&Target, &mut Window, &mut App)>;

pub(crate) struct RichText {
    pub line: Arc<Line>,
    pub document: Arc<str>,
    pub selection: SelectionHandle,
    pub open: OpenLink,
    pub mono: SharedString,
    pub theme: Theme,
}

pub(crate) struct Prose {
    text: SharedString,
    highlights: Vec<(Range<usize>, HighlightStyle)>,
    rich: Option<RichText>,
}

impl Prose {
    pub(crate) fn new(text: &str, highlights: Vec<(Range<usize>, HighlightStyle)>) -> Self {
        Self { text: if text.is_empty() { " ".into() } else { text.to_owned().into() }, highlights, rich: None }
    }

    pub(crate) fn rich(rich: RichText, highlights: Vec<(Range<usize>, HighlightStyle)>) -> Self {
        let mut prose = Self::new(&rich.line.text, highlights);
        prose.rich = Some(rich);
        prose
    }

    fn runs(&self, base: &TextStyle) -> Vec<TextRun> {
        let Some(rich) = &self.rich else {
            return styled_runs(&self.text, base, &self.highlights);
        };
        let mut styles = rich.line.styles.iter().peekable();
        let mut links = rich.line.links.iter().peekable();
        let mut finds = self.highlights.iter().peekable();
        let mut start = 0;
        let mut runs = Vec::new();
        while start < self.text.len() {
            while styles.peek().is_some_and(|(range, _)| range.end <= start) { styles.next(); }
            while links.peek().is_some_and(|(range, _)| range.end <= start) { links.next(); }
            while finds.peek().is_some_and(|(range, _)| range.end <= start) { finds.next(); }
            let mut end = self.text.len();
            let mut style = base.clone();
            if let Some((range, markdown)) = styles.peek() {
                if range.contains(&start) {
                    end = end.min(range.end);
                    if markdown.bold { style.font_weight = FontWeight::BOLD; }
                    if markdown.italic { style.font_style = FontStyle::Italic; }
                    if markdown.strike {
                        style.strikethrough = Some(StrikethroughStyle { thickness: px(1.), color: None });
                    }
                    if markdown.code {
                        style.font_family = rich.mono.clone();
                    }
                } else {
                    end = end.min(range.start);
                }
            }
            if let Some((range, _)) = links.peek() {
                if range.contains(&start) {
                    end = end.min(range.end);
                    style.color = rgb(rich.theme.accent).into();
                    style.underline = Some(UnderlineStyle { thickness: px(1.), ..Default::default() });
                } else {
                    end = end.min(range.start);
                }
            }
            if let Some((range, highlight)) = finds.peek() {
                if range.contains(&start) {
                    end = end.min(range.end);
                    style.background_color = highlight.background_color;
                } else {
                    end = end.min(range.start);
                }
            }
            runs.push(style.to_run(end - start));
            start = end;
        }
        runs
    }
}

pub(crate) struct ProseInteraction {
    hitbox: Hitbox,
    links: Vec<AnyElement>,
}

impl IntoElement for Prose {
    type Element = Self;

    fn into_element(self) -> Self {
        self
    }
}

impl Element for Prose {
    type RequestLayoutState = (Rc<RefCell<Vec<ShapedLine>>>, Pixels);
    type PrepaintState = Option<ProseInteraction>;

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static std::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        window: &mut Window,
        _: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        let style = window.text_style();
        let font_size = style.font_size.to_pixels(window.rem_size());
        let height = style
            .line_height
            .to_pixels(font_size.into(), window.rem_size());
        let runs = self.runs(&style);
        let text = self.text.clone();
        let lines = Rc::new(RefCell::new(Vec::new()));
        let measured = lines.clone();
        let id =
            window.request_measured_layout(Style::default(), move |known, available, window, _| {
                let width = if style.white_space == WhiteSpace::Normal {
                    known.width.or(match available.width {
                        AvailableSpace::Definite(width) => Some(width),
                        _ => None,
                    })
                } else {
                    None
                };
                let shaped = shape(window, &text, font_size, &runs, width);
                let widest = shaped
                    .iter()
                    .map(|line| line.width)
                    .fold(px(0.), Pixels::max)
                    .ceil();
                let dimensions = size(
                    width.map_or(widest, |width| width.min(widest)),
                    height * shaped.len() as f32,
                );
                *measured.borrow_mut() = shaped;
                dimensions
            });
        (id, (lines, height))
    }

    fn prepaint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        (lines, height): &mut Self::RequestLayoutState,
        window: &mut Window,
        cx: &mut App,
    ) -> Self::PrepaintState {
        let rich = self.rich.as_ref()?;
        let clip = window.content_mask().bounds;
        if rich.line.text.is_empty() || !clip.intersects(&bounds) {
            return None;
        }
        let hitbox = window.insert_hitbox(bounds, HitboxBehavior::Normal);
        let mut links = Vec::new();
        let mut link_ranges = rich.line.links.iter().enumerate().peekable();
        let mut start = 0;
        for (index, line) in lines.borrow().iter().enumerate() {
            let end = start + line.len();
            let y = bounds.origin.y + *height * index as f32;
            while let Some((link_index, (range, target))) = link_ranges.peek() {
                if range.start >= end { break; }
                let x = line.x_for_index(range.start.saturating_sub(start));
                let right = line.x_for_index(range.end.min(end) - start);
                let link_bounds = Bounds::new(point(bounds.origin.x + x, y), size(right - x, *height));
                if clip.intersects(&link_bounds) {
                    let target = target.clone();
                    let open = rich.open.clone();
                    let selection = rich.selection.clone();
                    let mut overlay = div().id(SharedString::from(format!("inline-link-{link_index}-{index}")))
                        .size_full().cursor_pointer().debug_selector(|| "transcript-link".into())
                        .tooltip(crate::theme::tooltip(target.tooltip()))
                        .on_click(move |_: &ClickEvent, window, cx| {
                            if selection.borrow().current.as_ref().is_none_or(|s| s.range().is_empty()) {
                                open(&target, window, cx);
                                cx.stop_propagation();
                            }
                        })
                        .into_any_element();
                    overlay.prepaint_as_root(link_bounds.origin,
                        size(AvailableSpace::Definite(link_bounds.size.width), AvailableSpace::Definite(*height)),
                        window, cx);
                    links.push(overlay);
                }
                if range.end > end { break; }
                link_ranges.next();
            }
            start = end;
        }
        Some(ProseInteraction { hitbox, links })
    }

    fn paint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        (lines, height): &mut Self::RequestLayoutState,
        interaction: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        let selected = self.rich.as_ref().and_then(|rich| {
            let selection = rich.selection.borrow();
            let s = selection.current.as_ref()?;
            if !Arc::ptr_eq(&s.text, &rich.document) { return None; }
            let range = s.range();
            Some((
                range.start.saturating_sub(rich.line.offset),
                range.end.saturating_sub(rich.line.offset),
                Theme::tint(rich.theme.accent),
            ))
        });
        let mut code = self.rich.as_ref().map(|rich| {
            (rich.line.styles.iter().filter(|(_, style)| style.code).peekable(), rich.theme.bg[2])
        });
        let mut start = 0;
        for (index, line) in lines.borrow().iter().enumerate() {
            let origin = bounds.origin + point(px(0.), *height * index as f32);
            let end = start + line.len();
            if let Some((spans, color)) = &mut code {
                while let Some((range, _)) = spans.peek() {
                    if range.start >= end { break; }
                    let x = line.x_for_index(range.start.saturating_sub(start));
                    let right = line.x_for_index(range.end.min(end) - start);
                    let chip = Bounds::new(
                        origin + point(x, px(2.)), size(right - x, *height - px(4.)),
                    );
                    window.paint_quad(fill(chip, rgb(*color)).corner_radii(px(3.)));
                    if range.end > end { break; }
                    spans.next();
                }
            }
            if let Err(error) = line.paint_background(origin, *height, window, cx) {
                hisyocode_core::dlog::err("prose.paint", &error.to_string());
            }
            if let Some((from, to, color)) = selected {
                let from = from.max(start);
                let to = to.min(end);
                if from < to {
                    let x = line.x_for_index(from - start);
                    let right = line.x_for_index(to - start);
                    let selection = Bounds::new(origin + point(x, px(0.)), size(right - x, *height));
                    window.paint_quad(fill(selection, color));
                }
            }
            if let Err(error) = line.paint(origin, *height, window, cx) {
                hisyocode_core::dlog::err("prose.paint", &error.to_string());
            }
            start = end;
        }
        if let Some(interaction) = interaction {
            let rich = self.rich.as_ref().unwrap();
            window.set_cursor_style(CursorStyle::IBeam, &interaction.hitbox);
            register_selection(rich, lines.clone(), *height, bounds.origin, &interaction.hitbox, window);
            for overlay in &mut interaction.links {
                overlay.paint(window, cx);
            }
        }
    }
}

fn register_selection(
    rich: &RichText,
    lines: Rc<RefCell<Vec<ShapedLine>>>,
    height: Pixels,
    origin: Point<Pixels>,
    hitbox: &Hitbox,
    window: &mut Window,
) {
    let state = rich.selection.clone();
    let text = rich.document.clone();
    let offset = rich.line.offset;
    let index = move |position: Point<Pixels>| {
        let lines = lines.borrow();
        let row = (((position.y - origin.y) / height).floor() as usize).min(lines.len() - 1);
        let line = &lines[row];
        let ix = line.closest_index_for_x(position.x - origin.x);
        offset + lines[..row].iter().map(ShapedLine::len).sum::<usize>() + ix
    };
    let down_index = index.clone();
    let down_hitbox = hitbox.clone();
    let down_state = state.clone();
    let down_text = text.clone();
    window.on_mouse_event(move |event: &MouseDownEvent, phase, window, _| {
        if phase == DispatchPhase::Bubble && event.button == MouseButton::Left && down_hitbox.is_hovered(window) {
            let anchor = down_index(event.position);
            down_state.borrow_mut().current = Some(SelectedText { text: down_text.clone(), anchor, head: anchor, dragging: true });
            window.refresh();
        }
    });
    let hitbox = hitbox.clone();
    window.on_mouse_event(move |event: &MouseMoveEvent, phase, window, _| {
        if phase == DispatchPhase::Bubble && event.pressed_button == Some(MouseButton::Left)
            && hitbox.is_hovered(window)
        {
            let mut selection = state.borrow_mut();
            if let Some(s) = selection.current.as_mut().filter(|s| s.dragging && Arc::ptr_eq(&s.text, &text)) {
                let head = index(event.position);
                if head != s.head {
                    s.head = head;
                    window.refresh();
                }
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lines(text: &str, width: f32) -> Vec<&str> {
        let clusters: Vec<_> = text
            .char_indices()
            .map(|(i, ch)| (i, px(if ch.is_ascii() { 0.5 } else { 1. })))
            .collect();
        wrap(text, &clusters, px(width))
            .into_iter()
            .map(|range| &text[range])
            .collect()
    }

    #[test]
    fn keeps_japanese_punctuation_and_openers_with_their_text() {
        for ch in NO_START.chars() {
            let text = format!("あい{ch}う");
            assert_eq!(lines(&text, 2.), ["あ", &format!("い{ch}"), "う"]);
        }
        for ch in NO_END.chars() {
            let text = format!("あ{ch}い");
            assert_eq!(lines(&text, 2.), ["あ", &format!("{ch}い")]);
        }
        assert_eq!(lines("「あ」、", 1.), ["「あ」、"]);
    }

    #[test]
    fn moves_a_latin_word_whole_and_splits_an_overlong_word() {
        assert_eq!(
            lines("日本語 Latin です", 4.),
            ["日本語 ", "Latin で", "す"]
        );
        assert_eq!(
            lines("日本 abcdefghi 後", 2.),
            ["日本 ", "abcd", "efgh", "i 後"]
        );
        assert_eq!(lines("日本 Latin", 4.), ["日本 ", "Latin"]);
        assert_eq!(lines("Latin、", 2.5), ["Latin、"]);
        assert_eq!(lines("あ「 い", 2.), ["あ", "「 い"]);
    }

    #[test]
    fn preserves_original_bytes_and_styles_across_breaks() {
        let text = "あいう";
        let style = TextStyle::default();
        let highlight = HighlightStyle {
            background_color: Some(gpui::red()),
            ..Default::default()
        };
        let runs = styled_runs(text, &style, &[(3..9, highlight)]);
        let (mut offset, mut index) = (0, 0);
        assert_eq!(
            slice_runs(&runs, &(0..6), &mut offset, &mut index)[1].background_color,
            highlight.background_color
        );
        let tail = slice_runs(&runs, &(6..9), &mut offset, &mut index);
        assert_eq!(tail[0].len, 3);
        assert_eq!(tail[0].background_color, highlight.background_color);
        assert_eq!(lines(text, 1.).concat(), text);
    }
}
