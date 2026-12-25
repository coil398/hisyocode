//! 小さな Markdown 分解。外部パーサは使わない。見出し・リスト・フェンス・段落だけ。

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Block {
    Heading { level: u8, text: String },
    Paragraph(String),
    List(Vec<String>),
    OrderedList(Vec<(String, String)>),
    Code { lang: Option<String>, text: String },
    Math { display: bool, text: String },
}

pub fn parse(input: &str) -> Vec<Block> {
    let mut blocks = Vec::new();
    let mut lines = input.lines().peekable();
    while let Some(line) = lines.next() {
        if let Some(rest) = line.strip_prefix("```") {
            let lang = {
                let lang = rest.trim();
                if lang.is_empty() {
                    None
                } else {
                    Some(lang.to_string())
                }
            };
            let body = lines.by_ref()
                .take_while(|row| row.trim_end() != "```")
                .collect::<Vec<_>>().join("\n");
            if lang.as_deref() == Some("math") {
                blocks.push(Block::Math {
                    display: true,
                    text: body,
                });
            } else {
                blocks.push(Block::Code { lang, text: body });
            }
            continue;
        }
        if let Some(heading) = heading(line) {
            blocks.push(heading);
            continue;
        }
        if is_list_item(line) {
            let mut items = vec![list_text(line)];
            while let Some(next) = lines.peek() {
                if is_list_item(next) {
                    items.push(list_text(lines.next().unwrap()));
                } else {
                    break;
                }
            }
            blocks.push(Block::List(items));
            continue;
        }
        if let Some(item) = ordered_item(line) {
            let mut items = vec![item];
            while let Some(next) = lines.next_if(|next| ordered_item(next).is_some()) {
                items.push(ordered_item(next).unwrap());
            }
            blocks.push(Block::OrderedList(items));
            continue;
        }
        if line.trim().is_empty() {
            continue;
        }
        let mut para = line.trim().to_string();
        while let Some(next) = lines.peek() {
            if next.trim().is_empty()
                || next.starts_with("```")
                || heading(next).is_some()
                || is_list_item(next)
                || ordered_item(next).is_some()
            {
                break;
            }
            para.push('\n');
            para.push_str(lines.next().unwrap().trim());
        }
        blocks.push(Block::Paragraph(para));
    }
    blocks
}

fn heading(line: &str) -> Option<Block> {
    let trimmed = line.trim_start();
    let mut level = 0u8;
    for ch in trimmed.chars() {
        if ch == '#' && level < 6 {
            level += 1;
        } else {
            break;
        }
    }
    if level == 0 {
        return None;
    }
    let rest = trimmed.get(level as usize..)?;
    if !rest.starts_with(' ') && !rest.is_empty() {
        return None;
    }
    Some(Block::Heading {
        level,
        text: rest.trim().to_string(),
    })
}

fn is_list_item(line: &str) -> bool {
    let t = line.trim_start();
    t.starts_with("- ") || t.starts_with("* ")
}

fn list_text(line: &str) -> String {
    let t = line.trim_start();
    t[2..].trim().to_string()
}

fn ordered_item(line: &str) -> Option<(String, String)> {
    let (number, text) = line.trim_start().split_once(". ")?;
    if number.is_empty() || !number.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    Some((format!("{number}."), text.trim().to_owned()))
}


#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MathPart {
    Text(String),
    Math { display: bool, text: String },
}

