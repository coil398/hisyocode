//! Measured soft wrapping for prose. Ranges refer to the original UTF-8 text.

use std::{cell::RefCell, ops::Range, rc::Rc};

use gpui::{
    point, px, size, App, AvailableSpace, Bounds, Element, ElementId, GlobalElementId,
    HighlightStyle, InspectorElementId, IntoElement, LayoutId, Pixels, ShapedLine, SharedString,
    Style, TextRun, TextStyle, WhiteSpace, Window,
};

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

pub(crate) struct Prose {
    text: SharedString,
    highlights: Vec<(Range<usize>, HighlightStyle)>,
    transcript: Option<crate::root::TranscriptSpan>,
}

impl Prose {
    pub(crate) fn new(text: &str, highlights: Vec<(Range<usize>, HighlightStyle)>) -> Self {
        Self {
            text: if text.is_empty() {
                " ".into()
            } else {
                text.to_owned().into()
            },
            highlights,
            transcript: None,
        }
    }

    pub(crate) fn selectable(mut self, span: crate::root::TranscriptSpan) -> Self {
        self.transcript = Some(span);
        self
    }
}

impl IntoElement for Prose {
    type Element = Self;

    fn into_element(self) -> Self {
        self
    }
}

impl Element for Prose {
    type RequestLayoutState = (Rc<RefCell<Vec<ShapedLine>>>, Pixels);
    type PrepaintState = ();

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
        let runs = styled_runs(&self.text, &style, &self.highlights);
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
        _: Bounds<Pixels>,
        _: &mut Self::RequestLayoutState,
        _: &mut Window,
        _: &mut App,
    ) {
    }

    fn paint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        (lines, height): &mut Self::RequestLayoutState,
        _: &mut (),
        window: &mut Window,
        cx: &mut App,
    ) {
        let lines = lines.borrow();
        for (index, line) in lines.iter().enumerate() {
            let origin = bounds.origin + point(px(0.), *height * index as f32);
            if let Err(error) = line
                .paint_background(origin, *height, window, cx)
                .and_then(|()| line.paint(origin, *height, window, cx))
            {
                hisyocode_core::dlog::err("prose.paint", &error.to_string());
            }
        }
        if let Some(span) = &self.transcript {
            span.paint_prose(bounds, &lines, *height, window, cx);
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
