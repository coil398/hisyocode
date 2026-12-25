use super::*;
use crate::{i18n::ui_label, ui_prefs::UiLanguage};

fn write(root: &Path, path: &str, contents: &str) {
    let path = root.join(path);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, contents).unwrap();
}

fn fixture(root: &Path) -> Preview {
    write(
        root,
        "plugin.json",
        r#"{"name":"utilities","hooks":"events.json"}"#,
    );
    write(
        root,
        "skills/check/SKILL.md",
        "---\nname: check\ndescription: Inspect the project\n---\n# Check",
    );
    write(root, "skills/check/references/usage.md", "Use the check.");
    write(
        root,
        "events.json",
        r#"{"hooks":{"SessionStart":[{"matcher":"startup","hooks":[{"type":"command","command":"bash \"${CLAUDE_PLUGIN_ROOT}/scripts/start.sh\""}]}],"beforeShellExecution":[{"command":"echo cursor"}]}}"#,
    );
    write(
        root,
        "scripts/start.sh",
        "#!/bin/sh\ntouch should-not-run\n",
    );
    write(root, "rules/project.md", "# Project rule");
    write(
        root,
        ".mcp.json",
        r#"{"mcpServers":{"sample":{"command":"node","args":["${PLUGIN_ROOT}/scripts/server.js"]}}}"#,
    );
    write(root, "scripts/server.js", "// MCP entry");
    preview(root.to_str().unwrap()).unwrap()
}

