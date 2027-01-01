use std::{borrow::Cow, ops::Range, sync::Arc};

use hisyocode_core::session::conversation_image::ConversationImage;
use pulldown_cmark::{Alignment, CodeBlockKind, Event, Options, Parser, Tag, TagEnd};

use crate::transcript::link::Target;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct Style {
    pub bold: bool,
    pub italic: bool,
    pub strike: bool,
    pub code: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Line {
    pub text: String,
    pub styles: Vec<(Range<usize>, Style)>,
    pub links: Vec<(Range<usize>, Target)>,
    pub offset: usize,
}

#[derive(Debug, PartialEq)]
pub(crate) enum Block {
    Text {
        heading: u8,
        lines: Vec<Arc<Line>>,
    },
    Quote(Vec<Block>),
    List(Vec<Item>),
    Code {
        language: Option<String>,
        text: Arc<str>,
        lines: Vec<Arc<Line>>,
    },
    Math { text: String, range: Range<usize> },
    Table {
        align: Vec<Alignment>,
        rows: Vec<Vec<Arc<Line>>>,
        widths: Vec<f32>,
        numeric: Vec<bool>,
    },
    Images(Vec<ConversationImage>),
    Rule,
}

#[derive(Debug, PartialEq)]
pub(crate) struct Item {
    pub marker: String,
    pub checked: Option<bool>,
    pub blocks: Vec<Block>,
}

#[derive(Debug, Default)]
pub(crate) struct Document {
    pub blocks: Vec<Block>,
    pub plain: Arc<str>,
}

#[derive(Default)]
struct Span {
    text: String,
    style: Style,
    target: Option<Target>,
    math: bool,
    task: Option<bool>,
    image: Option<ConversationImage>,
}

// The composer appends a section per attachment type, separated by blank lines.
pub(crate) fn without_attachment_refs(mut message: &str) -> &str {
    loop {
        let (body, section) = message.rsplit_once("\n\n").unwrap_or(("", message));
        let Some((heading, paths)) = section.split_once('\n') else { break };
        if !matches!(heading, "添付:" | "添付画像:") || paths.is_empty()
            || !paths.lines().all(|path| path.starts_with('/') || path.starts_with("\\\\")
                || matches!(path.as_bytes(), [b'A'..=b'Z' | b'a'..=b'z', b':', b'/' | b'\\', ..]))
        {
            break;
        }
        message = body;
    }
    message
}

pub(crate) fn parse_message(source: &str) -> Document {
    let body = without_attachment_refs(source);
    parse_with_attachments(body, source[body.len()..].trim_start_matches('\n'))
}

pub(crate) fn parse(source: &str) -> Document {
    parse_with_attachments(source, "")
}

fn parse_with_attachments(source: &str, attachments: &str) -> Document {
    let options = Options::ENABLE_TABLES
        | Options::ENABLE_STRIKETHROUGH
        | Options::ENABLE_TASKLISTS
        | Options::ENABLE_MATH;
    let source = latex_delimiters(source, options);
    let mut parser = Parser::new_ext(&source, options);
    let (mut blocks, _) = blocks(&mut parser, None, 0);
    // A path is one literal link. Markdown would consume the separator before a dot in Windows paths.
    for section in attachments.split_terminator("\n\n") {
        let mut paths = section.lines();
        let Some(heading) = paths.next() else { continue };
        let mut lines = vec![Arc::new(Line { text: heading.into(), ..Default::default() })];
        for path in paths {
            let target = Target::File { path: path.into(), line: None };
            let mut line = Line::default();
            append(&mut line, &target.label(""), Style::default(), Some(target));
            lines.push(Arc::new(line));
        }
        blocks.push(Block::Text { heading: 0, lines });
    }
    let mut plain = String::new();
    index_blocks(&mut blocks, &mut plain);
    Document {
        blocks,
        plain: plain.into(),
    }
}

// Use Markdown's source offsets so TeX delimiters in code and destinations stay literal.
fn latex_delimiters(source: &str, options: Options) -> Cow<'_, str> {
    if !source.contains(r"\(") && !source.contains(r"\[") {
        return Cow::Borrowed(source);
    }
    let mut converted = String::new();
    let mut copied = 0;
    let mut opening = None;
    for (event, range) in Parser::new_ext(source, options).into_offset_iter() {
        let marker = match event {
            Event::Text(_) => range
                .start
                .checked_sub(1)
                .and_then(|i| source.as_bytes().get(i..i + 2).map(|marker| (i, marker))),
            Event::End(
                TagEnd::Paragraph | TagEnd::Item | TagEnd::Heading(_) | TagEnd::TableCell,
            ) => {
                opening = None;
                None
            }
            _ => None,
        };
        match marker {
            Some((at, b"\\(")) => opening = Some((at, b')', "$")),
            Some((at, b"\\[")) => opening = Some((at, b']', "$$")),
            Some((at, [b'\\', close])) => {
                if let Some((start, _, dollars)) = opening.filter(|(_, d, _)| d == close) {
                    let body = source[start + 2..at].trim();
                    if !body.is_empty() {
                        converted.push_str(&source[copied..start]);
                        converted.push_str(dollars);
                        converted.push_str(body);
                        converted.push_str(dollars);
                        copied = at + 2;
                    }
                    opening = None;
                }
            }
            _ => {}
        }
    }
    if copied == 0 {
        Cow::Borrowed(source)
    } else {
        converted.push_str(&source[copied..]);
        Cow::Owned(converted)
    }
}

