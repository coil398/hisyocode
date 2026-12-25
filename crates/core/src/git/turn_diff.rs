//! ターン差分とブランチ比較の表示。git を動かさず、既にある数値を整形する。

use crate::git::checkpoint::WorkingChange;

pub fn format_working(changes: &[WorkingChange]) -> String {
    if changes.is_empty() {
        return "未コミットの変更はありません".into();
    }
    let mut lines = vec![format!("未コミット {} 件", changes.len())];
    for change in changes {
        lines.push(format!("- {} {}", change.status, change.path));
    }
    lines.join("\n")
}

pub fn format_ahead_behind(counts: Option<(u64, u64)>) -> String {
    match counts {
        Some((behind, ahead)) => format!("upstream より遅れ {behind} / 進み {ahead}"),
        None => "比較できる upstream がありません".into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_empty_and_counts() {
        assert!(format_ahead_behind(Some((2, 1))).contains("遅れ 2"));
        assert!(format_working(&[WorkingChange {
            path: "b.rs".into(),
            status: "M".into(),
        }])
        .contains("M b.rs"));
    }
}
