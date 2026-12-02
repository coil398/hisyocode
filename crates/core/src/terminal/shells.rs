//! 起動できるシェルの一覧。実在チェックは差し込める。試験は実バイナリを必須にしない。

use crate::agent::location::{HostOs, Location};

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ShellChoice {
    pub id: String,
    pub label: String,
    pub program: String,
    pub args: Vec<String>,
    pub location: Location,
}

/// `exists` が真の候補だけを返す。WSL は Windows だけで足す。
pub fn list_shells(
    host: HostOs,
    distros: &[String],
    exists: impl Fn(&str) -> bool,
) -> Vec<ShellChoice> {
    let mut out = Vec::new();
    match host {
        HostOs::Unix => {
            let mut seen = Vec::new();
            if let Ok(shell) = std::env::var("SHELL") {
                if !shell.is_empty() && exists(&shell) {
                    push_unique(&mut out, &mut seen, native_unix(&shell, ""));
                }
            }
            for (path, label) in [("/bin/bash", "bash"), ("/bin/zsh", "zsh"), ("/bin/sh", "sh")] {
                if exists(path) {
                    push_unique(&mut out, &mut seen, native_unix(path, label));
                }
            }
        }
        HostOs::Windows => {
            for (id, label, program) in [
                ("pwsh", "pwsh", "pwsh.exe"),
                ("cmd", "コマンド プロンプト", "cmd.exe"),
            ] {
                if exists(program) {
                    out.push(ShellChoice {
                        id: id.to_string(),
                        label: label.to_string(),
                        program: program.to_string(),
                        args: Vec::new(),
                        location: Location::Native,
                    });
                }
            }
            for distro in distros {
                if distro.is_empty() {
                    continue;
                }
                out.push(ShellChoice {
                    id: format!("wsl:{distro}"),
                    label: format!("WSL2 {distro}"),
                    program: "wsl.exe".to_string(),
                    args: vec!["-d".into(), distro.clone()],
                    location: Location::Wsl {
                        distro: distro.clone(),
                    },
                });
            }
        }
    }
    out
}

pub fn list_shells_on(host: HostOs, distros: &[String]) -> Vec<ShellChoice> {
    list_shells(host, distros, |program| which_exists(program))
}

fn home_choices() -> Vec<ShellChoice> {
    let host = HostOs::current();
    let distros = if host == HostOs::Windows {
        crate::agent::location::list_distros(host).unwrap_or_default().into_iter()
            .find(|distro| distro.is_default && !distro.internal)
            .map(|distro| distro.name).into_iter().collect()
    } else {
        Vec::new()
    };
    list_shells_on(host, &distros)
}

/// フォルダを選ばない端末で開けるシェル。
pub fn home_shells() -> Vec<ShellChoice> {
    home_choices()
}

/// User shell for an independent terminal. WSL resolves its Linux home itself.
/// `preferred` の id があればそのシェル、なければ既定の並びの先頭。
pub fn home_shell(preferred: Option<&str>) -> Result<(ShellChoice, Option<std::path::PathBuf>), String> {
    let host = HostOs::current();
    let choices = home_choices();
    let pick = preferred.and_then(|id| choices.iter().find(|shell| shell.id == id).cloned());
    let wsl = |mut wsl: ShellChoice| {
        wsl.args.extend(["--cd".into(), "~".into()]);
        (wsl, None)
    };
    if let Some(choice) = pick {
        return Ok(if matches!(choice.location, Location::Wsl { .. }) {
            wsl(choice)
        } else {
            (choice, Some(crate::sys::home_dir()))
        });
    }
    if let Some(found) = choices.iter().find(|shell| matches!(shell.location, Location::Wsl { .. })).cloned() {
        return Ok(wsl(found));
    }
    let choice = choices.into_iter().find(|shell| host == HostOs::Unix || matches!(shell.id.as_str(), "pwsh"))
        .ok_or("シェルがありません")?;
    Ok((choice, Some(crate::sys::home_dir())))
}

fn default_shell_path(home: &std::path::Path) -> std::path::PathBuf {
    home.join(".hisyocode/terminal-shell.json")
}

/// 新しいタブで使うシェルの id。決めていなければ `None`。
pub fn default_shell(home: &std::path::Path) -> Option<String> {
    let bytes = std::fs::read(default_shell_path(home)).ok()?;
    serde_json::from_slice::<std::collections::BTreeMap<String, String>>(&bytes).ok()?.remove("shell")
}

pub fn set_default_shell(home: &std::path::Path, id: &str) -> Result<(), String> {
    let path = default_shell_path(home);
    let dir = path.parent().ok_or("保存先がありません")?;
    std::fs::create_dir_all(dir).map_err(|err| err.to_string())?;
    let bytes = serde_json::to_vec(&std::collections::BTreeMap::from([("shell", id)])).map_err(|err| err.to_string())?;
    crate::events::save_atomic(dir, &path, &bytes).map_err(str::to_owned)
}

