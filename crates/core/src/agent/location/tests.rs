use super::*;
use crate::agent::StartParams;
use crate::session::PermissionMode;
use std::ffi::OsStr;

#[cfg(target_os = "linux")]
#[test]
fn wsl_monitor_reaps_only_the_matching_guest_before_provider_start() {
    use crate::agent::session_lease::{native_start, ProcessIdentity};
    use std::io::{BufRead, BufReader, Write};
    use std::process::{Command, Stdio};

    let literal = "path with spaces; $(false)";
    let spec = build_launch(&wsl("Ubuntu"), &CommandSpec {
        program: "/bin/echo".into(), args: vec![literal.into()], cwd: None, env: Vec::new(),
    }, HostOs::Windows).unwrap();
    let mut old = Command::new("/bin/sleep").arg("30").spawn().unwrap();
    let pid = old.id();
    let start = native_start(pid).unwrap().unwrap();
    for (expected, started) in [("gone", "other:1".to_owned()), ("killed", start)] {
        let identity = ProcessIdentity { pid, started };
        let launch = wsl_agent_launch(&spec, include_str!("../watch_agent.bash"), Some(&identity)).unwrap();
        let offset = launch.args.iter().position(|arg| arg == LOGIN_EXEC).unwrap() + 1;
        let mut child = Command::new(&launch.args[offset]).args(&launch.args[offset + 1..])
            .stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().unwrap();
        let mut output = BufReader::new(child.stdout.take().unwrap()).lines();
        assert_eq!(output.next().unwrap().unwrap(), format!("__hisyocode_reaped__ {expected} {pid}"));
        assert!(output.next().unwrap().unwrap().starts_with("__hisyocode_agent__ "));
        assert_eq!(old.try_wait().unwrap().is_some(), expected == "killed");
        writeln!(child.stdin.as_mut().unwrap(), "start").unwrap();
        assert!(output.next().unwrap().unwrap().starts_with("__hisyocode_provider_pid__ "));
        assert_eq!(output.next().unwrap().unwrap(), literal);
        assert!(child.wait().unwrap().success());
    }
    old.wait().unwrap();
}

fn wsl(distro: &str) -> Location {
    Location::Wsl { distro: distro.to_string() }
}

fn cfg() -> WslPathCfg {
    WslPathCfg::default()
}

fn windir() -> WslPathCfg {
    WslPathCfg {
        mount_root: "/windir/".to_string(),
    }
}

fn to_wsl(input: &str) -> Result<String, PathError> {
    to_location_path(input, &wsl("Ubuntu"), HostOs::Windows, &cfg())
}

fn to_win(input: &str) -> Result<String, PathError> {
    to_location_path(input, &Location::Native, HostOs::Windows, &cfg())
}