/// 段落内の `$...$` / `$$...$$` / `\(...\)` / `\[...\]` を分ける。
/// コードスパン内と `\$`、金額の `$` は本文のまま。閉じが無いものも本文のまま。
pub fn math_parts(input: &str) -> Vec<MathPart> {
    let mut parts = Vec::new();
    let mut buf = String::new();
    let chars: Vec<char> = input.chars().collect();
    let mut i = 0;

    fn flush_text(parts: &mut Vec<MathPart>, buf: &mut String) {
        if !buf.is_empty() {
            parts.push(MathPart::Text(std::mem::take(buf)));
        }
    }

    fn push_math(parts: &mut Vec<MathPart>, buf: &mut String, display: bool, text: String) {
        if text.is_empty() {
            return;
        }
        flush_text(parts, buf);
        parts.push(MathPart::Math { display, text });
    }

    while i < chars.len() {
        if chars[i] == '`' {
            if let Some(end) = code_span_end(&chars, i) {
                buf.extend(chars[i..end].iter());
                i = end;
                continue;
            }
            buf.push('`');
            i += 1;
            continue;
        }
        if chars[i] == '\\' && i + 1 < chars.len() && chars[i + 1] == '$' {
            buf.push('$');
            i += 2;
            continue;
        }
        if chars[i] == '\\' && i + 1 < chars.len() && chars[i + 1] == '[' {
            if let Some(end) = find_pair(&chars, i + 2, '\\', ']') {
                let text: String = chars[i + 2..end].iter().collect();
                i = end + 2;
                push_math(&mut parts, &mut buf, true, text);
                continue;
            }
            buf.push(chars[i]);
            i += 1;
            continue;
        }
        if chars[i] == '\\' && i + 1 < chars.len() && chars[i + 1] == '(' {
            if let Some(end) = find_pair(&chars, i + 2, '\\', ')') {
                let text: String = chars[i + 2..end].iter().collect();
                i = end + 2;
                push_math(&mut parts, &mut buf, false, text);
                continue;
            }
            buf.push(chars[i]);
            i += 1;
            continue;
        }
        if chars[i] == '$' {
            let display = i + 1 < chars.len() && chars[i + 1] == '$';
            if display {
                if let Some(end) = find_dollar_dollar(&chars, i + 2) {
                    let text: String = chars[i + 2..end].iter().collect();
                    i = end + 2;
                    push_math(&mut parts, &mut buf, true, text);
                    continue;
                }
                buf.push('$');
                i += 1;
                continue;
            }
            if i + 1 < chars.len() && chars[i + 1].is_ascii_digit() {
                buf.push('$');
                i += 1;
                continue;
            }
            if let Some(end) = find_inline_dollar(&chars, i + 1) {
                let text: String = chars[i + 1..end].iter().collect();
                i = end + 1;
                push_math(&mut parts, &mut buf, false, text);
                continue;
            }
            buf.push('$');
            i += 1;
            continue;
        }
        buf.push(chars[i]);
        i += 1;
    }
    if !buf.is_empty() {
        parts.push(MathPart::Text(buf));
    }
    if parts.is_empty() {
        parts.push(MathPart::Text(String::new()));
    }
    parts
}

/// Text はそのまま、Math は `math::plain`。
pub fn plain_with_math(input: &str) -> String {
    math_parts(input)
        .into_iter()
        .map(|part| match part {
            MathPart::Text(text) => text,
            MathPart::Math { text, .. } => crate::text::math::plain(&text),
        })
        .collect()
}

fn code_span_end(chars: &[char], start: usize) -> Option<usize> {
    let mut n = 0;
    while start + n < chars.len() && chars[start + n] == '`' {
        n += 1;
    }
    if n == 0 {
        return None;
    }
    let mut j = start + n;
    while j < chars.len() {
        if chars[j] == '`' {
            let mut m = 0;
            while j + m < chars.len() && chars[j + m] == '`' {
                m += 1;
            }
            if m == n {
                return Some(j + m);
            }
            j += m;
        } else {
            j += 1;
        }
    }
    None
}

fn find_inline_dollar(chars: &[char], start: usize) -> Option<usize> {
    if start >= chars.len() || chars[start].is_whitespace() || chars[start] == '$' || chars[start] == '\n' {
        return None;
    }
    let mut j = start;
    while j < chars.len() {
        if chars[j] == '\n' {
            return None;
        }
        if chars[j] == '\\' && j + 1 < chars.len() && (chars[j + 1] == '$' || chars[j + 1] == '\\') {
            j += 2;
            continue;
        }
        if chars[j] == '$' {
            if j > start && !chars[j - 1].is_whitespace() {
                return Some(j);
            }
            return None;
        }
        j += 1;
    }
    None
}

fn find_dollar_dollar(chars: &[char], start: usize) -> Option<usize> {
    let mut j = start;
    while j + 1 < chars.len() {
        if chars[j] == '$' && chars[j + 1] == '$' {
            return Some(j);
        }
        j += 1;
    }
    None
}

