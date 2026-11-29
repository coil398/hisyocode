//! Read hook declarations for a session or the new conversation's working directory.

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

use serde::Deserialize;
use serde_json::Value;

use crate::agent::location::{self, HostOs, Location, LocationError, WslPathCfg};
use crate::provider_paths::ProviderPaths;
use crate::session::AgentKind;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Provider {
    Claude,
    Codex,
    Antigravity,
    Cursor,
}

impl Provider {
    pub const ALL: [Self; 4] = [Self::Claude, Self::Codex, Self::Antigravity, Self::Cursor];

    pub fn for_agent(agent: &AgentKind) -> Option<Self> {
        match agent {
            AgentKind::Claude => Some(Self::Claude),
            AgentKind::Codex => Some(Self::Codex),
            AgentKind::Cursor => Some(Self::Cursor),
            AgentKind::Other(name) if matches!(name.as_str(), "agy" | "antigravity") => {
                Some(Self::Antigravity)
            }
            _ => None,
        }
    }
}

#[derive(Clone)]
pub struct Filesystem {
    paths: ProviderPaths,
    wsl_root: Option<PathBuf>,
}

impl Filesystem {
    pub fn home(&self) -> &Path {
        &self.paths.home
    }

    fn wsl_path(root: &Path, linux: &str) -> PathBuf {
        let separator = std::path::MAIN_SEPARATOR_STR;
        let mut path = root.to_owned();
        path.as_mut_os_string().push(linux.replace('/', separator));
        path
    }

    pub(crate) fn project(&self, cwd: &Path, location: &Location) -> Option<PathBuf> {
        if let Some(root) = &self.wsl_root {
            match location::to_location_path(
                &cwd.to_string_lossy(),
                location,
                HostOs::Windows,
                &WslPathCfg::default(),
            ) {
                Ok(linux) => Some(Self::wsl_path(root, &linux)),
                Err(error) => {
                    crate::dlog::kv(
                        "session_discovery.project_error",
                        &[
                            ("path", &cwd.to_string_lossy()),
                            ("error", &error.to_string()),
                        ],
                    );
                    None
                }
            }
        } else {
            cwd.is_absolute().then(|| cwd.to_owned())
        }
    }

    pub(crate) fn system(&self, provider: Provider) -> Option<PathBuf> {
        match &self.wsl_root {
            Some(root) => linux_system_directory(provider).map(|path| Self::wsl_path(root, path)),
            None => system_directory(provider),
        }
    }

    pub(crate) fn config_override(&self, provider: Provider) -> Option<PathBuf> {
        match provider {
            Provider::Claude => Some(self.paths.claude().to_owned()),
            Provider::Codex => Some(self.paths.codex().to_owned()),
            _ => None,
        }
    }
}

/// Retain each resolved WSL home across panel refreshes.
#[derive(Clone, Default)]
pub struct Filesystems(Arc<Mutex<HashMap<String, Filesystem>>>);

impl Filesystems {
    pub fn remember_wsl(&self, distro: &str, root: PathBuf, linux_home: &str) -> Filesystem {
        let filesystem = Filesystem {
            paths: ProviderPaths::native(&Filesystem::wsl_path(&root, linux_home)),
            wsl_root: Some(root),
        };
        self.0
            .lock()
            .unwrap()
            .insert(distro.to_owned(), filesystem.clone());
        filesystem
    }

    pub fn resolve(&self, home: PathBuf, location: &Location) -> Option<Filesystem> {
        let Location::Wsl { distro } = location else {
            return Some(Filesystem {
                paths: ProviderPaths::native(&home),
                wsl_root: None,
            });
        };
        if let Some(filesystem) = self.0.lock().unwrap().get(distro).cloned() {
            return Some(filesystem);
        }
        match ProviderPaths::resolve(&home, location) {
            Ok(paths) => {
                let root = location::wsl_unc("/", distro).expect("absolute Linux root");
                let filesystem = Filesystem { paths, wsl_root: Some(PathBuf::from(root)) };
                self.0.lock().unwrap().insert(distro.clone(), filesystem.clone());
                Some(filesystem)
            }
            Err(error) => {
                // WSL stderr may include shell startup output.
                let message = match error {
                    LocationError::Spawn(_) => "wsl.exe failed to resolve provider paths".into(),
                    other => other.to_string(),
                };
                crate::dlog::kv(
                    "session_discovery.home_error",
                    &[("distro", distro), ("error", &message)],
                );
                None
            }
        }
    }
}