#[test]
fn windows_and_unc_become_linux_paths() {
    assert_eq!(to_wsl(r"C:\Users\a\x").unwrap(), "/mnt/c/Users/a/x");
    assert_eq!(to_wsl("C:/Users/a/x").unwrap(), "/mnt/c/Users/a/x");
    assert_eq!(to_wsl(r"c:\Users\a\x").unwrap(), "/mnt/c/Users/a/x");
    assert_eq!(to_wsl(r"C:\").unwrap(), "/mnt/c");
    assert_eq!(to_wsl("C:/").unwrap(), "/mnt/c");
    assert_eq!(to_wsl(r"C:\Users\a\x\").unwrap(), "/mnt/c/Users/a/x");
    assert_eq!(to_wsl(r"C:\Users\.\a\b\..\c").unwrap(), "/mnt/c/Users/a/c");
    assert_eq!(to_wsl(r"C:\Users\あ\x").unwrap(), "/mnt/c/Users/あ/x");
    assert_eq!(to_wsl(r"\\wsl$\Ubuntu\home\a").unwrap(), "/home/a");
    assert_eq!(to_wsl(r"\\wsl.localhost\Ubuntu\home\a").unwrap(), "/home/a");
    assert_eq!(to_wsl(r"\\WSL$\ubuntu\home\a").unwrap(), "/home/a");
    assert_eq!(to_wsl("//wsl$/Ubuntu/home/a/").unwrap(), "/home/a");
    assert_eq!(to_wsl(r"\\wsl.localhost\Ubuntu").unwrap(), "/");
    assert_eq!(to_wsl("/home/a/").unwrap(), "/home/a");
    assert_eq!(to_wsl("/mnt/c/x").unwrap(), "/mnt/c/x");
    assert_eq!(to_wsl(r"\\wsl$\Other\home\a"), Err(PathError::OtherDistro));
    assert_eq!(to_wsl(r"\\wsl$\Ubuntu-22.04\home\a"), Err(PathError::OtherDistro));
}

#[test]
fn linux_paths_become_windows_paths() {
    assert_eq!(to_win("/mnt/c/x").unwrap(), r"C:\x");
    assert_eq!(to_win("/mnt/c/Users/a/x").unwrap(), r"C:\Users\a\x");
    assert_eq!(to_win("/mnt/c").unwrap(), r"C:\");
    assert_eq!(to_win("/mnt/c/").unwrap(), r"C:\");
    assert_eq!(to_win("/mnt/C/Users/あ/x/").unwrap(), r"C:\Users\あ\x");
    assert_eq!(to_win(r"C:/Users/a/x").unwrap(), r"C:\Users\a\x");
    assert_eq!(to_win(r"\\wsl$\Ubuntu\home\a").unwrap(), r"\\wsl.localhost\Ubuntu\home\a");
    assert_eq!(to_windows_view("/home/a", "Ubuntu", &cfg()).unwrap(), r"\\wsl.localhost\Ubuntu\home\a");
    assert_eq!(to_windows_view("/mnt/c/x", "Ubuntu", &cfg()).unwrap(), r"C:\x");
    assert_eq!(to_windows_view("/mnt/c", "Ubuntu", &cfg()).unwrap(), r"C:\");
    assert_eq!(to_win("/home/a"), Err(PathError::NotNative));
}

#[test]
fn mount_root_override_round_trips() {
    let cfg = windir();
    assert_eq!(
        to_location_path(r"C:\Users\a\x", &wsl("Ubuntu"), HostOs::Windows, &cfg).unwrap(),
        "/windir/c/Users/a/x"
    );
    assert_eq!(
        to_location_path("/windir/c/Users/a/x", &Location::Native, HostOs::Windows, &cfg).unwrap(),
        r"C:\Users\a\x"
    );
    assert_eq!(
        to_location_path(r"D:\", &wsl("Ubuntu"), HostOs::Windows, &cfg).unwrap(),
        "/windir/d"
    );
    let root = WslPathCfg {
        mount_root: "/".to_string(),
    };
    assert_eq!(
        to_location_path(r"C:\x", &wsl("Ubuntu"), HostOs::Windows, &root).unwrap(),
        "/c/x"
    );
}

#[test]
fn path_rejects_relative_nul_foreign_unc_and_escape() {
    assert_eq!(to_wsl(""), Err(PathError::Empty));
    assert_eq!(to_wsl("Users\\a"), Err(PathError::Relative));
    assert_eq!(to_wsl(".."), Err(PathError::Relative));
    assert_eq!(to_wsl("C:foo"), Err(PathError::Relative));
    assert_eq!(to_wsl("C:"), Err(PathError::Relative));
    assert_eq!(to_wsl("/home/a\0/b"), Err(PathError::Nul));
    assert_eq!(to_wsl(r"\\server\share\a"), Err(PathError::NotWslUnc));
    assert_eq!(to_wsl(r"\\?\C:\Users"), Err(PathError::NotWslUnc));
    assert_eq!(to_wsl("/foo/../../etc"), Err(PathError::EscapesRoot));
    assert_eq!(to_wsl(r"C:\..\Windows"), Err(PathError::EscapesRoot));
    assert_eq!(to_wsl(r"\\wsl$\Ubuntu\..\etc"), Err(PathError::EscapesRoot));
    assert_eq!(to_wsl("/foo/../bar").unwrap(), "/bar");
    assert_eq!(
        to_location_path(r"C:\Users\a", &Location::Native, HostOs::Unix, &cfg()),
        Err(PathError::NotNative)
    );
}

fn bad_mount() -> WslPathCfg {
    WslPathCfg {
        mount_root: "mnt".to_string(),
    }
}

#[test]
fn bad_mount_root_is_rejected() {
    let cfg = bad_mount();
    assert_eq!(
        to_location_path(r"C:\x", &wsl("Ubuntu"), HostOs::Windows, &cfg),
        Err(PathError::BadMount)
    );
}

fn spec(cwd: Option<&str>, env: Vec<(&str, &str)>, program: &str, args: &[&str]) -> CommandSpec {
    CommandSpec {
        program: program.to_string(),
        args: args.iter().map(|arg| (*arg).to_string()).collect(),
        cwd: cwd.map(str::to_string),
        env: env.into_iter().map(|(k, v)| (k.to_string(), v.to_string())).collect(),
    }
}

#[test]
fn user_values_stay_separate_argv_elements() {
    let launch = build_launch(
        &wsl("Ubuntu"),
        &spec(
            Some("/mnt/c/Users/me/My Documents"),
            vec![("FOO", "bar baz\"$();")],
            "my codex",
            &["app server", "quote'\"end", "$(rm -rf /)", "a;b", "line\nbreak"],
        ),
        HostOs::Windows,
    )
    .unwrap();
    assert_eq!(
        launch.args,
        vec![
            "-d".to_string(),
            "Ubuntu".to_string(),
            "--cd".to_string(),
            "/mnt/c/Users/me/My Documents".to_string(),
            "--exec".to_string(),
            "bash".to_string(),
            "-lc".to_string(),
            LOGIN_EXEC.to_string(),
            "env".to_string(),
            "FOO=bar baz\"$();".to_string(),
            "my codex".to_string(),
            "app server".to_string(),
            "quote'\"end".to_string(),
            "$(rm -rf /)".to_string(),
            "a;b".to_string(),
            "line\nbreak".to_string(),
        ]
    );
    assert_eq!(launch.args[7], r#"exec "$0" "$@""#);
    assert!(!launch.args[7].contains("line\nbreak"));
    assert!(!launch.args[7].contains("$(rm"));
    assert_eq!(launch.program, "wsl.exe");
    assert_eq!(launch.cwd, None);
}

#[test]
fn codex_app_server_in_ubuntu_uses_linux_cwd() {
    let cwd = to_wsl(r"C:\Users\me\proj").unwrap();
    assert_eq!(cwd, "/mnt/c/Users/me/proj");
    let launch = build_launch(
        &wsl("Ubuntu"),
        &spec(Some(&cwd), vec![("CODEX_HOME", "/home/me/.codex")], "codex", &["app-server"]),
        HostOs::Windows,
    )
    .unwrap();
    assert_eq!(launch.program, "wsl.exe");
    assert_eq!(
        launch.args,
        vec![
            "-d".to_string(),
            "Ubuntu".to_string(),
            "--cd".to_string(),
            "/mnt/c/Users/me/proj".to_string(),
            "--exec".to_string(),
            "bash".to_string(),
            "-lc".to_string(),
            r#"exec "$0" "$@""#.to_string(),
            "env".to_string(),
            "CODEX_HOME=/home/me/.codex".to_string(),
            "codex".to_string(),
            "app-server".to_string(),
        ]
    );
    assert_eq!(launch.cwd, None);
    assert_eq!(launch.env, vec![("CODEX_HOME".to_string(), "/home/me/.codex".to_string())]);
    let mut command = crate::sys::cmd(&launch.program);
    apply_to_command(&launch, &mut command);
    assert_eq!(command.get_program(), OsStr::new("wsl.exe"));
    let args: Vec<_> = command.get_args().collect();
    assert_eq!(args.len(), launch.args.len());
    assert_eq!(args[0], OsStr::new("-d"));
    assert_eq!(args[10], OsStr::new("codex"));
    assert_eq!(args[11], OsStr::new("app-server"));
    assert!(command.get_current_dir().is_none());
    assert!(command
        .get_envs()
        .any(|(key, value)| key == OsStr::new("CODEX_HOME") && value == Some(OsStr::new("/home/me/.codex"))));
}

#[test]
fn native_launch_passes_cwd_through() {
    let launch = build_launch(
        &Location::Native,
        &spec(Some("/tmp/proj"), vec![("A", "B")], "codex", &["app-server"]),
        HostOs::Unix,
    )
    .unwrap();
    assert_eq!(launch.program, "codex");
    assert_eq!(launch.args, vec!["app-server".to_string()]);
    assert_eq!(launch.cwd, Some(PathBuf::from("/tmp/proj")));
    assert_eq!(launch.env, vec![("A".to_string(), "B".to_string())]);
}

#[test]
fn wsl_on_unix_host_is_rejected() {
    let err = build_launch(&wsl("Ubuntu"), &spec(None, vec![], "codex", &[]), HostOs::Unix).unwrap_err();
    assert_eq!(err, LocationError::WslNeedsWindowsHost);
}

#[test]
fn distro_names_and_env_keys_are_checked() {
    let cases = [
        ("Ubuntu", true),
        ("Ubuntu-22.04", true),
        ("docker-desktop", true),
        ("", false),
        ("-d", false),
        ("--exec", false),
        ("my distro", false),
        ("a\nb", false),
        ("a\0b", false),
        ("tab\there", false),
    ];
    for (name, ok) in cases {
        let result = build_launch(&wsl(name), &spec(None, vec![], "codex", &[]), HostOs::Windows);
        assert_eq!(result.is_ok(), ok, "{name:?}");
    }
    let bad_env = build_launch(
        &wsl("Ubuntu"),
        &spec(None, vec![("A-B", "1")], "codex", &[]),
        HostOs::Windows,
    );
    assert_eq!(bad_env, Err(LocationError::InvalidEnvKey));
    let good = build_launch(
        &wsl("Ubuntu"),
        &spec(None, vec![("_OK1", "")], "codex", &[]),
        HostOs::Windows,
    )
    .unwrap();
    assert!(good.args.iter().any(|arg| arg == "_OK1="));
}

#[test]
fn wsl_launch_converts_drive_and_unc_cwd() {
    let drive = build_launch(
        &wsl("Ubuntu"),
        &spec(Some(r"C:\Users\me"), vec![], "codex", &[]),
        HostOs::Windows,
    )
    .unwrap();
    assert!(drive.args.windows(2).any(|pair| pair == ["--cd", "/mnt/c/Users/me"]));
    assert!(drive.cwd.is_none());
    assert!(drive.args.iter().all(|arg| !arg.contains('\\') && !arg.contains(":/")));
    let unc = build_launch(
        &wsl("Ubuntu"),
        &spec(Some(r"\\wsl.localhost\Ubuntu\home\me\proj"), vec![], "grok", &["agent", "--no-leader", "stdio"]),
        HostOs::Windows,
    )
    .unwrap();
    assert!(unc.args.windows(2).any(|pair| pair == ["--cd", "/home/me/proj"]));
    let dollar = build_launch(
        &wsl("Ubuntu"),
        &spec(Some(r"\\wsl$\Ubuntu\home\me\proj"), vec![], "agy", &["acp"]),
        HostOs::Windows,
    )
    .unwrap();
    assert!(dollar.args.windows(2).any(|pair| pair == ["--cd", "/home/me/proj"]));
    assert_eq!(
        build_launch(
            &wsl("Ubuntu"),
            &spec(Some(r"\\wsl$\Debian\home\me"), vec![], "codex", &[]),
            HostOs::Windows,
        )
        .unwrap_err(),
        LocationError::Path(PathError::OtherDistro)
    );
    assert_eq!(windows_view("/mnt/c/Users/me", "Ubuntu").unwrap(), r"C:\Users\me");
    assert_eq!(
        windows_view("/home/me/.codex", "Ubuntu").unwrap(),
        r"\\wsl.localhost\Ubuntu\home\me\.codex"
    );
    assert_eq!(
        location_cwd(r"C:\Users\me", &wsl("Ubuntu"), HostOs::Windows).unwrap(),
        "/mnt/c/Users/me"
    );
    assert_eq!(
        location_cwd(r"C:\Users\me", &Location::Native, HostOs::Windows).unwrap(),
        r"C:\Users\me"
    );
}

fn utf16(text: &str, bom: bool) -> Vec<u8> {
    let mut out = Vec::new();
    if bom {
        out.extend_from_slice(&[0xFF, 0xFE]);
    }
    for unit in text.encode_utf16() {
        out.extend_from_slice(&unit.to_le_bytes());
    }
    out
}

const LIST: &str = "\
  NAME                   STATE           VERSION\r\n\
* Ubuntu                 Running         2\r\n\
  Debian                 Stopped         1\r\n\
  docker-desktop         Stopped         2\r\n\
  docker-desktop-data    Stopped         2\r\n\
  Arch                   Installing      2\r\n\
  Weird                  Exporting       x\r\n";

fn assert_list(distros: &[Distro]) {
    assert_eq!(distros.len(), 6);
    assert_eq!(distros[0].name, "Ubuntu");
    assert!(distros[0].is_default);
    assert_eq!(distros[0].state, DistroState::Running);
    assert_eq!(distros[0].wsl_version, Some(2));
    assert!(!distros[0].internal);
    assert_eq!(distros[1].name, "Debian");
    assert!(!distros[1].is_default);
    assert_eq!(distros[1].state, DistroState::Stopped);
    assert_eq!(distros[1].wsl_version, Some(1));
    assert!(distros[2].internal && distros[2].name == "docker-desktop");
    assert!(distros[3].internal && distros[3].name == "docker-desktop-data");
    assert_eq!(distros[4].state, DistroState::Other("Installing".to_string()));
    assert_eq!(distros[4].wsl_version, Some(2));
    assert_eq!(distros[5].state, DistroState::Other("Exporting".to_string()));
    assert_eq!(distros[5].wsl_version, None);
    assert!(distros.iter().all(|distro| distro.name != "NAME"));
}

#[test]
fn parse_verbose_list_utf16_and_utf8() {
    assert_list(&parse_distro_list(&utf16(LIST, true)));
    assert_list(&parse_distro_list(&utf16(LIST, false)));
    assert_list(&parse_distro_list(LIST.as_bytes()));
    let lf = LIST.replace("\r\n", "\n");
    assert_list(&parse_distro_list(&utf16(&lf, true)));
}

#[test]
fn parse_skips_localized_header() {
    let text = "\
  名前                   状態            バージョン\r\n\
* Ubuntu                 Running         2\r\n\
  Debian                 Stopped         1\r\n";
    let distros = parse_distro_list(&utf16(&text, true));
    assert_eq!(distros.len(), 2);
    assert_eq!(distros[0].name, "Ubuntu");
    assert!(distros[0].is_default);
    assert_eq!(distros[1].name, "Debian");
    assert_eq!(distros[1].state, DistroState::Stopped);
    assert!(distros.iter().all(|distro| distro.name != "名前"));
}

#[test]
fn unix_host_lists_no_distros() {
    assert_eq!(list_distros(HostOs::Unix).unwrap(), Vec::<Distro>::new());
}

#[test]
fn list_location_choices_unix_is_native_only() {
    assert_eq!(
        list_location_choices(HostOs::Unix),
        vec![Location::Native]
    );
}

#[cfg(not(windows))]
#[test]
fn windows_only_spawns_are_unsupported_on_unix() {
    assert_eq!(list_distros(HostOs::Windows), Err(LocationError::Unsupported));
    assert_eq!(wsl_home("Ubuntu"), Err(LocationError::Unsupported));
}

#[test]
fn data_placement_native_wsl_location_and_wsl_host() {
    let native = hisyocode_base(&Location::Native, Path::new("/home/me"), None, DataPlacement::Host).unwrap();
    assert_eq!(native.as_seen_by_location, "/home/me/.hisyocode");
    assert_eq!(native.as_seen_by_host, PathBuf::from("/home/me/.hisyocode"));
    assert_eq!(native.worktrees_root, "/home/me/.hisyocode/worktrees");
    assert_eq!(native.scratch_root, "/home/me/.hisyocode/scratch");

    let on_linux = hisyocode_base(&wsl("Ubuntu"), Path::new(r"C:\Users\me"), Some("/home/me"), DataPlacement::Location).unwrap();
    assert_eq!(on_linux.as_seen_by_location, "/home/me/.hisyocode");
    assert_eq!(
        on_linux.as_seen_by_host,
        PathBuf::from(r"\\wsl.localhost\Ubuntu\home\me\.hisyocode")
    );
    assert_eq!(on_linux.worktrees_root, "/home/me/.hisyocode/worktrees");
    assert_eq!(on_linux.scratch_root, "/home/me/.hisyocode/scratch");

    let on_host = hisyocode_base(&wsl("Ubuntu"), Path::new(r"C:\Users\me"), None, DataPlacement::Host).unwrap();
    assert_eq!(on_host.as_seen_by_host, PathBuf::from(r"C:\Users\me\.hisyocode"));
    assert_eq!(on_host.as_seen_by_location, "/mnt/c/Users/me/.hisyocode");
    assert_eq!(on_host.worktrees_root, "/mnt/c/Users/me/.hisyocode/worktrees");
    assert_eq!(on_host.scratch_root, "/mnt/c/Users/me/.hisyocode/scratch");
}

#[test]
fn worktree_and_scratch_dirs_reject_unsafe_components() {
    assert_eq!(
        worktree_dir("/home/me/.hisyocode", "repo", "feat").unwrap(),
        "/home/me/.hisyocode/worktrees/repo/feat"
    );
    assert_eq!(
        worktree_dir(r"\\wsl.localhost\Ubuntu\home\me\.hisyocode", "リポ", "br").unwrap(),
        r"\\wsl.localhost\Ubuntu\home\me\.hisyocode\worktrees\リポ\br"
    );
    assert_eq!(scratch_dir("/home/me/.hisyocode", "id1").unwrap(), "/home/me/.hisyocode/scratch/id1");
    assert_eq!(worktree_dir("/home/me/.hisyocode", "..", "feat"), Err(PathError::EscapesRoot));
    assert_eq!(worktree_dir("/home/me/.hisyocode", "a/b", "feat"), Err(PathError::EscapesRoot));
    assert_eq!(worktree_dir("/home/me/.hisyocode", "", "feat"), Err(PathError::Empty));
    assert_eq!(scratch_dir("/home/me/.hisyocode", r"a\b"), Err(PathError::EscapesRoot));
    assert_eq!(scratch_dir("/home/me/.hisyocode", "."), Err(PathError::EscapesRoot));
}

#[test]
fn quiet_list_and_which_commands_are_fixed_argv() {
    let list = quiet_distro_query();
    assert_eq!(list.program, "wsl.exe");
    assert_eq!(list.args, vec!["-l".to_string(), "-q".to_string()]);
    assert!(list.cwd.is_none());

    let which = which_launch("Ubuntu", "codex", None).unwrap();
    assert_eq!(which.program, "wsl.exe");
    assert_eq!(
        which.args,
        vec![
            "-d".to_string(),
            "Ubuntu".to_string(),
            "--exec".to_string(),
            "sh".to_string(),
            "-lc".to_string(),
            "command -v codex".to_string(),
        ]
    );
    assert!(which.cwd.is_none());
    assert!(which.args.iter().all(|arg| !arg.contains(":\\") && !arg.contains("\\\\")));

    for program in ["claude", "codex", "grok", "opencode", "agy"] {
        let launch = which_launch("Debian", program, None).unwrap();
        assert_eq!(launch.args.last().map(String::as_str), Some(format!("command -v {program}")).as_deref());
    }
    assert_eq!(which_launch("Ubuntu", "codex;rm", None).unwrap_err(), LocationError::InvalidProgram);
    assert_eq!(which_launch("Ubuntu", "-codex", None).unwrap_err(), LocationError::InvalidProgram);
    assert_eq!(which_launch("Ubuntu", "../codex", None).unwrap_err(), LocationError::InvalidProgram);
    assert_eq!(which_launch("-d", "codex", None).unwrap_err(), LocationError::InvalidDistro);
}

#[test]
fn which_uses_login_path_as_fixed_argv() {
    let launch = which_launch("Ubuntu", "opencode", Some("/home/me/.opencode/bin:/home/linuxbrew/.linuxbrew/bin:/usr/bin")).unwrap();
    assert_eq!(
        launch.args,
        vec![
            "-d",
            "Ubuntu",
            "--exec",
            "env",
            "PATH=/home/me/.opencode/bin:/home/linuxbrew/.linuxbrew/bin:/usr/bin",
            "/bin/sh",
            "-c",
            "command -v opencode",
        ]
    );
}

#[test]
fn parse_login_path_finds_marker_and_rejects_missing_marker() {
    let bytes = b"\x1b[?2004hstartup notice\r\n__HISYOCODE_PATH__invalid\r\n\
            __HISYOCODE_PATH__/home/me/bin:/usr/bin\r\n\x1b[?2004lmore output\r\n";
    assert_eq!(parse_login_path(bytes).as_deref(), Some("/home/me/bin:/usr/bin"));
    assert_eq!(parse_login_path(b"startup output\n/usr/bin\n"), None);
    assert_eq!(parse_login_path(&utf16("__HISYOCODE_PATH__/home/me/bin:/usr/bin\r\n", true))
        .as_deref(), Some("/home/me/bin:/usr/bin"));
    assert_eq!(parse_command_v(b"startup warning\r\n/home/me/bin/codex\r\n").as_deref(),
        Some("/home/me/bin/codex"));
}

#[test]
fn wsl_program_probes_only_the_paths_it_needs() {
    let found = Some("/bin/test-agent".to_owned());
    assert_eq!(
        resolve_wsl_program(
            || Ok("/bin".into()), || panic!("interactive probe"), |_| panic!("terminal probe"),
            |_| Ok(found.clone()),
        ),
        Ok(found.clone()),
    );
    assert_eq!(
        resolve_wsl_program(
            || Ok("/bin".into()), || Ok("/interactive/bin".into()), |_| panic!("terminal probe"),
            |path| Ok(if path == "/interactive/bin" { found.clone() } else { None }),
        ),
        Ok(found.clone()),
    );
    assert_eq!(
        resolve_wsl_program(
            || Ok("/bin".into()), || Err(LocationError::Timeout), |_| Ok("/tty/bin".into()),
            |path| Ok(if path == "/tty/bin" { found.clone() } else { None }),
        ),
        Ok(found),
    );
}

#[cfg(target_os = "linux")]
#[test]
fn wsl_cli_lookup_shares_one_connection_per_path_across_hits_and_misses() {
    let bin = tempfile::tempdir().unwrap();
    let path = bin.path().to_str().unwrap();
    for name in ["codex", "devin"] {
        std::os::unix::fs::symlink("/bin/true", bin.path().join(name)).unwrap();
    }
    let lookup = WslCliLookup::default();
    let first = lookup.find("Ubuntu", path, "codex", |args| {
        let output = std::process::Command::new(&args[3]).args(&args[4..]).output().unwrap();
        assert!(output.status.success());
        Ok(output.stdout)
    });
    assert_eq!(first, Ok(Some(format!("{path}/codex"))));
    let cached = |name| lookup.find("Ubuntu", path, name, |_| panic!("reopened WSL for {name}"));
    assert_eq!(cached("grok"), Ok(None));
    assert_eq!(cached("devin"), Ok(Some(format!("{path}/devin"))));

    let timeout = lookup.find("Ubuntu", "/other", "codex", |_| Err(LocationError::Timeout));
    assert_eq!(timeout, Err(LocationError::Timeout));
    assert_eq!(lookup.find("Ubuntu", "/other", "agy", |_| panic!("repeated timeout")), timeout);
}

#[test]
fn wsl_catalog_does_not_reopen_a_blocked_optional_terminal_for_each_missing_program() {
    for available in [true, false] {
        let terminal = WslProbe::default();
        let resolve = |interactive, probe: fn() -> Result<String, LocationError>| {
            resolve_wsl_program(
                || Ok("/bin".into()),
                || interactive,
                |ttl| terminal.get(None, ttl, probe),
                |path| Ok((path == "/tty").then(|| "/tty/agent".into())),
            )
        };
        let shell = || if available { Ok("/interactive".into()) } else { Err(LocationError::Timeout) };
        let first = resolve(shell(), || Err(LocationError::Spawn("login waited for input".into())));
        assert_eq!(first, shell().map(|_| None));
        terminal.0.lock().unwrap().as_mut().unwrap().at -= WSL_PATH_RETRY_AFTER;
        if available {
            assert_eq!(resolve(shell(), || panic!("repeated optional login")), Ok(None));
            terminal.clear_failure();
        }
        assert_eq!(resolve(shell(), || Ok("/tty".into())), Ok(Some("/tty/agent".into())));
    }
}

#[test]
fn wsl_probe_shares_negative_lookups_and_retries_failures_after_cooldown() {
    let ttl = WSL_PATH_RETRY_AFTER;
    let probe = WslProbe::<Option<String>>::default();
    assert_eq!(probe.get(Some(ttl), Some(ttl), || Err(LocationError::Timeout)), Err(LocationError::Timeout));
    assert_eq!(probe.get(Some(ttl), Some(ttl), || panic!("repeated failure")), Err(LocationError::Timeout));
    probe.0.lock().unwrap().as_mut().unwrap().at -= ttl;
    assert_eq!(probe.get(Some(ttl), Some(ttl), || Ok(None)), Ok(None));
    assert_eq!(probe.get(Some(ttl), Some(ttl), || panic!("repeated miss")), Ok(None));

    let home = WslProbe::<String>::default();
    assert_eq!(home.get(Some(ttl), Some(Duration::ZERO), || Err(LocationError::Timeout)), Err(LocationError::Timeout));
    assert_eq!(home.get(Some(ttl), Some(Duration::ZERO), || Ok("/home/test".into())), Ok("/home/test".into()));
}

#[test]
fn ready_interactive_path_does_not_wait_for_a_background_terminal_lookup() {
    let terminal = WslProbe::<String>::default();
    let collect = || collect_wsl_login_path_result(
        Ok("/bin".into()),
        |_| Some("/usr/bin".into()),
        |probe, _| {
            assert!(!probe);
            terminal.cached_success()
        },
    ).unwrap().unwrap();
    let busy = terminal.0.lock().unwrap();
    assert_eq!(collect(), "/usr/bin:/bin");
    drop(busy);
    terminal.get(None, None, || Ok("/tty/bin".into())).unwrap();
    assert_eq!(collect(), "/usr/bin:/tty/bin:/bin");
}

#[test]
fn wsl_launch_path_includes_interactive_path_after_five_minutes() {
    let interactive = WslProbe::default();
    let collect = |probe: fn() -> Result<String, LocationError>| collect_wsl_login_path_result(
        Ok("/usr/bin:/bin".into()),
        |failure_ttl| interactive.get(None, failure_ttl, probe).ok(),
        |probe_terminal, _| {
            assert!(!probe_terminal);
            Some("/tty/bin:/usr/bin".into())
        },
    ).ok().flatten();
    let expected = Some("/nvm/bin:/usr/bin:/tty/bin:/bin");
    assert_eq!(collect(|| Ok("/nvm/bin:/usr/bin".into())).as_deref(), expected);
    interactive.0.lock().unwrap().as_mut().unwrap().at -= Duration::from_secs(301);
    assert_eq!(collect(|| panic!("repeated interactive probe")).as_deref(), expected);
    assert_eq!(collect_wsl_login_path_result(Ok("/usr/bin".into()), |_| None, |probe_terminal, _| {
        assert!(probe_terminal);
        Some("/tty/bin".into())
    }).unwrap().as_deref(), Some("/tty/bin:/usr/bin"));
}

#[test]
fn wsl_launch_path_prefers_interactive_node() {
    let path = collect_wsl_login_path_result(
        Ok("/usr/bin:/bin".into()),
        |_| Some("/nvm/bin:/usr/bin".into()),
        |probe_terminal, _| {
            assert!(!probe_terminal);
            None
        },
    );
    assert_eq!(path.unwrap().as_deref(), Some("/nvm/bin:/usr/bin:/bin"));
}

#[test]
fn wsl_launch_path_retries_failed_shells_only_without_a_primary_path() {
    for primary in [
        Ok("/usr/bin:/bin".to_owned()),
        Err(LocationError::Spawn("login shell did not report PATH".into())),
    ] {
        let has_primary = primary.is_ok();
        let expected = primary.as_ref().ok().cloned();
        let interactive = WslProbe::default();
        let terminal = WslProbe::default();
        let collect = |probe: fn() -> Result<String, LocationError>| collect_wsl_login_path_result(
            primary.clone(),
            |failure_ttl| interactive.get(None, failure_ttl, probe).ok(),
            |probe_terminal, failure_ttl| {
                assert!(probe_terminal);
                terminal.get(None, failure_ttl, probe).ok()
            },
        );
        assert_eq!(collect(|| Err(LocationError::Timeout)).unwrap(), expected);
        for probe in [&interactive, &terminal] {
            probe.0.lock().unwrap().as_mut().unwrap().at -= WSL_PATH_RETRY_AFTER;
        }
        if has_primary {
            assert_eq!(collect(|| panic!("repeated failed shell probe")).unwrap(), expected);
        } else {
            let calls = std::cell::Cell::new(0);
            let path = collect_wsl_login_path_result(
                Err(LocationError::Spawn("login shell did not report PATH".into())),
                |failure_ttl| interactive.get(None, failure_ttl, || {
                    calls.set(calls.get() + 1);
                    Err(LocationError::Timeout)
                }).ok(),
                |probe_terminal, failure_ttl| {
                    assert!(probe_terminal);
                    terminal.get(None, failure_ttl, || Ok("/tty/bin".into())).ok()
                },
            );
            assert_eq!(calls.get(), 1);
            assert_eq!(path.unwrap().as_deref(), Some("/tty/bin"));
        }
    }
}

#[test]
fn wsl_login_path_explicit_bypasses_background_timeout_and_shares_recovery() {
    let primary = WslProbe::<String>::default();
    assert_eq!(
        primary.get_with_mode(None, Some(WSL_PATH_RETRY_AFTER), false, || Err(
            LocationError::Timeout
        )),
        Err(LocationError::Timeout)
    );
    assert_eq!(
        primary.get_with_mode(None, Some(WSL_PATH_RETRY_AFTER), false, || panic!(
            "cached background timeout"
        )),
        Err(LocationError::Timeout)
    );
    assert_eq!(
        primary.get_with_mode(None, Some(Duration::ZERO), true, || Err(
            LocationError::Timeout
        )),
        Err(LocationError::Timeout)
    );
    assert!(
        primary
            .0
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(|entry| entry.background_failure)
    );
    let path = primary
        .get_with_mode(None, Some(Duration::ZERO), true, || Ok("/usr/bin".into()))
        .unwrap();
    assert_eq!(path, "/usr/bin");
    assert_eq!(
        primary.get_with_mode(None, Some(WSL_PATH_RETRY_AFTER), false, || panic!(
            "shared success"
        )),
        Ok(path)
    );
}

#[test]
fn wsl_login_path_explicit_bypasses_background_interactive_failure_and_recovers_after_clear() {
    let primary = Ok("/usr/bin:/bin".to_owned());
    let interactive = WslProbe::<String>::default();
    let terminal = WslProbe::<String>::default();
    let collect = |explicit,
                   iprobe: fn() -> Result<String, LocationError>,
                   tprobe: fn() -> Result<String, LocationError>| {
        collect_wsl_login_path_result(
            primary.clone(),
            |ttl| interactive.get_with_mode(None, ttl, explicit, iprobe).ok(),
            |probe_terminal, ttl| {
                if probe_terminal {
                    terminal.get_with_mode(None, ttl, explicit, tprobe).ok()
                } else {
                    None
                }
            },
        )
    };
    assert_eq!(
        collect(
            false,
            || Err(LocationError::Timeout),
            || Err(LocationError::Timeout)
        )
        .unwrap()
        .as_deref(),
        Some("/usr/bin:/bin")
    );
    assert_eq!(
        collect(
            false,
            || panic!("background failure cached"),
            || panic!("background failure cached")
        )
        .unwrap()
        .as_deref(),
        Some("/usr/bin:/bin")
    );
    assert_eq!(
        collect(
            true,
            || Ok("/nvm/bin:/usr/bin:/bin".into()),
            || panic!("interactive succeeded")
        )
        .unwrap()
        .as_deref(),
        Some("/nvm/bin:/usr/bin:/bin")
    );
    assert_eq!(
        interactive.get_with_mode(None, Some(WSL_PATH_RETRY_AFTER), false, || panic!(
            "shared success"
        )),
        Ok("/nvm/bin:/usr/bin:/bin".into())
    );

    let retry = WslProbe::<String>::default();
    assert_eq!(
        retry.get_with_mode(None, None, true, || Err(LocationError::Timeout)),
        Err(LocationError::Timeout)
    );
    assert_eq!(
        retry.get_with_mode(None, None, true, || panic!(
            "explicit failure cached forever until invalidated"
        )),
        Err(LocationError::Timeout)
    );
    retry.0.lock().unwrap().as_mut().unwrap().at -= WSL_PATH_RETRY_AFTER;
    assert_eq!(
        retry.get_with_mode(None, Some(WSL_PATH_RETRY_AFTER), false, || Err(LocationError::Timeout)),
        Err(LocationError::Timeout)
    );
    assert!(retry.0.lock().unwrap().as_ref().is_some_and(|entry| !entry.background_failure));
    assert_eq!(
        retry.get_with_mode(None, Some(WSL_PATH_RETRY_AFTER), true, || panic!("explicit failure retained")),
        Err(LocationError::Timeout)
    );
    retry.clear_failure();
    assert_eq!(
        retry.get_with_mode(None, None, true, || Ok("/recovered".into())),
        Ok("/recovered".into())
    );
    retry.clear_failure();
    assert_eq!(
        retry.get_with_mode(None, None, true, || panic!("success cache preserved")),
        Ok("/recovered".into())
    );
}

#[test]
fn wsl_timeout_on_non_interactive_short_circuits_program_and_path_probes() {
    assert_eq!(
        resolve_wsl_program(
            || Err(LocationError::Timeout),
            || panic!("interactive probe after timeout"),
            |_| panic!("terminal probe after timeout"),
            |_| panic!("check after timeout"),
        ),
        Err(LocationError::Timeout),
    );
    assert_eq!(
        collect_wsl_login_path_result(
            Err(LocationError::Timeout),
            |_| panic!("interactive probe after timeout"),
            |_, _| panic!("terminal probe after timeout"),
        ),
        Err(LocationError::Timeout),
    );
}

#[test]
fn wsl_distro_caches_share_results_and_respect_ttls() {
    let quiet = WslProbe::<Vec<String>>::new();
    let calls = std::cell::Cell::new(0);
    let bytes = utf16("Ubuntu\r\ndocker-desktop\r\nDebian\r\n", true);
    assert_eq!(
        cached_quiet_distros(&quiet, || {
            calls.set(calls.get() + 1);
            Ok(bytes.clone())
        }),
        Ok(vec!["Ubuntu".to_owned(), "Debian".to_owned()]),
    );
    assert_eq!(cached_quiet_distros(&quiet, || panic!("cached quiet hit")), Ok(vec!["Ubuntu".to_owned(), "Debian".to_owned()]));
    quiet.0.lock().unwrap().as_mut().unwrap().at -= WSL_QUIET_DISTROS_TTL;
    assert_eq!(
        cached_quiet_distros(&quiet, || {
            calls.set(calls.get() + 1);
            Err(LocationError::Timeout)
        }),
        Err(LocationError::Timeout),
    );
    assert_eq!(cached_quiet_distros(&quiet, || panic!("cached quiet failure")), Err(LocationError::Timeout));
    quiet.0.lock().unwrap().as_mut().unwrap().at -= WSL_DISTRO_FAILURE_TTL;
    assert_eq!(
        cached_quiet_distros(&quiet, || {
            calls.set(calls.get() + 1);
            Ok(b"Ubuntu\n".to_vec())
        }),
        Ok(vec!["Ubuntu".to_owned()]),
    );
    assert_eq!(calls.get(), 3);

    let list = WslProbe::<Vec<Distro>>::new();
    let table = utf16("  NAME      STATE   VERSION\r\n* Ubuntu    Running 2\r\n", true);
    let parsed = cached_distro_list(&list, || Ok(table.clone())).unwrap();
    assert_eq!(parsed.len(), 1);
    assert_eq!(parsed[0].name, "Ubuntu");
    assert_eq!(cached_distro_list(&list, || panic!("cached list hit")).unwrap(), parsed);
    list.0.lock().unwrap().as_mut().unwrap().at -= WSL_DISTRO_LIST_TTL;
    assert_eq!(cached_distro_list(&list, || Err(LocationError::Timeout)), Err(LocationError::Timeout));
    assert_eq!(cached_distro_list(&list, || panic!("cached list failure")), Err(LocationError::Timeout));
    list.0.lock().unwrap().as_mut().unwrap().at -= WSL_DISTRO_FAILURE_TTL;
    assert_eq!(cached_distro_list(&list, || Ok(table.clone())).unwrap(), parsed);
}

#[test]
fn wsl_home_background_negative_cache_never_blocks_explicit_lookup() {
    let home = WslProbe::<String>::new();
    assert_eq!(
        home.get(Some(WSL_HOME_TTL), Some(WSL_HOME_FAILURE_TTL), || Err(LocationError::Timeout)),
        Err(LocationError::Timeout),
    );
    assert_eq!(
        home.get(Some(WSL_HOME_TTL), Some(WSL_HOME_FAILURE_TTL), || panic!("cached background failure")),
        Err(LocationError::Timeout),
    );
    // Explicit wsl_home uses failure_ttl = Duration::ZERO, bypassing the background failure cache.
    assert_eq!(
        home.get(Some(WSL_HOME_TTL), Some(Duration::ZERO), || Ok("/home/me".into())),
        Ok("/home/me".into()),
    );
    assert_eq!(
        home.get(Some(WSL_HOME_TTL), Some(WSL_HOME_FAILURE_TTL), || panic!("shared success cache")),
        Ok("/home/me".into()),
    );
}

#[test]
fn wsl_stdout_error_falls_back_to_utf16le_stdout_when_stderr_is_empty() {
    let err = wsl_stdout_or_error(WslOutput {
        code: Some(1),
        stdout: utf16("Wsl/Service/CreateInstance/E_FAIL\r\n", true),
        stderr: Vec::new(),
    })
    .unwrap_err();
    assert_eq!(err, LocationError::Spawn("Wsl/Service/CreateInstance/E_FAIL".into()));

    let err = wsl_stdout_or_error(WslOutput {
        code: Some(2),
        stdout: b"ignored stdout".to_vec(),
        stderr: b"real stderr\n".to_vec(),
    })
    .unwrap_err();
    assert_eq!(err, LocationError::Spawn("real stderr".into()));

    let err = wsl_stdout_or_error(WslOutput {
        code: Some(7),
        stdout: Vec::new(),
        stderr: Vec::new(),
    })
    .unwrap_err();
    assert_eq!(err, LocationError::Spawn("exit 7".into()));
}

#[cfg(target_os = "linux")]
#[test]
fn probe_finds_executable_added_by_interactive_shell() {
    use std::{fs, os::unix::fs::PermissionsExt};

    let temp = tempfile::tempdir().unwrap();
    let install = temp.path().join("interactive-bin");
    fs::create_dir(&install).unwrap();
    let executable = install.join("interactive-agent");
    let write_executable = |path: &Path, contents: &str| {
        fs::write(path, contents).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
    };
    write_executable(&executable, "#!/bin/sh\nexit 0\n");
    let shell = temp.path().join("login-shell");
    write_executable(&shell, r#"#!/bin/sh
[ "$1" != "-lc" ] || exec /bin/sh -c "$2"
[ "$1" = "-lic" ] || exit 2
exec /bin/bash --noprofile --rcfile "$TEST_RC" -ic "$2"
"#);
    write_executable(&temp.path().join("getent"), r#"#!/bin/sh
printf 'test:x:1000:1000::/tmp:%s\n' "$TEST_SHELL"
"#);
    let rc = temp.path().join("bashrc");
    fs::write(&rc, "printf 'shell startup notice\\n'\nexport PATH=\"$TEST_BIN:$PATH\"\n").unwrap();
    let clean_path = format!("{}:/usr/bin:/bin", temp.path().display());
    let cargo_bin = temp.path().join(".cargo/bin");
    fs::create_dir_all(&cargo_bin).unwrap();
    let run_probe = |program, path: &str| {
        let spec = which_launch("Ubuntu", program, Some(path)).unwrap();
        crate::sys::cmd(&spec.args[3]).args(&spec.args[4..]).output().unwrap()
    };
    assert!(!run_probe("interactive-agent", &clean_path).status.success());
    let login_path = |mode| {
        let output = crate::sys::cmd("/bin/sh")
            .args(["-c", LOGIN_PATH_SCRIPT, "hisyocode", mode])
            .env("HOME", temp.path())
            .env("PATH", &clean_path)
            .env("TEST_SHELL", &shell)
            .env("TEST_RC", &rc)
            .env("TEST_BIN", &install)
            .output().unwrap();
        assert!(output.status.success(), "{:?}", output);
        parse_login_path(&output.stdout).unwrap()
    };
    let path = login_path("non_interactive");
    assert!(path.split(':').any(|dir| Some(dir) == cargo_bin.to_str()));
    assert!(!run_probe("interactive-agent", &path).status.success());
    let found = run_probe("interactive-agent", &login_path("interactive"));
    assert_eq!(parse_command_v(&found.stdout).as_deref(), executable.to_str());

    fs::write(&rc, "[ ! -t 0 ] || export PATH=\"$TEST_BIN:$PATH\"\n").unwrap();
    let interactive = login_path("interactive");
    assert!(!run_probe("interactive-agent", &interactive).status.success());
    let terminal = WslProbe::default();
    let tty_probes = std::cell::Cell::new(0);
    let resolve = |program| resolve_wsl_program(
        || Ok(path.clone()),
        || Ok(interactive.clone()),
        |ttl| terminal.get(None, ttl, || {
            tty_probes.set(tty_probes.get() + 1);
            Ok(login_path("tty"))
        }),
        |path| Ok(parse_command_v(&run_probe(program, path).stdout)),
    ).unwrap();
    assert_eq!(resolve("missing-one"), None);
    assert_eq!(resolve("missing-two"), None);
    assert_eq!(resolve("interactive-agent").as_deref(), executable.to_str());
    assert_eq!(tty_probes.get(), 1);
}

#[test]
fn parse_quiet_distros_reads_utf16le_and_utf8() {
    let text = "Ubuntu\r\nDebian\r\ndocker-desktop\r\n\r\nUbuntu-テスト\r\n";
    let parsed = parse_quiet_distros(&utf16(text, true));
    assert_eq!(parsed, vec!["Ubuntu", "Debian", "docker-desktop", "Ubuntu-テスト"]);
    assert_eq!(parse_quiet_distros(&utf16(text, false)), parsed);
    assert_eq!(parse_quiet_distros(text.as_bytes()), parsed);
    assert!(is_user_distro("Ubuntu"));
    assert!(is_user_distro("Ubuntu-テスト"));
    assert!(!is_user_distro("docker-desktop"));
    assert!(!is_user_distro("docker-desktop-data"));
    assert!(!is_user_distro("my distro"));
}

#[test]
fn command_v_keeps_only_linux_absolute_paths() {
    assert_eq!(parse_command_v(b"/usr/bin/codex\n"), Some("/usr/bin/codex".to_string()));
    assert_eq!(
        parse_command_v("/home/me/.local/bin/codex\n".as_bytes()),
        Some("/home/me/.local/bin/codex".to_string())
    );
    assert_eq!(parse_command_v(b"codex\n"), None);
    assert_eq!(parse_command_v(b"C:\\codex\n"), None);
    assert_eq!(parse_command_v(b"\n"), None);
    assert_eq!(parse_command_v(b""), None);
}

#[test]
fn unc_and_home_paths_convert_both_ways() {
    assert_eq!(
        unc_linux(r"\\wsl.localhost\Ubuntu\home\me\.codex\sessions").unwrap(),
        ("Ubuntu".to_string(), "/home/me/.codex/sessions".to_string())
    );
    assert_eq!(
        unc_linux(r"\\wsl$\Ubuntu\home\me").unwrap(),
        ("Ubuntu".to_string(), "/home/me".to_string())
    );
    assert_eq!(
        unc_linux(r"\\WSL.LOCALHOST\ubuntu\home\me").unwrap(),
        ("ubuntu".to_string(), "/home/me".to_string())
    );
    assert!(unc_linux(r"C:\Users\me").is_none());
    assert!(unc_linux("/home/me").is_none());
    assert_eq!(
        under_home(r"\\wsl.localhost\Ubuntu\home\me", "~/.codex/sessions").unwrap(),
        r"\\wsl.localhost\Ubuntu\home\me\.codex\sessions"
    );
    assert_eq!(
        under_home(r"\\wsl$\Debian\home\a", "~/.claude/projects").unwrap(),
        r"\\wsl$\Debian\home\a\.claude\projects"
    );
    assert_eq!(
        under_home(r"\\wsl.localhost\Ubuntu\home\me", "~/.grok/sessions").unwrap(),
        r"\\wsl.localhost\Ubuntu\home\me\.grok\sessions"
    );
    assert_eq!(
        under_home(r"\\wsl.localhost\Ubuntu\home\me", "~/.local/share/opencode").unwrap(),
        r"\\wsl.localhost\Ubuntu\home\me\.local\share\opencode"
    );
    assert!(under_home(r"\\wsl.localhost\Ubuntu\home\me", "/tmp").is_none());
}

#[test]
fn shell_launch_converts_windows_paths_to_linux() {
    let launch = wsl_shell_launch("Ubuntu", "/home/me/proj", "claude --model 'x'").unwrap();
    assert_eq!(launch.program, "wsl.exe");
    assert_eq!(
        launch.args,
        vec![
            "-d".to_string(),
            "Ubuntu".to_string(),
            "--cd".to_string(),
            "/home/me/proj".to_string(),
            "--exec".to_string(),
            "bash".to_string(),
            "-lc".to_string(),
            "claude --model 'x'".to_string(),
        ]
    );
    assert!(launch.cwd.is_none());
    let idle = wsl_shell_launch("Ubuntu", "/mnt/c/Users/me/proj", "").unwrap();
    assert_eq!(
        idle.args,
        vec![
            "-d".to_string(),
            "Ubuntu".to_string(),
            "--cd".to_string(),
            "/mnt/c/Users/me/proj".to_string(),
        ]
    );
    let drive = wsl_shell_launch("Ubuntu", r"C:\Users\me\proj", "codex").unwrap();
    assert!(drive.args.windows(2).any(|pair| pair == ["--cd", "/mnt/c/Users/me/proj"]));
    assert!(drive.args.iter().all(|arg| !arg.contains('\\')));
    let unc = wsl_shell_launch("Ubuntu", r"\\wsl$\Ubuntu\home\me", "").unwrap();
    assert_eq!(
        unc.args,
        vec![
            "-d".to_string(),
            "Ubuntu".to_string(),
            "--cd".to_string(),
            "/home/me".to_string(),
        ]
    );
    assert_eq!(
        wsl_shell_launch("Ubuntu", r"\\wsl$\Debian\home\me", "codex").unwrap_err(),
        LocationError::Path(PathError::OtherDistro)
    );
}

#[test]
fn any_program_uses_the_same_wsl_launcher() {
    let programs = [
        ("claude", &["-p"][..]),
        ("codex", &["app-server"][..]),
        ("opencode", &["acp"][..]),
        ("agy", &["acp"][..]),
        ("grok", &["agent", "--no-leader", "stdio"][..]),
    ];
    for (program, args) in programs {
        let launch = build_launch(
            &wsl("Ubuntu"),
            &spec(Some("/home/me/proj"), vec![], program, args),
            HostOs::Windows,
        )
        .unwrap();
        assert_eq!(launch.program, "wsl.exe");
        assert!(launch.args.windows(2).any(|pair| pair == ["--cd", "/home/me/proj"]));
        let at = launch.args.iter().position(|arg| arg == program).expect(program);
        let tail: Vec<&str> = launch.args[at + 1..].iter().map(String::as_str).collect();
        assert_eq!(tail, args);
        assert!(launch.cwd.is_none());
        assert!(launch.args.iter().all(|arg| !arg.contains(":\\")));
    }
}

#[test]
fn invalid_program_is_not_looked_up() {
    assert!(find_program_in_wsl("codex;rm").is_none());
    assert!(find_program_in_wsl("-codex").is_none());
    assert!(find_program_in_wsl("").is_none());
}

#[cfg(not(windows))]
#[test]
fn unix_host_does_not_report_wsl_programs() {
    assert!(find_program_in_wsl("codex").is_none());
    assert!(find_program_in_wsl("sh").is_none());
}

#[test]
fn location_json_and_start_params_without_location() {
    assert_eq!(
        serde_json::to_string(&Location::Native).unwrap(),
        r#"{"type":"native"}"#
    );
    let wsl = wsl("Ubuntu");
    assert_eq!(
        serde_json::to_string(&wsl).unwrap(),
        r#"{"type":"wsl","distro":"Ubuntu"}"#
    );
    let params = StartParams {
        project: None,
        side_session: false,
        account_profile: None,
        cwd: PathBuf::from("."),
        additional_folders: Vec::new(),
        model: None,
        permission_mode: PermissionMode::Supervised,
        initial_prompt: None,
        resume_native_id: None,
        service_tier: None,
        fork_from_native_id: None,
        effort: None,
        location: wsl,
    };
    let mut value = serde_json::to_value(&params).unwrap();
    assert_eq!(value["location"]["type"], "wsl");
    assert_eq!(value["location"]["distro"], "Ubuntu");
    value.as_object_mut().unwrap().remove("location");
    let back: StartParams = serde_json::from_value(value).unwrap();
    assert_eq!(back.location, Location::Native);
    let raw = r#"{
            "cwd": ".",
            "model": null,
            "permission_mode": "Supervised",
            "initial_prompt": null,
            "resume_native_id": null,
            "fork_from_native_id": null,
            "effort": null
        }"#;
    let back: StartParams = serde_json::from_str(raw).unwrap();
    assert_eq!(back.location, Location::Native);
}

#[cfg(unix)]
#[test]
fn wsl_connected_exec_marks_the_start_and_keeps_argv_output_and_exit_code() {
    let args: Vec<String> = ["-d", "Ubuntu", "--cd", "~", "--exec", "/bin/sh", "-c",
        r#"printf '%s|' "$@"; echo err >&2; exit 3"#, "name", "a b", "$(false)"].map(str::to_owned).into();
    let marked = wsl_connected_args(&args).unwrap();
    let exec = args.iter().position(|arg| arg == "--exec").unwrap();
    assert_eq!(marked[..=exec], args[..=exec]);
    let output = std::process::Command::new(&marked[exec + 1]).args(&marked[exec + 2..]).output().unwrap();
    let mut connected = false;
    let stdout = read_after_connected(output.stdout.as_slice(), || connected = true);
    assert!(connected);
    assert_eq!(stdout, b"a b|$(false)|");
    assert_eq!(output.stderr, b"err\n");
    assert_eq!(output.status.code(), Some(3));

    let failure = utf16("Wsl/Service/0x8007274c", true);
    assert_eq!(read_after_connected(failure.as_slice(), || panic!("never connected")), failure);
    assert_eq!(wsl_connected_args(&["--list".into(), "--quiet".into()]), None);
}

#[test]
fn wsl_connection_retry_covers_a_stalled_connection_only() {
    let secs = Duration::from_secs;
    // 設定の誤りはすぐ終わる。待ち切った分はもう一度待たない。
    assert!(!wsl_connection_lost(secs(2)) && !wsl_connection_lost(WSL_CONNECT_TIMEOUT));
    // 自分の接続が 30 秒で落ちた場合と、先の 1 本を待ってから落ちた場合。
    assert!(wsl_connection_lost(secs(30)) && wsl_connection_lost(secs(61)));
    assert_eq!(wsl_connect_budget(Duration::ZERO), WSL_CONNECT_TIMEOUT);
    assert_eq!(wsl_connect_budget(secs(61)), secs(30));
}
