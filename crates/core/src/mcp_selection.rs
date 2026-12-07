//! MCP sources and per-launch overrides for agent CLIs.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

use crate::agent::location::{self, HostOs, Location};
use crate::agent::{AgentError, StartParams};
use crate::session::PermissionMode;

pub(crate) const CLAUDE_CONNECTORS: &str = "ENABLE_CLAUDEAI_MCP_SERVERS";
/// Name under which hisyocode's own MCP server is handed to agents it starts.
pub const HISYOCODE_SERVER: &str = "hisyocode";
pub(crate) const HISYOCODE_TOKEN_ENV: &str = "HISYOCODE_MCP_TOKEN";

/// hisyocode's own MCP endpoint, reachable from agents on this machine.
#[derive(Clone)]
pub struct Endpoint {
    pub url: String,
    pub supervised_token: String,
    pub full_token: String,
}

pub(crate) struct LaunchEndpoint {
    pub url: String,
    pub token: String,
}

#[cfg(not(test))]
static HISYOCODE: std::sync::RwLock<Option<Endpoint>> = std::sync::RwLock::new(None);
#[cfg(test)]
thread_local! {
    // Keeps parallel tests from seeing each other's endpoint.
    static HISYOCODE: std::cell::RefCell<Option<Endpoint>> = const { std::cell::RefCell::new(None) };
    static WSL_MIRRORED: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) };
}
thread_local! {
    static MCP_CALLER: std::cell::RefCell<Option<String>> = const { std::cell::RefCell::new(None) };
}

/// Agents started after this call get (or lose) hisyocode's MCP tools.
pub fn set_hisyocode_endpoint(endpoint: Option<Endpoint>) {
    #[cfg(not(test))]
    {
        *HISYOCODE.write().unwrap_or_else(|error| error.into_inner()) = endpoint;
    }
    #[cfg(test)]
    HISYOCODE.with(|cell| *cell.borrow_mut() = endpoint);
}

/// 端末の `hisyocode` コマンドが読む接続先。サーバーが動いている間だけ置く。
pub fn write_cli_endpoint(home: &Path, endpoint: Option<&Endpoint>) -> io::Result<()> {
    let path = home.join(".hisyocode").join("mcp-endpoint.json");
    let Some(endpoint) = endpoint else {
        return match fs::remove_file(&path) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
            _ => Ok(()),
        };
    };
    fs::create_dir_all(path.parent().unwrap_or(home))?;
    let mut options = fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    options
        .open(&path)?
        .write_all(json!({"url": endpoint.url, "token": endpoint.supervised_token}).to_string().as_bytes())
}

fn hisyocode_endpoint(location: &Location) -> Option<Endpoint> {
    if matches!(location, Location::Wsl { .. }) {
        #[cfg(not(test))]
        let mirrored = crate::sys::wsl_mirrored_networking();
        #[cfg(test)]
        let mirrored = WSL_MIRRORED.get().unwrap_or_else(crate::sys::wsl_mirrored_networking);
        if !mirrored {
            return None;
        }
    }
    #[cfg(not(test))]
    return HISYOCODE.read().unwrap_or_else(|error| error.into_inner()).clone();
    #[cfg(test)]
    HISYOCODE.with(|cell| cell.borrow().clone())
}

pub(crate) fn with_mcp_caller<T>(key: &str, f: impl FnOnce() -> T) -> T {
    MCP_CALLER.with(|caller| {
        let previous = caller.replace(Some(key.to_owned()));
        let result = f();
        caller.replace(previous);
        result
    })
}

pub(crate) fn agent_endpoint(params: &StartParams) -> Option<LaunchEndpoint> {
    let endpoint = hisyocode_endpoint(&params.location)?;
    let token = if params.side_session && params.permission_mode != PermissionMode::Supervised {
        endpoint.full_token
    } else {
        endpoint.supervised_token
    };
    let token = MCP_CALLER.with(|caller| {
        caller.borrow().as_ref().map_or(token.clone(), |key| format!("{token}.{key}"))
    });
    Some(LaunchEndpoint { url: endpoint.url, token })
}