pub struct Hook {
    pub event: String,
    pub matcher: Option<String>,
    pub action: String,
    pub source: PathBuf,
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct Config {
    hooks: Value,
    notify: Vec<String>,
    disable_all_hooks: Option<bool>,
    #[serde(alias = "allow_managed_hooks_only")]
    allow_managed_hooks_only: Option<bool>,
    enabled_plugins: BTreeMap<String, bool>,
    plugins: BTreeMap<String, Value>,
    features: BTreeMap<String, Value>,
    projects: BTreeMap<PathBuf, Project>,
    #[serde(rename = "project_root_markers")]
    project_root_markers: Option<Vec<String>>,
}

#[derive(Deserialize)]
struct Project {
    trust_level: Option<String>,
}

#[derive(Default)]
pub struct Reader {
    files: HashMap<PathBuf, (Option<PathBuf>, SystemTime, Arc<Config>)>,
}

impl Reader {
    pub fn read(
        &mut self,
        providers: &[Provider],
        filesystem: &Filesystem,
        location: &Location,
        cwd: Option<&Path>,
    ) -> Vec<Hook> {
        let _span = crate::dlog::slow("session_hooks.read");
        let cwd = cwd.and_then(|cwd| filesystem.project(cwd, location));
        let mut hooks = Vec::new();
        for &provider in providers {
            let rows = self.read_sources(
                provider,
                filesystem.home(),
                cwd.as_deref(),
                filesystem.system(provider).as_deref(),
                filesystem.config_override(provider),
            );
            crate::dlog::kv(
                "session_hooks.read",
                &[
                    ("provider", &format!("{provider:?}")),
                    ("home", &filesystem.home().to_string_lossy()),
                    (
                        "cwd",
                        &cwd.as_deref()
                            .map(Path::to_string_lossy)
                            .unwrap_or_default(),
                    ),
                    ("count", &rows.len().to_string()),
                ],
            );
            hooks.extend(rows);
        }
        hooks
    }

