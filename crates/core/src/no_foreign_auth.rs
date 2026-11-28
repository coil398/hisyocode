use std::path::Path;

#[test]
fn core_sources_do_not_name_foreign_auth_files() {
    let needles = [
        concat!(".codex/", "auth.json"),
        concat!(".grok/", "auth.json"),
        concat!(".", "credentials.json"),
        concat!("cli-", "config.json"),
    ];
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let hits = foreign_auth_hits(&root, &needles);
    assert!(
        hits.is_empty(),
        "other tools' auth files are named outside scan.rs skip rules and tests:\n{}",
        hits.join("\n")
    );
}

fn foreign_auth_hits(root: &Path, needles: &[&str]) -> Vec<String> {
    let mut hits = Vec::new();
    let mut dirs = vec![root.to_path_buf()];
    while let Some(dir) = dirs.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                dirs.push(path);
                continue;
            }
            if path.extension().and_then(|ext| ext.to_str()) != Some("rs") {
                continue;
            }
            let Ok(text) = std::fs::read_to_string(&path) else {
                continue;
            };
            let rel = path.strip_prefix(root).unwrap_or(&path);
            hits.extend(hits_in_file(rel, &text, needles));
        }
    }
    hits.sort();
    hits
}

fn hits_in_file(rel: &Path, text: &str, needles: &[&str]) -> Vec<String> {
    let scan = rel == Path::new("scan.rs");
    let mut depth = 0i32;
    let mut test_open: Vec<i32> = Vec::new();
    let mut skip_open: Option<i32> = None;
    let mut pending_test = false;
    let mut pending_skip = false;
    let mut hits = Vec::new();
    for (idx, line) in text.lines().enumerate() {
        let in_test = !test_open.is_empty();
        let in_skip = skip_open.is_some();
        if line_names_foreign_auth(line, needles)
            && !in_test
            && !(scan && (in_skip || is_scan_skip_line(line)))
        {
            hits.push(format!("{}:{}: {}", rel.display(), idx + 1, line.trim()));
        }
        if line.contains("#[cfg(test)]") || line.contains("#[test]") {
            pending_test = true;
        }
        if scan && line.contains("fn skip_dir") {
            pending_skip = true;
        }
        for ch in line.chars() {
            if ch == '{' {
                depth += 1;
                if pending_test {
                    test_open.push(depth);
                    pending_test = false;
                }
                if pending_skip {
                    skip_open = Some(depth);
                    pending_skip = false;
                }
            } else if ch == '}' {
                test_open.retain(|open| *open != depth);
                if skip_open == Some(depth) {
                    skip_open = None;
                }
                depth -= 1;
            }
        }
    }
    hits
}

fn line_names_foreign_auth(line: &str, needles: &[&str]) -> bool {
    needles.iter().any(|needle| line.contains(needle))
}

fn is_scan_skip_line(line: &str) -> bool {
    line.contains("!=") && line.contains("auth.json")
}