fn blocks<'a>(
    events: &mut impl Iterator<Item = Event<'a>>,
    end: Option<TagEnd>,
    depth: usize,
) -> (Vec<Block>, Option<bool>) {
    // Keep exceptionally deep documents off the recursive layout and drop stacks.
    if depth == 64 {
        skip_container(events);
        return (Vec::new(), None);
    }
    let mut result = Vec::new();
    let mut checked = None;
    let mut loose = Vec::new();
    while let Some(event) = events.next() {
        let block = match event {
            Event::End(tag) if Some(tag) == end => break,
            Event::Start(Tag::Paragraph) => {
                flush_text(
                    &mut result,
                    &mut checked,
                    0,
                    inlines(events, TagEnd::Paragraph, Style::default(), 0),
                );
                continue;
            }
            Event::Start(Tag::Heading { level, .. }) => {
                flush_text(
                    &mut result,
                    &mut checked,
                    level as u8,
                    inlines(events, TagEnd::Heading(level), Style::default(), 0),
                );
                continue;
            }
            Event::Start(Tag::BlockQuote(kind)) => {
                Block::Quote(blocks(events, Some(TagEnd::BlockQuote(kind)), depth + 1).0)
            }
            Event::Start(Tag::List(start)) => {
                let mut items = Vec::new();
                while let Some(Event::Start(Tag::Item)) = events.next() {
                    let (children, checked) = blocks(events, Some(TagEnd::Item), depth + 1);
                    let marker = start.map_or_else(
                        || "•".into(),
                        |start| format!("{}.", start + items.len() as u64),
                    );
                    items.push(Item {
                        marker,
                        checked,
                        blocks: children,
                    });
                }
                Block::List(items)
            }
            Event::Start(Tag::CodeBlock(kind)) => {
                let language = match kind {
                    CodeBlockKind::Fenced(info) => {
                        info.split_whitespace().next().map(str::to_owned)
                    }
                    CodeBlockKind::Indented => None,
                };
                let mut text = String::new();
                for event in events.by_ref() {
                    match event {
                        Event::End(TagEnd::CodeBlock) => break,
                        Event::Text(part) => text.push_str(&part),
                        _ => {}
                    }
                }
                if language.as_deref() == Some("math") {
                    Block::Math { text: text.trim_end_matches('\n').into(), range: 0..0 }
                } else {
                    let lines = text
                        .strip_suffix('\n')
                        .unwrap_or(&text)
                        .split('\n')
                        .map(|text| {
                            Arc::new(Line {
                                text: text.to_owned(),
                                ..Default::default()
                            })
                        })
                        .collect();
                    Block::Code {
                        language,
                        text: text.into(),
                        lines,
                    }
                }
            }
            Event::Start(Tag::Table(align)) => {
                let rows = table(events);
                let mut widths = vec![100.; align.len()];
                for row in &rows {
                    for (cell, width) in row.iter().zip(&mut widths) {
                        let units: f32 = cell
                            .text
                            .chars()
                            .map(|ch| if ch.is_ascii() { 8. } else { 16. })
                            .sum();
                        *width = f32::max(*width, (units + 24.).min(300.));
                    }
                }
                let numeric = (0..align.len()).map(|index| {
                    rows.len() > 1 && rows[1..].iter().all(|row| row.get(index).is_some_and(|cell| {
                        cell.text.trim().parse::<f64>().is_ok_and(f64::is_finite)
                    }))
                }).collect();
                Block::Table {
                    align,
                    rows,
                    widths,
                    numeric,
                }
            }
            Event::Rule => Block::Rule,
            other => {
                inline(other, events, &mut loose, Style::default(), 0);
                continue;
            }
        };
        flush_text(&mut result, &mut checked, 0, std::mem::take(&mut loose));
        result.push(block);
    }
    flush_text(&mut result, &mut checked, 0, loose);
    (result, checked)
}

