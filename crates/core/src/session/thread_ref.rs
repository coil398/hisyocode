//! スレッド参照を入力欄に入れる形式。

pub fn format_mention(key: &str) -> String {
    let key = key.trim().trim_start_matches('@');
    format!("@{key}")
}
