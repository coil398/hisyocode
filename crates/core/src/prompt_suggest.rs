//! 直前のアシスタント文から、次の入力候補を拾う。モデルは呼ばない。

/// 疑問に見える行・文を最大 5 件返す。短すぎるもの・長すぎるものは捨てる。
pub fn from_text(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    for line in text.lines() {
        let trimmed = trim_prefix(line);
        if trimmed.is_empty() {
            continue;
        }
        for piece in trimmed.split_inclusive(|c| c == '?' || c == '？') {
            let item = piece.trim();
            if !usable(item) {
                continue;
            }
            if !out.iter().any(|existing: &String| existing == item) {
                out.push(item.to_string());
            }
            if out.len() >= 5 {
                return out;
            }
        }
    }
    out
}

fn trim_prefix(line: &str) -> &str {
    let mut s = line.trim();
    loop {
        let next = s
            .trim_start_matches(['-', '*', '•', '・', '>', '#', '0', '1', '2', '3', '4', '5', '6', '7', '8', '9'])
            .trim_start_matches(['.', ')', ':', ' ', '\t']);
        if next == s {
            break;
        }
        s = next.trim();
    }
    s
}

fn usable(item: &str) -> bool {
    let chars = item.chars().count();
    if chars < 6 || chars > 120 {
        return false;
    }
    item.contains('?') || item.contains('？')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn picks_questions_and_drops_noise() {
        let text = "作業はここまでです。\n- 次はテストを書きますか？\nはい。\n??\nこの方針で進めますか?\n短?\n";
        let got = from_text(text);
        assert_eq!(
            got,
            vec![
                "次はテストを書きますか？".to_string(),
                "この方針で進めますか?".to_string(),
            ]
        );
    }

    #[test]
    fn empty_when_no_question() {
        assert!(from_text("完了しました。").is_empty());
    }
}
