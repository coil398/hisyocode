//! 差分コメントの短い操作案内。他プロダクトの文書は写さない。

pub fn text() -> &'static str {
    "レビュー案内: 変更ファイルを開き、パレットの「差分にコメント」で `相対パス:行 本文` と書く。コメントはローカルに保存する。会話の巻き戻しは「会話を巻き戻す」だけ。"
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mentions_comment_and_rollback() {
        let text = text();
        assert!(text.contains("差分にコメント"));
        assert!(text.contains("会話を巻き戻す"));
    }
}