#[test]
fn manifest_preview_and_scope_compatibility() {
    let dir = tempfile::tempdir().unwrap();
    let package = fixture(dir.path());
    assert_eq!(package.name, "utilities");
    assert_eq!(package.items.len(), 5);
    assert_eq!(package.targets(&Scope::Global), AIS);
    let project = Scope::Project(dir.path().to_owned());
    assert_eq!(package.targets(&project), AIS[..4]);
    let start = package
        .items
        .iter()
        .find(|item| item.name == "SessionStart")
        .unwrap();
    assert_eq!(start.ais, [Ai::Claude, Ai::Codex]);
    assert!(start.detail.contains("scripts/start.sh") && start.detail.contains("startup"));
    let skill = package
        .items
        .iter()
        .find(|item| item.kind == Kind::Skill)
        .unwrap();
    assert_eq!(
        skill.detail,
        "---\nname: check\ndescription: Inspect the project\n---"
    );
    assert!(!dir.path().join("should-not-run").exists());

    write(
        dir.path(),
        ".claude-plugin/plugin.json",
        r#"{"name":"native","hooks":"./events.json"}"#,
    );
    let package = preview(
        dir.path()
            .join(".claude-plugin/plugin.json")
            .to_str()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(package.name, "native");
    assert_eq!(package.targets(&project), [Ai::Claude]);
    assert!(package
        .items
        .iter()
        .find(|item| item.name == "beforeShellExecution")
        .unwrap()
        .ais
        .is_empty());
}

#[test]
fn project_install_toggle_and_removal_keep_existing_settings() {
    let source = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    let other = tempfile::tempdir().unwrap();
    let store = Store::new(home.path().into());
    let package = fixture(source.path());
    let settings = ".claude/settings.local.json";
    let original = "{\n  \"hooks\": { \"SessionStart\": [ { \"hooks\": [{\"type\":\"command\",\"command\":\"echo old\"}] } ] },\n  \"permissions\": {}\n}";
    write(project.path(), settings, original);
    let scope = Scope::Project(project.path().into());
    store.install(&package, Ai::Claude, scope).unwrap();
    let entries = store.list().unwrap();
    assert_eq!(entries.len(), 1);
    let item = &entries[0];
    assert!(item.enabled);
    assert_eq!(item.scope, Scope::Project(crate::git::checkpoint::strip_verbatim(fs::canonicalize(project.path()).unwrap())));
    assert!(!home.path().join(".claude").exists());
    assert!(!other.path().join(".claude").exists());
    assert!(!project.path().join("should-not-run").exists());
    let data = fs::read_to_string(project.path().join(settings)).unwrap();
    assert!(data.contains("echo old") && data.contains("scripts/start.sh"));
    let server: Value =
        serde_json::from_slice(&fs::read(project.path().join(".mcp.json")).unwrap()).unwrap();
    assert_eq!(server["mcpServers"]["sample"]["command"], "node");
    assert!(project
        .path()
        .join(".claude/skills/check/references/usage.md")
        .is_file());
    assert!(project
        .path()
        .join(".claude/rules")
        .read_dir()
        .unwrap()
        .next()
        .is_some());

    store
        .install(&package, Ai::Claude, Scope::Project(other.path().into()))
        .unwrap();
    store.set_enabled(&item.id, false).unwrap();
    let entries = store.list().unwrap();
    assert_eq!(
        entries
            .iter()
            .map(|entry| entry.enabled)
            .collect::<Vec<_>>(),
        [false, true]
    );
    assert!(other.path().join(".claude/skills/check/SKILL.md").is_file());
    assert_eq!(
        fs::read_to_string(project.path().join(settings)).unwrap(),
        original
    );
    assert!(!project
        .path()
        .join(".claude/skills/check/SKILL.md")
        .exists());
    assert!(!project
        .path()
        .join(BUNDLE_FILES)
        .join(&item.id)
        .join("scripts/start.sh")
        .exists());
    store.set_enabled(&item.id, true).unwrap();
    assert!(project
        .path()
        .join(".claude/skills/check/SKILL.md")
        .is_file());
    store.remove(&item.id).unwrap();
    let remaining = store.list().unwrap();
    assert_eq!(remaining.len(), 1);
    assert_eq!(remaining[0].id, entries[1].id);
    assert_eq!(
        fs::read_to_string(project.path().join(settings)).unwrap(),
        original
    );
    assert!(!project
        .path()
        .join(".claude/skills/check/SKILL.md")
        .exists());
}

#[test]
fn native_placements_and_config_comments() {
    let source = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    let store = Store::new(home.path().into());
    let package = fixture(source.path());
    let original = "# settings\n[mcp_servers.old]\ncommand = \"old\" # keep\n";
    write(home.path(), ".codex/config.toml", original);
    store.install(&package, Ai::Codex, Scope::Global).unwrap();
    assert!(home.path().join(".agents/skills/check/SKILL.md").exists());
    assert!(home.path().join(".codex/hooks.json").exists());
    let config = fs::read_to_string(home.path().join(".codex/config.toml")).unwrap();
    assert!(config.starts_with(original));
    let config: toml::Table = config.parse().unwrap();
    assert_eq!(
        config["mcp_servers"]["sample"]["command"].as_str(),
        Some("node")
    );
    let id = &store.list().unwrap()[0].id;
    store.remove(id).unwrap();
    assert_eq!(
        fs::read_to_string(home.path().join(".codex/config.toml")).unwrap(),
        original
    );

    write(project.path(), "opencode.jsonc", "{\n // preserve OpenCode config\n \"mcp\": { \"old\":{\"type\":\"local\",\"command\":[\"old\"]}, },\n}\n");
    let scope = Scope::Project(project.path().into());
    store
        .install(&package, Ai::OpenCode, scope.clone())
        .unwrap();
    let config = fs::read_to_string(project.path().join("opencode.jsonc")).unwrap();
    assert!(config.contains("// preserve OpenCode config") && config.contains("\"sample\""));
    assert!(project
        .path()
        .join(".opencode/skills/check/SKILL.md")
        .is_file());
    store.install(&package, Ai::Cursor, scope).unwrap();
    let hooks: Value =
        serde_json::from_slice(&fs::read(project.path().join(".cursor/hooks.json")).unwrap())
            .unwrap();
    assert_eq!(hooks["version"], 1);
    assert_eq!(
        hooks["hooks"]["beforeShellExecution"][0]["command"],
        "echo cursor"
    );
    store
        .install(&package, Ai::Secretary, Scope::Global)
        .unwrap();
    assert!(home
        .path()
        .join(".hisyocode/home/skills/check/SKILL.md")
        .is_file());
    assert_eq!(
        store.install(
            &package,
            Ai::Secretary,
            Scope::Project(project.path().into())
        ),
        Err(Error::Incompatible)
    );
}

#[test]
fn rejects_manifest_traversal_and_late_destination_collision() {
    let dir = tempfile::tempdir().unwrap();
    write(dir.path(), "plugin.json", r#"{"skills":["../outside"]}"#);
    assert_eq!(
        preview(dir.path().to_str().unwrap()).unwrap_err(),
        Error::UnsafePath
    );
    let package = fixture(dir.path());
    let home = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    write(
        project.path(),
        ".mcp.json",
        r#"{"mcpServers":{"sample":{"command":"mine"}}}"#,
    );
    let store = Store::new(home.path().into());
    assert_eq!(
        store.install(&package, Ai::Claude, Scope::Project(project.path().into())),
        Err(Error::Conflict)
    );
    assert!(!project.path().join(".claude").exists());
    assert!(store.list().unwrap().is_empty());
}

#[test]
#[cfg(unix)]
fn refuses_symlinks_in_sources_targets_and_lease() {
    use std::os::unix::fs::symlink;
    let source = tempfile::tempdir().unwrap();
    let package = fixture(source.path());
    let outside = tempfile::tempdir().unwrap();
    symlink(outside.path(), source.path().join("escape")).unwrap();
    assert_eq!(
        preview(source.path().to_str().unwrap()).unwrap_err(),
        Error::UnsafePath
    );

    let home = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    let store = Store::new(home.path().into());
    symlink(outside.path(), project.path().join(".claude")).unwrap();
    let scope = Scope::Project(project.path().into());
    let link = home.path().join("project-link");
    symlink(outside.path(), &link).unwrap();
    assert_eq!(
        store.install(&package, Ai::Claude, Scope::Project(link)),
        Err(Error::UnsafePath)
    );
    assert_eq!(
        store.install(&package, Ai::Claude, scope.clone()),
        Err(Error::UnsafePath)
    );
    fs::remove_file(project.path().join(".claude")).unwrap();
    fs::create_dir(project.path().join(".claude")).unwrap();
    symlink(
        outside.path().join("settings.json"),
        project.path().join(".claude/settings.local.json"),
    )
    .unwrap();
    assert_eq!(
        store.install(&package, Ai::Claude, scope),
        Err(Error::UnsafePath)
    );

    let lease = home.path().join(".hisyocode/bundles.lease");
    fs::remove_file(&lease).unwrap();
    symlink(outside.path().join("lease"), lease).unwrap();
    assert_eq!(
        store.install(&package, Ai::Claude, Scope::Global),
        Err(Error::UnsafePath)
    );
    assert!(fs::read_dir(outside.path()).unwrap().next().is_none());
}

#[test]
fn edited_hook_is_preserved_while_disabling_the_bundle() {
    let source = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    let store = Store::new(home.path().into());
    store
        .install(&fixture(source.path()), Ai::Claude, Scope::Global)
        .unwrap();
    let path = home.path().join(".claude/settings.json");
    let mut settings: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    settings["hooks"]["SessionStart"][0]["hooks"][0]["timeout"] = json!(10);
    let config = settings.to_string();
    fs::write(&path, &config).unwrap();
    let entry = &store.list().unwrap()[0];
    let script = home
        .path()
        .join(BUNDLE_FILES)
        .join(&entry.id)
        .join("scripts/start.sh");
    let script_contents = fs::read(&script).unwrap();
    store.set_enabled(&entry.id, false).unwrap();
    assert_eq!(fs::read_to_string(&path).unwrap(), config);
    assert_eq!(fs::read(&script).unwrap(), script_contents);
    assert!(!store.list().unwrap()[0].enabled);
    assert!(!home.path().join(".claude/skills/check/SKILL.md").exists());
    store.set_enabled(&entry.id, true).unwrap();
    assert!(store.list().unwrap()[0].enabled);
    let reenabled: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    assert_eq!(
        reenabled["hooks"]["SessionStart"].as_array().unwrap().len(),
        2
    );
    store.remove(&entry.id).unwrap();
    assert!(store.list().unwrap().is_empty());
    assert_eq!(fs::read_to_string(&path).unwrap(), config);
    assert_eq!(fs::read(&script).unwrap(), script_contents);
}

#[test]
fn interrupted_transaction_is_rolled_back_under_the_lease() {
    let home = tempfile::tempdir().unwrap();
    let root = edit::root(home.path()).unwrap();
    let mut edits = ["partly-written", "manually-edited"].map(|path| Edit {
        root: root.clone(),
        path: path.into(),
        patch: edit::Patch::file(b"data"),
        execute: 0,
        remove_empty: false,
    });
    let pending = Transaction::plan(&mut edits, true, false, None).unwrap();
    let path =
        edit::safe_path(&root, Path::new(".hisyocode/bundles.json"), true, false).unwrap();
    save(
        &path,
        &Ledger {
            installed: Vec::new(),
            pending: pending.clone(),
        },
    )
    .unwrap();
    Transaction::apply(&pending).unwrap();
    fs::write(root.join("manually-edited"), b"keep").unwrap();
    let lease = fs::File::create(root.join(".hisyocode/bundles.lease")).unwrap();
    lease.lock().unwrap();
    let contender = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(root.join(".hisyocode/bundles.lease"))
        .unwrap();
    assert!(matches!(
        contender.try_lock(),
        Err(fs::TryLockError::WouldBlock)
    ));
    let (tx, rx) = std::sync::mpsc::channel();
    let contender_root = root.clone();
    let thread = std::thread::spawn(move || {
        tx.send(Store::new(contender_root).list().unwrap()).unwrap();
    });
    assert!(rx
        .recv_timeout(std::time::Duration::from_millis(20))
        .is_err());
    assert!(root.join("partly-written").exists());
    drop(lease);
    assert!(rx
        .recv_timeout(std::time::Duration::from_secs(3))
        .unwrap()
        .is_empty());
    thread.join().unwrap();
    assert!(!root.join("partly-written").exists());
    assert_eq!(fs::read(root.join("manually-edited")).unwrap(), b"keep");
    let source = tempfile::tempdir().unwrap();
    let store = Store::new(root);
    store
        .install(&fixture(source.path()), Ai::Claude, Scope::Global)
        .unwrap();
    assert_eq!(store.list().unwrap().len(), 1);
    let ledger: Ledger = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
    assert!(ledger.pending.is_empty());
}

#[cfg(unix)]
#[test]
fn global_install_updates_linked_configs_and_skill_directories() {
    use std::os::unix::fs::symlink;
    let source = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    let dotfiles = tempfile::tempdir().unwrap();
    let store = Store::new(home.path().into());
    let bundle = fixture(source.path());

    let original = "{\"keep\":true,\"hooks\":{\"SessionStart\":[]}}\n";
    write(dotfiles.path(), "claude/settings.json", original);
    write(dotfiles.path(), "codex.toml", "# keep\n");
    fs::create_dir(dotfiles.path().join("claude-skills")).unwrap();
    fs::create_dir_all(dotfiles.path().join("agents/skills")).unwrap();
    fs::create_dir(home.path().join(".codex")).unwrap();
    let links = [
        ("claude", ".claude"),
        ("claude-skills", ".claude/skills"),
        ("agents/skills", ".agents/skills"),
        ("codex.toml", ".codex/config.toml"),
    ];
    fs::create_dir(home.path().join(".agents")).unwrap();
    for (target, link) in links {
        symlink(dotfiles.path().join(target), home.path().join(link)).unwrap();
    }
    let claude = dotfiles.path().join("claude/settings.json");
    // A settings file link also works underneath a linked directory.
    fs::rename(&claude, dotfiles.path().join("claude.json")).unwrap();
    symlink("../claude.json", &claude).unwrap();
    store.install(&bundle, Ai::Claude, Scope::Global).unwrap();
    store.install(&bundle, Ai::Codex, Scope::Global).unwrap();
    assert!(fs::read_to_string(dotfiles.path().join("claude.json"))
        .unwrap()
        .contains("scripts/start.sh"));
    assert!(fs::read_to_string(dotfiles.path().join("codex.toml"))
        .unwrap()
        .contains("mcp_servers"));
    for skills in ["claude-skills", "agents/skills"] {
        assert!(dotfiles
            .path()
            .join(skills)
            .join("check/SKILL.md")
            .is_file());
    }
    for bundle in store.list().unwrap() {
        store.remove(&bundle.id).unwrap();
    }
    assert_eq!(
        fs::read_to_string(dotfiles.path().join("claude.json")).unwrap(),
        original
    );
    assert_eq!(
        fs::read_to_string(dotfiles.path().join("codex.toml")).unwrap(),
        "# keep\n"
    );
    assert_eq!(fs::read_link(&claude).unwrap(), Path::new("../claude.json"));
    for (target, link) in links {
        assert_eq!(
            fs::read_link(home.path().join(link)).unwrap(),
            dotfiles.path().join(target)
        );
    }
    for skills in ["claude-skills", "agents/skills"] {
        assert!(!dotfiles.path().join(skills).join("check/SKILL.md").exists());
    }
}

#[cfg(unix)]
#[test]
fn a_global_transaction_preserves_a_retargeted_settings_link() {
    use std::os::unix::fs::symlink;
    let home = tempfile::tempdir().unwrap();
    let root = edit::root(home.path()).unwrap();
    write(&root, "original.json", "{}");
    write(&root, "other.json", "{}");
    symlink("original.json", root.join("settings.json")).unwrap();
    let mut edits = [Edit {
        root: root.clone(),
        path: "settings.json".into(),
        patch: edit::Patch::key(&["new"], json!(1)),
        execute: 0,
        remove_empty: false,
    }];
    let changes = Transaction::plan(&mut edits, true, true, None).unwrap();
    fs::remove_file(root.join("settings.json")).unwrap();
    symlink("other.json", root.join("settings.json")).unwrap();
    assert_eq!(
        Transaction::apply(&changes),
        Err((Error::UnsafePath, 0))
    );
    for file in ["original.json", "other.json"] {
        assert_eq!(fs::read_to_string(root.join(file)).unwrap(), "{}");
    }
}

#[cfg(windows)]
#[test]
fn windows_bundle_paths_omit_the_verbatim_prefix() {
    let source = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    let verbatim = fs::canonicalize(project.path()).unwrap();
    let bundle = fixture(source.path());
    let store = Store::new(home.path().into());
    store
        .install(&bundle, Ai::Codex, Scope::Project(verbatim.clone()))
        .unwrap();
    let installed = store.list().unwrap().pop().unwrap();
    let Scope::Project(root) = installed.scope else {
        panic!("project scope expected")
    };
    assert!(!root.to_string_lossy().starts_with(r"\\?\"));
    assert_eq!(
        edit::safe_path(&verbatim, Path::new(".codex/hooks.json"), false, false),
        Ok(root.join(".codex/hooks.json")),
    );
    let hooks: Value =
        serde_json::from_slice(&fs::read(root.join(".codex/hooks.json")).unwrap()).unwrap();
    let command = hooks["hooks"]["SessionStart"][0]["hooks"][0]["command"]
        .as_str()
        .unwrap();
    assert!(!command.contains(r"\\?\"));
    assert!(command.contains(&root.to_str().unwrap().replace('\\', "/")));
    let config: toml::Table = fs::read_to_string(root.join(".codex/config.toml"))
        .unwrap()
        .parse()
        .unwrap();
    let arg = config["mcp_servers"]["sample"]["args"][0].as_str().unwrap();
    assert!(arg.starts_with(root.to_str().unwrap()) && !arg.starts_with(r"\\?\"));
}

#[test]
fn remove_and_disable_after_project_is_moved() {
    let source = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    let projects = tempfile::tempdir().unwrap();
    let store = Store::new(home.path().into());
    let bundle = fixture(source.path());
    for (name, disable_first) in [("disable", true), ("remove", false), ("return", true)] {
        let project = projects.path().join(name);
        fs::create_dir(&project).unwrap();
        store
            .install(&bundle, Ai::Claude, Scope::Project(project.clone()))
            .unwrap();
        let id = store.list().unwrap().pop().unwrap().id;
        let moved = projects.path().join(format!("{name}-moved"));
        fs::rename(&project, &moved).unwrap();
        if disable_first {
            store.set_enabled(&id, false).unwrap();
            assert!(!store.list().unwrap()[0].enabled);
        }
        let location = if name == "return" {
            fs::rename(&moved, &project).unwrap();
            &project
        } else {
            &moved
        };
        store.remove(&id).unwrap();
        assert!(store.list().unwrap().is_empty());
        assert_eq!(
            location.join(".claude/skills/check/SKILL.md").is_file(),
            name != "return"
        );
    }
}

#[test]
fn cleanup_preserves_manual_files_and_already_removed_entries() {
    let source = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    let bundle = fixture(source.path());
    let store = Store::new(home.path().into());
    let scope = Scope::Project(project.path().to_owned());
    store.install(&bundle, Ai::Codex, scope).unwrap();
    let id = store.list().unwrap().pop().unwrap().id;
    let edited_skill = project.path().join(".agents/skills/check/SKILL.md");
    fs::write(&edited_skill, "edited skill").unwrap();
    let hooks =
        r#"{"hooks":{"SessionStart":[{"hooks":[{"type":"command","command":"other"}]}]}}"#;
    write(project.path(), ".codex/hooks.json", hooks);
    write(project.path(), "AGENTS.md", "# Users' instructions");
    store.remove(&id).unwrap();
    assert!(store.list().unwrap().is_empty());
    assert_eq!(fs::read_to_string(&edited_skill).unwrap(), "edited skill");
    assert_eq!(
        fs::read_to_string(project.path().join(".codex/hooks.json")).unwrap(),
        hooks
    );
    assert_eq!(
        fs::read_to_string(project.path().join("AGENTS.md")).unwrap(),
        "# Users' instructions"
    );
    assert!(!project.path().join(".codex/config.toml").exists());
    assert!(!project
        .path()
        .join(".agents/skills/check/references/usage.md")
        .exists());
}

#[test]
fn cleanup_rolls_back_if_a_file_changes_after_planning() {
    verify_cleanup_apply_failure(false);
}

#[cfg(target_os = "linux")]
#[test]
fn cleanup_rolls_back_if_a_file_cannot_be_removed() {
    verify_cleanup_apply_failure(true);
}

fn verify_cleanup_apply_failure(write_failure: bool) {
    let source = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    let store = Store::new(home.path().into());
    store
        .install(&fixture(source.path()), Ai::Claude, Scope::Global)
        .unwrap();
    let root = edit::root(home.path()).unwrap();
    let settings = root.join(".claude/settings.json");
    let original = fs::read(&settings).unwrap();
    let id = store.list().unwrap()[0].id.clone();
    for remove in [false, true] {
        let result = store.with_ledger(|path, mut ledger| {
            let item = &ledger.installed[0];
            let mut edits = item.edits.clone();
            let package = Path::new(BUNDLE_FILES).join(&id);
            let failed_path = if write_failure {
                // The kernel refuses to unlink this procfs entry even as root.
                let proc = PathBuf::from("/proc");
                let file = PathBuf::from("version");
                edits.insert(
                    0,
                    Edit {
                        patch: edit::Patch::file(&fs::read(proc.join(&file)).unwrap()),
                        root: proc,
                        path: file,
                        execute: 0,
                        remove_empty: false,
                    },
                );
                None
            } else {
                Some(root.join(&edits[0].path))
            };
            let changes = Transaction::plan(&mut edits, false, true, Some(&package))?;
            let original_file = failed_path.as_ref().map(|path| {
                let bytes = fs::read(path).unwrap();
                fs::write(path, b"manual edit").unwrap();
                bytes
            });
            let installed = if remove {
                Vec::new()
            } else {
                let mut disabled = item.clone();
                disabled.enabled = false;
                vec![disabled]
            };
            let result = commit(path, &mut ledger, installed, changes);
            if let (Some(path), Some(bytes)) = (failed_path, original_file) {
                assert_eq!(fs::read(&path).unwrap(), b"manual edit");
                fs::write(path, bytes).unwrap();
            }
            let saved: Ledger = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
            assert!(saved.pending.is_empty());
            result
        });
        let expected = if write_failure {
            Error::Write
        } else {
            Error::Conflict
        };
        assert_eq!(result, Err(expected));
        assert_eq!(fs::read(&settings).unwrap(), original);
        let entries = store.list().unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].id, id);
        assert!(entries[0].enabled);
    }
    store.remove(&id).unwrap();
    assert!(store.list().unwrap().is_empty());
}

#[test]
fn invalid_json_leaves_the_bundle_enabled_until_cleanup_can_be_retried() {
    let source = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    let store = Store::new(home.path().into());
    store
        .install(&fixture(source.path()), Ai::Claude, Scope::Global)
        .unwrap();
    let settings = home.path().join(".claude/settings.json");
    let original = fs::read(&settings).unwrap();
    let id = store.list().unwrap()[0].id.clone();
    fs::write(&settings, b"{\"hooks\":").unwrap();
    for remove in [false, true] {
        let result = if remove {
            store.remove(&id)
        } else {
            store.set_enabled(&id, false)
        };
        assert_eq!(result, Err(Error::Read));
        let entries = store.list().unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].id, id);
        assert!(entries[0].enabled);
    }
    assert!(home.path().join(".claude/skills/check/SKILL.md").is_file());
    fs::write(settings, original).unwrap();
    store.remove(&id).unwrap();
    assert!(store.list().unwrap().is_empty());
}

#[test]
fn removing_a_disabled_bundle_keeps_files_and_config_owned_by_another_enabled_bundle() {
    let source = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    let store = Store::new(home.path().into());
    write(
        source.path(),
        "skills/check/SKILL.md",
        "---\nname: check\ndescription: Shared skill\n---\n# Check",
    );
    write(
        source.path(),
        ".mcp.json",
        r#"{"mcpServers":{"shared":{"command":"npx","args":["demo"]}}}"#,
    );
    let bundle = preview(source.path().to_str().unwrap()).unwrap();
    store.install(&bundle, Ai::Claude, Scope::Global).unwrap();
    let first_id = store.list().unwrap()[0].id.clone();
    store.set_enabled(&first_id, false).unwrap();

    store.install(&bundle, Ai::Claude, Scope::Global).unwrap();
    let second_id = store
        .list()
        .unwrap()
        .into_iter()
        .find(|entry| entry.id != first_id)
        .unwrap()
        .id;

    store.remove(&first_id).unwrap();
    let entries = store.list().unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].id, second_id);
    assert!(entries[0].enabled);
    assert!(home.path().join(".claude/skills/check/SKILL.md").is_file());
    let mcp = fs::read_to_string(home.path().join(".claude.json")).unwrap();
    assert!(mcp.contains("shared"));
}

#[test]
fn invalid_codex_toml_blocks_bundle_disable_and_removal_until_fixed() {
    let source = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    let store = Store::new(home.path().into());
    let scope = Scope::Project(project.path().into());
    store
        .install(&fixture(source.path()), Ai::Codex, scope)
        .unwrap();
    let config = project.path().join(".codex/config.toml");
    let original = fs::read_to_string(&config).unwrap();
    let id = store.list().unwrap()[0].id.clone();
    fs::write(&config, format!("{original}\n[broken\n")).unwrap();
    for remove in [false, true] {
        let result = if remove {
            store.remove(&id)
        } else {
            store.set_enabled(&id, false)
        };
        assert_eq!(result, Err(Error::Read));
        let entries = store.list().unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].id, id);
        assert!(entries[0].enabled);
    }
    fs::write(&config, &original).unwrap();
    store.remove(&id).unwrap();
    assert!(store.list().unwrap().is_empty());
}

