//! 未導入の公式 CLI を端末で入れて、続けてログインする。

use crate::agent::location::{self, LaunchSpec, Location};
use crate::providers::provider_login::{self, ProviderLogin};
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
        ProviderLogin::Sakana if !windows => Some(Source::Script("https://dl.code.sakana.ai/cli/install.sh")),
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

/// cmd へ引数を分けて渡す。内側の二重引用符は cmd が解かないので使わない。
fn windows_args(source: Source, login: &provider_login::LoginCmd) -> Vec<String> {
    let Source::Npm(package) = source else {
        return Vec::new();
    };
    ["/C", "npm", "install", "-g", package, "&&", login.program.as_str()]
        .into_iter()
        .map(str::to_owned)
        .chain(login.args.iter().cloned())
        .collect()
}

/// 導入してそのままログインまで進める端末のコマンド。
pub fn launch(kind: ProviderLogin, place: &Location, cwd: &Path) -> Result<LaunchSpec, String> {
    let windows = cfg!(windows) && matches!(place, Location::Native);
    let source = source(kind, windows).ok_or("この AI は画面から入れられません")?;
    let login = provider_login::login_cmd(kind);
    let login_path = if kind == ProviderLogin::Sakana { r#"PATH="$HOME/.local/bin:$PATH" "# } else { "" };
    match place {
        Location::Native => {
            let (program, args) = if windows {
                ("cmd".to_owned(), windows_args(source, &login))
            } else {
                let script = format!("{} && {login_path}{}", install_line(source), provider_login::terminal_command(&login));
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
            let script = format!("{} && {login_path}{quoted}", install_line(source));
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
        let login = provider_login::login_cmd(ProviderLogin::Codex);
        if cfg!(windows) {
            assert_eq!(spec.program, "cmd");
            assert_eq!(spec.args, [
                "/C", "npm", "install", "-g", "@openai/codex", "&&", login.program.as_str(), "login",
            ]);
        } else {
            assert_eq!(spec.program, "sh");
            let script = format!(
                "npm install -g @openai/codex && {} 'login'",
                provider_login::shell_quote(&login.program),
            );
            assert_eq!(spec.args, ["-c", &script]);
        }
        assert!(installable(ProviderLogin::Claude, &Location::Native));
        assert!(!installable(ProviderLogin::Grok, &Location::Native));
        assert!(launch(ProviderLogin::Grok, &Location::Native, Path::new("/tmp")).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn installs_sakana_and_finds_it_in_the_same_shell() {
        let spec = launch(ProviderLogin::Sakana, &Location::Native, Path::new("/tmp")).unwrap();
        let login = provider_login::login_cmd(ProviderLogin::Sakana);
        assert_eq!(spec.args, ["-c", &format!(
            r#"curl -fsSL https://dl.code.sakana.ai/cli/install.sh | bash && PATH="$HOME/.local/bin:$PATH" {}"#,
            provider_login::terminal_command(&login),
        )]);
    }

    #[test]
    fn windows_passes_cmd_separate_arguments_without_inner_quotes() {
        let login = provider_login::login_cmd(ProviderLogin::Claude);
        let args = windows_args(Source::Npm("@anthropic-ai/claude-code"), &login);
        assert_eq!(
            args,
            ["/C", "npm", "install", "-g", "@anthropic-ai/claude-code", "&&", login.program.as_str(), "auth", "login"]
        );
        assert!(args.iter().all(|arg| !arg.contains('"')));
    }

    #[test]
    fn wsl_runs_the_same_script_in_the_distro() {
        let place = Location::Wsl { distro: "Ubuntu".into() };
        let spec = launch(ProviderLogin::OpenCode, &place, Path::new("/home/me")).unwrap();
        assert_eq!(spec.program, "wsl.exe");
        assert!(spec.args.last().unwrap().starts_with("npm install -g opencode-ai && 'opencode'"));
    }
}
