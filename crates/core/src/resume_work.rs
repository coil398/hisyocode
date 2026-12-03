//! 終了時に作業中だった会話の記録。起動時に続きを始めるために使う。

use std::fs;
use std::path::{Path, PathBuf};

fn path(base: &Path) -> PathBuf {
    base.join("working.json")
}

/// 作業中の会話 id を保存する。
pub fn save(base: &Path, threads: &[String]) -> Result<(), String> {
    let body = serde_json::to_vec(threads).map_err(|error| error.to_string())?;
    let target = path(base);
    let temp = target.with_extension("json.tmp");
    fs::write(&temp, body).map_err(|error| error.to_string())?;
    fs::rename(&temp, &target).map_err(|error| error.to_string())
}

/// 保存された会話 id。ファイルが無い・壊れているときは空。
pub fn load(base: &Path) -> Vec<String> {
    fs::read(path(base)).ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn saved_threads_round_trip_and_missing_file_is_empty() {
        let dir = tempfile::tempdir().unwrap();
        assert!(load(dir.path()).is_empty());
        save(dir.path(), &["h-1".into(), "h-2".into()]).unwrap();
        assert_eq!(load(dir.path()), ["h-1", "h-2"]);
        save(dir.path(), &[]).unwrap();
        assert!(load(dir.path()).is_empty());
    }
}