#[test]
fn removes_created_text_files_and_preserves_preexisting_empty_files() {
    let home = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    let source = tempfile::tempdir().unwrap();
    let store = Store::new(home.path().into());
    let scope = Scope::Project(project.path().into());
    let agents = project.path().join("AGENTS.md");
    write(source.path(), "AGENTS.md", "First rule");
    let first = preview(source.path().to_str().unwrap()).unwrap();
    store.install(&first, Ai::Codex, scope.clone()).unwrap();
    let first_id = store.list().unwrap().pop().unwrap().id;
    write(source.path(), "AGENTS.md", "Second rule");
    let second = preview(source.path().to_str().unwrap()).unwrap();
    store.install(&second, Ai::Codex, scope.clone()).unwrap();
    let second_id = store.list().unwrap().pop().unwrap().id;
    store.remove(&first_id).unwrap();
    assert!(fs::read_to_string(&agents).unwrap().contains("Second rule"));
    store.set_enabled(&second_id, false).unwrap();
    assert!(!agents.exists());
    fs::write(&agents, "").unwrap();
    store.set_enabled(&second_id, true).unwrap();
    store.remove(&second_id).unwrap();
    assert_eq!(fs::read_to_string(&agents).unwrap(), "");
}

#[cfg(unix)]
#[test]
fn copied_files_keep_unix_execute_bits_without_a_shebang() {
    use std::os::unix::fs::PermissionsExt;
    let source = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    write(source.path(), "skills/check/SKILL.md", "# Check");
    write(source.path(), "skills/check/tool", "binary content");
    let file = source.path().join("skills/check/tool");
    fs::set_permissions(file, fs::Permissions::from_mode(0o651)).unwrap();
    let bundle = preview(source.path().to_str().unwrap()).unwrap();
    let store = Store::new(home.path().into());
    store.install(&bundle, Ai::Claude, Scope::Global).unwrap();
    let installed = home.path().join(".claude/skills/check/tool");
    assert_eq!(
        fs::metadata(installed).unwrap().permissions().mode() & 0o111,
        0o011
    );
}

