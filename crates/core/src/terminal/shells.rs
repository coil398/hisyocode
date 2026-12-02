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
                ("powershell", "Windows PowerShell", "powershell.exe"),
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

/// User shell for an independent terminal. WSL resolves its Linux home itself.
pub fn home_shell() -> Result<(ShellChoice, Option<std::path::PathBuf>), String> {
    let host = HostOs::current();
    let distros = if host == HostOs::Windows {
        crate::agent::location::list_distros(host).unwrap_or_default().into_iter()
            .find(|distro| distro.is_default && !distro.internal)
            .map(|distro| distro.name).into_iter().collect()
    } else {
        Vec::new()
    };
    let choices = list_shells_on(host, &distros);
    if let Some(mut wsl) = choices.iter().find(|shell| matches!(shell.location, Location::Wsl { .. })).cloned() {
        wsl.args.extend(["--cd".into(), "~".into()]);
        return Ok((wsl, None));
    }
    let choice = choices.into_iter().find(|shell| host == HostOs::Unix || matches!(shell.id.as_str(), "pwsh" | "powershell"))
        .ok_or("シェルがありません")?;
    Ok((choice, Some(crate::sys::home_dir())))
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
