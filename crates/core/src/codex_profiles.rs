//! Each registered name is a separate native Codex CLI home.
use std::path::{Path, PathBuf};

fn root(home: &Path) -> PathBuf {
    home.join(".hisyocode").join("codex-profiles")
}

fn valid(name: &str) -> bool {
    !name.is_empty()
        && name
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_'))
}

pub fn resolve(home: &Path, name: &str) -> Option<PathBuf> {
    if !valid(name) {
        return None;
    }
    let path = root(home).join(name);
    path.symlink_metadata().ok()?.is_dir().then_some(path)
}

pub fn names(home: &Path) -> Vec<String> {
    let mut names: Vec<_> = std::fs::read_dir(root(home))
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| entry.file_name().into_string().ok())
        .filter(|name| resolve(home, name).is_some())
        .collect();
    names.sort();
    names
}
