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
    let mut hits = Vec::new();
    for source in crate::test_sources::production(&root) {
        for (index, line) in source.text.lines().enumerate() {
            if needles.iter().any(|needle| line.contains(needle)) {
                let path = source.path.strip_prefix(&root).unwrap();
                hits.push(format!("{}:{}: {}", path.display(), index + 1, line.trim()));
            }
        }
    }
    assert!(hits.is_empty(), "other tools' auth files are named outside tests:\n{}", hits.join("\n"));
}