fn skip_container<'a>(events: &mut impl Iterator<Item = Event<'a>>) {
    let mut depth = 0;
    for event in events {
        match event {
            Event::Start(_) => depth += 1,
            Event::End(_) if depth == 0 => break,
            Event::End(_) => depth -= 1,
            _ => {}
        }
    }
}

fn inlines<'a>(
    events: &mut impl Iterator<Item = Event<'a>>,
    end: TagEnd,
    style: Style,
    depth: usize,
) -> Vec<Span> {
    if depth == 64 {
        skip_container(events);
        return Vec::new();
    }
    let mut spans = Vec::new();
    while let Some(event) = events.next() {
        if event == Event::End(end) {
            break;
        }
        inline(event, events, &mut spans, style, depth);
    }
    spans
}

fn inline<'a>(
    event: Event<'a>,
    events: &mut impl Iterator<Item = Event<'a>>,
    spans: &mut Vec<Span>,
    mut style: Style,
    depth: usize,
) {
    let text = match event {
        Event::Start(tag) => {
            if let Tag::Image { dest_url, .. } = &tag {
                let label: String = inlines(events, tag.to_end(), style, depth + 1)
                    .into_iter().map(|span| span.text).collect();
                spans.push(Span {
                    image: Some(ConversationImage::reference(dest_url, &label)),
                    text: label,
                    ..Span::default()
                });
                return;
            }
            match &tag {
                Tag::Emphasis => style.italic = true,
                Tag::Strong => style.bold = true,
                Tag::Strikethrough => style.strike = true,
                _ => {}
            }
            let mut children = inlines(events, tag.to_end(), style, depth + 1);
            if let Tag::Link { dest_url, .. } = tag {
                if let Some(target) = Target::parse(&dest_url, true) {
                    if matches!(target, Target::File { .. }) || children.is_empty() {
                        let style = children.first().map_or(style, |span| span.style);
                        children = vec![Span {
                            text: target.label(""),
                            style,
                            ..Default::default()
                        }];
                    }
                    for child in &mut children {
                        child.target = Some(target.clone());
                    }
                }
            }
            spans.extend(children);
            return;
        }
        Event::Text(text) | Event::Html(text) | Event::InlineHtml(text) => text,
        Event::Code(text) => {
            style.code = true;
            text
        }
        Event::InlineMath(text) => hisyocode_core::text::math::plain(&text).into(),
        Event::DisplayMath(text) => {
            spans.push(Span {
                text: text.into_string(),
                math: true,
                style,
                ..Default::default()
            });
            return;
        }
        Event::SoftBreak | Event::HardBreak => "\n".into(),
        Event::TaskListMarker(checked) => {
            spans.push(Span {
                task: Some(checked),
                ..Default::default()
            });
            return;
        }
        _ => return,
    };
    if !style.code {
        if let Some(last) = spans.last_mut().filter(|last| {
            !last.math && last.task.is_none() && last.target.is_none() && last.image.is_none() && last.style == style
        }) {
            last.text.push_str(&text);
            return;
        }
    }
    spans.push(Span {
        text: text.into_string(),
        style,
        ..Default::default()
    });
}