    fn read_sources(
        &mut self,
        provider: Provider,
        home: &Path,
        cwd: Option<&Path>,
        system: Option<&Path>,
        user_override: Option<PathBuf>,
    ) -> Vec<Hook> {
        let mut hooks = Vec::new();
        match provider {
            Provider::Claude => {
                let user = user_override.unwrap_or_else(|| home.join(".claude"));
                let user_path = user.join("settings.json");
                let mut sources = vec![(user_path.clone(), self.config(&user_path))];
                if let Some(project) = cwd.map(|path| path.join(".claude")) {
                    for name in ["settings.json", "settings.local.json"] {
                        let path = project.join(name);
                        let config = self.config(&path);
                        sources.push((path, config));
                    }
                }

                let mut managed = Vec::new();
                if let Some(system) = system {
                    managed.push(system.join("managed-settings.json"));
                    let directory = system.join("managed-settings.d");
                    crate::dlog::kv(
                        "session_hooks.config_dir",
                        &[("path", &directory.to_string_lossy())],
                    );
                    let mut fragments = fs::read_dir(&directory)
                        .inspect_err(|error| {
                            if error.kind() != std::io::ErrorKind::NotFound {
                                config_error(
                                    &directory,
                                    "read_dir",
                                    &format!("{:?}", error.kind()),
                                );
                            }
                        })
                        .into_iter()
                        .flatten()
                        .filter_map(|entry| {
                            entry
                                .inspect_err(|error| {
                                    config_error(
                                        &directory,
                                        "entry",
                                        &format!("{:?}", error.kind()),
                                    );
                                })
                                .ok()
                        })
                        .map(|entry| entry.path())
                        .filter(|path| {
                            path.extension().is_some_and(|ext| ext == "json")
                                && path
                                    .file_name()
                                    .is_some_and(|name| !name.to_string_lossy().starts_with('.'))
                        })
                        .collect::<Vec<_>>();
                    fragments.sort();
                    managed.extend(fragments);
                }
                let managed = managed
                    .into_iter()
                    .map(|path| {
                        let config = self.config(&path);
                        (path, config)
                    })
                    .collect::<Vec<_>>();
                let effective_flag = |flag: fn(&Config) -> Option<bool>| {
                    managed.iter().rev().find_map(|(_, config)| flag(config)) == Some(true)
                };
                if effective_flag(|c| c.disable_all_hooks) {
                    return hooks;
                }
                let managed_only = effective_flag(|c| c.allow_managed_hooks_only);
                let disabled = sources
                    .iter()
                    .rev()
                    .find_map(|(_, config)| config.disable_all_hooks)
                    == Some(true);
                let mut plugins = BTreeMap::new();
                if !managed_only && !disabled {
                    for (path, config) in &sources {
                        collect(&config.hooks, path, &mut hooks);
                        plugins.extend(
                            config
                                .enabled_plugins
                                .iter()
                                .map(|(name, enabled)| (name.clone(), *enabled)),
                        );
                    }
                }
                for (path, config) in &managed {
                    collect(&config.hooks, path, &mut hooks);
                    plugins.extend(
                        config
                            .enabled_plugins
                            .iter()
                            .map(|(name, enabled)| (name.clone(), *enabled)),
                    );
                }
                if plugins.values().any(|enabled| *enabled) {
                    let installed = self.config(&user.join("plugins/installed_plugins.json"));
                    for (name, _) in plugins.iter().filter(|(_, enabled)| **enabled) {
                        let Some(installation) = installed
                            .plugins
                            .get(name)
                            .and_then(Value::as_array)
                            .into_iter()
                            .flatten()
                            .filter(|entry| installation_applies(entry, cwd))
                            .max_by_key(|entry| match entry["scope"].as_str() {
                                Some("local") => 2,
                                Some("project") => 1,
                                _ => 0,
                            })
                        else {
                            continue;
                        };
                        if let Some(root) = installation["installPath"]
                            .as_str()
                            .and_then(|path| installation_path(&user, path))
                        {
                            let path = root.join("hooks/hooks.json");
                            collect(&self.config(&path).hooks, &path, &mut hooks);
                            let path = root.join(".claude-plugin/plugin.json");
                            let manifest = self.config(&path);
                            if let Some(entries) = manifest.hooks.as_array() {
                                for entry in entries {
                                    collect(entry, &path, &mut hooks);
                                }
                            } else {
                                collect(&manifest.hooks, &path, &mut hooks);
                            }
                        }
                    }
                }
            }
            Provider::Codex => {
                let user = user_override.unwrap_or_else(|| home.join(".codex"));
                let mut layers = Vec::new();
                if let Some(system) = system {
                    layers.push(system.to_owned());
                }
                let user_path = user.join("config.toml");
                let user_config = self.config(&user_path);
                if !user_config.notify.is_empty() {
                    hooks.push(Hook {
                        event: "notify".into(),
                        matcher: None,
                        action: user_config.notify.join(" "),
                        source: user_path,
                    });
                }
                layers.push(user);
                if let Some(cwd) = cwd {
                    let markers = user_config.project_root_markers.as_deref();
                    let root = cwd
                        .ancestors()
                        .find(|path| match markers {
                            Some(markers) => {
                                markers.iter().any(|marker| path.join(marker).exists())
                            }
                            None => path.join(".git").exists(),
                        })
                        .unwrap_or(cwd);
                    let trusted = cwd.ancestors().find_map(|path| {
                        user_config.projects.iter().find_map(|(project, settings)| {
                            same_location_path(path, project)
                                .then_some(settings.trust_level.as_deref())
                                .flatten()
                        })
                    }) == Some("trusted");
                    if trusted {
                        let project_layers = cwd
                            .ancestors()
                            .take_while(|path| *path != root)
                            .chain(std::iter::once(root))
                            .collect::<Vec<_>>();
                        layers.extend(
                            project_layers
                                .into_iter()
                                .rev()
                                .map(|path| path.join(".codex")),
                        );
                    }
                }
                let settings = layers
                    .iter()
                    .map(|dir| {
                        let path = dir.join("config.toml");
                        let config = self.config(&path);
                        (path, config)
                    })
                    .collect::<Vec<_>>();
                let requirements = system.map(|dir| dir.join("requirements.toml"));
                let managed = requirements.as_ref().map(|path| self.config(path));
                let hooks_enabled = |config: &Config| {
                    config
                        .features
                        .get("hooks")
                        .or_else(|| config.features.get("codex_hooks"))
                        .and_then(Value::as_bool)
                };
                let enabled = managed.as_deref().and_then(hooks_enabled).or_else(|| {
                    settings
                        .iter()
                        .rev()
                        .find_map(|(_, config)| hooks_enabled(config))
                });
                if enabled != Some(false) {
                    let managed_only = managed
                        .as_ref()
                        .and_then(|config| config.allow_managed_hooks_only)
                        == Some(true);
                    for (dir, (path, config)) in layers.iter().zip(settings) {
                        if managed_only && system != Some(dir.as_path()) {
                            continue;
                        }
                        collect(&config.hooks, &path, &mut hooks);
                        let path = dir.join("hooks.json");
                        collect(&self.config(&path).hooks, &path, &mut hooks);
                    }
                    if let (Some(path), Some(config)) = (requirements, managed) {
                        collect(&config.hooks, &path, &mut hooks);
                    }
                }
            }
            Provider::Antigravity => {
                let mut groups = BTreeMap::new();
                for path in std::iter::once(home.join(".gemini/config/hooks.json"))
                    .chain(cwd.map(|path| path.join(".agents/hooks.json")))
                {
                    let config = self.config(&path);
                    if let Some(entries) = config.hooks.as_object() {
                        for (name, entry) in entries {
                            groups.insert(name.clone(), (path.clone(), entry.clone()));
                        }
                    }
                }
                for (source, group) in groups.into_values() {
                    if group["enabled"] != false {
                        collect(&group, &source, &mut hooks);
                    }
                }
            }
            Provider::Cursor => {
                for path in std::iter::once(home.join(".cursor/hooks.json"))
                    .chain(cwd.map(|path| path.join(".cursor/hooks.json")))
                {
                    collect(&self.config(&path).hooks, &path, &mut hooks);
                }
            }
        }
        hooks
    }

