//! `gh pr diff` の出力を、行コメントを付けられる形に分ける。

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LineKind {
    Hunk,
    Context,
    Add,
    Remove,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiffLine {
    pub kind: LineKind,
    pub old: Option<u32>,
    pub new: Option<u32>,
    pub text: String,
}

impl DiffLine {
    /// コメントを付ける行番号と側。ハンクの見出しには付けられない。
    pub fn target(&self) -> Option<(u32, Side)> {
        match self.kind {
            LineKind::Add | LineKind::Context => self.new.map(|line| (line, Side::Right)),
            LineKind::Remove => self.old.map(|line| (line, Side::Left)),
            LineKind::Hunk => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Side {
    Left,
    Right,
}

impl Side {
    pub fn api(self) -> &'static str {
        match self {
            Self::Left => "LEFT",
            Self::Right => "RIGHT",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiffFile {
    pub path: String,
    pub added: usize,
    pub removed: usize,
    pub binary: bool,
    pub lines: Vec<DiffLine>,
}

pub fn parse(text: &str) -> Vec<DiffFile> {
    let mut files: Vec<DiffFile> = Vec::new();
    let (mut old, mut new) = (0u32, 0u32);
    let mut in_hunk = false;
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("diff --git ") {
            in_hunk = false;
            let path = rest
                .rsplit_once(" b/")
                .map_or(rest, |(_, path)| path)
                .to_owned();
            files.push(DiffFile { path, added: 0, removed: 0, binary: false, lines: Vec::new() });
            continue;
        }
        let Some(file) = files.last_mut() else { continue };
        if !in_hunk {
            if let Some(path) = line.strip_prefix("+++ b/") {
                file.path = path.to_owned();
            } else if let Some(path) = line.strip_prefix("--- a/") {
                file.path = path.to_owned();
            } else if line.starts_with("Binary files") || line.starts_with("GIT binary patch") {
                file.binary = true;
            }
        }
        if let Some(rest) = line.strip_prefix("@@ ") {
            in_hunk = true;
            let (start_old, start_new) = hunk_starts(rest);
            old = start_old;
            new = start_new;
            file.lines.push(DiffLine { kind: LineKind::Hunk, old: None, new: None, text: line.to_owned() });
            continue;
        }
        if !in_hunk {
            continue;
        }
        let (kind, text) = match line.chars().next() {
            Some('+') => (LineKind::Add, &line[1..]),
            Some('-') => (LineKind::Remove, &line[1..]),
            Some(' ') => (LineKind::Context, &line[1..]),
            Some('\\') => continue,
            _ => (LineKind::Context, line),
        };
        let entry = match kind {
            LineKind::Add => {
                file.added += 1;
                new += 1;
                DiffLine { kind, old: None, new: Some(new - 1), text: text.to_owned() }
            }
            LineKind::Remove => {
                file.removed += 1;
                old += 1;
                DiffLine { kind, old: Some(old - 1), new: None, text: text.to_owned() }
            }
            _ => {
                old += 1;
                new += 1;
                DiffLine { kind, old: Some(old - 1), new: Some(new - 1), text: text.to_owned() }
            }
        };
        file.lines.push(entry);
    }
    files
}

fn hunk_starts(header: &str) -> (u32, u32) {
    let mut parts = header.split_whitespace();
    let start = |part: Option<&str>, sign: char| {
        part.and_then(|part| part.strip_prefix(sign))
            .and_then(|part| part.split(',').next())
            .and_then(|number| number.parse().ok())
            .unwrap_or(1)
    };
    (start(parts.next(), '-'), start(parts.next(), '+'))
}

#[cfg(test)]
mod tests {
    use super::*;

    const DIFF: &str = "diff --git a/src/a.rs b/src/a.rs\nindex 1..2 100644\n--- a/src/a.rs\n+++ b/src/a.rs\n@@ -1,3 +1,3 @@ fn main\n keep\n-old\n+new\n tail\n\\ No newline at end of file\ndiff --git a/img.png b/img.png\nBinary files a/img.png and b/img.png differ\n";

    #[test]
    fn numbers_lines_on_both_sides() {
        let files = parse(DIFF);
        assert_eq!(files.len(), 2);
        let file = &files[0];
        assert_eq!((file.path.as_str(), file.added, file.removed), ("src/a.rs", 1, 1));
        let targets: Vec<_> = file.lines.iter().map(DiffLine::target).collect();
        assert_eq!(
            targets,
            [None, Some((1, Side::Right)), Some((2, Side::Left)), Some((2, Side::Right)), Some((3, Side::Right))]
        );
        assert!(files[1].binary && files[1].lines.is_empty());
    }
}
