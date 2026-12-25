//! Provider storage paths in the environment used to launch the CLI.

use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};

#[cfg(any(windows, test))]
use crate::agent::location;
use crate::agent::location::{Location, LocationError};

#[derive(Clone)]
pub struct ProviderPaths {
    pub home: PathBuf,
    claude: PathBuf,
    codex: PathBuf,
    opencode_data: PathBuf,
    opencode_db: Option<PathBuf>,
    opencode_channel_dbs: bool,
}

impl ProviderPaths {
    pub fn resolve(home: &Path, location: &Location) -> Result<Self, LocationError> {
        match location {
            Location::Native => Ok(Self::native(home)),
            Location::Wsl { distro } => wsl_paths(distro),
        }
    }

    pub fn claude(&self) -> &Path {
        &self.claude
    }

    pub fn codex(&self) -> &Path {
        &self.codex
    }

    pub fn opencode_data(&self) -> &Path {
        &self.opencode_data
    }

    pub fn opencode_databases(&self) -> Vec<PathBuf> {
        let mut databases: Vec<_> = self.opencode_db.iter().cloned().collect();
        if self.opencode_channel_dbs {
            let mut channels: Vec<_> = std::fs::read_dir(&self.opencode_data)
                .into_iter()
                .flatten()
                .filter_map(Result::ok)
                .filter(|entry| {
                    let name = entry.file_name();
                    name.to_str()
                        .and_then(|name| name.strip_prefix("opencode-"))
                        .and_then(|name| name.strip_suffix(".db"))
                        .is_some_and(|channel| {
                            !channel.is_empty()
                                && channel.bytes().all(|byte| {
                                    byte.is_ascii_alphanumeric()
                                        || matches!(byte, b'.' | b'_' | b'-')
                                })
                        })
                })
                .map(|entry| entry.path())
                .filter(|path| path.is_file())
                .collect();
            channels.sort_unstable();
            databases.extend(channels);
        }
        databases
    }

    pub fn native(home: &Path) -> Self {
        let use_env = home == crate::sys::home_dir();
        Self::from_env(
            home,
            |name| use_env.then(|| std::env::var_os(name)).flatten(),
            Path::is_absolute,
        )
    }

    fn from_env(
        home: &Path,
        env: impl Fn(&str) -> Option<OsString>,
        absolute: impl Fn(&Path) -> bool,
    ) -> Self {
        let setting = |name| {
            env(name)
                .filter(|value| !value.is_empty())
                .map(PathBuf::from)
        };
        let opencode_data = setting("XDG_DATA_HOME")
            .unwrap_or_else(|| home.join(".local/share"))
            .join("opencode");
        let opencode_override = setting("OPENCODE_DB");
        let opencode_channel_dbs = opencode_override.is_none()
            && !env("OPENCODE_DISABLE_CHANNEL_DB")
                .is_some_and(|value| value == "1" || value == "true");
        let opencode_db = opencode_override.unwrap_or_else(|| PathBuf::from("opencode.db"));
        let opencode_db = if opencode_db == OsStr::new(":memory:") {
            None
        } else if absolute(&opencode_db) {
            Some(opencode_db)
        } else {
            Some(opencode_data.join(opencode_db))
        };
        Self {
            home: home.to_owned(),
            claude: setting("CLAUDE_CONFIG_DIR").unwrap_or_else(|| home.join(".claude")),
            codex: setting("CODEX_HOME").unwrap_or_else(|| home.join(".codex")),
            opencode_data,
            opencode_db,
            opencode_channel_dbs,
        }
    }
}

#[cfg(any(windows, test))]
const WSL_PROBE: &str = r#"printf '\0hisyocode-provider-paths\0%s\0%s\0%s\0%s\0%s\0%s\0' "$HOME" "$CLAUDE_CONFIG_DIR" "$CODEX_HOME" "$XDG_DATA_HOME" "$OPENCODE_DB" "$OPENCODE_DISABLE_CHANNEL_DB""#;

