//! 端末の出力から URL とファイルパスを見つける。実在の確認は開く側が行う。

use std::ops::Range;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TerminalLink {
    Url(String),
    Path { path: String, line: Option<usize> },
}

impl TerminalLink {
    /// コピーするときの文字列。
    pub fn text(&self) -> &str {
        match self {
            Self::Url(url) => url,
            Self::Path { path, .. } => path,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LinkMatch {
    /// 行の文字の位置。
    pub range: Range<usize>,
    pub link: TerminalLink,
}

pub(super) fn separator(ch: char) -> bool {
    ch.is_whitespace() || matches!(ch, '"' | '\'' | '`' | '<' | '>' | '|')
}

/// `at` にある文字を含む URL かパス。
pub fn find_link(chars: &[char], at: usize) -> Option<LinkMatch> {
    if at >= chars.len() || separator(chars[at]) {
        return None;
    }
    let mut start = at;
    while start > 0 && !separator(chars[start - 1]) {
        start -= 1;
    }
    let mut end = at + 1;
    while end < chars.len() && !separator(chars[end]) {
        end += 1;
    }
    url_in(chars, start, end, at).or_else(|| path_in(chars, start, end, at))
}

pub(super) fn starts_url(chars: &[char]) -> bool {
    chars.starts_with(&['h', 't', 't', 'p', ':', '/', '/'])
        || chars.starts_with(&['h', 't', 't', 'p', 's', ':', '/', '/'])
}

/// スライスに含まれる最後の HTTP(S) URL。
pub fn find_last_url(chars: &[char]) -> Option<String> {
    let mut end = chars.len();
    for token in chars.rsplit(|ch| separator(*ch)) {
        let start = end - token.len();
        if let Some(at) = (start..end).find(|&at| starts_url(&chars[at..end])) {
            if let Some(LinkMatch { link: TerminalLink::Url(url), .. }) = url_in(chars, start, end, at) {
                return Some(url);
            }
        }
        end = start.saturating_sub(1);
    }
    None
}

fn url_in(chars: &[char], start: usize, end: usize, at: usize) -> Option<LinkMatch> {
    let starts_here = |index| starts_url(&chars[index..end]);
    let first = (start..=at).find(|index| starts_here(*index))?;
    let end = trim_end(chars, first, end);
    (at < end).then(|| LinkMatch {
        range: first..end,
        link: TerminalLink::Url(chars[first..end].iter().collect()),
    })
}

/// 文末の句読点と、対応する開きのない閉じ括弧を外した終わり。
fn trim_end(chars: &[char], start: usize, mut end: usize) -> usize {
    while end > start {
        let last = chars[end - 1];
        let open = match last {
            ')' => Some('('),
            ']' => Some('['),
            '}' => Some('{'),
            _ => None,
        };
        let drop = match open {
            Some(open) => {
                let slice = &chars[start..end];
                slice.iter().filter(|ch| **ch == last).count() > slice.iter().filter(|ch| **ch == open).count()
            }
            None => matches!(last, '.' | ',' | ';' | ':' | '!' | '?'),
        };
        if !drop {
            break;
        }
        end -= 1;
    }
    end
}

fn path_in(chars: &[char], mut start: usize, end: usize, at: usize) -> Option<LinkMatch> {
    while start < end && matches!(chars[start], '(' | '[' | '{') {
        start += 1;
    }
    if let Some(equals) = (start..end).find(|index| chars[*index] == '=') {
        if chars[start..equals].iter().all(|ch| *ch == '-' || ch.is_alphanumeric() || *ch == '_') {
            start = equals + 1;
        }
    }
    let end = trim_end(chars, start, end);
    if at < start || at >= end {
        return None;
    }
    let token: String = chars[start..end].iter().collect();
    let (path, line) = split_line(&token);
    path_like(path, line.is_some()).then(|| LinkMatch {
        range: start..end,
        link: TerminalLink::Path { path: path.to_owned(), line },
    })
}

/// `file:12` と `file:12:3` の行番号を分ける。
fn split_line(token: &str) -> (&str, Option<usize>) {
    let mut rest = token;
    let mut numbers = Vec::new();
    while numbers.len() < 2 {
        let Some((head, tail)) = rest.rsplit_once(':') else { break };
        let Ok(number) = tail.parse::<usize>() else { break };
        numbers.push(number);
        rest = head;
    }
    match numbers.last() {
        Some(line) if !rest.is_empty() => (rest, Some(*line)),
        _ => (token, None),
    }
}

fn path_like(path: &str, has_line: bool) -> bool {
    if path.is_empty() || path.starts_with("//") || path.contains("://") {
        return false;
    }
    let bytes = path.as_bytes();
    let rooted = path.starts_with('/')
        || path.starts_with("~/")
        || path.starts_with("./")
        || path.starts_with("../")
        || (bytes.len() > 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' && matches!(bytes[2], b'\\' | b'/'));
    if rooted {
        return path.len() > 1 && !path.chars().all(|ch| matches!(ch, '/' | '.' | '~' | '\\'));
    }
    let name = path.rsplit(['/', '\\']).next().unwrap_or(path);
    let extension = name.rsplit_once('.').filter(|(stem, ext)| {
        !stem.is_empty()
            && ext.chars().next().is_some_and(|ch| ch.is_ascii_alphabetic())
            && ext.chars().all(|ch| ch.is_ascii_alphanumeric())
    });
    if path.contains(['/', '\\']) {
        extension.is_some() || has_line
    } else {
        extension.is_some() && has_line
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(text: &str, needle: &str) -> Option<LinkMatch> {
        let chars: Vec<char> = text.chars().collect();
        let index = text.find(needle).map(|byte| text[..byte].chars().count()).unwrap();
        find_link(&chars, index)
    }

    #[test]
    fn urls_drop_trailing_punctuation_but_keep_balanced_parens() {
        let hit = at("see (https://example.com/a_(b)). ok", "example").unwrap();
        assert_eq!(hit.link, TerminalLink::Url("https://example.com/a_(b)".into()));
        let hit = at("Local: http://localhost:5173/, press", "5173").unwrap();
        assert_eq!(hit.link, TerminalLink::Url("http://localhost:5173/".into()));
        assert!(at("see https://example.com now", "see").is_none());
    }

    #[test]
    fn oauth_url_keeps_an_unencoded_redirect_uri() {
        let url = "https://auth.example/authorize?redirect_uri=http://localhost:8080/callback&state=abc";
        let chars: Vec<char> = url.chars().collect();
        assert_eq!(find_last_url(&chars).as_deref(), Some(url));
        for needle in ["https://", "redirect_uri", "http://localhost"] {
            let hit = at(url, needle).unwrap();
            assert_eq!(hit.range, 0..chars.len());
            assert_eq!(hit.link, TerminalLink::Url(url.into()));
        }
    }

    #[test]
    fn last_url_accepts_a_prefix_and_prefers_the_last_token() {
        let prefixed = "url=https://example.com/a";
        let chars: Vec<char> = prefixed.chars().collect();
        assert_eq!(find_last_url(&chars).as_deref(), Some("https://example.com/a"));
        assert_eq!(at(prefixed, "https://").unwrap().link, TerminalLink::Url("https://example.com/a".into()));

        let chars: Vec<char> = format!("{prefixed} https://example.com/b").chars().collect();
        assert_eq!(find_last_url(&chars).as_deref(), Some("https://example.com/b"));
    }

    #[test]
    fn paths_carry_line_numbers() {
        let hit = at("error at src/main.rs:12:5: oops", "main").unwrap();
        assert_eq!(hit.link, TerminalLink::Path { path: "src/main.rs".into(), line: Some(12) });
        let hit = at("  --> crates/core/src/lib.rs:7", "lib").unwrap();
        assert_eq!(hit.link, TerminalLink::Path { path: "crates/core/src/lib.rs".into(), line: Some(7) });
        let hit = at("open /tmp/log.txt now", "log").unwrap();
        assert_eq!(hit.link, TerminalLink::Path { path: "/tmp/log.txt".into(), line: None });
        let hit = at("main.rs:3 failed", "main").unwrap();
        assert_eq!(hit.link, TerminalLink::Path { path: "main.rs".into(), line: Some(3) });
        let hit = at(r"C:\work\app\a.ts:9", "app").unwrap();
        assert_eq!(hit.link, TerminalLink::Path { path: r"C:\work\app\a.ts".into(), line: Some(9) });
    }

    #[test]
    fn prose_and_versions_are_not_links() {
        assert!(at("use and/or here", "and").is_none());
        assert!(at("version 1.2.3 released", "1.2").is_none());
        assert!(at("// comment", "comment").is_none());
        assert!(at("plain words", "plain").is_none());
        assert!(at("done.", "done").is_none());
    }
}