#[test]
fn previews_full_rules_skill_metadata_and_skill_hook_warning() {
    let source = tempfile::tempdir().unwrap();
    let rule = format!("{}\n最後のルール\n", "規則".repeat(350));
    write(source.path(), "rules/full.md", &rule);
    let metadata = "---\nname: check\ndescription: >-\n  Check the project\n\"hooks\":\n  Stop:\n    - hooks:\n        - type: command\n          command: echo checked\n---";
    write(
        source.path(),
        "skills/check/SKILL.md",
        &format!("{metadata}\n# Check"),
    );
    write(
        source.path(),
        "skills/plain/SKILL.md",
        "---\nname: plain\nmetadata:\n  hooks: a nested key\n---\n# Plain",
    );
    let bundle = preview(source.path().to_str().unwrap()).unwrap();
    let preview_rule = bundle
        .items
        .iter()
        .find(|item| item.kind == Kind::Rule)
        .unwrap();
    assert_eq!(preview_rule.detail, rule);
    assert!(!preview_rule.runs_commands);
    let skill = bundle
        .items
        .iter()
        .find(|item| item.name == "check")
        .unwrap();
    assert_eq!(skill.detail, metadata);
    assert!(skill.runs_commands);
    assert!(
        !bundle
            .items
            .iter()
            .find(|item| item.name == "plain")
            .unwrap()
            .runs_commands
    );
}