#[cfg(any(windows, test))]
fn parse_wsl_paths(bytes: &[u8], distro: &str) -> Result<ProviderPaths, LocationError> {
    let marker = b"\0hisyocode-provider-paths\0";
    let raw = bytes
        .windows(marker.len())
        .position(|part| part == marker)
        .and_then(|i| std::str::from_utf8(&bytes[i + marker.len()..]).ok())
        .ok_or_else(|| LocationError::Spawn("login shell did not report provider paths".into()))?;
    let mut fields = raw.split_terminator('\0');
    let [Some(home), Some(claude), Some(codex), Some(data), Some(db), Some(disable_channels)] =
        std::array::from_fn(|_| fields.next())
    else {
        return Err(LocationError::Spawn("incomplete provider paths".into()));
    };
    // Join relative overrides against the login home before converting Linux paths to UNC.
    let as_host = |path: &Path| {
        let raw = path.to_string_lossy().replace('\\', "/");
        let linux = if raw.starts_with('/') {
            raw
        } else {
            format!("{home}/{raw}")
        };
        location::wsl_unc(&linux, distro)
            .map(PathBuf::from)
            .map_err(LocationError::from)
    };
    let paths = ProviderPaths::from_env(
        Path::new(home),
        |name| {
            Some(OsString::from(match name {
                "CLAUDE_CONFIG_DIR" => claude,
                "CODEX_HOME" => codex,
                "XDG_DATA_HOME" => data,
                "OPENCODE_DB" => db,
                "OPENCODE_DISABLE_CHANNEL_DB" => disable_channels,
                _ => return None,
            }))
        },
        |path| path.to_string_lossy().starts_with('/'),
    );
    Ok(ProviderPaths {
        home: location::wsl_unc(home, distro).map(PathBuf::from)?,
        claude: as_host(&paths.claude)?,
        codex: as_host(&paths.codex)?,
        opencode_data: as_host(&paths.opencode_data)?,
        opencode_db: paths.opencode_db.as_deref().map(as_host).transpose()?,
        opencode_channel_dbs: paths.opencode_channel_dbs,
    })
}

#[cfg(windows)]
fn wsl_paths(distro: &str) -> Result<ProviderPaths, LocationError> {
    use std::collections::VecDeque;
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};
    type Probe = Arc<Mutex<Option<(Instant, Result<ProviderPaths, LocationError>)>>>;
    static CACHE: Mutex<VecDeque<(String, Probe)>> = Mutex::new(VecDeque::new());
    const CACHE_DISTROS: usize = 64;
    const RETRY_AFTER: Duration = Duration::from_secs(120);

    location::validate_distro(distro)?;
    let key = distro.to_lowercase();
    let probe = {
        let mut cache = CACHE.lock().unwrap();
        let probe = cache.iter().position(|(name, _)| name == &key)
            .and_then(|index| cache.remove(index)).map(|(_, probe)| probe).unwrap_or_default();
        cache.push_back((key, Arc::clone(&probe)));
        if cache.len() > CACHE_DISTROS {
            cache.pop_front();
        }
        probe
    };
    // Separate distros can probe concurrently. Readers of one distro share the result.
    let mut cached = probe.lock().unwrap();
    if let Some((at, result)) = cached.as_ref() {
        if result.is_ok() || at.elapsed() < RETRY_AFTER {
            return result.clone();
        }
    }
    let started = Instant::now();
    let result = location::capture_wsl(&[
        "-d".into(),
        distro.into(),
        "--cd".into(),
        "~".into(),
        "--exec".into(),
        "bash".into(),
        "-lc".into(),
        r#"exec /bin/sh -c "$1""#.into(),
        "hisyocode-provider-paths".into(),
        WSL_PROBE.into(),
    ])
    .and_then(|bytes| parse_wsl_paths(&bytes, distro))
    .inspect(|paths| {
        let location = Location::Wsl { distro: distro.into() };
        if let Ok(home) = location::location_cwd(
            &paths.home.to_string_lossy(), &location, location::HostOs::Windows,
        ) {
            location::remember_wsl_home(distro, home);
        }
    });
    crate::dlog::kv(
        "wsl.provider-paths",
        &[
            ("distro", distro),
            ("result", if result.is_ok() { "ok" } else { "error" }),
            ("elapsed_ms", &started.elapsed().as_millis().to_string()),
        ],
    );
    *cached = Some((Instant::now(), result.clone()));
    result
}