fn hisyocode_definition(endpoint: &LaunchEndpoint) -> Value {
    json!({
        "type": "http",
        "url": endpoint.url,
        "headers": {"Authorization": format!("Bearer {}", endpoint.token)},
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Provider {
    Claude,
    Codex,
}

impl Provider {
    pub fn for_id(id: &str) -> Option<Self> {
        match id {
            "claude" => Some(Self::Claude),
            "codex" => Some(Self::Codex),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Source {
    User,
    Project,
    Plugin,
    ClaudeAi,
    /// hisyocode's own server, added to agents it starts.
    Hisyocode,
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct Server {
    pub source: Source,
    pub name: String,
}

impl Server {
    fn codex_plugin(&self) -> Option<(&str, &str)> {
        if self.source != Source::Plugin { return None; }
        self.name.strip_prefix("plugin:")?.split_once(':')
    }

    pub fn display_name(&self, provider: Provider) -> &str {
        match provider {
            Provider::Codex => self.codex_plugin().map_or(&self.name, |(_, name)| name),
            Provider::Claude => &self.name,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Preferences {
    pub claude_ai: bool,
    claude_off: BTreeSet<Server>,
    codex_off: BTreeSet<Server>,
}

impl Preferences {
    fn disabled(&self, provider: Provider) -> &BTreeSet<Server> {
        match provider {
            Provider::Claude => &self.claude_off,
            Provider::Codex => &self.codex_off,
        }
    }

    pub fn enabled(&self, provider: Provider, server: &Server) -> bool {
        !self.disabled(provider).contains(server)
    }

    pub fn set_enabled(&mut self, provider: Provider, server: Server, enabled: bool) {
        let disabled = match provider {
            Provider::Claude => &mut self.claude_off,
            Provider::Codex => &mut self.codex_off,
        };
        if enabled {
            disabled.remove(&server);
        } else {
            disabled.insert(server);
        }
    }
}

struct Paths {
    location: Location,
    home: PathBuf,
    cwd: Option<PathBuf>,
    claude_config: Option<PathBuf>,
    codex_home: Option<PathBuf>,
}

impl Paths {
    fn resolve(home: &Path, location: &Location, cwd: Option<&Path>) -> Result<Self, AgentError> {
        let env_path = |key| {
            std::env::var_os(key)
                .filter(|value| !value.is_empty())
                .map(PathBuf::from)
        };
        let (home, claude_config, codex_home) = match location {
            Location::Native if home == crate::sys::home_dir() => (
                home.to_owned(),
                env_path("CLAUDE_CONFIG_DIR"),
                env_path("CODEX_HOME"),
            ),
            Location::Native => (home.to_owned(), None, None),
            Location::Wsl { distro } => {
                let args = [
                    "-d",
                    distro,
                    "--exec",
                    "bash",
                    "-lc",
                    r#"printf '%s\n' "$HOME" "${CLAUDE_CONFIG_DIR:-}" "${CODEX_HOME:-}""#,
                ]
                .map(str::to_owned);
                let bytes = location::capture_wsl(&args).map_err(launch_error)?;
                let output = location::decode_wsl_text(&bytes);
                let mut paths = output.lines().rev();
                let as_unc = |path: &str| location::wsl_unc(path, distro).ok().map(PathBuf::from);
                let codex = paths.next().and_then(as_unc);
                let claude = paths.next().and_then(as_unc);
                let home = paths
                    .next()
                    .and_then(as_unc)
                    .ok_or_else(|| launch_error("WSL のホームが見つかりません"))?;
                (home, claude, codex)
            }
        };
        let cwd = cwd
            .map(|path| {
                let raw = path.to_string_lossy();
                match location {
                    Location::Native => Ok::<_, AgentError>(path.to_owned()),
                    Location::Wsl { distro } => {
                        let linux = location::location_cwd(&raw, location, HostOs::current())
                            .map_err(launch_error)?;
                        Ok(location::wsl_unc(&linux, distro)
                            .map_err(launch_error)?
                            .into())
                    }
                }
            })
            .transpose()?;
        Ok(Self {
            location: location.clone(),
            home,
            cwd,
            claude_config,
            codex_home,
        })
    }

    fn local_claude_project<'a>(&self, global: &'a Value) -> &'a Value {
        let canonical = self.cwd.as_ref().and_then(|dir| dir.canonicalize().ok());
        self.cwd
            .iter()
            .chain(canonical.iter())
            .rev()
            .find_map(|dir| {
                global["projects"]
                    .get(self.cli_path(dir).replace('\\', "/"))
                    .or_else(|| global["projects"].get(self.cli_path(dir)))
            })
            .unwrap_or(&Value::Null)
    }

    fn cli_path(&self, path: &Path) -> String {
        let raw = path.to_string_lossy();
        if self.location != Location::Native {
            if let Some((_, linux)) = location::unc_linux(&raw) {
                return linux;
            }
        }
        raw.into_owned()
    }

    fn host_path(&self, raw: &str) -> Option<PathBuf> {
        match &self.location {
            Location::Native => Some(raw.into()),
            Location::Wsl { distro } => location::wsl_unc(raw, distro).ok().map(Into::into),
        }
    }

    fn claude_system(&self) -> Option<PathBuf> {
        match &self.location {
            Location::Native => {
                crate::session_hooks::system_directory(crate::session_hooks::Provider::Claude)
            }
            Location::Wsl { .. } => self.host_path("/etc/claude-code"),
        }
    }
}

fn read_json(path: &Path) -> Value {
    match fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes).unwrap_or_else(|_| {
            crate::dlog::err("mcp.discover", "invalid JSON");
            Value::Null
        }),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Value::Null,
        Err(error) => {
            crate::dlog::err("mcp.discover", &format!("kind={:?}", error.kind()));
            Value::Null
        }
    }
}

fn entries(value: &Value) -> impl Iterator<Item = (&String, &Value)> {
    value.as_object().into_iter().flatten()
}

fn strings(value: &Value) -> impl Iterator<Item = &str> {
    value
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
}

#[derive(Default)]
struct ClaudeSources {
    definitions: BTreeMap<Server, Value>,
    connectors: BTreeSet<Server>,
    rejected: BTreeSet<String>,
    native_filter: bool,
}

impl ClaudeSources {
    fn read(paths: &Paths) -> Self {
        let config = paths
            .claude_config
            .clone()
            .unwrap_or_else(|| paths.home.join(".claude"));
        let global_path = paths
            .claude_config
            .as_ref()
            .unwrap_or(&paths.home)
            .join(".claude.json");
        let global = read_json(&global_path);
        let local = paths.local_claude_project(&global);
        let mut out = Self::default();
        out.add(Source::User, &global["mcpServers"]);
        if let Some(cwd) = &paths.cwd {
            let mut dirs: Vec<_> = cwd
                .ancestors()
                .filter(|dir| !dir.as_os_str().is_empty())
                .collect();
            dirs.reverse();
            for dir in dirs {
                let file = read_json(&dir.join(".mcp.json"));
                out.add(Source::Project, &file["mcpServers"]);
            }
            out.add(Source::Project, &local["mcpServers"]);
        }
        out.rejected
            .extend(strings(&local["disabledMcpServers"]).map(str::to_owned));
        out.connectors.extend(
            strings(&global["claudeAiMcpEverConnected"]).map(|name| Server {
                source: Source::ClaudeAi,
                name: name.to_owned(),
            }),
        );

        let system = paths.claude_system();
        let settings_files = [config.join("settings.json")]
            .into_iter()
            .chain(paths.cwd.iter().flat_map(|dir| {
                [
                    dir.join(".claude/settings.json"),
                    dir.join(".claude/settings.local.json"),
                ]
            }))
            .chain(system.iter().map(|dir| dir.join("managed-settings.json")));
        let mut enabled = BTreeMap::new();
        for path in settings_files {
            let settings = read_json(&path);
            enabled.extend(
                entries(&settings["enabledPlugins"])
                    .filter_map(|(id, value)| Some((id.clone(), value.as_bool()?))),
            );
            for name in strings(&settings["disabledMcpjsonServers"]) {
                if local["mcpServers"].get(name).is_none() {
                    out.rejected.insert(name.to_owned());
                }
            }
            out.native_filter |= settings.get("managedMcpServers").is_some();
        }
        out.native_filter |= system.is_some_and(|dir| dir.join("managed-mcp.json").is_file());
        for name in strings(&local["disabledMcpjsonServers"]) {
            if local["mcpServers"].get(name).is_none() {
                out.rejected.insert(name.to_owned());
            }
        }
        out.plugins(paths, &config, &enabled);
        out
    }

    fn add(&mut self, source: Source, definitions: &Value) {
        for (name, definition) in entries(definitions).filter(|(_, value)| value.is_object()) {
            self.definitions.insert(
                Server {
                    source,
                    name: name.clone(),
                },
                definition.clone(),
            );
        }
    }

    fn plugins(&mut self, paths: &Paths, config: &Path, enabled: &BTreeMap<String, bool>) {
        let registered = read_json(&config.join("plugins/installed_plugins.json"));
        let cwd = paths
            .cwd
            .as_ref()
            .map(|p| paths.cli_path(p).replace('\\', "/"));
        for (id, installs) in entries(&registered["plugins"]) {
            if enabled.get(id) != Some(&true) {
                continue;
            }
            let install = installs
                .as_array()
                .into_iter()
                .flatten()
                .filter(|entry| match entry["scope"].as_str() {
                    Some("user" | "managed") => true,
                    Some("project" | "local") => {
                        entry["projectPath"].as_str().is_some_and(|project| {
                            let project = project.replace('\\', "/");
                            cwd.as_ref()
                                .is_some_and(|cwd| Path::new(cwd).starts_with(Path::new(&project)))
                        })
                    }
                    _ => false,
                })
                .max_by_key(|entry| match entry["scope"].as_str() {
                    Some("local") => 3,
                    Some("project") => 2,
                    Some("user") => 1,
                    _ => 0,
                });
            let Some(root) = install.and_then(|entry| entry["installPath"].as_str()) else {
                continue;
            };
            let Some(dir) = paths.host_path(root) else {
                continue;
            };
            let manifest = read_json(&dir.join(".claude-plugin/plugin.json"));
            let name = manifest["name"]
                .as_str()
                .or_else(|| id.split_once('@').map(|(name, _)| name))
                .unwrap_or(id);
            let mut servers = Map::new();
            plugin_servers(&dir, &Value::String("./.mcp.json".into()), &mut servers);
            plugin_servers(&dir, &manifest["mcpServers"], &mut servers);
            let data = config.join("plugins/data").join(id.replace(
                |ch: char| !(ch.is_ascii_alphanumeric() || ch == '-' || ch == '_'),
                "-",
            ));
            let data = paths.cli_path(&data);
            for (server, mut def) in servers {
                if let Some(definition) = def.as_object_mut() {
                    for value in definition.values_mut() {
                        expand_plugin(value, root, &data);
                    }
                    if definition.get("command").is_some() {
                        if let Some(env) = definition
                            .entry("env")
                            .or_insert_with(|| json!({}))
                            .as_object_mut()
                        {
                            env.entry("CLAUDE_PLUGIN_ROOT")
                                .or_insert_with(|| json!(root));
                            env.entry("CLAUDE_PLUGIN_DATA")
                                .or_insert_with(|| json!(data));
                        }
                    }
                    self.definitions.insert(
                        Server {
                            source: Source::Plugin,
                            name: format!("plugin:{name}:{server}"),
                        },
                        def,
                    );
                }
            }
        }
    }

    fn selected(&self, prefs: &Preferences) -> Map<String, Value> {
        let mut result = Map::new();
        // Claude gives local/project definitions precedence over user definitions.
        for source in [Source::Plugin, Source::User, Source::Project] {
            for (server, definition) in &self.definitions {
                if server.source == source
                    && prefs.enabled(Provider::Claude, server)
                    && !self.rejected.contains(&server.name)
                {
                    result.insert(server.name.clone(), definition.clone());
                }
            }
        }
        result
    }
}

fn plugin_servers(dir: &Path, spec: &Value, servers: &mut Map<String, Value>) {
    match spec {
        Value::Object(config) => servers.extend(config.clone()),
        Value::Array(items) => items
            .iter()
            .for_each(|item| plugin_servers(dir, item, servers)),
        Value::String(path) if path.starts_with("./") && path.ends_with(".json") => {
            let file = dir.join(path);
            if file
                .canonicalize()
                .ok()
                .zip(dir.canonicalize().ok())
                .is_some_and(|(file, root)| file.starts_with(root))
            {
                let config = read_json(&file);
                if let Some(definitions) = config.get("mcpServers").unwrap_or(&config).as_object() {
                    servers.extend(definitions.clone());
                }
            }
        }
        _ => {}
    }
}

fn expand_plugin(value: &mut Value, root: &str, data: &str) {
    match value {
        Value::String(value) if value.contains("${CLAUDE_PLUGIN_") => {
            *value = value
                .replace("${CLAUDE_PLUGIN_ROOT}", root)
                .replace("${CLAUDE_PLUGIN_DATA}", data);
        }
        Value::Array(values) => values
            .iter_mut()
            .for_each(|value| expand_plugin(value, root, data)),
        Value::Object(fields) => fields
            .values_mut()
            .for_each(|value| expand_plugin(value, root, data)),
        _ => {}
    }
}

fn codex_servers(paths: &Paths) -> Vec<Server> {
    fn config(path: &Path) -> Option<toml::Table> {
        fs::read_to_string(path).ok()?.parse().ok()
    }

    let directory = paths
        .codex_home
        .clone()
        .unwrap_or_else(|| paths.home.join(".codex"));
    let user = config(&directory.join("config.toml"));
    let mut servers = BTreeSet::new();
    let mut add = |source, config: &toml::Table| {
        if let Some(definitions) = config.get("mcp_servers").and_then(toml::Value::as_table) {
            servers.extend(definitions.keys().map(|name| Server {
                source,
                name: name.clone(),
            }));
        }
    };
    if let Some(user) = &user {
        add(Source::User, user);
    }
    let trusted_cwd = paths.cwd.as_ref().filter(|cwd| {
        let projects = user
            .as_ref()
            .and_then(|cfg| cfg.get("projects"))
            .and_then(toml::Value::as_table);
        cwd.ancestors().find_map(|dir| {
            let raw = paths.cli_path(dir);
            let projects = projects?;
            projects
                .get(&raw)
                .or_else(|| projects.get(&raw.replace('\\', "/")))?
                .get("trust_level")?
                .as_str()
        }) == Some("trusted")
    });
    if let Some(cwd) = trusted_cwd {
        let markers = user
            .as_ref()
            .and_then(|cfg| cfg.get("project_root_markers"))
            .and_then(toml::Value::as_array);
        let root = cwd
            .ancestors()
            .find(|dir| {
                markers.map_or_else(
                    || dir.join(".git").exists(),
                    |markers| {
                        markers
                            .iter()
                            .filter_map(toml::Value::as_str)
                            .any(|marker| dir.join(marker).exists())
                    },
                )
            })
            .unwrap_or(cwd);
        for dir in cwd
            .ancestors()
            .take_while(|dir| *dir != root)
            .chain(std::iter::once(root))
        {
            if let Some(layer) = config(&dir.join(".codex/config.toml")) {
                add(Source::Project, &layer);
            }
        }
    }
    servers.into_iter().collect()
}

#[derive(Default)]
pub struct Inventory {
    pub claude: Vec<Server>,
    pub codex: Vec<Server>,
}

/// The settings view receives only names and sources, never configuration values.
pub fn discover(home: &Path, location: &Location, cwd: Option<&Path>) -> Result<Inventory, String> {
    let _timer = crate::dlog::slow("mcp.discover");
    let paths = Paths::resolve(home, location, cwd).map_err(|error| error.to_string())?;
    let sources = ClaudeSources::read(&paths);
    Ok(Inventory {
        claude: sources
            .definitions
            .into_keys()
            .chain(sources.connectors)
            .collect(),
        codex: codex_servers(&paths),
    })
}

/// How a server stands for a session started in this folder.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum State {
    On,
    /// Turned off in hisyocode's MCP settings.
    Off,
    /// Disabled by the agent's own configuration.
    Disabled,
    /// claude.ai connectors are switched off as a whole.
    ConnectorsOff,
    /// A same-named definition with higher precedence wins.
    Shadowed,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionServer {
    pub server: Server,
    pub state: State,
    /// Transport and target (command line or URL without query). Never env or headers.
    pub transport: Option<String>,
    pub target: Option<String>,
}

fn describe(definition: &Value) -> (Option<String>, Option<String>) {
    if let Some(command) = definition["command"].as_str() {
        let line = std::iter::once(command)
            .chain(strings(&definition["args"]))
            .collect::<Vec<_>>()
            .join(" ");
        let kind = definition["type"].as_str().unwrap_or("stdio");
        return (Some(kind.to_owned()), Some(line));
    }
    let url = definition["url"].as_str().map(|url| {
        url.split(['?', '#']).next().unwrap_or(url).to_owned()
    });
    let kind = definition["type"].as_str().map(str::to_owned).or_else(|| url.as_ref().map(|_| "http".to_owned()));
    (kind, url)
}

/// MCP servers that a session of `provider` in `cwd` sees, with their state.
pub fn session_servers(
    home: &Path,
    location: &Location,
    cwd: Option<&Path>,
    provider: Provider,
) -> Result<Vec<SessionServer>, String> {
    let _timer = crate::dlog::slow("mcp.session_servers");
    let paths = Paths::resolve(home, location, cwd).map_err(|error| error.to_string())?;
    let prefs = crate::ui_prefs::load(home).mcp;
    let state = |server: &Server| {
        if prefs.enabled(provider, server) { State::On } else { State::Off }
    };
    let mut out = Vec::new();
    if let Some(endpoint) = hisyocode_endpoint(location) {
        out.push(SessionServer {
            server: Server { source: Source::Hisyocode, name: HISYOCODE_SERVER.into() },
            state: State::On,
            transport: Some("http".into()),
            target: Some(endpoint.url),
        });
    }
    match provider {
        Provider::Claude => {
            let sources = ClaudeSources::read(&paths);
            // Project definitions win over user ones, and user ones over plugins.
            let rank = |source: Source| match source {
                Source::Project => 0,
                Source::User => 1,
                _ => 2,
            };
            let mut ordered: Vec<_> = sources.definitions.iter().collect();
            ordered.sort_by_key(|(server, _)| (rank(server.source), server.name.clone()));
            let mut seen = BTreeSet::new();
            for (server, definition) in ordered {
                let (transport, target) = describe(definition);
                let state = if !seen.insert(server.name.clone()) {
                    State::Shadowed
                } else if sources.rejected.contains(&server.name) {
                    State::Disabled
                } else {
                    state(server)
                };
                out.push(SessionServer { server: server.clone(), state, transport, target });
            }
            for server in &sources.connectors {
                let state = if prefs.claude_ai { state(server) } else { State::ConnectorsOff };
                out.push(SessionServer { server: server.clone(), state, transport: None, target: None });
            }
        }
        Provider::Codex => {
            let plugins = prefs.codex_off.iter().filter(|server| server.codex_plugin().is_some()).cloned();
            for server in codex_servers(&paths).into_iter().chain(plugins) {
                let state = state(&server);
                out.push(SessionServer { server, state, transport: None, target: None });
            }
        }
    }
    Ok(out)
}

#[derive(Default)]
pub(crate) struct ClaudeLaunch {
    pub args: Vec<String>,
    pub env: Vec<(String, String)>,
    pub config: Option<tempfile::TempPath>,
}

pub(crate) fn claude_launch(
    home: &Path,
    location: &Location,
    cwd: &Path,
    profile: Option<&Path>,
    own: Option<&LaunchEndpoint>,
) -> Result<ClaudeLaunch, AgentError> {
    let _timer = crate::dlog::slow("mcp.claude.launch");
    let prefs = crate::ui_prefs::load(home).mcp;
    let mut launch = ClaudeLaunch::default();
    if !prefs.claude_ai {
        launch.env.push((CLAUDE_CONNECTORS.into(), "false".into()));
    }
    if let Some(dir) = profile {
        let mut paths = Paths::resolve(home, location, Some(cwd))?;
        paths.claude_config = Some(dir.to_owned());
        let config = read_json(&dir.join(".claude.json"));
        let project = paths.local_claude_project(&config);
        // Named profiles omit project settings to keep account selection isolated.
        // Forward only servers explicitly registered locally for this exact folder.
        // Do not turn repository .mcp.json entries into implicitly trusted servers.
        let selected: Map<_, _> = entries(&project["mcpServers"])
            .filter(|(name, definition)| {
                definition.is_object()
                    && !strings(&project["disabledMcpServers"]).any(|disabled| disabled == *name)
                    && prefs.enabled(Provider::Claude, &Server { source: Source::Project, name: (*name).clone() })
            })
            .map(|(name, definition)| (name.clone(), definition.clone()))
            .collect();
        let mut selected = selected;
        if let Some(endpoint) = own {
            selected.insert(HISYOCODE_SERVER.into(), hisyocode_definition(endpoint));
        }
        if !selected.is_empty() {
            let bytes = serde_json::to_vec(&json!({"mcpServers": selected})).map_err(launch_error)?;
            let config = private_config(&paths, &bytes).map_err(launch_error)?;
            launch.args.extend(["--mcp-config".into(), paths.cli_path(&config)]);
            launch.config = Some(config);
        }
        // Preserve native filtering of explicitly disabled servers even when
        // the named profile has no local MCP definitions.
        let sources = ClaudeSources::read(&paths);
        let denied: BTreeSet<_> = sources.definitions.keys()
            .chain(sources.connectors.iter())
            .filter(|server| !prefs.enabled(Provider::Claude, server))
            .map(|server| server.name.as_str())
            .collect();
        if !denied.is_empty() {
            let rules: Vec<_> = denied.into_iter().map(|name| json!({"serverName": name})).collect();
            launch.args.extend([
                "--settings".into(),
                json!({"deniedMcpServers": rules}).to_string(),
            ]);
        }
        return Ok(launch);
    }
    if prefs.claude_off.is_empty()
        || (!prefs.claude_ai
            && prefs
                .claude_off
                .iter()
                .all(|server| server.source == Source::ClaudeAi))
    {
        add_own_config(&mut launch, home, location, cwd, own)?;
        return Ok(launch);
    }
    let paths = Paths::resolve(home, location, Some(cwd))?;
    let sources = ClaudeSources::read(&paths);
    let disabled: BTreeSet<_> = sources
        .definitions
        .keys()
        .filter(|server| !prefs.enabled(Provider::Claude, server))
        .chain(
            prefs
                .claude_off
                .iter()
                .filter(|server| prefs.claude_ai && server.source == Source::ClaudeAi),
        )
        .map(|server| server.name.as_str())
        .collect();
    if disabled.is_empty() {
        add_own_config(&mut launch, home, location, cwd, own)?;
        return Ok(launch);
    }
    let mut selected = sources.selected(&prefs);
    // Strict mode also removes live account connectors. Let Claude resolve and
    // authenticate those itself, and retain plugin-managed secrets and policy.
    let native_filter = prefs.claude_ai
        || sources.native_filter
        || selected
            .values()
            .any(|def| def.to_string().contains("${user_config."));
    if native_filter {
        let denied: Vec<_> = disabled
            .into_iter()
            .map(|name| json!({ "serverName": name }))
            .collect();
        launch.args.extend([
            "--settings".into(),
            json!({ "deniedMcpServers": denied }).to_string(),
        ]);
        add_own_config(&mut launch, home, location, cwd, own)?;
    } else {
        if let Some(endpoint) = own {
            selected.insert(HISYOCODE_SERVER.into(), hisyocode_definition(endpoint));
        }
        let bytes = serde_json::to_vec(&json!({ "mcpServers": selected })).map_err(launch_error)?;
        let config = private_config(&paths, &bytes).map_err(launch_error)?;
        launch.args.extend([
            "--strict-mcp-config".into(),
            "--mcp-config".into(),
            paths.cli_path(&config),
        ]);
        launch.config = Some(config);
    }
    crate::dlog::kv(
        "mcp.claude.launch",
        &[
            ("selected", &selected.len().to_string()),
            ("claude_ai", if prefs.claude_ai { "on" } else { "off" }),
            ("mode", if native_filter { "deny" } else { "strict" }),
        ],
    );
    Ok(launch)
}

/// Adds hisyocode's server alongside the agent's own MCP configuration.
fn add_own_config(
    launch: &mut ClaudeLaunch,
    home: &Path,
    location: &Location,
    cwd: &Path,
    own: Option<&LaunchEndpoint>,
) -> Result<(), AgentError> {
    let Some(endpoint) = own else { return Ok(()) };
    let paths = Paths::resolve(home, location, Some(cwd))?;
    let bytes = serde_json::to_vec(&json!({
        "mcpServers": {HISYOCODE_SERVER: hisyocode_definition(endpoint)}
    }))
    .map_err(launch_error)?;
    let config = private_config(&paths, &bytes).map_err(launch_error)?;
    launch.args.extend(["--mcp-config".into(), paths.cli_path(&config)]);
    launch.config = Some(config);
    Ok(())
}

pub(crate) fn codex_args(
    home: &Path,
    location: &Location,
    cwd: &Path,
    profile_home: Option<&Path>,
    endpoint: Option<&LaunchEndpoint>,
) -> Result<Vec<String>, AgentError> {
    let prefs = crate::ui_prefs::load(home).mcp;
    // Dotted keys add hisyocode without replacing the user's own server table.
    let own: Vec<String> = endpoint.into_iter().flat_map(|endpoint| [
        "-c".to_owned(),
        format!("mcp_servers.{HISYOCODE_SERVER}.url={}", toml::Value::String(endpoint.url.clone())),
        "-c".to_owned(),
        format!("mcp_servers.{HISYOCODE_SERVER}.bearer_token_env_var={}", toml::Value::String(HISYOCODE_TOKEN_ENV.into())),
    ]).collect();
    if prefs.codex_off.is_empty() {
        return Ok(own);
    }
    let mut paths = Paths::resolve(home, location, Some(cwd))?;
    if let Some(profile_home) = profile_home { paths.codex_home = Some(profile_home.into()); }
    let names: BTreeSet<_> = codex_servers(&paths)
        .into_iter()
        .filter(|server| !prefs.enabled(Provider::Codex, server))
        .map(|server| server.name)
        .collect();
    let mut args = Vec::new();
    if !names.is_empty() {
        // The inline table also addresses TOML keys containing dots or quotes.
        let disabled = toml::Value::Table(names.into_iter().map(|name| {
            (name, toml::Value::Table([("enabled".into(), toml::Value::Boolean(false))].into_iter().collect()))
        }).collect());
        args.extend(["-c".into(), format!("mcp_servers={disabled}")]);
    }
    let mut plugin_servers: BTreeMap<&str, toml::Table> = BTreeMap::new();
    for (plugin, name) in prefs.codex_off.iter().filter_map(Server::codex_plugin) {
        plugin_servers.entry(plugin).or_default().insert(name.into(),
            toml::Value::Table([("enabled".into(), toml::Value::Boolean(false))].into_iter().collect()));
    }
    if !plugin_servers.is_empty() {
        let disabled = toml::Value::Table(plugin_servers.into_iter().map(|(plugin, servers)| {
            (plugin.into(), toml::Value::Table([("mcp_servers".into(), toml::Value::Table(servers))].into_iter().collect()))
        }).collect());
        args.extend(["-c".into(), format!("plugins={disabled}")]);
    }
    args.extend(own);
    Ok(args)
}

fn launch_error(error: impl std::fmt::Display) -> AgentError {
    AgentError::Io {
        message: format!("MCP の起動設定を読み込めません（{error}）"),
    }
}

fn private_config(paths: &Paths, bytes: &[u8]) -> io::Result<tempfile::TempPath> {
    let dir = paths.home.join(".hisyocode/mcp-config");
    if let Location::Wsl { distro } = &paths.location {
        // Create the file on Linux so that the mode is set before writing over UNC.
        let args = [
            "-d",
            distro,
            "--exec",
            "bash",
            "-c",
            r#"umask 077; mkdir -p -- "$1" && mktemp --suffix=.json -- "$1/claude.XXXXXXXXXX""#,
            "mcp-config",
            &paths.cli_path(&dir),
        ]
        .map(str::to_owned);
        let stdout = location::capture_wsl(&args).map_err(io::Error::other)?;
        let name = location::decode_wsl_text(&stdout);
        let path = paths
            .host_path(name.trim())
            .ok_or_else(|| io::Error::other("MCP config path"))?;
        let temp = tempfile::TempPath::try_from_path(path)?;
        fs::OpenOptions::new()
            .write(true)
            .open(&temp)?
            .write_all(bytes)?;
        return Ok(temp);
    }
    fs::create_dir_all(&dir)?;
    let mut file = tempfile::Builder::new()
        .prefix("claude-")
        .suffix(".json")
        .tempfile_in(dir)?;
    #[cfg(windows)]
    restrict_windows_file(file.path())?;
    file.write_all(bytes)?;
    Ok(file.into_temp_path())
}

#[cfg(windows)]
fn restrict_windows_file(path: &Path) -> io::Result<()> {
    use std::os::windows::ffi::OsStrExt as _;
    use std::ptr::null_mut;
    use windows_sys::Win32::Foundation::LocalFree;
    use windows_sys::Win32::Security::{
        Authorization::{ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1},
        SetFileSecurityW, DACL_SECURITY_INFORMATION, PROTECTED_DACL_SECURITY_INFORMATION,
    };

    let path: Vec<_> = path.as_os_str().encode_wide().chain([0]).collect();
    // Protected DACL with a single Owner Rights ACE. No inherited read access.
    let policy: Vec<_> = "D:P(A;;FA;;;OW)".encode_utf16().chain([0]).collect();
    let mut descriptor = null_mut();
    // The inputs are NUL-terminated and LocalFree releases the allocated descriptor.
    unsafe {
        if ConvertStringSecurityDescriptorToSecurityDescriptorW(
            policy.as_ptr(),
            SDDL_REVISION_1,
            &mut descriptor,
            null_mut(),
        ) == 0
        {
            return Err(io::Error::last_os_error());
        }
        let status = SetFileSecurityW(
            path.as_ptr(),
            DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
            descriptor,
        );
        let error = (status == 0).then(io::Error::last_os_error);
        LocalFree(descriptor);
        error.map_or(Ok(()), Err)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(path: &Path, value: Value) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, serde_json::to_vec(&value).unwrap()).unwrap();
    }

    fn server(source: Source, name: &str) -> Server {
        Server {
            source,
            name: name.into(),
        }
    }

    fn fixture(home: &Path) -> PathBuf {
        let project = home.join("repo");
        let plugin = home.join("fixture-plugin");
        let nested = project.join("src");
        fs::create_dir_all(&nested).unwrap();
        fs::create_dir(project.join(".git")).unwrap();
        write(
            &home.join(".claude.json"),
            json!({
                "mcpServers": {
                    "personal": {"type": "http", "url": "https://example.invalid", "headers": {"X-Test": "fixture"}},
                    "same": {"command": "user"}
                },
                "projects": {
                    nested.to_string_lossy(): {
                        "mcpServers": {"local": {"command": "local"}}
                    }
                },
                "claudeAiMcpEverConnected": ["claude.ai Fixture"]
            }),
        );
        write(
            &project.join(".mcp.json"),
            json!({"mcpServers": {
                "same": {"command": "project"},
                "project": {"command": "project"},
                "rejected": {"command": "rejected"}
            }}),
        );
        write(
            &nested.join(".claude/settings.local.json"),
            json!({"disabledMcpjsonServers": ["rejected"]}),
        );
        write(
            &home.join(".claude/settings.json"),
            json!({"enabledPlugins": {"plugin@market": true, "off@market": false}}),
        );
        write(
            &home.join(".claude/plugins/installed_plugins.json"),
            json!({
                "version": 2, "plugins": {
                    "plugin@market": [{"scope": "user", "installPath": plugin}],
                    "off@market": [{"scope": "user", "installPath": plugin}]
                }
            }),
        );
        write(
            &plugin.join(".mcp.json"),
            json!({"manifest": {"command": "${CLAUDE_PLUGIN_ROOT}/server"}}),
        );
        write(
            &plugin.join(".claude-plugin/plugin.json"),
            json!({
                "name": "fixture-plugin",
                "mcpServers": ["./additional.json", {"inline": {"type": "http", "url": "https://inline.invalid"}}]
            }),
        );
        write(
            &plugin.join("additional.json"),
            json!({"additional": {"command": "additional"}}),
        );
        fs::create_dir_all(home.join(".codex")).unwrap();
        fs::write(
            home.join(".codex/config.toml"),
            format!("[mcp_servers.personal]\nurl = 'https://example.invalid'\n[projects.{}]\ntrust_level = 'trusted'\n",
                toml::Value::String(project.to_string_lossy().into_owned())),
        )
        .unwrap();
        fs::create_dir_all(project.join(".codex")).unwrap();
        fs::write(
            project.join(".codex/config.toml"),
            "[mcp_servers.project]\ncommand = 'fixture'\n",
        )
        .unwrap();
        nested
    }

    #[test]
    fn discovers_claude_and_codex_mcp_sources_from_config_files() {
        let home = tempfile::tempdir().unwrap();
        let cwd = fixture(home.path());
        let inventory = discover(home.path(), &Location::Native, Some(&cwd)).unwrap();
        assert_eq!(
            inventory.claude,
            [
                server(Source::User, "personal"),
                server(Source::User, "same"),
                server(Source::Project, "local"),
                server(Source::Project, "project"),
                server(Source::Project, "rejected"),
                server(Source::Project, "same"),
                server(Source::Plugin, "plugin:fixture-plugin:additional"),
                server(Source::Plugin, "plugin:fixture-plugin:inline"),
                server(Source::Plugin, "plugin:fixture-plugin:manifest"),
                server(Source::ClaudeAi, "claude.ai Fixture"),
            ]
        );
        assert_eq!(
            inventory.codex,
            [
                server(Source::User, "personal"),
                server(Source::Project, "project"),
            ]
        );
    }

    #[test]
    fn session_servers_report_state_and_target_without_secrets() {
        let home = tempfile::tempdir().unwrap();
        let cwd = fixture(home.path());
        let mut prefs = crate::ui_prefs::UiPrefs::default();
        prefs.mcp.set_enabled(Provider::Claude, server(Source::Project, "project"), false);
        crate::ui_prefs::save(home.path(), &prefs).unwrap();
        let rows = session_servers(home.path(), &Location::Native, Some(&cwd), Provider::Claude).unwrap();
        let find = |source, name: &str| rows.iter().find(|row| row.server == server(source, name)).unwrap();
        assert_eq!(find(Source::Project, "project").state, State::Off);
        assert_eq!(find(Source::Project, "rejected").state, State::Disabled);
        assert_eq!(find(Source::Project, "same").state, State::On);
        assert_eq!(find(Source::User, "same").state, State::Shadowed);
        assert_eq!(find(Source::ClaudeAi, "claude.ai Fixture").state, State::ConnectorsOff);
        let personal = find(Source::User, "personal");
        assert_eq!(personal.transport.as_deref(), Some("http"));
        assert_eq!(personal.target.as_deref(), Some("https://example.invalid"));
        assert_eq!(find(Source::Project, "local").target.as_deref(), Some("local"));
        let codex = session_servers(home.path(), &Location::Native, Some(&cwd), Provider::Codex).unwrap();
        assert_eq!(codex.len(), 2);
    }

    #[test]
    fn wsl_claude_config_uses_a_linux_path_for_the_cli() {
        let paths = Paths {
            location: Location::Wsl { distro: "Ubuntu".into() },
            home: location::wsl_unc("/home/user", "Ubuntu").unwrap().into(),
            cwd: None,
            claude_config: None,
            codex_home: None,
        };
        let config = paths.home.join(".hisyocode/mcp-config/claude.fixture.json");
        let linux = "/home/user/.hisyocode/mcp-config/claude.fixture.json";
        assert_eq!(paths.cli_path(&config), linux);
        assert_eq!(
            paths.host_path(linux).unwrap(),
            PathBuf::from(r"\\wsl.localhost\Ubuntu\home\user\.hisyocode\mcp-config\claude.fixture.json"),
        );
    }

    #[test]
    fn endpoint_token_includes_the_mcp_caller_only_during_launch() {
        let home = tempfile::tempdir().unwrap();
        let cwd = fixture(home.path());
        set_hisyocode_endpoint(Some(Endpoint {
            url: "http://127.0.0.1:17475/mcp".into(),
            supervised_token: "hym_fixture".into(),
            full_token: "hym_full_fixture".into(),
        }));
        let params = StartParams {
            side_session: false, account_profile: None, cwd, additional_folders: Vec::new(),
            model: None, permission_mode: PermissionMode::Supervised, initial_prompt: None,
            resume_native_id: None, service_tier: None, fork_from_native_id: None,
            effort: None, location: Location::Native,
        };
        assert_eq!(with_mcp_caller("k1", || agent_endpoint(&params).unwrap().token), "hym_fixture.k1");
        assert_eq!(agent_endpoint(&params).unwrap().token, "hym_fixture");
        set_hisyocode_endpoint(None);
    }

    #[test]
    fn started_agents_receive_hisyocode_mcp_server() {
        let home = tempfile::tempdir().unwrap();
        let cwd = fixture(home.path());
        let endpoint = Endpoint {
            url: "http://127.0.0.1:17475/mcp".into(),
            supervised_token: "hym_fixture".into(),
            full_token: "hym_full_fixture".into(),
        };
        set_hisyocode_endpoint(Some(endpoint.clone()));
        let mut params = StartParams {
            side_session: false,
            account_profile: None,
            cwd: cwd.clone(),
            additional_folders: Vec::new(),
            model: None,
            permission_mode: PermissionMode::Supervised,
            initial_prompt: None,
            resume_native_id: None,
            service_tier: None,
            fork_from_native_id: None,
            effort: None,
            location: Location::Native,
        };
        let config_of = |launch: &ClaudeLaunch| {
            let at = launch.args.iter().position(|arg| arg == "--mcp-config").unwrap();
            read_json(Path::new(&launch.args[at + 1]))
        };

        // No servers turned off: only hisyocode's config is added.
        for side_session in [false, true] {
            for permission in [PermissionMode::Supervised, PermissionMode::AutoEdits,
                PermissionMode::AutoReview, PermissionMode::Auto, PermissionMode::FullAccess] {
                let expected = if side_session && permission != PermissionMode::Supervised {
                    "hym_full_fixture"
                } else {
                    "hym_fixture"
                };
                params.side_session = side_session;
                params.permission_mode = permission;
                let own = agent_endpoint(&params).unwrap();
                assert_eq!(own.token, expected);
                let launch = claude_launch(home.path(), &params.location, &cwd, None, Some(&own)).unwrap();
                let config = config_of(&launch);
                assert_eq!(config["mcpServers"]["hisyocode"]["url"], endpoint.url);
                assert_eq!(config["mcpServers"]["hisyocode"]["headers"]["Authorization"], format!("Bearer {expected}"));
                assert!(!launch.args.iter().any(|arg| arg == "--strict-mcp-config"));
                assert!(!launch.args.iter().any(|arg| arg.contains(expected)));
            }
        }
        let own = agent_endpoint(&params).unwrap();

        // Strict mode keeps hisyocode next to the selected servers.
        let mut prefs = crate::ui_prefs::UiPrefs::default();
        prefs.mcp.set_enabled(Provider::Claude, server(Source::User, "personal"), false);
        crate::ui_prefs::save(home.path(), &prefs).unwrap();
        let launch = claude_launch(home.path(), &Location::Native, &cwd, None, Some(&own)).unwrap();
        assert_eq!(launch.args.iter().filter(|arg| *arg == "--mcp-config").count(), 1);
        let config = config_of(&launch);
        assert!(config["mcpServers"]["hisyocode"].is_object());
        assert!(config["mcpServers"]["personal"].is_null());

        let args = codex_args(home.path(), &Location::Native, &cwd, None, Some(&own)).unwrap();
        assert_eq!(args, [
            "-c", r#"mcp_servers.hisyocode.url="http://127.0.0.1:17475/mcp""#,
            "-c", r#"mcp_servers.hisyocode.bearer_token_env_var="HISYOCODE_MCP_TOKEN""#,
        ]);

        let rows = session_servers(home.path(), &Location::Native, Some(&cwd), Provider::Codex).unwrap();
        assert_eq!(rows[0].server.source, Source::Hisyocode);

        params.location = Location::Wsl { distro: "fixture".into() };
        WSL_MIRRORED.set(Some(false));
        assert!(agent_endpoint(&params).is_none());
        WSL_MIRRORED.set(Some(true));
        let own = agent_endpoint(&params).unwrap();
        assert_eq!(own.token, endpoint.full_token);
        assert_eq!(codex_args(home.path(), &params.location, &cwd, None, Some(&own)).unwrap(), args);
        WSL_MIRRORED.set(None);
        set_hisyocode_endpoint(None);
        params.location = Location::Native;
        let own = agent_endpoint(&params);
        assert!(codex_args(home.path(), &params.location, &cwd, None, own.as_ref()).unwrap().is_empty());
    }

    #[test]
    fn strict_claude_config_keeps_enabled_definitions_private() {
        let home = tempfile::tempdir().unwrap();
        let cwd = fixture(home.path());
        let mut prefs = crate::ui_prefs::UiPrefs::default();
        for selected in [
            server(Source::User, "personal"),
            server(Source::Project, "project"),
            server(Source::Plugin, "plugin:fixture-plugin:inline"),
        ] {
            prefs.mcp.set_enabled(Provider::Claude, selected, false);
        }
        crate::ui_prefs::save(home.path(), &prefs).unwrap();

        let launch = claude_launch(home.path(), &Location::Native, &cwd, None, None).unwrap();
        let path = launch.config.as_deref().unwrap();
        assert_eq!(&launch.args[..2], ["--strict-mcp-config", "--mcp-config"]);
        assert_eq!(Path::new(&launch.args[2]), path);
        assert!(path.starts_with(home.path().join(".hisyocode/mcp-config")));
        let generated = read_json(path);
        let definitions = generated["mcpServers"].as_object().unwrap();
        assert_eq!(
            definitions
                .keys()
                .map(String::as_str)
                .collect::<BTreeSet<_>>(),
            [
                "local",
                "plugin:fixture-plugin:additional",
                "plugin:fixture-plugin:manifest",
                "same",
            ]
            .into_iter()
            .collect()
        );
        assert_eq!(definitions["same"]["command"], "project");
        let plugin_root = home.path().join("fixture-plugin");
        let manifest = &definitions["plugin:fixture-plugin:manifest"];
        assert_eq!(
            manifest["command"],
            format!("{}/server", plugin_root.display())
        );
        assert_eq!(
            manifest["env"]["CLAUDE_PLUGIN_ROOT"],
            plugin_root.to_string_lossy().as_ref()
        );

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            assert_eq!(
                fs::metadata(path).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
        let path = path.to_owned();
        drop(launch);
        assert!(!path.exists());
    }

    #[test]
    fn named_claude_forwards_only_enabled_mcp_registered_in_current_folder() {
        let home = tempfile::tempdir().unwrap();
        let root = home.path();
        let project = root.join("project");
        let other = root.join("other");
        let profile = root.join("profile");
        for dir in [&project, &other, &profile] {
            fs::create_dir_all(dir).unwrap();
        }
        let slack = json!({"type":"http","url":"https://slack.example/mcp","oauth":{"clientId":"fixture"}});
        write(&project.join(".mcp.json"), json!({
            "mcpServers": {"unapproved": {"command":"never-start"}}
        }));
        write(&profile.join(".claude.json"), json!({
            "mcpServers": {"user": {"command":"user-only"}},
            "projects": {
                (project.to_string_lossy()): {
                    "mcpServers": {
                        "slack": slack,
                        "off": {"command":"disabled"},
                        "rejected": {"command":"rejected"}
                    },
                    "disabledMcpServers": ["rejected"]
                },
                (other.to_string_lossy()): {"mcpServers": {"other": {"command":"other"}}}
            }
        }));
        let mut prefs = crate::ui_prefs::UiPrefs::default();
        prefs.mcp.set_enabled(Provider::Claude, server(Source::Project, "off"), false);
        crate::ui_prefs::save(root, &prefs).unwrap();

        let launch = claude_launch(root, &Location::Native, &project, Some(&profile), None).unwrap();
        assert_eq!(launch.args[0], "--mcp-config");
        assert!(!launch.args.iter().any(|s| s == "--strict-mcp-config"));
        let cfg = launch.config.as_deref().unwrap();
        assert_eq!(read_json(cfg), json!({"mcpServers": {"slack": slack}}));
        assert_eq!(launch.args[2], "--settings");
        assert_eq!(serde_json::from_str::<Value>(&launch.args[3]).unwrap(),
            json!({"deniedMcpServers": [{"serverName":"off"}]}));

        let launch = claude_launch(root, &Location::Native, &other, Some(&profile), None).unwrap();
        assert_eq!(read_json(launch.config.as_deref().unwrap()),
            json!({"mcpServers":{"other":{"command":"other"}}}));
        let different_profile = root.join("different-profile");
        let launch = claude_launch(root, &Location::Native, &project, Some(&different_profile), None).unwrap();
        assert!(launch.config.is_none());
    }

    #[test]
    fn claude_launch_matrix_preserves_connector_and_local_choices() {
        let home = tempfile::tempdir().unwrap();
        let cwd = fixture(home.path());
        let local = server(Source::User, "personal");
        let connector = server(Source::ClaudeAi, "claude.ai Fixture");
        for connectors_on in [false, true] {
            for local_on in [false, true] {
                for connector_on in [false, true] {
                    let mut prefs = crate::ui_prefs::UiPrefs::default();
                    prefs.mcp.claude_ai = connectors_on;
                    prefs
                        .mcp
                        .set_enabled(Provider::Claude, local.clone(), local_on);
                    prefs
                        .mcp
                        .set_enabled(Provider::Claude, connector.clone(), connector_on);
                    crate::ui_prefs::save(home.path(), &prefs).unwrap();
                    let launch = claude_launch(home.path(), &Location::Native, &cwd, None, None).unwrap();
                    assert_eq!(
                        launch.env,
                        if connectors_on {
                            vec![]
                        } else {
                            vec![(CLAUDE_CONNECTORS.into(), "false".into())]
                        }
                    );
                    if !connectors_on && !local_on {
                        assert_eq!(launch.args[0], "--strict-mcp-config");
                        assert!(launch.config.is_some());
                    } else if connectors_on && !(local_on && connector_on) {
                        assert_eq!(launch.args[0], "--settings");
                        assert!(launch.config.is_none());
                        let args: Value = serde_json::from_str(&launch.args[1]).unwrap();
                        let denied: BTreeSet<_> = args["deniedMcpServers"]
                            .as_array()
                            .unwrap()
                            .iter()
                            .map(|rule| rule["serverName"].as_str().unwrap())
                            .collect();
                        assert_eq!(
                            denied,
                            [
                                (!local_on).then_some(local.name.as_str()),
                                (!connector_on).then_some(connector.name.as_str())
                            ]
                            .into_iter()
                            .flatten()
                            .collect()
                        );
                    } else {
                        assert!(launch.args.is_empty());
                        assert!(launch.config.is_none());
                    }
                }
            }
        }
    }

    #[test]
    fn codex_plugin_switch_disables_just_that_plugins_server_on_launch() {
        let home = tempfile::tempdir().unwrap();
        let root = home.path();
        let plugin = server(Source::Plugin, "plugin:example@fixture:docs.server");
        let mut prefs = crate::ui_prefs::load(root);
        prefs.mcp.set_enabled(Provider::Codex, plugin.clone(), false);
        crate::ui_prefs::save(root, &prefs).unwrap();

        let rows = session_servers(root, &Location::Native, None, Provider::Codex).unwrap();
        assert!(rows.iter().any(|row| row.server == plugin && row.state == State::Off));
        assert_eq!(plugin.display_name(Provider::Codex), "docs.server");
        let args = codex_args(root, &Location::Native, root, None, None).unwrap();
        assert_eq!(args[0], "-c");
        let config: toml::Table = args[1].parse().unwrap();
        assert_eq!(config["plugins"]["example@fixture"]["mcp_servers"]["docs.server"]["enabled"].as_bool(), Some(false));
        assert!(config["plugins"]["example@fixture"].get("enabled").is_none());
    }

    #[test]
    fn mcp_preferences_round_trip_and_codex_disables_only_selected_config() {
        let home = tempfile::tempdir().unwrap();
        let cwd = fixture(home.path());
        let mut prefs: crate::ui_prefs::UiPrefs = serde_json::from_str("{}").unwrap();
        let personal = server(Source::User, "personal");
        assert!(!prefs.mcp.claude_ai);
        assert!(prefs.mcp.enabled(Provider::Claude, &personal));
        assert!(prefs.mcp.enabled(Provider::Codex, &personal));
        assert!(codex_args(home.path(), &Location::Native, &cwd, None, None)
            .unwrap()
            .is_empty());
        prefs
            .mcp
            .set_enabled(Provider::Codex, personal.clone(), false);
        prefs
            .mcp
            .set_enabled(Provider::Codex, server(Source::Project, "missing"), false);
        prefs.mcp.claude_ai = true;
        crate::ui_prefs::save(home.path(), &prefs).unwrap();
        let mut loaded = crate::ui_prefs::load(home.path());
        assert_eq!(loaded, prefs);
        assert!(loaded.mcp.enabled(Provider::Claude, &personal));
        assert!(!loaded.mcp.enabled(Provider::Codex, &personal));
        let args = codex_args(home.path(), &Location::Native, &cwd, None, None).unwrap();
        assert_eq!(args[0], "-c");
        let overrides: toml::Table = args[1].parse().unwrap();
        assert_eq!(overrides["mcp_servers"].as_table().unwrap().len(), 1);
        assert_eq!(
            overrides["mcp_servers"]["personal"]["enabled"].as_bool(),
            Some(false)
        );
        loaded.mcp.set_enabled(Provider::Codex, personal, true);
        loaded
            .mcp
            .set_enabled(Provider::Codex, server(Source::Project, "project"), false);
        crate::ui_prefs::save(home.path(), &loaded).unwrap();
        assert!(!codex_args(home.path(), &Location::Native, &cwd, None, None)
            .unwrap()
            .is_empty());
        fs::write(home.path().join(".codex/config.toml"), "").unwrap();
        assert!(codex_args(home.path(), &Location::Native, &cwd, None, None)
            .unwrap()
            .is_empty());
    }
}