#[test]
fn unsupported_hooks_are_previewed_but_only_commands_are_installed() {
    let source = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    write(
        source.path(),
        "hooks.json",
        r#"{"hooks":{"SessionStart":[{"matcher":"startup","hooks":[
            {"type":"http","url":"https://example.com"},
            {"type":"prompt","prompt":"check"},
            {"type":"agent","prompt":"inspect"},
            {"type":"mcp_tool","name":"sample"},
            {"type":"command","command":"$CLAUDE_PLUGIN_ROOT/bin/tool","args":["${CLAUDE_PLUGIN_ROOT}/input","$CLAUDE_PLUGIN_ROOT/data","$CLAUDE_PLUGIN_ROOT_SUFFIX"]}
        ]}],"beforeShellExecution":[{"type":"http","url":"https://example.com"}]}}"#,
    );
    let bundle = preview(source.path().to_str().unwrap()).unwrap();
    let unsupported: Vec<_> = bundle
        .items
        .iter()
        .filter(|item| item.ais.is_empty())
        .collect();
    assert_eq!(unsupported.len(), 5);
    assert!(unsupported
        .iter()
        .all(|item| item.kind == Kind::Hook && !item.runs_commands));
    assert!(unsupported
        .iter()
        .any(|item| item.detail.contains("mcp_tool")));
    let store = Store::new(home.path().into());
    store.install(&bundle, Ai::Claude, Scope::Global).unwrap();
    let installed = store.list().unwrap().pop().unwrap();
    let root = edit::root(home.path())
        .unwrap()
        .join(".hisyocode/bundles")
        .join(installed.id);
    let settings: Value =
        serde_json::from_slice(&fs::read(home.path().join(".claude/settings.json")).unwrap())
            .unwrap();
    let group = &settings["hooks"]["SessionStart"][0];
    assert_eq!(group["matcher"], "startup");
    assert_eq!(group["hooks"].as_array().unwrap().len(), 1);
    assert_eq!(
        group["hooks"][0]["command"],
        format!("{}/bin/tool", root.display())
    );
    assert_eq!(
        group["hooks"][0]["args"],
        json!([
            format!("{}/input", root.display()),
            format!("{}/data", root.display()),
            "$CLAUDE_PLUGIN_ROOT_SUFFIX"
        ])
    );
    let mut shell = json!({"command":"sh \"$CLAUDE_PLUGIN_ROOT/bin/tool\""});
    expand_command(&mut shell, &root).unwrap();
    let command = shell["command"].as_str().unwrap();
    let shell_root = root.to_str().unwrap();
    let shell_root = if cfg!(windows) {
        shell_root.replace('\\', "/")
    } else {
        shell_root.to_owned()
    };
    assert!(command.contains(&shell_root));
    assert_eq!(command.starts_with("export "), cfg!(unix));
}

