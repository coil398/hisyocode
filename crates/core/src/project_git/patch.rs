use super::*;

#[derive(Clone, Debug, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
pub struct FileDiff {
    pub path: PathBuf,
    pub deleted: bool,
    pub untracked: bool,
    pub added: usize,
    pub removed: usize,
    pub hunks: Vec<Hunk>,
    pub summary: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
pub struct Hunk {
    pub header: String,
    pub lines: Vec<Line>,
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
pub struct Line {
    pub old: Option<u32>,
    pub new: Option<u32>,
    pub mark: char,
    pub text: String,
}

pub(super) fn parse_patch(path: PathBuf, deleted: bool, patch: &str) -> FileDiff {
    let mut file = FileDiff { path, deleted, untracked: false, added: 0, removed: 0, hunks: Vec::new(), summary: Vec::new() };
    let (mut old, mut new) = (0, 0);
    let start = |word: &str, mark| word.strip_prefix(mark)?.split(',').next()?.parse::<u32>().ok();
    for line in patch.split_terminator('\n') {
        if line.starts_with("@@ ") {
            let mut words = line.split_ascii_whitespace().skip(1);
            if let (Some(a), Some(b)) = (words.next().and_then(|w| start(w, '-')), words.next().and_then(|w| start(w, '+'))) {
                (old, new) = (a, b);
                file.hunks.push(Hunk { header: line.into(), lines: Vec::new() });
            }
        } else if let Some(hunk) = file.hunks.last_mut() {
            let (mark, text) = match line.as_bytes().first() {
                Some(b' ' | b'+' | b'-' | b'\\') => (line.as_bytes()[0] as char, &line[1..]),
                _ => continue,
            };
            let old_no = matches!(mark, ' ' | '-').then_some(old);
            let new_no = matches!(mark, ' ' | '+').then_some(new);
            old += u32::from(old_no.is_some());
            new += u32::from(new_no.is_some());
            file.added += usize::from(mark == '+');
            file.removed += usize::from(mark == '-');
            hunk.lines.push(Line { old: old_no, new: new_no, mark, text: text.into() });
        } else if ["Binary files ", "old mode ", "new mode ", "new file mode ", "deleted file mode ", "rename from ", "rename to "]
            .iter().any(|prefix| line.starts_with(prefix)) {
            file.summary.push(line.into());
        }
    }
    file
}

fn is_diff_header_next_line(rest: &str) -> bool {
    let after_first = match rest.split_once('\n') {
        Some((_, after)) => after,
        None => return false,
    };
    [
        "old mode ",
        "new mode ",
        "deleted file mode ",
        "new file mode ",
        "copy from ",
        "rename from ",
        "similarity index ",
        "dissimilarity index ",
        "index ",
        "Binary files ",
        "GIT binary patch",
        "--- ",
    ]
    .iter()
    .any(|prefix| after_first.starts_with(prefix))
}

fn split_patch_blocks(patch: &str) -> Vec<&str> {
    if patch.is_empty() {
        return Vec::new();
    }
    let mut starts = Vec::new();
    let mut offset = 0usize;
    for line in patch.split_inclusive('\n') {
        if let Some(after) = line.strip_prefix("diff --git ") {
            if is_diff_header_next_line(&patch[offset..]) || after.starts_with("a/") {
                starts.push((offset, true));
            }
        } else if line.starts_with("diff --cc ") || line.starts_with("diff --combined ") || line.starts_with("* Unmerged path ") {
            starts.push((offset, false));
        }
        offset += line.len();
    }
    if starts.is_empty() {
        return Vec::new();
    }
    let mut blocks = Vec::with_capacity(starts.len());
    for i in 0..starts.len() {
        let (offset, ordinary) = starts[i];
        if !ordinary { continue; }
        let start = offset + "diff --git ".len();
        let end = starts.get(i + 1).map_or(patch.len(), |(offset, _)| *offset);
        let block = patch[start..end].trim_end_matches('\n');
        blocks.push(block);
    }
    blocks
}

pub(super) fn parse_diff(bytes: &[u8]) -> Vec<FileDiff> {
    // --raw -z supplies exact paths (including whitespace and non-UTF-8).
    // With --patch the raw records are followed by an empty NUL record.
    let mut records = bytes.split(|byte| *byte == 0);
    let mut files = Vec::new();
    while let Some(meta) = records.next().filter(|meta| meta.starts_with(b":")) {
        let status = meta.rsplit(|byte| *byte == b' ').next().and_then(|code| code.first()).copied();
        let Some(mut path) = records.next() else { return Vec::new() };
        if matches!(status, Some(b'R' | b'C')) {
            let Some(destination) = records.next() else { return Vec::new() };
            path = destination;
        }
        // Unmerged and combined records have no ordinary diff --git block.
        if status == Some(b'U') || meta.starts_with(b"::") { continue; }
        files.push((git_path(path), status == Some(b'D'), status == Some(b'T')));
    }
    let remaining = records.collect::<Vec<_>>();
    let patch = String::from_utf8_lossy(remaining.first().copied().unwrap_or_default());
    let blocks = split_patch_blocks(&patch);
    let mut idx = 0usize;
    let mut out = Vec::with_capacity(files.len());
    for (path, deleted, typechange) in files {
        let first = blocks.get(idx).copied().unwrap_or_default();
        if idx < blocks.len() {
            idx += 1;
        }
        let mut parsed = parse_patch(path.clone(), deleted, first);
        if typechange {
            if let Some(second) = blocks.get(idx).copied() {
                let first_head = first.lines().next().unwrap_or("");
                let second_head = second.lines().next().unwrap_or("");
                if !first_head.is_empty() && first_head == second_head {
                    idx += 1;
                    let extra = parse_patch(path, deleted, second);
                    parsed.added += extra.added;
                    parsed.removed += extra.removed;
                    parsed.hunks.extend(extra.hunks);
                    parsed.summary.extend(extra.summary);
                }
            }
        }
        out.push(parsed);
    }
    out
}

/// 空白だけが違う行を文脈行にし、変更の残らないハンクを除く。
pub fn ignore_whitespace(file: &FileDiff) -> FileDiff {
    let squash = |text: &str| text.chars().filter(|c| !c.is_whitespace()).collect::<String>();
    let mut out = FileDiff {
        path: file.path.clone(),
        deleted: file.deleted,
        untracked: file.untracked,
        added: 0,
        removed: 0,
        hunks: Vec::new(),
        summary: file.summary.clone(),
    };
    for hunk in &file.hunks {
        let mut lines: Vec<Line> = Vec::new();
        let copy = |line: &Line, mark| Line { old: line.old, new: line.new, mark, text: line.text.clone() };
        let mut index = 0;
        while index < hunk.lines.len() {
            if hunk.lines[index].mark == ' ' || hunk.lines[index].mark == '\\' {
                lines.push(copy(&hunk.lines[index], hunk.lines[index].mark));
                index += 1;
                continue;
            }
            let start = index;
            while index < hunk.lines.len() && hunk.lines[index].mark != ' ' {
                index += 1;
            }
            let run = &hunk.lines[start..index];
            let removed: Vec<_> = run.iter().filter(|line| line.mark == '-').collect();
            let added: Vec<_> = run.iter().filter(|line| line.mark == '+').collect();
            if removed.len() != added.len() {
                lines.extend(removed.iter().map(|line| copy(line, '-')));
                lines.extend(added.iter().map(|line| copy(line, '+')));
            } else {
                let (mut gone, mut came) = (Vec::new(), Vec::new());
                for (old, new) in removed.into_iter().zip(added) {
                    if squash(&old.text) == squash(&new.text) {
                        lines.extend(gone.drain(..).map(|line: &Line| copy(line, '-')));
                        lines.extend(came.drain(..).map(|line: &Line| copy(line, '+')));
                        lines.push(Line { old: old.old, new: new.new, mark: ' ', text: new.text.clone() });
                    } else {
                        gone.push(old);
                        came.push(new);
                    }
                }
                lines.extend(gone.into_iter().map(|line| copy(line, '-')));
                lines.extend(came.into_iter().map(|line| copy(line, '+')));
            }
            lines.extend(run.iter().filter(|line| line.mark == '\\').map(|line| copy(line, '\\')));
        }
        let added = lines.iter().filter(|line| line.mark == '+').count();
        let removed = lines.iter().filter(|line| line.mark == '-').count();
        if added + removed > 0 {
            out.added += added;
            out.removed += removed;
            out.hunks.push(Hunk { header: hunk.header.clone(), lines });
        }
    }
    out
}

/// 左右並べ用に、削除行と追加行を同じ段へ並べる。
pub fn split_rows(lines: &[Line]) -> Vec<(Option<&Line>, Option<&Line>)> {
    let mut rows = Vec::new();
    let mut index = 0;
    while index < lines.len() {
        match lines[index].mark {
            '-' | '+' => {
                let start = index;
                while index < lines.len() && matches!(lines[index].mark, '-' | '+') {
                    index += 1;
                }
                let run = &lines[start..index];
                let mut removed = run.iter().filter(|line| line.mark == '-');
                let mut added = run.iter().filter(|line| line.mark == '+');
                loop {
                    let (left, right) = (removed.next(), added.next());
                    if left.is_none() && right.is_none() {
                        break;
                    }
                    rows.push((left, right));
                }
            }
            '\\' => index += 1,
            _ => {
                rows.push((Some(&lines[index]), Some(&lines[index])));
                index += 1;
            }
        }
    }
    rows
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum DiffScope {
    #[default]
    Working,
    Staged,
    Unstaged,
    Turn { turn: u32, from_commit: String, to_commit: Option<String> },
    Branch { base: String },
    Commit { sha: String },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiffSearchHit {
    pub file_index: usize,
    pub hunk_index: usize,
    pub line_index: usize,
    pub path: PathBuf,
    pub line_number: Option<u32>,
    pub preview: String,
}

pub fn search_diff_files(files: &[FileDiff], query: &str) -> Vec<DiffSearchHit> {
    let query = query.trim().to_lowercase();
    let mut hits = Vec::new();
    if query.is_empty() {
        return hits;
    }
    for (file_index, file) in files.iter().enumerate() {
        for (hunk_index, hunk) in file.hunks.iter().enumerate() {
            for (line_index, line) in hunk.lines.iter().enumerate() {
                if line.text.to_lowercase().contains(&query) {
                    hits.push(DiffSearchHit {
                        file_index, hunk_index, line_index, path: file.path.clone(),
                        line_number: line.new.or(line.old), preview: line.text.clone(),
                    });
                }
            }
        }
    }
    hits
}