fn flush_text(blocks: &mut Vec<Block>, checked: &mut Option<bool>, heading: u8, spans: Vec<Span>) {
    let mut lines = Vec::new();
    for span in spans {
        if let Some(task) = span.task {
            *checked = Some(task);
        } else if span.math || span.image.is_some() {
            if !lines.is_empty() && lines.iter().any(|line: &Line| !line.text.trim().is_empty()) {
                blocks.push(Block::Text {
                    heading,
                    lines: std::mem::take(&mut lines)
                        .into_iter()
                        .map(Arc::new)
                        .collect(),
                });
            }
            lines.clear();
            if let Some(image) = span.image {
                if let Some(Block::Images(images)) = blocks.last_mut() {
                    images.push(image);
                } else {
                    blocks.push(Block::Images(vec![image]));
                }
            } else {
                blocks.push(Block::Math { text: span.text, range: 0..0 });
            }
        } else {
            push_lines(&mut lines, span);
        }
    }
    if lines.iter().any(|line| !line.text.trim().is_empty()) || heading > 0 {
        blocks.push(Block::Text {
            heading,
            lines: lines.into_iter().map(Arc::new).collect(),
        });
    }
}

fn push_lines(lines: &mut Vec<Line>, span: Span) {
    if lines.is_empty() {
        lines.push(Line::default());
    }
    for (index, part) in span.text.split('\n').enumerate() {
        if index > 0 {
            lines.push(Line::default());
        }
        let line = lines.last_mut().unwrap();
        if let Some(target) = &span.target {
            append(line, part, span.style, Some(target.clone()));
        } else if span.style.code {
            if let Some(target @ Target::File { .. }) = Target::parse(part, false) {
                append(line, &target.label(""), span.style, Some(target));
            } else {
                append(line, part, span.style, None);
            }
        } else {
            linkify(line, part, span.style);
        }
    }
}

fn append(line: &mut Line, text: &str, style: Style, target: Option<Target>) {
    if text.is_empty() {
        return;
    }
    let start = line.text.len();
    line.text.push_str(text);
    let range = start..line.text.len();
    if style != Style::default() {
        if let Some((previous, _)) = line
            .styles
            .last_mut()
            .filter(|(previous, last)| previous.end == start && *last == style)
        {
            previous.end = range.end;
        } else {
            line.styles.push((range.clone(), style));
        }
    }
    if let Some(target) = target {
        if let Some((previous, _)) = line
            .links
            .last_mut()
            .filter(|(previous, link)| previous.end == range.start && *link == target)
        {
            previous.end = range.end;
        } else {
            line.links.push((range, target));
        }
    }
}

fn linkify(line: &mut Line, text: &str, style: Style) {
    let separator =
        |ch: char| ch.is_whitespace() || "「」『』【】〈〉（）！？、。。，<>\u{3000}".contains(ch);
    let mut start = 0;
    for word in text.split_inclusive(separator) {
        let token = word.trim_end_matches(separator);
        let candidate = token.trim_start_matches(['(', '[', '{', '"', '\'']);
        let pos = start + token.len() - candidate.len();
        if !candidate.starts_with("www.") && !candidate.contains([':', '/', '\\']) {
            append(line, word, style, None);
            start += word.len();
            continue;
        }
        let candidate = trim_link_end(candidate);
        let web = candidate
            .strip_prefix("www.")
            .filter(|rest| rest.contains('.'));
        let target = if web.is_some() {
            Target::parse(&format!("https://{candidate}"), false)
        } else if candidate.contains([':', '/', '\\']) {
            Target::parse(candidate, false)
        } else {
            None
        };
        if let Some(target) = target {
            append(line, &text[start..pos], style, None);
            let label = target.label(web.map_or("", |_| candidate));
            append(line, &label, style, Some(target));
            append(line, &word[pos - start + candidate.len()..], style, None);
        } else {
            append(line, word, style, None);
        }
        start += word.len();
    }
}