fn which_exists(program: &str) -> bool {
    let path = std::path::Path::new(program);
    if path.is_absolute() || program.contains('/') || program.contains('\\') {
        return path.is_file();
    }
    let Ok(path_var) = std::env::var("PATH") else {
        return false;
    };
    for dir in std::env::split_paths(&path_var) {
        if dir.join(program).is_file() {
            return true;
        }
        #[cfg(windows)]
        {
            let exe = if program.ends_with(".exe") {
                dir.join(program)
            } else {
                dir.join(format!("{program}.exe"))
            };
            if exe.is_file() {
                return true;
            }
        }
    }
    false
}

fn native_unix(program: &str, label: &str) -> ShellChoice {
    let id = std::path::Path::new(program)
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or(label)
        .to_string();
    ShellChoice {
        label: if label.is_empty() { id.clone() } else { label.to_string() },
        id,
        program: program.to_string(),
        args: Vec::new(),
        location: Location::Native,
    }
}

fn push_unique(out: &mut Vec<ShellChoice>, seen: &mut Vec<String>, choice: ShellChoice) {
    if seen.iter().any(|id| id == &choice.id) {
        return;
    }
    seen.push(choice.id.clone());
    out.push(choice);
}

#[cfg(any(windows, test))]
pub(super) fn windows_launch_spec(
    choice: &ShellChoice,
    cwd: Option<&std::path::Path>,
) -> Result<crate::agent::location::LaunchSpec, String> {
    use crate::agent::location::{build_launch, wsl_shell_launch, CommandSpec, LaunchSpec};

    let cwd = cwd.map(|path| path.to_string_lossy().into_owned());
    if let Location::Wsl { distro } = &choice.location {
        return if let Some(cwd) = &cwd {
            wsl_shell_launch(distro, cwd, "").map_err(|err| err.to_string())
        } else {
            crate::agent::location::validate_distro(distro).map_err(|err| err.to_string())?;
            Ok(LaunchSpec {
                program: "wsl.exe".into(),
                args: choice.args.clone(),
                cwd: None,
                env: Vec::new(),
            })
        };
    }
    let spec = CommandSpec {
        program: choice.program.clone(),
        args: choice.args.clone(),
        cwd,
        env: Vec::new(),
    };
    build_launch(&Location::Native, &spec, HostOs::Windows).map_err(|err| err.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wsl_project_uses_default_shell_in_linux_directory() {
        let choice = list_shells(HostOs::Windows, &["Ubuntu".into()], |_| false)
            .remove(0);
        let launch = windows_launch_spec(
            &choice,
            Some(std::path::Path::new(r"\\wsl.localhost\Ubuntu\home\me\my repo")),
        ).unwrap();
        assert_eq!(launch.program, "wsl.exe");
        assert_eq!(launch.args, ["-d", "Ubuntu", "--cd", "/home/me/my repo"]);
        assert!(launch.cwd.is_none());
    }

    #[test]
    fn default_shell_round_trips_in_the_home_folder() {
        let home = std::env::temp_dir().join(format!("hisyocode-shell-{}", std::process::id()));
        assert_eq!(default_shell(&home), None);
        set_default_shell(&home, "zsh").unwrap();
        assert_eq!(default_shell(&home).as_deref(), Some("zsh"));
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn unix_list_uses_injected_paths_only() {
        let list = list_shells(HostOs::Unix, &["Ubuntu".into()], |p| p == "/bin/bash" || p == "/bin/sh");
        assert!(list.iter().all(|item| matches!(item.location, Location::Native)));
        let ids: Vec<_> = list.iter().map(|item| item.id.as_str()).collect();
        assert!(ids.contains(&"bash"));
        assert!(ids.contains(&"sh"));
        assert!(!ids.iter().any(|id| id.starts_with("wsl:")));
    }

    #[test]
    fn windows_list_adds_wsl_distros() {
        let list = list_shells(HostOs::Windows, &["Ubuntu".into()], |p| {
            p == "pwsh.exe" || p == "cmd.exe"
        });
        assert!(list.iter().any(|item| item.id == "pwsh"));
        assert!(list.iter().any(|item| item.id == "cmd"));
        let wsl = list.iter().find(|item| item.id == "wsl:Ubuntu").unwrap();
        assert_eq!(wsl.label, "WSL2 Ubuntu");
        assert_eq!(
            wsl.location,
            Location::Wsl {
                distro: "Ubuntu".into()
            }
        );
        assert_eq!(wsl.program, "wsl.exe");
    }
}
