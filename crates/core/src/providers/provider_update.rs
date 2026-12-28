//! 導入元に合わせてプロバイダーの更新コマンドを選ぶ。

use crate::agent::location::{self, LaunchSpec, Location};
use crate::providers::provider_login::{self, ProviderLogin};
use crate::providers::provider_status;
use std::path::Path;

pub fn registry_package(kind: ProviderLogin, installed: &str) -> Option<&'static str> {
    match kind {
        ProviderLogin::Codex => Some("@openai/codex"),
        ProviderLogin::Claude => Some("@anthropic-ai/claude-code"),
        ProviderLogin::OpenCode => match version(installed)?.0[0] {
            0 | 1 => Some("opencode-ai"),
            _ => Some("@opencode/cli"),
        },
        _ => None,
    }
}

/// 公式レジストリの latest は安定版。同じ版番号の prerelease も更新対象。
pub fn is_newer(latest: &str, installed: &str) -> bool {
    version(latest)
        .zip(version(installed))
        .is_some_and(|(latest, installed)| latest > installed)
}

pub fn same_version(before: &str, after: &str) -> bool {
    match (version_token(before), version_token(after)) {
        (Some((before, _, _)), Some((after, _, _))) => before == after,
        _ => before.trim() == after.trim(),
    }
}

fn version_token(text: &str) -> Option<(&str, [u64; 3], bool)> {
    text.split_whitespace().find_map(|token| {
        let token = token.trim_matches(|ch: char| matches!(ch, '(' | ')' | ',' | '"' | '\''));
        let token = token.trim_start_matches('v');
        let clean = token.split('+').next()?;
        let (core, stable) = clean
            .split_once('-')
            .map_or((clean, true), |(core, _)| (core, false));
        let mut numbers = core.split('.');
        let version = [
            numbers.next()?.parse().ok()?,
            numbers.next()?.parse().ok()?,
            numbers.next()?.parse().ok()?,
        ];
        numbers.next().is_none().then_some((token, version, stable))
    })
}

fn version(text: &str) -> Option<([u64; 3], bool)> {
    version_token(text).map(|(_, number, stable)| (number, stable))
}

fn locate(place: &Location, program: &str) -> Option<(String, String)> {
    match place {
        Location::Native => {
            let path = provider_login::program_path(program)?;
            let resolved = crate::git::checkpoint::strip_verbatim(std::fs::canonicalize(&path).ok()?);
            Some((
                crate::git::checkpoint::strip_verbatim(path).to_string_lossy().into_owned(),
                resolved.to_string_lossy().into_owned(),
            ))
        }
        Location::Wsl { .. } => {
            let result = provider_status::run(
                place,
                "sh",
                &[
                    "-c",
                    r#"p=$(command -v -- "$1") && printf '%s\n' "$p" && readlink -f -- "$p""#,
                    "hisyocode",
                    program,
                ],
            )?;
            if !result.success {
                return None;
            }
            let mut lines = result.output.lines();
            Some((lines.next()?.to_owned(), lines.next()?.to_owned()))
        }
    }
}

fn brew_install(path: &str) -> Option<(&str, &str, &str)> {
    for (directory, flag) in [("/Cellar/", "--formula"), ("/Caskroom/", "--cask")] {
        if let Some((prefix, rest)) = path.split_once(directory) {
            return Some((prefix, flag, rest.split('/').next()?));
        }
    }
    None
}