    fn config(&mut self, path: &Path) -> Arc<Config> {
        crate::dlog::kv("session_hooks.config", &[("path", &path.to_string_lossy())]);
        let target = wsl_link_target(path);
        let read_path = target.as_deref().unwrap_or(path);
        let modified = match fs::metadata(read_path).and_then(|metadata| {
            if metadata.is_file() {
                metadata.modified()
            } else {
                Err(std::io::ErrorKind::NotFound.into())
            }
        }) {
            Ok(modified) => modified,
            Err(error) => {
                self.files.remove(path);
                if error.kind() != std::io::ErrorKind::NotFound {
                    config_error(path, "metadata", &format!("{:?}", error.kind()));
                }
                return Arc::default();
            }
        };
        if let Some((cached_target, cached, config)) = self.files.get(path) {
            if *cached_target == target && *cached == modified {
                return Arc::clone(config);
            }
        }
        let config = match fs::read_to_string(read_path) {
            Ok(content) => {
                let parsed = if path.extension().is_some_and(|ext| ext == "toml") {
                    toml::from_str(&content).ok()
                } else if path.ends_with(".gemini/config/hooks.json")
                    || path.ends_with(".agents/hooks.json")
                {
                    serde_json::from_str(&content).ok().map(|hooks| Config {
                        hooks,
                        ..Config::default()
                    })
                } else {
                    serde_json::from_str(&content).ok()
                };
                parsed.unwrap_or_else(|| {
                    config_error(path, "parse", "invalid config");
                    Config::default()
                })
            }
            Err(error) => {
                config_error(path, "read", &format!("{:?}", error.kind()));
                return Arc::default();
            }
        };
        let config = Arc::new(config);
        self.files
            .insert(path.to_owned(), (target, modified, Arc::clone(&config)));
        config
    }
}

pub(crate) fn wsl_link_target(path: &Path) -> Option<PathBuf> {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;

        let (distro, linux) = location::unc_linux(&path.to_string_lossy())?;
        // 9P exposes Linux symlinks as reparse points, but opening the UNC path
        // can fail when Windows tries to follow the Linux target.
        let meta = path
            .ancestors()
            .find_map(|entry| entry.symlink_metadata().ok())?;
        if meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0 {
            return None;
        }
        let resolved = location::validate_distro(&distro)
            .and_then(|()| {
                location::capture_wsl(&[
                    "-d".into(),
                    distro.clone(),
                    "--exec".into(),
                    "/usr/bin/realpath".into(),
                    "-e".into(),
                    "--".into(),
                    linux,
                ])
            })
            .ok()
            .and_then(|bytes| {
                let stdout = location::decode_wsl_text(&bytes);
                let linux = stdout.strip_suffix('\n').unwrap_or(&stdout);
                location::wsl_unc(linux, &distro).ok().map(PathBuf::from)
            });
        if let Some(target) = &resolved {
            crate::dlog::kv(
                "session_discovery.wsl_link",
                &[
                    ("path", &path.to_string_lossy()),
                    ("target", &target.to_string_lossy()),
                ],
            );
        } else {
            crate::dlog::kv(
                "session_discovery.wsl_link_error",
                &[("path", &path.to_string_lossy())],
            );
        }
        resolved
    }
    #[cfg(not(windows))]
    {
        let _ = path;
        None
    }
}

