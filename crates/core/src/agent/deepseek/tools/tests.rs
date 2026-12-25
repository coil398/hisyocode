#[cfg(windows)]
#[test]
fn cmd_cwd_converts_only_equivalent_local_drive_paths() {
    use std::path::{Component, Path, Prefix};
    let home = tempfile::tempdir().unwrap();
    let approved = home.path().canonicalize().unwrap();
    let cwd = super::cmd_working_directory(&approved).unwrap();
    assert!(matches!(cwd.components().next(),
        Some(Component::Prefix(prefix)) if matches!(prefix.kind(), Prefix::Disk(_))));
    assert_eq!(cwd.canonicalize().unwrap(), approved);
    for unsupported in [r"\\?\UNC\server\share\folder", r"\\server\share\folder",
        r"\\?\Volume{00000000-0000-0000-0000-000000000000}\folder", r"C:relative"]
    {
        assert!(super::cmd_working_directory(Path::new(unsupported)).is_err());
    }
}

use super::*;

#[test]
fn shell_approval_is_scoped_to_cwd_and_reusable_prefix() {
    let home = tempfile::tempdir().unwrap();
    let cwd = home.path().join("work");
    fs::create_dir_all(cwd.join("sub")).unwrap();
    let workspace = Workspace::new(cwd, &[], Location::Native);
    let key = |command, cwd| {
        workspace
            .prepare("run_shell", &json!({"command": command, "cwd": cwd}).to_string())
            .unwrap()
            .approval()
            .2
    };
    let python = key("python3 a.py", ".");
    assert!(python.is_some());
    assert_eq!(python, key("python3 a.py --check", "."));
    assert_ne!(python, key("python3 b.py", "."));
    assert_eq!(key(r#"python3 -c "pass""#, "."), None);
    assert_eq!(key("bash -c true", "."), None);

    assert!(key("git status", ".").is_some());
    assert_eq!(key("git -c core.sshCommand=example status", "."), None);
    assert_eq!(key("git -C sub status", "."), None);
    assert_eq!(key("rm tmp.txt", "."), None);
    assert_eq!(key("rm -rf *", "."), None);

    let cargo = key("cargo check", ".");
    assert!(cargo.is_some());
    assert_eq!(cargo, key("cargo check -p app", "."));
    assert_ne!(cargo, key("cargo check", "sub"));
    assert_ne!(cargo, key("cargo test", "."));
    assert_ne!(cargo, key("./cargo check", "."));
}

#[test]
fn wsl_paths_resolve_with_posix_rules_on_both_hosts() {
    for (host, cwd) in [
        (HostOs::Unix, "/home/test/project"),
        (HostOs::Windows, r"\\wsl.localhost\Ubuntu\home\test\project"),
    ] {
        let workspace = Workspace {
            cwd: cwd.into(),
            roots: Vec::new(),
            location: Location::Wsl { distro: "Ubuntu".into() },
        };
        for (input, expected) in [
            ("src/./file.rs", "/home/test/project/src/file.rs"),
            ("/var/tmp//./notes", "/var/tmp/notes"),
            ("../shared/notes", "/home/test/shared/notes"),
            ("/../../file", "/file"),
        ] {
            let (actual, display) = workspace.resolve_path(input, host).unwrap();
            assert_eq!(display.to_str(), Some(expected));
            let expected_host = if host == HostOs::Windows {
                format!(r"\\wsl.localhost\Ubuntu{}", expected.replace('/', "\\"))
            } else {
                expected.to_owned()
            };
            assert_eq!(actual.to_str(), Some(expected_host.as_str()));
        }
    }
}

#[cfg(unix)]
#[test]
fn wsl_file_tools_use_display_path_in_item_approval_and_result() {
    let home = tempfile::tempdir().unwrap();
    let workspace = Workspace::new(
        home.path().to_owned(),
        &[],
        Location::Wsl { distro: "Ubuntu".into() },
    );
    let args = json!({"path": "sub/../notes.txt", "content": "test"}).to_string();
    let tool = workspace.prepare("write_file", &args).unwrap();
    let expected = home.path().join("notes.txt");
    let display = expected.to_str().unwrap();
    assert_eq!(tool.item(&args).1, display);
    assert!(matches!(tool.approval().0, ApprovalKind::FileChange { paths, .. } if paths == [display]));
    let output = workspace
        .execute(&tool, &PermissionMode::Supervised, &AtomicBool::new(false), |_| {})
        .unwrap();
    assert_eq!(output.text, format!("{display} に書き込みました"));
    assert_eq!(fs::read_to_string(expected).unwrap(), "test");
}

#[test]
fn authorization_uses_canonical_roots_for_missing_paths_and_symlinks() {
    let root = tempfile::tempdir().unwrap();
    let cwd = root.path().join("workspace");
    let extra = root.path().join("additional");
    let outside = root.path().join("outside");
    for path in [&cwd, &extra, &outside] {
        fs::create_dir(path).unwrap();
    }
    let workspace = Workspace::new(
        cwd.clone(),
        &[extra.to_string_lossy().into_owned()],
        Location::Native,
    );
    let write = |path: &Path| {
        workspace
            .prepare(
                "write_file",
                &json!({"path": path, "content": "test"}).to_string(),
            )
            .unwrap()
    };
    for path in [PathBuf::from("new/notes.txt"), extra.join("new/notes.txt")] {
        assert!(!write(&path).requires_approval(&PermissionMode::AutoEdits));
    }
    assert!(
        write(Path::new("../outside/new/notes.txt"))
            .requires_approval(&PermissionMode::AutoEdits)
    );
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(&outside, cwd.join("escape")).unwrap();
        assert!(
            write(Path::new("escape/new/notes.txt"))
                .requires_approval(&PermissionMode::AutoEdits)
        );
    }
}

#[test]
fn shell_metacharacters_and_code_execution_require_approval() {
    let home = tempfile::tempdir().unwrap();
    let workspace = Workspace::new(home.path().to_owned(), &[], Location::Native);
    for command in [
        "pwd; pwd",
        "pwd && pwd",
        "cat /etc/passwd",
        "echo $(pwd)",
        "find . -exec printf x",
        "git branch -D main",
        "cargo check",
        "cargo test",
    ] {
        let tool = workspace
            .prepare("run_shell", &json!({"command": command}).to_string())
            .unwrap();
        assert!(tool.requires_approval(&PermissionMode::Auto), "{command}");
        assert!(
            !tool.requires_approval(&PermissionMode::FullAccess),
            "{command}"
        );
    }
}
