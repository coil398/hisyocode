use super::{decode_entities, strip_blocks};

#[derive(Debug, PartialEq, Eq)]
pub struct HtmlBlock {
    pub kind: HtmlBlockKind,
    pub text: String,
    pub cells: Vec<HtmlCell>,
}

#[derive(Debug, PartialEq, Eq)]
pub struct HtmlCell {
    pub text: String,
    pub header: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HtmlBlockKind {
    Heading(u8),
    Paragraph,
    Item,
    TableRow,
    Preformatted,
}

pub fn html_blocks(raw: &str) -> Vec<HtmlBlock> {
    use HtmlBlockKind::*;

    let cleaned = strip_blocks(raw);
    let mut source = cleaned.as_str();
    let mut blocks = Vec::new();
    let mut text = String::new();
    let mut kind = Paragraph;
    let mut cells = Vec::new();
    let mut cell = None;
    let mut hidden = false;
    let mut head_title = false;
    let mut head_templates = 0usize;
    let mut link = None;
    let flush_cell = |cells: &mut Vec<_>, text: &mut String, cell: &mut Option<bool>| {
        if let Some(header) = cell.take() {
            cells.push(HtmlCell {
                text: text.trim().to_owned(),
                header,
            });
        }
        text.clear();
    };
    let flush = |blocks: &mut Vec<_>,
                 text: &mut String,
                 kind,
                 cells: &mut Vec<_>,
                 cell: &mut Option<bool>| {
        if kind == TableRow {
            flush_cell(cells, text, cell);
        }
        let content = if kind == Preformatted { text.as_str() } else { text.trim() };
        if !content.is_empty() || !cells.is_empty() {
            blocks.push(HtmlBlock {
                kind,
                text: content.to_owned(),
                cells: std::mem::take(cells),
            });
        }
        text.clear();
    };
    while let Some(open) = source.find('<') {
        let chunk = &source[..open];
        if hidden && !head_title && head_templates == 0 && !chunk.trim().is_empty() {
            hidden = false;
        }
        if !hidden {
            append_text(&mut text, chunk, kind == Preformatted);
        }
        source = &source[open + 1..];
        let mut quote = None;
        let Some(end) = source.char_indices().find_map(|(i, ch)| match (quote, ch) {
            (Some(mark), ch) if mark == ch => {
                quote = None;
                None
            }
            (None, '"' | '\'') => {
                quote = Some(ch);
                None
            }
            (None, '>') => Some(i),
            _ => None,
        }) else {
            break;
        };
        let tag = source[..end].trim();
        source = &source[end + 1..];
        let close = tag.starts_with('/');
        let tag = tag.trim_start_matches('/');
        let name_end = tag
            .find(|ch: char| ch.is_ascii_whitespace() || ch == '/')
            .unwrap_or(tag.len());
        let name = tag[..name_end].to_ascii_lowercase();
        if hidden && head_title {
            head_title = !(close && name == "title");
            continue;
        }
        if hidden && (name == "template" || head_templates != 0) {
            match name.as_str() {
                "template" if close => head_templates = head_templates.saturating_sub(1),
                "template" => head_templates += 1,
                _ => {}
            }
            continue;
        }
        if name == "head" {
            hidden = !close;
            continue;
        }
        if hidden {
            if close || name.starts_with(['!', '?']) || matches!(
                name.as_str(),
                "html" | "title" | "base" | "basefont" | "bgsound" | "link" | "meta"
                    | "style" | "script" | "noscript"
            ) {
                head_title = !close && name == "title";
                continue;
            }
            hidden = false;
        }
        match name.as_str() {
            "a" if close => {
                if let Some(target) = link.take() {
                    text.push_str(" (");
                    text.push_str(&decode_entities(target));
                    text.push(')');
                }
            }
            "a" => link = href(&tag[name_end..]),
            "td" | "th" if kind == TableRow => {
                flush_cell(&mut cells, &mut text, &mut cell);
                if !close {
                    cell = Some(name == "th");
                }
            }
            "br" => text.push('\n'),
            "thead" | "tbody" | "tfoot" | "table" if close && kind == TableRow => {
                flush(&mut blocks, &mut text, kind, &mut cells, &mut cell);
                kind = Paragraph;
            }
            "tr" | "li" | "p" | "div" | "section" | "article" | "pre" | "hr" | "h1" | "h2"
            | "h3" | "h4" | "h5" | "h6" => {
                if kind == TableRow && name != "tr" {
                    continue;
                }
                flush(&mut blocks, &mut text, kind, &mut cells, &mut cell);
                kind = if close {
                    Paragraph
                } else {
                    match name.as_str() {
                        "tr" => TableRow,
                        "li" => Item,
                        "pre" => {
                            source = source.strip_prefix("\r\n").or_else(|| source.strip_prefix('\n')).unwrap_or(source);
                            Preformatted
                        }
                        name if name.starts_with('h') && name != "hr" => {
                            Heading(name.as_bytes()[1] - b'0')
                        }
                        _ => Paragraph,
                    }
                };
            }
            _ => {}
        }
    }
    if hidden && !head_title && head_templates == 0 && !source.trim().is_empty() {
        hidden = false;
    }
    if !hidden {
        append_text(&mut text, source, kind == Preformatted);
    }
    flush(&mut blocks, &mut text, kind, &mut cells, &mut cell);
    blocks
}

fn append_text(text: &mut String, raw: &str, preformatted: bool) {
    let decoded = decode_entities(raw);
    if preformatted {
        text.push_str(&decoded.replace("\r\n", "\n").replace('\r', "\n"));
        return;
    }
    for ch in decoded.chars() {
        if ch.is_whitespace() {
            if !text.is_empty() && !text.ends_with(char::is_whitespace) {
                text.push(' ');
            }
        } else {
            text.push(ch);
        }
    }
}

fn href(mut attrs: &str) -> Option<&str> {
    while !attrs.trim_start().is_empty() {
        attrs = attrs.trim_start();
        let end = attrs
            .find(|c: char| c.is_ascii_whitespace() || c == '=')
            .unwrap_or(attrs.len());
        let (name, rest) = attrs.split_at(end);
        let Some(value) = rest.trim_start().strip_prefix('=') else {
            attrs = rest;
            continue;
        };
        let value = value.trim_start();
        let (value, rest) = if let Some(mark @ ('"' | '\'')) = value.chars().next() {
            let quoted = &value[1..];
            let end = quoted.find(mark)?;
            (&quoted[..end], &quoted[end + 1..])
        } else {
            value.split_at(value.find(char::is_whitespace).unwrap_or(value.len()))
        };
        if name.eq_ignore_ascii_case("href") {
            return (!value.is_empty()).then_some(value);
        }
        attrs = rest;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn body_implicitly_ends_head() {
        let blocks = html_blocks("<html><head><title>Hidden</title><body><h1>Visible</h1>");
        assert_eq!(blocks.len(), 1);
        assert_eq!(blocks[0].text, "Visible");
    }

    #[test]
    fn heading_implicitly_ends_head_without_body_tag() {
        for source in [
            "<head><title>T</title><h1>本文</h1>",
            "<head><title>T <p> hidden</title><template><div>Hidden</div></template><meta charset=utf-8><h1>本文</h1>",
        ] {
            let blocks = html_blocks(source);
            assert_eq!(blocks.len(), 1);
            assert_eq!(blocks[0].kind, HtmlBlockKind::Heading(1));
            assert_eq!(blocks[0].text, "本文");
        }
    }

    #[test]
    fn table_end_implicitly_ends_rows() {
        let blocks = html_blocks("<table><tbody><tr><td>1<tr><td>2</tbody></table><p>After</p>");
        assert_eq!(blocks.len(), 3);
        assert_eq!(blocks[0].cells[0].text, "1");
        assert_eq!(blocks[1].cells[0].text, "2");
        assert_eq!(blocks[2].text, "After");
    }

    #[test]
    fn pre_preserves_line_breaks_and_indentation() {
        let blocks = html_blocks("<pre>\r\n  one\r\n\r\n    &lt;two&gt;\n</pre><p>After</p>");
        assert_eq!(blocks[0].kind, HtmlBlockKind::Preformatted);
        assert_eq!(blocks[0].text, "  one\n\n    <two>\n");
        assert_eq!(blocks[1].text, "After");
    }
}