fn config_error(path: &Path, stage: &str, error: &str) {
    crate::dlog::kv(
        "session_hooks.config_error",
        &[
            ("path", &path.to_string_lossy()),
            ("stage", stage),
            ("error", error),
        ],
    );
}

fn linux_system_directory(provider: Provider) -> Option<&'static str> {
    match provider {
        Provider::Claude => Some("/etc/claude-code"),
        Provider::Codex => Some("/etc/codex"),
        _ => None,
    }
}

pub(crate) fn system_directory(provider: Provider) -> Option<PathBuf> {
    if cfg!(windows) {
        match provider {
            Provider::Claude => Some(PathBuf::from(r"C:\Program Files\ClaudeCode")),
            Provider::Codex => std::env::var_os("ProgramData")
                .map(PathBuf::from)
                .map(|path| path.join("OpenAI/Codex")),
            _ => None,
        }
    } else if cfg!(target_os = "macos") && provider == Provider::Claude {
        Some(PathBuf::from("/Library/Application Support/ClaudeCode"))
    } else {
        linux_system_directory(provider).map(PathBuf::from)
    }
}

fn same_location_path(host: &Path, provider: &Path) -> bool {
    if let Some((_, linux)) = location::unc_linux(&host.to_string_lossy()) {
        if Path::new(&linux) == provider {
            return true;
        }
    }
    host == provider
}

pub(crate) fn installation_applies(entry: &Value, cwd: Option<&Path>) -> bool {
    match entry["scope"].as_str() {
        Some("user" | "managed") => true,
        Some("local" | "project") => entry["projectPath"].as_str().is_some_and(|project| {
            cwd.is_some_and(|cwd| {
                cwd.ancestors()
                    .any(|path| same_location_path(path, Path::new(project)))
            })
        }),
        _ => false,
    }
}

pub(crate) fn installation_path(user: &Path, path: &str) -> Option<PathBuf> {
    if let Some((distro, _)) = location::unc_linux(&user.to_string_lossy()) {
        return location::wsl_unc(path, &distro).ok().map(PathBuf::from);
    }
    Path::new(path).is_absolute().then(|| PathBuf::from(path))
}

