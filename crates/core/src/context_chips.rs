//! 入力欄へ挿入するコンテキストチップの文言。

pub fn terminal_excerpt(text: &str, max_chars: usize) -> String {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let mut excerpt = String::new();
    for ch in trimmed.chars() {
        if excerpt.chars().count() >= max_chars {
            excerpt.push('…');
            break;
        }
        excerpt.push(ch);
    }
    format!("端末抜粋:\n{excerpt}")
}

pub fn preview_note(path: &str, note: &str) -> String {
    let path = path.trim();
    let note = note.trim();
    if path.is_empty() && note.is_empty() {
        return String::new();
    }
    if note.is_empty() {
        format!("プレビュー: {path}")
    } else if path.is_empty() {
        format!("プレビュー注釈: {note}")
    } else {
        format!("プレビュー注釈: {path}\n{note}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trims_and_caps_excerpt() {
        assert!(terminal_excerpt("  abcdefghij  ", 4).contains("abcd…"));
        assert!(preview_note("src/a.rs", "注意").contains("src/a.rs"));
        assert!(preview_note("", "").is_empty());
    }
}