#[cfg(not(windows))]
fn wsl_paths(_distro: &str) -> Result<ProviderPaths, LocationError> {
    Err(LocationError::Unsupported)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn opencode_db_is_relative_to_data_and_can_be_in_memory() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().join("home");
        let data = temp.path().join("xdg");
        let absolute = temp.path().join("elsewhere.sqlite");
        for (db, expected) in [
            (OsString::from(""), Some(data.join("opencode/opencode.db"))),
            (
                OsString::from("custom/profile.sqlite"),
                Some(data.join("opencode/custom/profile.sqlite")),
            ),
            (absolute.clone().into_os_string(), Some(absolute)),
            (OsString::from(":memory:"), None),
        ] {
            let paths = ProviderPaths::from_env(
                &home,
                |name| match name {
                    "XDG_DATA_HOME" => Some(data.clone().into_os_string()),
                    "OPENCODE_DB" => Some(db.clone()),
                    _ => None,
                },
                Path::is_absolute,
            );
            assert_eq!(
                paths.opencode_databases(),
                expected.into_iter().collect::<Vec<_>>()
            );
        }
        let defaults = ProviderPaths::from_env(&home, |_| None, Path::is_absolute);
        assert_eq!(defaults.opencode_data(), home.join(".local/share/opencode"));
    }

    #[test]
    fn opencode_discovers_channel_databases_when_no_override_is_set() {
        let home = tempfile::tempdir().unwrap();
        let paths = ProviderPaths::from_env(home.path(), |_| None, Path::is_absolute);
        let data = paths.opencode_data();
        std::fs::create_dir_all(data).unwrap();
        for name in ["opencode-dev.db", "opencode-dev.db-wal", "unrelated.db"] {
            std::fs::write(data.join(name), "").unwrap();
        }
        assert_eq!(
            paths.opencode_databases(),
            [data.join("opencode.db"), data.join("opencode-dev.db")]
        );
        let disabled = ProviderPaths::from_env(
            home.path(),
            |name| (name == "OPENCODE_DISABLE_CHANNEL_DB").then(|| "true".into()),
            Path::is_absolute,
        );
        assert_eq!(disabled.opencode_databases(), [data.join("opencode.db")]);
    }

    #[cfg(unix)]
    #[test]
    fn wsl_login_probe_parses_overrides_and_ignores_shell_banner() {
        let output = std::process::Command::new("bash")
            .args([
                "-c",
                r#"printf 'shell banner\n'; exec /bin/sh -c "$1""#,
                "probe",
                WSL_PROBE,
            ])
            .env("HOME", "/home/test user")
            .env("CLAUDE_CONFIG_DIR", "/opt/claude profile")
            .env("CODEX_HOME", "/opt/codex profile")
            .env("XDG_DATA_HOME", "/data/opencode files")
            .env("OPENCODE_DB", "custom/profile.sqlite")
            .output()
            .unwrap();
        assert!(output.status.success());
        let paths = parse_wsl_paths(&output.stdout, "Ubuntu").unwrap();
        assert_eq!(
            paths.home,
            Path::new(r"\\wsl.localhost\Ubuntu\home\test user")
        );
        assert_eq!(
            paths.claude(),
            Path::new(r"\\wsl.localhost\Ubuntu\opt\claude profile")
        );
        assert_eq!(
            paths.codex(),
            Path::new(r"\\wsl.localhost\Ubuntu\opt\codex profile")
        );
        assert_eq!(
            paths.opencode_databases(),
            [PathBuf::from(
                r"\\wsl.localhost\Ubuntu\data\opencode files\opencode\custom\profile.sqlite"
            )]
        );
        let unexported = std::process::Command::new("bash")
            .args([
                "-c",
                r#"CODEX_HOME=/unexported; exec /bin/sh -c "$1""#,
                "probe",
                WSL_PROBE,
            ])
            .env("HOME", "/home/test user")
            .env_remove("CODEX_HOME")
            .output()
            .unwrap();
        assert_eq!(
            parse_wsl_paths(&unexported.stdout, "Ubuntu")
                .unwrap()
                .codex(),
            Path::new(r"\\wsl.localhost\Ubuntu\home\test user\.codex"),
        );
        assert!(parse_wsl_paths(b"shell banner", "Ubuntu").is_err());
    }
}
