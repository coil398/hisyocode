//! Named CLI homes, scoped to the provider and the location that runs it.

use crate::agent::location::{self, CommandSpec, DataPlacement, Location};
use crate::agent::AgentError;
use std::io;
use std::path::{Path, PathBuf};

pub const PROVIDERS: [&str; 2] = ["codex", "claude"];
pub(crate) const CODEX_FILE_AUTH: &str = r#"cli_auth_credentials_store="file""#;

pub fn supported(provider: &str) -> bool {
    PROVIDERS.contains(&provider)
}

fn valid(name: &str) -> bool {
    !name.is_empty()
        && name
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_'))
}

pub struct AccountHome {
    host: PathBuf,
    linux: Option<String>,
}

pub struct ProfilePaths {
    pub host: PathBuf,
    cli: String,
}

impl AccountHome {
    pub fn for_location(home: &Path, location: &Location) -> Result<Self, String> {
        match location {
            Location::Native => Ok(Self::native(home)),
            Location::Wsl { distro } => {
                let wsl_home = location::wsl_home(distro).map_err(|err| err.to_string())?;
                Self::wsl(home, location, &wsl_home)
            }
        }
    }

    fn native(home: &Path) -> Self {
        Self {
            host: home.join(".hisyocode"),
            linux: None,
        }
    }

    fn wsl(home: &Path, location: &Location, wsl_home: &str) -> Result<Self, String> {
        let base =
            location::hisyocode_base(location, home, Some(wsl_home), DataPlacement::Location)
                .map_err(|err| err.to_string())?;
        Ok(Self {
            host: base.as_seen_by_host,
            linux: Some(base.as_seen_by_location),
        })
    }

    fn profile(&self, provider: &str, name: &str) -> Result<ProfilePaths, String> {
        if !supported(provider) {
            return Err("このプロバイダーではアカウントを追加できない".into());
        }
        if !valid(name) {
            return Err("名前には英数字、ハイフン、アンダースコアが使えます".into());
        }
        let dir = format!("{provider}-profiles");
        let (host, cli) = if let Some(linux) = &self.linux {
            // The host spelling is a UNC path and the CLI spelling is a Linux path.
            (
                self.host.join(&dir).join(name),
                format!("{linux}/{dir}/{name}"),
            )
        } else {
            let host = self.host.join(&dir).join(name);
            let cli = host
                .to_str()
                .ok_or("アカウントのフォルダー名を確認してください")?
                .to_owned();
            (host, cli)
        };
        Ok(ProfilePaths { host, cli })
    }

    pub fn resolve(&self, provider: &str, name: &str) -> Result<ProfilePaths, String> {
        let profile = self.profile(provider, name)?;
        if !profile
            .host
            .symlink_metadata()
            .is_ok_and(|metadata| metadata.is_dir())
        {
            return Err(format!("{provider} のアカウント「{name}」が見つからない"));
        }
        Ok(profile)
    }

    pub fn names(&self, provider: &str) -> Result<Vec<String>, String> {
        if !supported(provider) {
            return Ok(Vec::new());
        }
        let entries = match std::fs::read_dir(self.host.join(format!("{provider}-profiles"))) {
            Ok(entries) => entries,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(error.to_string()),
        };
        let mut names = Vec::new();
        for entry in entries {
            let entry = entry.map_err(|err| err.to_string())?;
            if let Ok(name) = entry.file_name().into_string() {
                if valid(&name) && entry.file_type().map_err(|err| err.to_string())?.is_dir() {
                    names.push(name);
                }
            }
        }
        names.sort();
        Ok(names)
    }

    pub fn create(&self, provider: &str, name: &str) -> Result<ProfilePaths, String> {
        let profile = self.profile(provider, name)?;
        std::fs::create_dir_all(self.host.join(format!("{provider}-profiles")))
            .map_err(|err| err.to_string())?;
        let mut builder = std::fs::DirBuilder::new();
        #[cfg(unix)]
        std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
        builder.create(&profile.host).map_err(|err| {
            if err.kind() == io::ErrorKind::AlreadyExists {
                format!("アカウント「{name}」はすでにあります")
            } else {
                err.to_string()
            }
        })?;
        Ok(profile)
    }

    pub fn delete(&self, provider: &str, name: &str) -> Result<(), String> {
        let profile = self.resolve(provider, name)?;
        std::fs::remove_dir_all(profile.host).map_err(|err| err.to_string())
    }
}

impl ProfilePaths {
    pub(crate) fn cli_path(&self) -> &str {
        &self.cli
    }