fn find_pair(chars: &[char], start: usize, first: char, second: char) -> Option<usize> {
    let mut j = start;
    while j + 1 < chars.len() {
        if chars[j] == first && chars[j + 1] == second {
            return Some(j);
        }
        j += 1;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_splits_headings_lists_code_and_paragraphs() {
        let blocks = parse("# Title\n\nhello\nworld\n\n- a\n- b\n\n```rs\nlet x = 1;\n```\n");
        assert_eq!(
            blocks,
            vec![
                Block::Heading {
                    level: 1,
                    text: "Title".into()
                },
                Block::Paragraph("hello\nworld".into()),
                Block::List(vec!["a".into(), "b".into()]),
                Block::Code {
                    lang: Some("rs".into()),
                    text: "let x = 1;".into()
                },
            ]
        );
    }

    #[test]
    fn math_parts_split_inline_and_display() {
        assert_eq!(
            math_parts("面積は $a^2$ です。"),
            vec![
                MathPart::Text("面積は ".into()),
                MathPart::Math {
                    display: false,
                    text: "a^2".into()
                },
                MathPart::Text(" です。".into()),
            ]
        );
        assert_eq!(
            math_parts("$$E=mc^2$$"),
            vec![MathPart::Math {
                display: true,
                text: "E=mc^2".into()
            }]
        );
        assert_eq!(
            math_parts("値段 $12"),
            vec![MathPart::Text("値段 $12".into())]
        );
        assert_eq!(
            math_parts(r"\(x\)"),
            vec![MathPart::Math {
                display: false,
                text: "x".into()
            }]
        );
        assert_eq!(
            math_parts(r"\[x\]"),
            vec![MathPart::Math {
                display: true,
                text: "x".into()
            }]
        );
        assert_eq!(
            math_parts("$5 and $10"),
            vec![MathPart::Text("$5 and $10".into())]
        );
        assert_eq!(
            math_parts(r"cost is \$5"),
            vec![MathPart::Text("cost is $5".into())]
        );
        assert_eq!(
            math_parts("code `$x$` and $y$"),
            vec![
                MathPart::Text("code `$x$` and ".into()),
                MathPart::Math {
                    display: false,
                    text: "y".into()
                },
            ]
        );
        assert_eq!(math_parts("$foo"), vec![MathPart::Text("$foo".into())]);
        assert!(math_parts("$$")
            .iter()
            .all(|part| !matches!(part, MathPart::Math { .. })));
        assert!(math_parts("$$$$")
            .iter()
            .all(|part| !matches!(part, MathPart::Math { .. })));
    }

    #[test]
    fn parse_math_fence_is_math_block() {
        assert_eq!(
            parse("```math\nE=mc^2\n```\n"),
            vec![Block::Math {
                display: true,
                text: "E=mc^2".into()
            }]
        );
    }

    #[test]
    fn escaped_dollar_inside_math_is_not_closer() {
        assert_eq!(
            math_parts(r"$a \$ b$"),
            vec![MathPart::Math {
                display: false,
                text: r"a \$ b".into()
            }]
        );
    }

    #[test]
    fn inline_dollar_rejects_newline_and_padded_currency() {
        for sample in ["$a\nb$", "$ 10 and $ 20", "price $10 and $20"] {
            assert!(
                math_parts(sample)
                    .iter()
                    .all(|part| !matches!(part, MathPart::Math { .. })),
                "unexpected math part for {sample:?}: {:?}",
                math_parts(sample)
            );
        }
    }
}

/// Source ranges for image syntax. Code spans and fenced examples produce no image.
pub fn replace_images(input: &str, mut render: impl FnMut(crate::session::conversation_image::ConversationImage) -> String) -> String {
    use pulldown_cmark::{Event, LinkType, Options, Parser, Tag, TagEnd};

    if !input.contains("![") { return input.to_owned(); }
    let parser = Parser::new_ext(input, Options::ENABLE_MATH | Options::ENABLE_TABLES);
    let mut found = Vec::new();
    let mut image = None;
    let mut events = parser.into_offset_iter();
    while let Some((event, range)) = events.next() {
        match event {
            Event::Start(Tag::Image { dest_url, id, link_type, .. }) if image.is_none() => {
                if matches!(link_type, LinkType::Reference | LinkType::Collapsed | LinkType::Shortcut) {
                    if let Some(definition) = events.reference_definitions().get(&id) {
                        found.push((definition.span.clone(), String::new()));
                    }
                }
                image = Some((range, dest_url, String::new(), 1));
            }
            Event::Start(Tag::Image { .. }) => {
                if let Some((_, _, _, depth)) = &mut image { *depth += 1; }
            }
            Event::End(TagEnd::Image) => {
                if let Some((_, _, _, depth)) = &mut image {
                    *depth -= 1;
                    if *depth == 0 {
                        let (range, target, label, _) = image.take().unwrap();
                        let replacement = render(crate::session::conversation_image::ConversationImage::reference(&target, &label));
                        found.push((range, replacement));
                    }
                }
            }
            Event::Text(text) | Event::Code(text) => {
                if let Some((_, _, label, _)) = &mut image { label.push_str(&text); }
            }
            _ => {}
        }
    }
    found.sort_unstable_by_key(|(range, _)| (range.start, range.end));
    found.dedup_by(|(left, _), (right, _)| left == right);
    let mut text = input.to_owned();
    for (range, replacement) in found.into_iter().rev() {
        text.replace_range(range, &replacement);
    }
    text
}

#[cfg(test)]
mod image_tests {
    use super::*;

    #[test]
    fn markdown_images_preserve_order_and_remove_reference_targets() {
        let source = "前 ![**図**](<out/plot (1).png>) 後\n\n![写真][ref]\n\n[ref]: file:///private/photo.png\n\n`![例](test.png)`";
        let mut labels = Vec::new();
        let result = replace_images(source, |image| {
            labels.push(image.label);
            "|image|".into()
        });
        assert_eq!(labels, ["図", "写真"]);
        assert!(result.contains("前 |image| 後"));
        assert!(result.ends_with("`![例](test.png)`"));
        assert!(!result.contains("private"));
        assert!(!result.contains("out/plot"));
    }
}