fn trim_link_end(candidate: &str) -> &str {
    let mut excess = [0i32; 3];
    for ch in candidate.bytes() {
        match ch {
            b'(' => excess[0] -= 1,
            b')' => excess[0] += 1,
            b'[' => excess[1] -= 1,
            b']' => excess[1] += 1,
            b'{' => excess[2] -= 1,
            b'}' => excess[2] += 1,
            _ => {}
        }
    }
    candidate.trim_end_matches(|ch| {
        let index = match ch {
            ')' => 0,
            ']' => 1,
            '}' => 2,
            '.' | ',' | '!' | '?' | ';' | '"' | '\'' => return true,
            _ => return false,
        };
        excess[index] -= 1;
        excess[index] >= 0
    })
}

fn table<'a>(events: &mut impl Iterator<Item = Event<'a>>) -> Vec<Vec<Arc<Line>>> {
    let mut rows = Vec::new();
    let mut row = Vec::new();
    while let Some(event) = events.next() {
        match event {
            Event::Start(Tag::TableCell) => {
                let mut cells = Vec::new();
                for mut span in inlines(events, TagEnd::TableCell, Style::default(), 0) {
                    if span.math {
                        span.text = hisyocode_core::text::math::plain(&span.text);
                    }
                    push_lines(&mut cells, span);
                }
                row.push(Arc::new(cells.pop().unwrap_or_default()));
            }
            Event::End(TagEnd::TableHead | TagEnd::TableRow) => {
                rows.push(std::mem::take(&mut row));
            }
            Event::End(TagEnd::Table) => break,
            _ => {}
        }
    }
    rows
}

