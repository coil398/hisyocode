//! 未導入の公式 CLI を端末で入れて、続けてログインする。

use crate::agent::location::{self, LaunchSpec, Location};
use crate::provider_login::{self, ProviderLogin};
use std::path::Path;

/// 導入の方法。公式が案内するものだけを持つ。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Source {
    Npm(&'static str),
    /// 公式のインストールスクリプト。Unix 系だけ。
    Script(&'static str),
}

fn source(kind: ProviderLogin, windows: bool) -> Option<Source> {
    match kind {
        ProviderLogin::Claude => Some(Source::Npm("@anthropic-ai/claude-code")),
        ProviderLogin::Codex => Some(Source::Npm("@openai/codex")),
        ProviderLogin::OpenCode => Some(Source::Npm("opencode-ai")),
        ProviderLogin::Cursor if !windows => Some(Source::Script("https://cursor.com/install")),
        _ => None,
    }
}

/// 画面から入れられるか。
pub fn installable(kind: ProviderLogin, place: &Location) -> bool {
    source(kind, cfg!(windows) && matches!(place, Location::Native)).is_some()
}

fn install_line(source: Source) -> String {
    match source {
        Source::Npm(package) => format!("npm install -g {package}"),
        Source::Script(url) => format!("curl -fsSL {url} | bash"),
    }
}

/// 導入してそのままログインまで進める端末のコマンド。
pub fn launch(kind: ProviderLogin, place: &Location, cwd: &Path) -> Result<LaunchSpec, String> {
    let windows = cfg!(windows) && matches!(place, Location::Native);
    let source = source(kind, windows).ok_or("この AI は画面から入れられません")?;
    let login = provider_login::login_cmd(kind);
    match place {
        Location::Native => {
            let script = format!("{} && {}", install_line(source), provider_login::terminal_command(&login));
            let (program, args) = if windows {
                ("cmd".to_owned(), vec!["/C".to_owned(), script])
            } else {
                ("sh".to_owned(), vec!["-c".to_owned(), script])
            };
            Ok(LaunchSpec { program, args, cwd: Some(cwd.to_path_buf()), env: Vec::new() })
        }
        Location::Wsl { distro } => {
            let quoted = std::iter::once(login.official_name)
                .chain(login.args.iter().map(String::as_str))
                .map(provider_login::shell_quote)
                .collect::<Vec<_>>()
                .join(" ");
            let script = format!("{} && {quoted}", install_line(source));
            location::wsl_shell_launch(distro, &cwd.to_string_lossy(), &script).map_err(|error| error.to_string())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn installs_with_the_official_package_then_logs_in() {
        let spec = launch(ProviderLogin::Codex, &Location::Native, Path::new("/tmp")).unwrap();
        let script = spec.args.last().unwrap();
        assert!(script.starts_with("npm install -g @openai/codex && "), "{script}");
        assert!(script.contains("login"), "{script}");
        assert!(installable(ProviderLogin::Claude, &Location::Native));
        assert!(!installable(ProviderLogin::Grok, &Location::Native));
        assert!(launch(ProviderLogin::Grok, &Location::Native, Path::new("/tmp")).is_err());
    }

    #[test]
    fn wsl_runs_the_same_script_in_the_distro() {
        let place = Location::Wsl { distro: "Ubuntu".into() };
        let spec = launch(ProviderLogin::OpenCode, &place, Path::new("/home/me")).unwrap();
        assert_eq!(spec.program, "wsl.exe");
        assert!(spec.args.last().unwrap().starts_with("npm install -g opencode-ai && 'opencode'"));
    }
}
