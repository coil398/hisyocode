//! Measured soft wrapping for prose. Ranges refer to the original UTF-8 text.

use std::{cell::RefCell, ops::Range, rc::Rc, sync::Arc};

use gpui::{
    point, px, size, App, AppContext, AvailableSpace, Bounds, Element, ElementId, GlobalElementId,
    div, fill, rgb, AnyElement, ClickEvent, FontStyle, FontWeight,
    HighlightStyle, InspectorElementId, InteractiveElement, IntoElement,
    LayoutId, Pixels,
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
    // 禁則で折れる所がない（「？？？…」など）とき、はみ出さないよう cluster の前で折る。
    // 開き括弧の直後では折らない。句読点が1つだけなら行末にぶら下げる。
    let forced = |start: usize, i: usize| {
        let opener = text[clusters[start].0..clusters[i].0].chars().rev()
            .find(|ch| !ch.is_whitespace()).is_some_and(|ch| NO_END.contains(ch));
        let hanging = NO_START.contains(starts[i])
            && starts.get(i + 1).is_none_or(|next| !NO_START.contains(*next));
        (i > start && !opener && !hanging).then_some(i)
    };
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
                    end = soft.or(hard).or_else(|| forced(start, i)).unwrap_or(end);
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
                if let Some(fit) = forced(start, i) {
                    end = fit;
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

pub(crate) type OpenLink = Rc<dyn Fn(&Target, &mut Window, &mut App)>;

pub(crate) struct RichText {
    pub line: Arc<Line>,
    pub open: OpenLink,
    pub links: Vec<crate::root::LinkItem>,
    pub code: Option<Arc<str>>,
    pub mono: SharedString,
    pub theme: Theme,
}

pub(crate) struct Prose {
    text: SharedString,
    highlights: Vec<(Range<usize>, HighlightStyle)>,
    rich: Option<RichText>,
    span: Option<crate::root::SelectableSpan>,
}

impl Prose {
    pub(crate) fn new(text: &str, highlights: Vec<(Range<usize>, HighlightStyle)>) -> Self {
        Self { text: if text.is_empty() { " ".into() } else { text.to_owned().into() }, highlights, rich: None, span: None }
    }

    pub(crate) fn rich(rich: RichText, span: crate::root::SelectableSpan, highlights: Vec<(Range<usize>, HighlightStyle)>) -> Self {
        let mut prose = Self::new(&rich.line.text, highlights).selectable(span);
        prose.rich = Some(rich);
        prose
    }

    pub(crate) fn selectable(mut self, span: crate::root::SelectableSpan) -> Self {
        self.span = Some(span);
        self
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
    links: Vec<AnyElement>,
}

impl IntoElement for Prose {
    type Element = Self;

    fn into_element(self) -> Self {
        self
    }
}

pub(crate) struct ProseLayoutState {
    /// 最後に測ったときの折り返し幅と行。
    lines: Rc<RefCell<(Option<Pixels>, Vec<ShapedLine>)>>,
    line_height: Pixels,
    font_size: Pixels,
    runs: Vec<TextRun>,
    wraps: bool,
}

impl ProseLayoutState {
    /// 配置の測定は幅の違う試し測りを何度も呼び、最後の結果が確定した幅のものとは限らない。
    /// 確定した幅と違う幅で割った行なら、描く前にその幅で割り直す。
    fn fit(&self, text: &SharedString, width: Pixels, window: &Window) {
        let wanted = self.wraps.then_some(width);
        let stale = match (self.lines.borrow().0, wanted) {
            (Some(measured), Some(wanted)) => (measured - wanted).abs() > px(0.5),
            (measured, wanted) => measured.is_some() != wanted.is_some(),
        };
        if stale {
            *self.lines.borrow_mut() = (wanted, shape(window, text, self.font_size, &self.runs, wanted));
        }
    }
}

impl Element for Prose {
    type RequestLayoutState = ProseLayoutState;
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
        let measured_runs = runs.clone();
        let text = self.text.clone();
        let lines = Rc::new(RefCell::new((None, Vec::new())));
        let measured_lines = lines.clone();
        let white_space = style.white_space;
        let id =
            window.request_measured_layout(Style::default(), move |known, available, window, _| {
                let min_content = known.width.is_none() && available.width == AvailableSpace::MinContent;
                let width = if white_space == WhiteSpace::Normal {
                    known.width.or(match available.width {
                        AvailableSpace::Definite(width) => Some(width),
                        // 最小幅は折り返せる単位ごとに割ったときの最大幅。
                        AvailableSpace::MinContent => Some(px(0.)),
                        AvailableSpace::MaxContent => None,
                    })
                } else {
                    None
                };
                let shaped = shape(window, &text, font_size, &measured_runs, width);
                let widest = shaped
                    .iter()
                    .map(|line| line.width)
                    .fold(px(0.), Pixels::max)
                    .ceil();
                let dimensions = size(
                    if min_content { widest } else { width.map_or(widest, |width| width.min(widest)) },
                    height * shaped.len() as f32,
                );
                *measured_lines.borrow_mut() = (width, shaped);
                dimensions
            });
        (
            id,
            ProseLayoutState {
                lines,
                line_height: height,
                font_size,
                runs,
                wraps: white_space == WhiteSpace::Normal,
            },
        )
    }

    fn prepaint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        state: &mut Self::RequestLayoutState,
        window: &mut Window,
        cx: &mut App,
    ) -> Self::PrepaintState {
        state.fit(&self.text, bounds.size.width, window);
        let rich = self.rich.as_ref()?;
        let clip = window.content_mask().bounds;
        if rich.line.text.is_empty() || !clip.intersects(&bounds) {
            return None;
        }
        let height = state.line_height;
        let mut links = Vec::new();
        let mut link_ranges = rich.line.links.iter().enumerate().peekable();
        let mut start = 0;
        let span = self.span.as_ref()?;
        let (turn, item) = span.id_key()?;
        let line_offset = rich.line.offset;
        for (index, line) in state.lines.borrow().1.iter().enumerate() {
            let end = start + line.len();
            let y = bounds.origin.y + height * index as f32;
            while let Some((link_index, (range, target))) = link_ranges.peek() {
                if range.start >= end { break; }
                let x = line.x_for_index(range.start.saturating_sub(start));
                let right = line.x_for_index(range.end.min(end) - start);
                let link_bounds = Bounds::new(point(bounds.origin.x + x, y), size(right - x, height));
                if clip.intersects(&link_bounds) {
                    let target = target.clone();
                    let open = rich.open.clone();
                    let link = rich.links[*link_index].clone();
                    let drag_item = link.drag();
                    let code = rich.code.clone();
                    let span = span.clone();
                    let drag_span = span.clone();
                    let menu_span = span.clone();
                    let mut overlay = div()
                        .id(SharedString::from(format!(
                            "inline-link-{turn}-{item}-{line_offset}-{link_index}-{index}"
                        )))
                        .size_full()
                        .cursor_pointer()
                        .debug_selector(|| "transcript-link".into())
                        .tooltip(crate::theme::tooltip(target.tooltip()))
                        .on_mouse_down(
                            gpui::MouseButton::Right,
                            move |event: &gpui::MouseDownEvent, window, cx| {
                                menu_span.open_link_menu(event.position, link.clone(), code.clone(), window, cx);
                            },
                        )
                        .on_drag(drag_item, move |drag, _, _, cx| {
                            drag_span.clear_selection(cx);
                            cx.new(|_| drag.clone())
                        })
                        .on_click(move |_: &ClickEvent, window, cx| {
                            if !span.has_selection(cx) {
                                open(&target, window, cx);
                                cx.stop_propagation();
                            }
                        })
                        .into_any_element();
                    overlay.prepaint_as_root(link_bounds.origin,
                        size(AvailableSpace::Definite(link_bounds.size.width), AvailableSpace::Definite(height)),
                        window, cx);
                    links.push(overlay);
                }
                if range.end > end { break; }
                link_ranges.next();
            }
            start = end;
        }
        Some(ProseInteraction { links })
    }

    fn paint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        state: &mut Self::RequestLayoutState,
        interaction: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        state.fit(&self.text, bounds.size.width, window);
        let lines = state.lines.borrow();
        let lines = &lines.1;
        let height = state.line_height;
        let mut code = self.rich.as_ref().map(|rich| {
            (rich.line.styles.iter().filter(|(_, style)| style.code).peekable(), rich.theme.bg[2])
        });
        let mut start = 0;
        for (index, line) in lines.iter().enumerate() {
            let origin = bounds.origin + point(px(0.), height * index as f32);
            let end = start + line.len();
            if let Some((spans, color)) = &mut code {
                while let Some((range, _)) = spans.peek() {
                    if range.start >= end { break; }
                    let x = line.x_for_index(range.start.saturating_sub(start));
                    let right = line.x_for_index(range.end.min(end) - start);
                    let chip = Bounds::new(
                        origin + point(x, px(2.)), size(right - x, height - px(4.)),
                    );
                    window.paint_quad(fill(chip, rgb(*color)).corner_radii(px(3.)));
                    if range.end > end { break; }
                    spans.next();
                }
            }
            if let Err(error) = line.paint_background(origin, height, window, cx) {
                hisyocode_core::dlog::err("prose.paint", &error.to_string());
            }
            if let Err(error) = line.paint(origin, height, window, cx) {
                hisyocode_core::dlog::err("prose.paint", &error.to_string());
            }
            start = end;
        }
        if let Some(span) = &self.span {
            span.paint_prose(bounds, &lines, height, window, cx);
        }
        if let Some(interaction) = interaction {
            for overlay in &mut interaction.links {
                overlay.paint(window, cx);
            }
        }
    }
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

    #[gpui::test]
    fn min_content_width_is_the_widest_unbreakable_piece(cx: &mut gpui::TestAppContext) {
        // 最小幅を一行の全幅で答えると、欄とほぼ同じ幅の段落が幅 0 で割った高さのまま置かれ、
        // 下に大きな空白ができた。最小幅は割れる単位ごとの最大幅で答え、描く行も確定した幅で割る。
        let cx = cx.add_empty_window();
        let (state, _) = cx.draw(
            point(px(0.), px(0.)),
            size(AvailableSpace::MinContent, AvailableSpace::MinContent),
            |_, _| Prose::new("あいうえお", Vec::new()),
        );
        assert_eq!(state.lines.borrow().1.len(), 5);
        let (state, _) = cx.draw(
            point(px(0.), px(0.)),
            size(AvailableSpace::Definite(px(1000.)), AvailableSpace::MinContent),
            |_, _| Prose::new("あいうえお", Vec::new()),
        );
        assert_eq!(state.lines.borrow().1.len(), 1);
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
        assert_eq!(lines("「あ」、", 2.), ["「あ", "」、"]);
    }

    #[test]
    fn breaks_a_run_that_kinsoku_cannot_break_instead_of_overflowing() {
        let text = format!("なんで続けちゃダメなことあるの{}", "？".repeat(12));
        let wrapped = lines(&text, 10.);
        assert_eq!(wrapped.concat(), text);
        assert!(wrapped.iter().all(|line| line.chars().count() <= 10), "{wrapped:?}");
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