fn index_blocks(blocks: &mut [Block], plain: &mut String) {
    fn index(line: &mut Line, plain: &mut String, delimiter: char) {
        line.offset = plain.len();
        plain.push_str(&line.text);
        plain.push(delimiter);
    }
    for block in blocks {
        match block {
            Block::Text { lines, .. } | Block::Code { lines, .. } => {
                for line in lines {
                    index(Arc::get_mut(line).unwrap(), plain, '\n');
                }
            }
            Block::Quote(children) => index_blocks(children, plain),
            Block::List(items) => {
                for item in items {
                    if let Some(checked) = item.checked {
                        plain.push_str(if checked { "[x] " } else { "[ ] " });
                    } else {
                        plain.push_str(&item.marker);
                        plain.push(' ');
                    }
                    index_blocks(&mut item.blocks, plain);
                }
            }
            Block::Math { text, range } => {
                let start = plain.len();
                plain.push_str(&hisyocode_core::text::math::plain(text));
                *range = start..plain.len();
                plain.push('\n');
            }
            Block::Table { rows, .. } => {
                for row in rows {
                    let last = row.len().saturating_sub(1);
                    for (i, cell) in row.iter_mut().enumerate() {
                        index(
                            Arc::get_mut(cell).unwrap(),
                            plain,
                            if i == last { '\n' } else { '\t' },
                        );
                    }
                }
            }
            Block::Images(images) => {
                for image in images {
                    plain.push_str(&image.label);
                    plain.push('\n');
                }
            }
            Block::Rule => plain.push('\n'),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pasted_files_keep_their_exact_paths_and_separate_links() {
        let first = r"C:\Users\A B\.hisyocode\attachments\text-1-111\貼り付け.txt";
        let second = r"C:\Users\A B\.hisyocode\attachments\text-1-222\貼り付け.txt";
        let source = format!("添付:\n{first}\n{second}");
        let doc = parse_message(&source);
        let [Block::Text { lines, .. }] = doc.blocks.as_slice() else { panic!() };
        assert_eq!(doc.plain.as_ref(), "添付:\n貼り付け.txt\n貼り付け.txt\n");
        for (line, path) in lines[1..].iter().zip([first, second]) {
            assert_eq!(line.links, vec![(0..line.text.len(), Target::File { path: path.into(), line: None })]);
        }
        let with_body = format!("**確認**\n\n{source}\n\n添付画像:\n/tmp/a [1].png");
        assert_eq!(parse_message(&with_body).plain.as_ref(), "確認\n添付:\n貼り付け.txt\n貼り付け.txt\n添付画像:\na [1].png\n");
    }

    #[test]
    fn parses_headings_paragraphs_styles_links_and_rule() {
        let doc = parse("# 見出し\n\n**太字** *斜体* ~~取消~~ `code` [公式](https://example.com)\nhttps://example.org/a_(b).\n\n---\n");
        assert!(matches!(&doc.blocks[0], Block::Text { heading: 1, .. }));
        let Block::Text { heading: 0, lines } = &doc.blocks[1] else {
            panic!("{doc:?}")
        };
        assert_eq!(lines[0].text, "太字 斜体 取消 code 公式");
        assert!(lines[0].styles.iter().any(|(_, s)| s.bold));
        assert!(lines[0].styles.iter().any(|(_, s)| s.italic));
        assert!(lines[0].styles.iter().any(|(_, s)| s.strike));
        assert!(lines[0].styles.iter().any(|(_, s)| s.code));
        assert_eq!(
            lines[0].links[0].1,
            Target::Web("https://example.com".into())
        );
        assert_eq!(
            lines[1].links[0].1,
            Target::Web("https://example.org/a_(b)".into())
        );
        assert!(matches!(&doc.blocks[2], Block::Rule));
    }

    #[test]
    fn parses_nested_lists_tasks_quotes_and_numbering() {
        let doc = parse(
            "7. 一つ目\n   - [x] 完了\n\n     3. 入れ子\n   - [ ] 未着手\n7. 二つ目\n\n> 引用\n",
        );
        let Block::List(items) = &doc.blocks[0] else {
            panic!("{doc:?}")
        };
        assert_eq!(
            items.iter().map(|i| i.marker.as_str()).collect::<Vec<_>>(),
            ["7.", "8."]
        );
        let Block::List(nested) = &items[0].blocks[1] else {
            panic!("{doc:?}")
        };
        assert_eq!(nested[0].checked, Some(true));
        assert_eq!(nested[1].checked, Some(false));
        let Block::List(deeper) = &nested[0].blocks[1] else {
            panic!("{doc:?}")
        };
        assert_eq!(deeper[0].marker, "3.");
        assert!(matches!(&doc.blocks[1], Block::Quote(_)));
    }

    #[test]
    fn preserves_math_forms_without_converting_code_or_currency() {
        let doc = parse(r"式 \(x^2\) と `\(y\)` と $5 and $10");
        assert_eq!(doc.plain.as_ref(), "式 x² と \\(y\\) と $5 and $10\n");
        assert!(matches!(&parse(r"\[a^2\]").blocks[0], Block::Math { text, range } if text == "a^2" && *range == (0..3)));
    }

    #[test]
    fn parses_tables_code_and_short_file_links() {
        let doc = parse("| 名称 | 値 |\n| :--- | ---: |\n| [source](file:///home/me/project/source.rs#L42) | **42** |\n\n~~~rs extra\nlet x = \"**raw**\";\n~~~");
        let Block::Table { align, rows, .. } = &doc.blocks[0] else {
            panic!("{doc:?}")
        };
        assert_eq!(align, &[Alignment::Left, Alignment::Right]);
        assert_eq!(rows[1][0].text, "source.rs:42");
        assert_eq!(
            rows[1][0].links[0].1.tooltip(),
            "/home/me/project/source.rs:42"
        );
        assert_eq!(
            &doc.plain[rows[1][0].offset..][.."source.rs:42".len()],
            "source.rs:42"
        );
        let Block::Code {
            language,
            text,
            lines,
        } = &doc.blocks[1]
        else {
            panic!("{doc:?}")
        };
        assert_eq!(language.as_deref(), Some("rs"));
        assert_eq!(text.as_ref(), "let x = \"**raw**\";\n");
        assert_eq!(lines[0].text, text.trim_end());
        assert!(lines[0].styles.is_empty());
    }
}