fn collect(events: &Value, source: &Path, target: &mut Vec<Hook>) {
    let native_windows = cfg!(windows) && location::unc_linux(&source.to_string_lossy()).is_none();
    let Some(events) = events.as_object() else {
        return;
    };
    for (event, entries) in events {
        for entry in entries.as_array().into_iter().flatten() {
            let matcher = entry["matcher"].as_str().filter(|value| !value.is_empty());
            let handlers = entry["hooks"]
                .as_array()
                .map(Vec::as_slice)
                .unwrap_or(std::slice::from_ref(entry));
            for handler in handlers {
                let action = match handler["type"].as_str().unwrap_or("command") {
                    "command" => native_windows
                        .then(|| handler["command_windows"].as_str())
                        .flatten()
                        .or_else(|| handler["command"].as_str())
                        .map(|command| {
                            std::iter::once(command)
                                .chain(
                                    handler["args"]
                                        .as_array()
                                        .into_iter()
                                        .flatten()
                                        .filter_map(Value::as_str),
                                )
                                .collect::<Vec<_>>()
                                .join(" ")
                        }),
                    "http" => handler["url"].as_str().map(str::to_owned),
                    "prompt" | "agent" => handler["prompt"].as_str().map(str::to_owned),
                    "mcp_tool" => handler["tool"].as_str().map(|tool| {
                        handler["server"]
                            .as_str()
                            .map_or_else(|| tool.to_owned(), |server| format!("{server}/{tool}"))
                    }),
                    _ => None,
                };
                if let Some(action) = action.filter(|action| !action.is_empty()) {
                    target.push(Hook {
                        event: event.clone(),
                        matcher: matcher.map(str::to_owned),
                        action,
                        source: source.to_owned(),
                    });
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(root: &Path, name: &str, content: &str) {
        let file = root.join(name);
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(file, content).unwrap();
    }

    #[test]
    fn claude_merges_scopes_and_reads_only_enabled_plugins() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        let cwd = home.join("repo");
        let system = home.join("system");
        write(
            home,
            ".claude/settings.json",
            r#"{"hooks":{"Stop":[{"hooks":[{"type":"command","command":"user"}]}]},"enabledPlugins":{"one@test":true,"two@test":true}}"#,
        );
        write(
            &cwd,
            ".claude/settings.json",
            r#"{"hooks":{"PreToolUse":[{"matcher":"Bash","hooks":[{"type":"command","command":"project"}]}]}}"#,
        );
        write(
            &cwd,
            ".claude/settings.local.json",
            r#"{"enabledPlugins":{"two@test":false}}"#,
        );
        write(
            &system,
            "managed-settings.d/10-hooks.json",
            r#"{"hooks":{"Stop":[{"hooks":[{"type":"command","command":"managed"}]}]}}"#,
        );
        write(
            home,
            ".claude/plugins/installed_plugins.json",
            &serde_json::json!({
                "plugins": {
                    "one@test": [{"scope": "user", "installPath": home.join("one")}],
                    "two@test": [{"scope": "user", "installPath": home.join("two")}],
                }
            })
            .to_string(),
        );
        write(
            home,
            "one/hooks/hooks.json",
            r#"{"hooks":{"Stop":[{"hooks":[{"type":"command","command":"one"}]}]}}"#,
        );
        write(
            home,
            "two/hooks/hooks.json",
            r#"{"hooks":{"Stop":[{"hooks":[{"type":"command","command":"two"}]}]}}"#,
        );

        let rows =
            Reader::default().read_sources(Provider::Claude, home, Some(&cwd), Some(&system), None);
        let actions: Vec<_> = rows.iter().map(|row| row.action.as_str()).collect();
        assert_eq!(actions, ["user", "project", "managed", "one"]);
        assert_eq!(rows[1].matcher.as_deref(), Some("Bash"));
        assert_eq!(rows[1].source, cwd.join(".claude/settings.json"));
    }

    #[test]
    fn codex_reads_inline_and_json_hooks_and_respects_project_trust() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        let cwd = home.join("repo");
        write(
            home,
            ".codex/hooks.json",
            r#"{"hooks":{"Stop":[{"hooks":[{"type":"command","command":"user"}]}]}}"#,
        );
        write(
            &cwd,
            ".codex/config.toml",
            r#"
notify = ["project-notify"]
[[hooks.PreToolUse]]
matcher = "Bash"
[[hooks.PreToolUse.hooks]]
type = "command"
command = "project"
"#,
        );
        write(
            home,
            ".codex/config.toml",
            r#"notify = ["notify-user", "arg"]"#,
        );
        let mut reader = Reader::default();
        let rows = reader.read_sources(Provider::Codex, home, Some(&cwd), None, None);
        assert_eq!(
            rows.iter()
                .map(|row| row.action.as_str())
                .collect::<Vec<_>>(),
            ["notify-user arg", "user"]
        );
        let mut trusted = toml::Table::new();
        trusted.insert(
            "projects".into(),
            toml::Value::Table(toml::Table::from_iter([(
                cwd.to_string_lossy().into_owned(),
                toml::Value::Table(toml::Table::from_iter([(
                    "trust_level".into(),
                    "trusted".into(),
                )])),
            )])),
        );
        fs::remove_file(home.join(".codex/config.toml")).unwrap();
        write(
            home,
            ".codex/config.toml",
            &toml::to_string(&trusted).unwrap(),
        );
        let rows = Reader::default().read_sources(Provider::Codex, home, Some(&cwd), None, None);
        assert_eq!(
            rows.iter()
                .map(|row| row.action.as_str())
                .collect::<Vec<_>>(),
            ["user", "project"]
        );
    }

    #[test]
    fn codex_requirements_override_user_hook_settings() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        let system = home.join("system");
        write(home, ".codex/config.toml", "[features]\nhooks = false");
        write(
            home,
            ".codex/hooks.json",
            r#"{"hooks":{"Stop":[{"hooks":[{"type":"command","command":"user"}]}]}}"#,
        );
        write(
            &system,
            "requirements.toml",
            r#"
allow_managed_hooks_only = true
[features]
hooks = true
[[hooks.PreToolUse]]
matcher = "Bash"
[[hooks.PreToolUse.hooks]]
type = "command"
command = "managed"
"#,
        );
        let rows = Reader::default().read_sources(Provider::Codex, home, None, Some(&system), None);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].action, "managed");
    }

    #[test]
    fn antigravity_and_cursor_use_their_own_layouts() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        let cwd = home.join("repo");
        write(
            &cwd,
            ".agents/hooks.json",
            r#"{"boot":{"SessionStart":[{"command":"boot"}]},"off":{"enabled":false,"Stop":[{"command":"off"}]}}"#,
        );
        write(
            home,
            ".cursor/hooks.json",
            r#"{"version":1,"hooks":{"afterFileEdit":[{"command":"format"}]}}"#,
        );
        let mut reader = Reader::default();
        let agy = reader.read_sources(Provider::Antigravity, home, Some(&cwd), None, None);
        assert_eq!(agy.len(), 1);
        assert_eq!(agy[0].event, "SessionStart");
        let cursor = reader.read_sources(Provider::Cursor, home, Some(&cwd), None, None);
        assert_eq!(cursor.len(), 1);
        assert_eq!(cursor[0].event, "afterFileEdit");
    }

    #[test]
    fn cached_hooks_follow_mtime_and_file_removal() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        let name = ".cursor/hooks.json";
        write(home, name, r#"{"hooks":{"stop":[{"command":"first"}]}}"#);
        let mut reader = Reader::default();
        let read =
            |reader: &mut Reader| reader.read_sources(Provider::Cursor, home, None, None, None);
        assert_eq!(read(&mut reader)[0].action, "first");
        let path = home.join(name);
        let old_mtime = fs::metadata(&path).unwrap().modified().unwrap();
        write(home, name, r#"{"hooks":{"stop":[{"command":"second"}]}}"#);
        fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(old_mtime + std::time::Duration::from_secs(2))
            .unwrap();
        assert_eq!(read(&mut reader)[0].action, "second");
        fs::remove_file(path).unwrap();
        assert!(read(&mut reader).is_empty());
    }
}
