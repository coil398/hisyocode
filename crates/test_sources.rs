//! Shared by the tests that read the sources as text.
//!
//! Test code is `tests.rs`, `*_tests.rs`, everything below a `tests/` directory, and items behind
//! `#[test]` or `#[cfg(test)]`. Everything else counts as production code.

use std::fs;
use std::path::{Path, PathBuf};

pub struct Source {
    pub path: PathBuf,
    /// Lines that belong to tests are blank, so line numbers match the file.
    pub text: String,
}

/// Every production source below `dir`. Unreadable files fail the test instead of being skipped.
pub fn production(dir: &Path) -> Vec<Source> {
    let mut sources = Vec::new();
    let mut dirs = vec![dir.to_path_buf()];
    while let Some(dir) = dirs.pop() {
        for entry in fs::read_dir(&dir).unwrap_or_else(|error| panic!("{}: {error}", dir.display())) {
            let path = entry.unwrap().path();
            let name = path.file_name().unwrap().to_str().unwrap();
            if path.is_dir() {
                if name != "tests" {
                    dirs.push(path);
                }
            } else if name.ends_with(".rs") && name != "tests.rs" && !name.ends_with("_tests.rs") {
                let text = fs::read_to_string(&path).unwrap_or_else(|error| panic!("{}: {error}", path.display()));
                sources.push(Source { text: without_test_items(&text), path });
            }
        }
    }
    assert!(!sources.is_empty(), "no sources below {}", dir.display());
    sources.sort_by(|a, b| a.path.cmp(&b.path));
    sources
}

/// An item ends at the closing brace with the indentation of its first line.
fn without_test_items(source: &str) -> String {
    let mut skip = None;
    let mut test_attribute = false;
    let mut result = String::new();
    for line in source.lines() {
        let trimmed = line.trim_start();
        let indent = line.len() - trimmed.len();
        if let Some(block) = skip {
            if indent == block && trimmed.starts_with('}') {
                skip = None;
            }
        } else if trimmed == "#[test]" || trimmed == "#[cfg(test)]"
            || (trimmed.starts_with("#[cfg(all(") && trimmed.replace("not(test)", "").contains("test"))
        {
            test_attribute = true;
        } else if test_attribute {
            if !(trimmed.starts_with("#[") || trimmed.starts_with("//") || trimmed.is_empty()) {
                skip = trimmed.ends_with('{').then_some(indent);
                test_attribute = false;
            }
        } else {
            result.push_str(line);
        }
        result.push('\n');
    }
    result
}

#[test]
fn production_sources_cover_split_files_and_leave_tests_out() {
    let dir = tempfile::tempdir().unwrap();
    let write = |path: &str, text: &str| {
        let path = dir.path().join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    };
    write("a.rs", "use x;\n#[cfg(test)]\nmod tests;\n#[cfg(all(unix, not(test)))]\nfn kept() {\n    body();\n}\n");
    write("a/b/deep.rs", "#[cfg(test)]\nmod tests {\n    fn hidden() {\n    }\n}\nfn after() {}\n");
    for test_file in ["a/tests.rs", "a/b_tests.rs", "a/tests/more.rs", "a/tests/deep/more.rs"] {
        write(test_file, "fn hidden() {}\n");
    }
    write("a/notes.txt", "hidden");
    let sources = production(dir.path());
    let paths: Vec<_> = sources.iter().map(|source| source.path.strip_prefix(dir.path()).unwrap()).collect();
    assert_eq!(paths, [Path::new("a/b/deep.rs"), Path::new("a.rs")]);
    assert_eq!(sources[0].text, "\n\n\n\n\nfn after() {}\n");
    assert_eq!(sources[1].text, "use x;\n\n\n#[cfg(all(unix, not(test)))]\nfn kept() {\n    body();\n}\n");
}