    pub(crate) fn configure(&self, provider: &str, location: &Location, spec: &mut CommandSpec) {
        match provider {
            "codex" => spec.env.push(("CODEX_HOME".into(), self.cli.clone())),
            "claude" => {
                spec.env
                    .push(("CLAUDE_CONFIG_DIR".into(), self.cli.clone()));
                spec.env.push((
                    "ANTHROPIC_CONFIG_DIR".into(),
                    format!("{}/anthropic", self.cli),
                ));
                if matches!(location, Location::Wsl { .. }) {
                    // Remove credentials inherited from the distro shell as well as from Windows.
                    let mut args = Vec::new();
                    for key in crate::agent::claude::PROFILE_ENV_REMOVE {
                        args.extend(["-u".into(), (*key).into()]);
                    }
                    args.push(std::mem::replace(&mut spec.program, "env".into()));
                    args.append(&mut spec.args);
                    spec.args = args;
                }
            }
            _ => unreachable!("profile provider"),
        }
    }
}

pub(crate) fn native_env_remove(provider: &str) -> &'static [&'static str] {
    if provider == "claude" {
        crate::agent::claude::PROFILE_ENV_REMOVE
    } else {
        &[]
    }
}

pub(crate) fn selected(
    home: &Path,
    location: &Location,
    provider: &str,
    name: Option<&str>,
) -> Result<Option<ProfilePaths>, AgentError> {
    name.map(|name| AccountHome::for_location(home, location)?.resolve(provider, name))
        .transpose()
        .map_err(|message| AgentError::Rejected { message })
}

pub fn names(home: &Path, provider: &str) -> Vec<String> {
    AccountHome::native(home)
        .names(provider)
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn create_list_and_delete_in_a_temporary_home() {
        let dir = tempfile::tempdir().unwrap();
        let home = AccountHome::native(dir.path());
        assert!(home.names("codex").unwrap().is_empty());
        let work = home.create("codex", "work-2").unwrap();
        assert_eq!(
            work.host,
            dir.path().join(".hisyocode/codex-profiles/work-2")
        );
        assert_eq!(home.resolve("codex", "work-2").unwrap().host, work.host);
        home.create("codex", "first").unwrap();
        home.create("claude", "work-2").unwrap();
        std::fs::write(work.host.with_file_name("file"), []).unwrap();
        assert!(home.create("codex", "work-2").is_err());
        for name in ["", "../outside", "a/b", r"a\b", "a b"] {
            assert!(home.create("codex", name).is_err());
            assert!(home.delete("codex", name).is_err());
        }
        assert_eq!(names(dir.path(), "codex"), ["first", "work-2"]);
        home.delete("codex", "work-2").unwrap();
        assert!(!work.host.exists());
        assert_eq!(home.names("codex").unwrap(), ["first"]);
        assert_eq!(home.names("claude").unwrap(), ["work-2"]);
    }

    #[test]
    fn wsl_profile_uses_its_distro_home_and_linux_environment() {
        let location = Location::Wsl {
            distro: "Ubuntu".into(),
        };
        let home =
            AccountHome::wsl(Path::new(r"C:\Users\me"), &location, "/home/test user").unwrap();
        for (provider, key) in [("codex", "CODEX_HOME"), ("claude", "CLAUDE_CONFIG_DIR")] {
            let profile = home.profile(provider, "work").unwrap();
            let linux = format!("/home/test user/.hisyocode/{provider}-profiles/work");
            assert_eq!(profile.cli, linux);
            assert_eq!(
                profile.host,
                PathBuf::from(r"\\wsl.localhost\Ubuntu\home\test user\.hisyocode")
                    .join(format!("{provider}-profiles"))
                    .join("work")
            );
            let mut spec = CommandSpec {
                program: provider.into(),
                args: vec!["start".into()],
                cwd: Some("/work".into()),
                env: vec![],
            };
            profile.configure(provider, &location, &mut spec);
            let launch =
                location::build_launch(&location, &spec, location::HostOs::Windows).unwrap();
            assert_eq!(&launch.args[..4], ["-d", "Ubuntu", "--cd", "/work"]);
            assert!(launch.args.contains(&format!("{key}={linux}")));
            assert!(launch.args.ends_with(&[provider.into(), "start".into()]));
            if provider == "claude" {
                assert!(launch
                    .args
                    .windows(2)
                    .any(|args| args == ["-u", "ANTHROPIC_API_KEY"]));
            }
        }
    }
}
