//! Each registered name is a separate native CLI home.
use std::path::{Path, PathBuf};

pub fn supported(provider: &str) -> bool {
    matches!(provider, "codex" | "claude")
}

fn root(home: &Path, provider: &str) -> Option<PathBuf> {
    supported(provider).then(|| home.join(".hisyocode").join(format!("{provider}-profiles")))
}

fn valid(name: &str) -> bool {
    !name.is_empty()
        && name
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_'))
}

pub fn resolve(home: &Path, provider: &str, name: &str) -> Option<PathBuf> {
    if !valid(name) {
        return None;
    }
    let path = root(home, provider)?.join(name);
    path.symlink_metadata().ok()?.is_dir().then_some(path)
}

pub fn names(home: &Path, provider: &str) -> Vec<String> {
    let Some(root) = root(home, provider) else { return Vec::new(); };
    let mut names: Vec<_> = std::fs::read_dir(root)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| entry.file_name().into_string().ok())
        .filter(|name| resolve(home, provider, name).is_some())
        .collect();
    names.sort();
    names
}