#[test]
fn windows_shell_hooks_expand_unquoted_plugin_roots_with_forward_slashes() {
    let command = "python3 ${CLAUDE_PLUGIN_ROOT}/scripts/start.py $CLAUDE_PLUGIN_ROOT/config.json";
    let path = r"C:\Users\example\.hisyocode\bundles\plugin";
    assert_eq!(
        expand_shell_command(command, path, true).unwrap(),
        "python3 C:/Users/example/.hisyocode/bundles/plugin/scripts/start.py C:/Users/example/.hisyocode/bundles/plugin/config.json"
    );
}

#[test]
fn bundle_categories_and_errors_have_english_labels() {
    for error in [
        Error::Source,
        Error::UnsafePath,
        Error::TooLarge,
        Error::InvalidBundle,
        Error::NoItems,
        Error::Incompatible,
        Error::Conflict,
        Error::Read,
        Error::Write,
    ] {
        assert_ne!(ui_label(UiLanguage::En, error.label()), error.label());
    }
    assert_eq!(ui_label(UiLanguage::En, Ai::Secretary.label()), "Secretary");
    assert_eq!(ui_label(UiLanguage::En, Kind::Hook.label()), "Hook");
    assert_eq!(
        ui_label(UiLanguage::En, "スキルとフックをまとめて入れる"),
        "Install skills and hooks together"
    );
}
