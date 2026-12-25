use std::ops::Range;

use gpui::{
    px, rgb, FontStyle, FontWeight, HighlightStyle, StrikethroughStyle, TextRun, TextStyle,
};
use pulldown_cmark::{CodeBlockKind, Event, LinkType, Options, Parser, Tag, TagEnd};

use crate::theme::{self, Theme};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Mark {
    Bold,
    Italic,
    Strike,
    CodeBlock,
    InlineCode,
    Link,
    Marker,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct MarkdownStyle(u8);

impl MarkdownStyle {
    fn has(self, mark: Mark) -> bool {
        self.0 & (1 << mark as usize) != 0
    }

    fn apply(self, style: &mut TextStyle, theme: Theme) {
        if self.has(Mark::Bold) {
            style.font_weight = FontWeight::BOLD;
        }
        if self.has(Mark::Italic) {
            style.font_style = FontStyle::Italic;
        }
        if self.has(Mark::Strike) {
            style.strikethrough = Some(StrikethroughStyle {
                thickness: px(1.),
                color: None,
            });
        }
        if self.has(Mark::CodeBlock) || self.has(Mark::InlineCode) {
            style.font_family = theme::font_mono().into();
        }
        if self.has(Mark::InlineCode) {
            style.background_color = Some(rgb(theme.log).into());
        }
        if self.has(Mark::Marker) {
            style.color = rgb(theme.fg[2]).into();
        } else if self.has(Mark::Link) {
            style.color = rgb(theme.accent).into();
        }
    }
}

pub(super) type MarkdownHighlights = Vec<(Range<usize>, MarkdownStyle)>;

pub(super) fn highlights(source: &str) -> MarkdownHighlights {
    let mut endpoints = Vec::new();
    let mut mark = |range: Range<usize>, mark: Mark| {
        if !range.is_empty() {
            endpoints.push((range.start, mark, true));
            endpoints.push((range.end, mark, false));
        }
    };
    let mut code_block = None;
    let mut code_text = Vec::new();
    let mut link_label_end = None;
    for (event, range) in Parser::new_ext(source, Options::ENABLE_STRIKETHROUGH).into_offset_iter()
    {
        if let Some(end) = &mut link_label_end {
            if !matches!(event, Event::End(TagEnd::Link)) {
                *end = range.end.max(*end);
            }
        }
        let raw = &source[range.clone()];
        let inline = match event {
            Event::Start(Tag::Strong) => Some((Mark::Bold, 2)),
            Event::Start(Tag::Emphasis) => Some((Mark::Italic, 1)),
            Event::Start(Tag::Strikethrough) if raw.starts_with("~~") && raw.ends_with("~~") => {
                Some((Mark::Strike, 2))
            }
            Event::Code(_) => Some((Mark::InlineCode, backticks(raw))),
            _ => None,
        };
        if let Some((style, delimiter)) = inline {
            let body = range.start + delimiter..range.end - delimiter;
            mark(range.start..body.start, Mark::Marker);
            mark(body.clone(), style);
            mark(body.end..range.end, Mark::Marker);
            continue;
        }

        match event {
            Event::Start(Tag::Heading { .. }) => {
                let line = raw.trim_start_matches([' ', '\t']);
                let hashes = line.bytes().take_while(|&byte| byte == b'#').count();
                if hashes > 0 && line[hashes..].starts_with([' ', '\t']) {
                    let start = range.start + raw.len() - line.len();
                    let content = line[hashes..].trim_end();
                    let title = content.trim_end_matches('#');
                    let end = if title.ends_with([' ', '\t']) {
                        title.len()
                    } else {
                        content.len()
                    };
                    mark(start..start + hashes, Mark::Marker);
                    mark(start + hashes..start + hashes + end, Mark::Bold);
                    mark(
                        start + hashes + end..start + hashes + content.len(),
                        Mark::Marker,
                    );
                }
            }
            Event::Start(Tag::Item) => {
                let content = raw.trim_start_matches([' ', '\t']);
                let marker = content
                    .split([' ', '\t', '\r', '\n'])
                    .next()
                    .unwrap_or_default();
                if matches!(marker, "-" | "*")
                    || marker.strip_suffix('.').is_some_and(|digits| {
                        !digits.is_empty() && digits.bytes().all(|byte| byte.is_ascii_digit())
                    })
                {
                    let start = range.start + raw.len() - content.len();
                    mark(start..start + marker.len(), Mark::Marker);
                }
            }
            Event::Start(Tag::CodeBlock(kind)) => {
                let fenced = matches!(kind, CodeBlockKind::Fenced(_));
                code_block = Some(fenced);
                let opening = raw.trim_start_matches([' ', '\t']);
                let fence = backticks(opening);
                if fenced && fence >= 3 {
                    let start = range.start + raw.len() - opening.len();
                    mark(start..start + fence, Mark::Marker);
                    if let Some((_, last)) = raw.rsplit_once('\n') {
                        let closing = last.trim_start_matches([' ', '\t', '>']);
                        let ticks = backticks(closing);
                        if ticks >= fence && closing[ticks..].trim().is_empty() {
                            let start = range.end - closing.len();
                            mark(start..start + ticks, Mark::Marker);
                        }
                    }
                }
            }
            Event::End(TagEnd::CodeBlock) => code_block = None,
            Event::Text(_) => {
                if let Some(fenced) = code_block {
                    code_text.push(range.clone());
                    if fenced {
                        mark(range, Mark::CodeBlock);
                    }
                }
            }
            Event::Start(Tag::Link {
                link_type: LinkType::Inline,
                ..
            }) => {
                link_label_end = Some(range.start + 1);
            }
            Event::End(TagEnd::Link) => {
                if let Some(label_end) = link_label_end.take() {
                    if let Some(close) = source[label_end..range.end].find("](") {
                        let end = label_end + close;
                        mark(range.start..range.start + 1, Mark::Marker);
                        mark(range.start + 1..end, Mark::Link);
                        mark(end..range.end, Mark::Marker);
                    }
                }
            }
            _ => {}
        }
    }

    // A single block quote can have a marker on each source line.
    let mut code_text = code_text.into_iter().peekable();
    let mut line_start = 0;
    for line in source.split_inclusive('\n') {
        let mut rest = line;
        while let Some(after) = rest.trim_start_matches(' ').strip_prefix('>') {
            let start = line_start + line.len() - after.len() - 1;
            while code_text.peek().is_some_and(|range| range.end <= start) {
                code_text.next();
            }
            if code_text.peek().is_some_and(|range| range.contains(&start)) {
                break;
            }
            mark(start..start + 1, Mark::Marker);
            rest = after;
        }
        line_start += line.len();
    }

    // Flatten overlapping Markdown ranges into ordered, non-overlapping byte spans.
    endpoints.sort_unstable_by_key(|&(at, _, _)| at);
    let mut counts = [0; Mark::Marker as usize + 1];
    let mut style = MarkdownStyle::default();
    let mut start = 0;
    let mut spans = Vec::new();
    for (end, mark, opening) in endpoints {
        if start < end && style.0 != 0 {
            spans.push((start..end, style));
        }
        let index = mark as usize;
        if opening {
            counts[index] += 1;
            style.0 |= 1 << index;
        } else {
            counts[index] -= 1;
            if counts[index] == 0 {
                style.0 &= !(1 << index);
            }
        }
        start = end;
    }
    spans
}

fn backticks(text: &str) -> usize {
    text.bytes().take_while(|&byte| byte == b'`').count()
}

pub(super) fn text_runs(
    len: usize,
    base: &TextStyle,
    theme: Theme,
    markdown: &MarkdownHighlights,
    composition: &[(Range<usize>, HighlightStyle)],
) -> Vec<TextRun> {
    let mut markdown = markdown.iter().peekable();
    let mut composition = composition.iter().peekable();
    let mut start = 0;
    let mut runs = Vec::new();
    while start < len {
        while markdown.peek().is_some_and(|(range, _)| range.end <= start) {
            markdown.next();
        }
        while composition
            .peek()
            .is_some_and(|(range, _)| range.end <= start)
        {
            composition.next();
        }

        let mut end = len;
        let mut style = base.clone();
        if let Some((range, markdown)) = markdown.peek() {
            if range.contains(&start) {
                markdown.apply(&mut style, theme);
                end = end.min(range.end);
            } else {
                end = end.min(range.start);
            }
        }
        if let Some((range, highlight)) = composition.peek() {
            if range.contains(&start) {
                style = style.highlight(*highlight);
                end = end.min(range.end);
            } else {
                end = end.min(range.start);
            }
        }
        runs.push(style.to_run(end - start));
        start = end;
    }
    runs
}

#[cfg(test)]
mod tests {
    use super::*;

    fn marked_text(source: &str, mark: Mark) -> Vec<&str> {
        highlights(source)
            .into_iter()
            .filter(|(_, style)| style.has(mark))
            .map(|(range, _)| &source[range])
            .collect()
    }

    #[test]
    fn inline_markdown_preserves_source_ranges() {
        let source =
            "**太字** __bold__ *斜体* _italic_ `**code**` [リンク](https://example.com) ~~削除~~";
        assert_eq!(marked_text(source, Mark::Bold), ["太字", "bold"]);
        assert_eq!(marked_text(source, Mark::Italic), ["斜体", "italic"]);
        assert_eq!(marked_text(source, Mark::InlineCode), ["**code**"]);
        assert_eq!(marked_text(source, Mark::Link), ["リンク"]);
        assert_eq!(marked_text(source, Mark::Strike), ["削除"]);
        assert_eq!(
            marked_text(source, Mark::Marker),
            [
                "**",
                "**",
                "__",
                "__",
                "*",
                "*",
                "_",
                "_",
                "`",
                "`",
                "[",
                "](https://example.com)",
                "~~",
                "~~",
            ]
        );
    }

    #[test]
    fn line_markdown_uses_source_markers_and_keeps_fenced_code_literal() {
        for level in 1..=6 {
            let hashes = "#".repeat(level);
            let source = format!("{hashes} 見出し");
            assert_eq!(marked_text(&source, Mark::Bold), [" 見出し"]);
            assert_eq!(marked_text(&source, Mark::Marker), [hashes]);
        }
        let source = "- item\n* item\n\n1. item\n2. item\n\n> quote\n> quote\n\n```rust\n**太字**\n> code\n```\n**太字**";
        assert_eq!(
            marked_text(source, Mark::Marker),
            ["-", "*", "1.", "2.", ">", ">", "```", "```", "**", "**"]
        );
        assert_eq!(
            marked_text(source, Mark::CodeBlock).concat(),
            "**太字**\n> code\n"
        );
        assert_eq!(marked_text(source, Mark::Bold), ["太字"]);
    }

    #[test]
    fn incomplete_or_escaped_inline_markup_stays_plain() {
        for source in [
            "**abc",
            "__abc",
            "*abc",
            "_abc",
            "`abc",
            "~~abc",
            "[abc](url",
            r"\*abc\*",
            "~abc~",
        ] {
            assert!(highlights(source).is_empty(), "{source:?}");
        }
    }

    #[test]
    fn adjacent_and_nested_markup_keeps_disjoint_ranges() {
        let source = "***太字と斜体***[リンク](example.com/foo](bar))";
        assert_eq!(marked_text(source, Mark::Bold), ["太字と斜体"]);
        assert_eq!(marked_text(source, Mark::Link), ["リンク"]);
        let spans = highlights(source);
        assert!(spans
            .windows(2)
            .all(|pair| pair[0].0.end <= pair[1].0.start));
        let inner = spans
            .iter()
            .find(|(range, _)| &source[range.clone()] == "太字と斜体")
            .unwrap();
        assert!(inner.1.has(Mark::Italic));
    }
}