fn npm_prefix(path: &str, package: &str) -> Option<String> {
    let (prefix, tail) = path.split_once("/node_modules/")?;
    (tail == package
        || tail
            .strip_prefix(package)
            .is_some_and(|tail| tail.starts_with('/')))
    .then(|| prefix.strip_suffix("/lib").unwrap_or(prefix).to_owned())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum PackageManager {
    Brew,
    Npm,
}

pub fn launch(
    kind: ProviderLogin,
    place: &Location,
    installed: &str,
) -> Result<(LaunchSpec, Option<PackageManager>), String> {
    let command = provider_login::login_cmd(kind);
    let cli = if matches!(place, Location::Native) {
        &command.program
    } else {
        command.official_name
    };
    let (path, resolved) =
        locate(place, cli).ok_or_else(|| format!("{} が見つかりません", command.official_name))?;
    let normalized = resolved.replace('\\', "/");
    let native_windows = cfg!(windows) && matches!(place, Location::Native);
    let package = registry_package(kind, installed);

    let prefix = package.and_then(|package| {
        if native_windows
            && Path::new(&resolved)
                .extension()
                .is_none_or(|ext| !ext.eq_ignore_ascii_case("exe"))
        {
            let parent = Path::new(&path).parent()?;
            return parent
                .join("node_modules")
                .join(package)
                .join("package.json")
                .is_file()
                .then(|| parent.to_string_lossy().into_owned());
        }
        npm_prefix(&normalized, package)
    });
    let (program, args, manager) = if let Some((prefix, flag, entry)) = brew_install(&normalized) {
        (
            format!("{prefix}/bin/brew"),
            vec!["upgrade".into(), flag.into(), entry.into()],
            Some(PackageManager::Brew),
        )
    } else if let Some((prefix, package)) = prefix.zip(package) {
        let (program, args) = npm_command(place, &prefix, package)?;
        (program, args, Some(PackageManager::Npm))
    } else {
        let args: &[&str] = match kind {
            ProviderLogin::Codex
            | ProviderLogin::Claude
            | ProviderLogin::Cursor
            | ProviderLogin::Agy
            | ProviderLogin::Devin
            | ProviderLogin::Grok
            | ProviderLogin::Sakana => &["update"],
            ProviderLogin::OpenCode => &["upgrade"],
        };
        if native_windows
            && Path::new(&resolved)
                .extension()
                .is_none_or(|ext| !ext.eq_ignore_ascii_case("exe"))
        {
            return Err("この導入方法の更新コマンドを確認できません".into());
        }
        (path, args.iter().map(|arg| (*arg).into()).collect(), None)
    };
    let spec = match place {
        Location::Native => LaunchSpec {
            program,
            args,
            cwd: None,
            env: Vec::new(),
        },
        Location::Wsl { distro } => {
            let command = std::iter::once(program.as_str())
                .chain(args.iter().map(String::as_str))
                .map(provider_login::shell_quote)
                .collect::<Vec<_>>()
                .join(" ");
            let path = location::try_wsl_login_path(distro)
                .map_err(|err| err.to_string())?
                .map(|path| format!("export PATH={}; ", provider_login::shell_quote(&path)))
                .unwrap_or_default();
            let script = format!("{path}cd && exec {command}");
            location::wsl_shell_launch(distro, "/", &script).map_err(|err| err.to_string())?
        }
    };
    Ok((spec, manager))
}

fn npm_command(
    place: &Location,
    prefix: &str,
    package: &str,
) -> Result<(String, Vec<String>), String> {
    let (npm, _) = locate(place, "npm").ok_or("npm が見つかりません")?;
    let update = [
        "install".into(),
        "-g".into(),
        "--prefix".into(),
        prefix.into(),
        format!("{package}@latest"),
    ];
    #[cfg(windows)]
    if matches!(place, Location::Native) {
        let node = provider_login::program_path("node.exe").ok_or("Node.js が見つかりません")?;
        let cli = Path::new(&npm)
            .parent()
            .ok_or("npm の場所が分かりません")?
            .join("node_modules/npm/bin/npm-cli.js");
        if !cli.is_file() {
            return Err("npm-cli.js が見つかりません".into());
        }
        let args = std::iter::once(cli.to_string_lossy().into_owned())
            .chain(update)
            .collect();
        return Ok((node.to_string_lossy().into_owned(), args));
    }
    Ok((npm, update.into()))
}

pub fn check_cli(kind: ProviderLogin, place: &Location) -> Option<String> {
    if kind == ProviderLogin::Sakana {
        // The official installer uses this stable release feed. `sakana update` installs immediately.
        let release = reqwest::blocking::Client::builder()
            .timeout(std::time::Duration::from_secs(8))
            .build().ok()?
            .get("https://dl.code.sakana.ai/cli/feeds/stable")
            .send().ok()?.error_for_status().ok()?.text().ok()?;
        return version_token(release.trim()).map(|(version, _, _)| version.to_owned());
    }
    let cmd = provider_login::login_cmd(kind);
    let cli = if matches!(place, Location::Native) {
        &cmd.program
    } else {
        cmd.official_name
    };
    // Some versions install immediately without a documented check-only option.
    let help = provider_status::run(place, cli, &["update", "--help"])?;
    if !help.success {
        return None;
    }
    let flag = help.output.lines().find_map(|line| {
        let mut options = line.split_whitespace();
        let first = options.next()?.trim_end_matches(',');
        let option = if first.starts_with('-') && !first.starts_with("--") {
            options.next()?.trim_end_matches(',')
        } else {
            first
        };
        matches!(option, "--check" | "--check-only").then_some(option)
    })?;
    let result = provider_status::run(place, cli, &["update", flag])?;
    if !result.success {
        return None;
    }
    result
        .output
        .lines()
        .filter(|line| {
            let lower = line.to_ascii_lowercase();
            lower.contains("latest") || lower.contains("available")
        })
        .flat_map(str::split_whitespace)
        .rev()
        .find_map(|word| {
            let word = word.trim_matches(|ch: char| matches!(ch, '(' | ')' | ',' | '"' | '\''));
            version(word).map(|_| word.trim_start_matches('v').to_owned())
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identifies_brew_and_npm_from_resolved_paths() {
        assert_eq!(
            brew_install("/opt/homebrew/Cellar/opencode/1.0/bin/opencode"),
            Some(("/opt/homebrew", "--formula", "opencode"))
        );
        assert_eq!(
            brew_install("/opt/homebrew/Caskroom/codex/0.1/codex"),
            Some(("/opt/homebrew", "--cask", "codex"))
        );
        assert_eq!(
            npm_prefix(
                "/tmp/node/lib/node_modules/@openai/codex/bin/codex.js",
                "@openai/codex"
            )
            .as_deref(),
            Some("/tmp/node")
        );
        assert_eq!(
            npm_prefix(
                "/tmp/node/lib/node_modules/@openai/codex-other/bin/codex.js",
                "@openai/codex"
            ),
            None
        );
        assert_eq!(
            registry_package(ProviderLogin::OpenCode, "opencode v1.2.3"),
            Some("opencode-ai")
        );
        assert_eq!(
            registry_package(ProviderLogin::OpenCode, "opencode v2.4.2"),
            Some("@opencode/cli")
        );
    }

    #[cfg(unix)]
    #[test]
    fn npm_update_runs_the_fake_cli_in_the_owned_terminal() {
        use crate::agent::location::HostOs;
        use crate::terminal::{spawn_shell, ShellChoice};
        use std::{
            fs,
            os::unix::fs::{symlink, PermissionsExt},
            time::{Duration, Instant},
        };

        const CHILD: &str = "HISYOCODE_FAKE_UPDATE_PREFIX";
        let Some(prefix) = std::env::var_os(CHILD) else {
            let prefix = crate::sys::home_dir().join("provider-update-fixture");
            let bin = prefix.join("bin");
            let package = prefix.join("lib/node_modules/@openai/codex");
            fs::create_dir_all(&bin).unwrap();
            fs::create_dir_all(&package).unwrap();
            let write = |path: &Path, code: &str| {
                fs::write(path, code).unwrap();
                fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
            };
            write(
                &package.join("codex"),
                r#"#!/bin/sh
case "$*" in
    --version)
        if [ -f "$HISYOCODE_FAKE_UPDATE_PREFIX/updated" ]; then
            printf '%s\n' 'codex-cli 10.2.3'
        else
            printf '%s\n' 'codex-cli 10.2.0'
        fi ;;
    'login status') printf '%s\n' 'Logged in' ;;
    *) exit 4 ;;
esac
"#,
            );
            symlink(package.join("codex"), bin.join("codex")).unwrap();
            write(
                &bin.join("npm"),
                r#"#!/bin/sh
[ "$1 $2 $3" = 'install -g --prefix' ] || exit 3
[ "$4" = "$HISYOCODE_FAKE_UPDATE_PREFIX" ] || exit 5
[ "$5" = '@openai/codex@latest' ] || exit 6
: > "$HISYOCODE_FAKE_UPDATE_PREFIX/updated"
printf '%s\n' 'fake npm output'
"#,
            );
            write(
                &bin.join("grok"),
                r#"#!/bin/sh
case "$*" in
    'update --help') printf '%s\n' '  --check  Check without installing' ;;
    'update --check') printf '%s\n' 'Update available: 1.2.3' ;;
    *) exit 7 ;;
esac
"#,
            );
            let result = crate::sys::cmd(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    concat!(
                        module_path!(),
                        "::npm_update_runs_the_fake_cli_in_the_owned_terminal"
                    )
                    .trim_start_matches(concat!(env!("CARGO_CRATE_NAME"), "::")),
                ])
                .env(CHILD, &prefix)
                .env("PATH", bin)
                .env_remove("HISYOCODE_CODEX")
                .env_remove("HISYOCODE_GROK")
                .output()
                .unwrap();
            fs::remove_dir_all(prefix).unwrap();
            let stdout = String::from_utf8_lossy(&result.stdout);
            assert!(result.status.success() && stdout.contains("1 passed"), "{stdout}");
            return;
        };
        let place = Location::Native;
        assert_eq!(check_cli(ProviderLogin::Grok, &place).as_deref(), Some("1.2.3"));
        let initial = provider_status::probe(ProviderLogin::Codex, &place);
        assert_eq!(initial.version.as_deref(), Some("codex-cli 10.2.0"));
        let (spec, manager) = launch(
            ProviderLogin::Codex,
            &place,
            initial.version.as_deref().unwrap(),
        )
        .unwrap();
        assert_eq!(manager, Some(PackageManager::Npm));
        assert_eq!(
            spec.program,
            Path::new(&prefix).join("bin/npm").display().to_string()
        );
        let key = "update:codex:native";
        let choice = ShellChoice {
            id: key.into(),
            label: "fake npm".into(),
            program: spec.program,
            args: spec.args,
            location: place.clone(),
        };
        let mut terminal = spawn_shell(&choice, None, HostOs::Unix, &[]).unwrap();
        let mut output = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            output.extend(terminal.read().unwrap());
            if let Some(code) = terminal.exit_code().unwrap() {
                assert_eq!(code, 0);
                loop {
                    let rest = terminal.read().unwrap();
                    if rest.is_empty() { break; }
                    output.extend(rest);
                }
                break;
            }
            assert!(Instant::now() < deadline, "fake updater timed out");
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(String::from_utf8_lossy(&output).contains("fake npm output"));
        let installed = provider_status::probe(ProviderLogin::Codex, &place);
        assert_eq!(installed.version.as_deref(), Some("codex-cli 10.2.3"));
        assert!(!is_newer("10.2.3", installed.version.as_deref().unwrap()));
    }

    #[test]
    fn compares_published_versions_numerically() {
        assert!(is_newer("2.1.10", "Claude 2.1.9"));
        assert!(is_newer("1.0.0", "v1.0.0-beta.2"));
        assert!(!is_newer("2.1.9", "codex-cli 2.1.10"));
        assert!(!is_newer("2.1.10", "unavailable"));
        assert!(!is_newer("2.1.10", "2.1.10"));
    }
}
