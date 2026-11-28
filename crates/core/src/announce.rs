//! スクリーンリーダー向けの短いアナウンス。ウィンドウタイトルは変えない。

pub fn thread_selected(title: &str) -> String {
    format!("スレッドを選びました: {title}")
}

pub fn sent() -> String {
    "送信しました".into()
}

pub fn approval_needed() -> String {
    "承認待ちです".into()
}

pub fn error(text: &str) -> String {
    format!("エラー: {text}")
}

pub fn limit_reached() -> String {
    "上限に達しました".into()
}

pub fn resumed() -> String {
    "再開しました".into()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn phrases_are_short_and_japanese() {
        assert!(thread_selected("議事").contains("議事"));
        assert_eq!(sent(), "送信しました");
        assert_eq!(approval_needed(), "承認待ちです");
        assert_eq!(error("無い"), "エラー: 無い");
        assert_eq!(limit_reached(), "上限に達しました");
        assert_eq!(resumed(), "再開しました");
    }
}
