use super::*;

#[test]
fn instruction_conditions_follow_provider_frontmatter() {
    let claude = Path::new("/repo/.claude/rules/sub/checks.md");
    let cursor = Path::new("/repo/.cursor/rules/checks.mdc");
    assert_eq!(application(claude, "---\r\npaths:\r\n  - \"src/**/*.rs\"\r\n  - tests/**\r\n---\r\n"), Application::Paths(vec!["src/**/*.rs".into(), "tests/**".into()]));
    assert_eq!(application(cursor, "---\nglobs: '*.{rs,toml}' # comment\nalwaysApply: false\n---\n"), Application::Paths(vec!["*.{rs,toml}".into()]));
    assert_eq!(application(cursor, "---\nglobs: '**/*'\nalwaysApply: true\n---"), Application::Always);
    assert_eq!(application(cursor, "---\ndescription: >-\n  Review API\n  changes\n---"), Application::Description("Review API changes".into()));
    assert_eq!(application(cursor, "---\ndescription: ''\nalwaysApply: false\n---"), Application::Manual);
    assert_eq!(application(claude, "# Always"), Application::Always);
    assert_eq!(application(cursor, "---\nglobs: [\n---"), Application::Unknown);
}

#[test]
fn cursor_accepts_unquoted_globs_that_look_like_yaml_aliases() {
    let path = Path::new("/repo/.cursor/rules/checks.mdc");
    for globs in ["**/*.ts", "*.ts,*.tsx"] {
        let text = format!("---\nglobs: {globs} # file patterns\nalwaysApply: false\n---\n");
        assert_eq!(application(path, &text), Application::Paths(vec![globs.into()]));
    }
    assert_eq!(
        application(path, "---\nglobs: **/*.ts\nalwaysApply: true\n---\n"),
        Application::Always,
    );
}

#[test]
fn discovers_parent_global_and_new_instruction_files() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path();
    let repo = home.join("repo");
    let cwd = repo.join("child");
    fs::create_dir_all(&cwd).unwrap();
    fs::create_dir(repo.join(".git")).unwrap();
    fs::create_dir(home.join(".claude")).unwrap();
    fs::write(home.join(".claude/CLAUDE.md"), "# Global").unwrap();
    fs::write(repo.join("CLAUDE.md"), "# Project").unwrap();
    let filesystem = crate::session::session_hooks::Filesystems::default().resolve(home.into(), &Location::Native).unwrap();
    let mut query = Query { provider: Provider::Claude, location: Location::Native, cwd: Some(cwd.clone()), thread: String::new(), native_id: None };
    let folders = instruction_folders(&query, &filesystem);
    assert!(folders.iter().any(|folder| folder.global && folder.files[0].path().ends_with(".claude/CLAUDE.md")));
    assert!(folders.iter().any(|folder| folder.folder == repo && folder.files[0].path().ends_with("CLAUDE.md")));
    let folder = folders.iter().find(|folder| folder.folder == cwd).unwrap();
    assert!(folder.target(InstructionKind::ClaudeRule, "../outside").is_err());
    let rule = folder.target(InstructionKind::ClaudeRule, "checks").unwrap();
    let snapshot = rule.open().unwrap();
    assert!(snapshot.text().is_none());
    snapshot.save(home, "---\npaths: ['src/**']\n---\nCheck tests.\n").unwrap();
    let sources = Reader::default().read(home, &query, &filesystem);
    assert!(sources.instructions.iter().any(|instruction| instruction.source.ends_with("checks.md")));
    let folders = instruction_folders(&query, &filesystem);
    let folder = folders.iter().find(|folder| folder.folder == cwd).unwrap();
    assert_eq!(folder.files[0].path(), rule.path());
    assert_eq!(folder.application(rule.path(), rule.open().unwrap().text().unwrap()), Application::Paths(vec!["src/**".into()]));
    query.provider = Provider::Codex;
    let folders = instruction_folders(&query, &filesystem);
    let folder = folders.iter().find(|folder| folder.folder == repo).unwrap();
    let agents = folder.target(InstructionKind::Agents, "").unwrap();
    agents.open().unwrap().save(home, "# Instructions").unwrap();
    assert_eq!(fs::read_to_string(repo.join("AGENTS.md")).unwrap(), "# Instructions");
}
