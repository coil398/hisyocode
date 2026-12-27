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

pub mod managed;

pub(crate) const CLAUDE_CONNECTORS: &str = "ENABLE_CLAUDEAI_MCP_SERVERS";
/// Name under which hisyocode's own MCP server is handed to agents it starts.
pub const HISYOCODE_SERVER: &str = "hisyocode";
/// Approves project tools and provider discovery on hisyocode’s own MCP server.
pub(crate) fn is_preapproved_hisyocode_tool(server: &str, tool: &str) -> bool {
    let server_matches = server == HISYOCODE_SERVER
        || server.strip_prefix(HISYOCODE_SERVER).is_some_and(|suffix| {
            suffix.strip_prefix('_').is_some_and(|id| id.len() == 8 && id.bytes().all(|b| b.is_ascii_hexdigit()))
        });
    server_matches && matches!(
        tool,
        "hisyocode_project_memory_read"
            | "hisyocode_project_memory_save"
            | "hisyocode_project_status"
            | "hisyocode_project_task_start"
            | "hisyocode_project_task_send"
            | "hisyocode_project_task_close"
            | "hisyocode_providers_list"
    )
}
pub(crate) const HISYOCODE_TOKEN_ENV: &str = "HISYOCODE_MCP_TOKEN";
/// 起動したエージェントのキー。端末で使う `hisyocode` コマンドが、MCP と同じ呼び出し元を名乗るために読む。
pub(crate) const CALLER_ENV: &str = "HISYOCODE_MCP_CALLER";

/// hisyocode's own MCP endpoint, reachable from agents on this machine.
#[derive(Clone, Serialize, Deserialize)]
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
pub(crate) fn set_hisyocode_endpoint(endpoint: Option<Endpoint>) {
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

pub(crate) fn mcp_caller() -> Option<String> {
    MCP_CALLER.with(|caller| caller.borrow().clone())
}

pub(crate) fn agent_endpoint(params: &StartParams) -> Option<LaunchEndpoint> {
    let endpoint = hisyocode_endpoint(&params.location)?;
    let token = if params.side_session && params.permission_mode != PermissionMode::Supervised {
        endpoint.full_token
    } else {
        endpoint.supervised_token
    };
    let token = match mcp_caller() {
        Some(key) => format!("{token}.{key}"),
        None => token,
    };
    Some(LaunchEndpoint { url: endpoint.url, token })
}

fn hisyocode_definition(endpoint: &LaunchEndpoint) -> Value {
    json!({
        "type": "http",
        "url": endpoint.url,
        "headers": {"Authorization": format!("Bearer {}", endpoint.token)},
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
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

type WslUserPaths = (PathBuf, Option<PathBuf>, Option<PathBuf>);
type WslUserPathsEntry = std::sync::Arc<std::sync::Mutex<Option<(std::time::Instant, WslUserPaths)>>>;
type WslUserPathsCache = std::sync::Mutex<BTreeMap<String, WslUserPathsEntry>>;

const WSL_PATHS_TTL: std::time::Duration = std::time::Duration::from_secs(300);

fn cached_wsl_user_paths(
    distro: &str,
    probe: impl FnOnce() -> Result<WslUserPaths, AgentError>,
) -> Result<WslUserPaths, AgentError> {
    static CACHE: std::sync::OnceLock<WslUserPathsCache> = std::sync::OnceLock::new();
    cached_wsl_user_paths_in(CACHE.get_or_init(Default::default), distro, probe)
}

fn cached_wsl_user_paths_in(
    cache: &WslUserPathsCache,
    distro: &str,
    probe: impl FnOnce() -> Result<WslUserPaths, AgentError>,
) -> Result<WslUserPaths, AgentError> {
    let entry = cache
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .entry(distro.to_ascii_lowercase())
        .or_default()
        .clone();
    let mut cached = entry.lock().unwrap_or_else(|error| error.into_inner());
    if let Some((at, paths)) = cached.as_ref() {
        if at.elapsed() < WSL_PATHS_TTL {
            return Ok(paths.clone());
        }
    }
    match probe() {
        Ok(paths) => {
            *cached = Some((std::time::Instant::now(), paths.clone()));
            Ok(paths)
        }
        Err(error) => {
            *cached = None;
            Err(error)
        }
    }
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
            Location::Wsl { distro } => cached_wsl_user_paths(distro, || {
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
                Ok((home, claude, codex))
            })?,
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
        let Some(dir) = managed::project_path(self) else { return &Value::Null };
        let dir = self.cli_path(claude_project_root(&dir));
        global["projects"].get(dir.replace('\\', "/"))
            .or_else(|| global["projects"].get(dir))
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
                crate::session::session_hooks::system_directory(crate::session::session_hooks::Provider::Claude)
            }
            Location::Wsl { .. } => self.host_path("/etc/claude-code"),
        }
    }
}

fn claude_project_root(dir: &Path) -> &Path {
    dir.ancestors().find(|path| has_project_marker(path, ".git")).unwrap_or(dir)
}

fn has_project_marker(dir: &Path, marker: &str) -> bool {
    let path = dir.join(marker);
    path.exists() && (marker != ".git" || !path.is_dir() || path.join("HEAD").exists())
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

    /// `deniedMcpServers` は名前だけを見る。同じ名前で使うサーバーが残る分は拒否せず、
    /// Claude の優先順位で負ける分は `forwarded` に入れて `--mcp-config` で勝たせる。
    fn denied<'a>(
        &self, prefs: &Preferences, disabled: impl Iterator<Item = &'a Server>, own: bool,
        forwarded: &mut Map<String, Value>,
    ) -> BTreeSet<&'a str> {
        let mut kept = self.selected(prefs);
        let mut denied = BTreeSet::new();
        for server in disabled.filter(|server| !own || server.name != HISYOCODE_SERVER) {
            if !kept.contains_key(&server.name) {
                denied.insert(server.name.as_str());
            } else if server.source == Source::Project {
                forwarded.extend(kept.remove_entry(&server.name));
            }
        }
        denied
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

fn merge_codex_config(base: &mut toml::Table, layer: toml::Table) {
    for (key, value) in layer {
        match (base.get_mut(&key), value) {
            (Some(toml::Value::Table(base)), toml::Value::Table(layer)) => merge_codex_config(base, layer),
            (_, value) => { base.insert(key, value); }
        }
    }
}

#[derive(Default)]
struct CodexConfig {
    effective: toml::Table,
    inventory: BTreeSet<Server>,
    sources: BTreeMap<Server, Vec<PathBuf>>,
    winners: BTreeMap<String, Source>,
    readable: bool,
}

impl CodexConfig {
    fn servers(&self) -> Option<&toml::Table> {
        self.effective.get("mcp_servers")?.as_table()
    }

    fn add(&mut self, source: Source, path: &Path, config: toml::Table) {
        if let Some(definitions) = config.get("mcp_servers").and_then(toml::Value::as_table) {
            let canonical = crate::providers::codex_config_file::destination(path).ok();
            for name in definitions.keys() {
                let server = Server { source, name: name.clone() };
                self.inventory.insert(server.clone());
                self.winners.insert(name.clone(), source);
                if let Some(path) = &canonical {
                    self.sources.entry(server).or_default().push(path.clone());
                }
            }
        }
        merge_codex_config(&mut self.effective, config);
    }

    fn read(paths: &Paths) -> Self {
        let read = |path: &Path| -> Result<Option<toml::Table>, ()> {
            match fs::read_to_string(path) {
                Ok(raw) => raw.parse().map(Some).map_err(|_| ()),
                Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
                Err(_) => Err(()),
            }
        };
        let mut out = Self { readable: true, ..Default::default() };
        let directory = paths.codex_home.clone().unwrap_or_else(|| paths.home.join(".codex"));
        let user_path = directory.join("config.toml");
        let load = |out: &mut Self, source, path: &Path| {
            match read(path) {
                Ok(Some(config)) => out.add(source, path, config),
                Ok(None) => {}
                Err(()) => out.readable = false,
            }
        };
        let system = if cfg!(windows) && paths.location == Location::Native {
            std::env::var_os("ProgramData").map(|dir| PathBuf::from(dir).join("OpenAI/Codex"))
        } else {
            paths.host_path("/etc/codex")
        };
        if let Some(system) = &system {
            load(&mut out, Source::User, &system.join("config.toml"));
        }
        load(&mut out, Source::User, &user_path);
        let discovery = out.effective.clone();
        if let Some(cwd) = managed::project_path(paths) {
            let markers = discovery.get("project_root_markers").and_then(toml::Value::as_array);
            let root = cwd.ancestors().find(|dir| {
                markers.map_or_else(|| has_project_marker(dir, ".git"), |markers| {
                    markers.iter().filter_map(toml::Value::as_str).any(|marker| has_project_marker(dir, marker))
                })
            }).unwrap_or(&cwd);
            let projects = discovery.get("projects").and_then(toml::Value::as_table);
            let trust = |dir: &Path| {
                let raw = paths.cli_path(dir);
                let projects = projects?;
                projects.get(&raw).or_else(|| projects.get(&raw.replace('\\', "/")))?
                    .get("trust_level")?.as_str()
            };
            let repo = cwd.ancestors().find(|dir| has_project_marker(dir, ".git"));
            let dirs: Vec<_> = cwd.ancestors().take_while(|dir| *dir != root)
                .chain(std::iter::once(root)).collect();
            if trust(&cwd) != Some("untrusted") {
                for dir in dirs.into_iter().rev() {
                    if trust(dir).or_else(|| trust(root)).or_else(|| repo.and_then(trust)) != Some("trusted") {
                        continue;
                    }
                    let path = dir.join(".codex/config.toml");
                    if crate::providers::codex_config_file::destination(&path).ok()
                        != crate::providers::codex_config_file::destination(&user_path).ok()
                    {
                        load(&mut out, Source::Project, &path);
                    }
                }
            }
        }
        out
    }
}

fn codex_servers(paths: &Paths) -> Vec<Server> {
    CodexConfig::read(paths).inventory.into_iter().collect()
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
/// `account` is the named account the session runs with.
pub fn session_servers(
    home: &Path,
    location: &Location,
    cwd: Option<&Path>,
    provider: Provider,
    account: Option<&str>,
) -> Result<Vec<SessionServer>, String> {
    let _timer = crate::dlog::slow("mcp.session_servers");
    let mut paths = Paths::resolve(home, location, cwd).map_err(|error| error.to_string())?;
    let prefs = crate::ui_prefs::load(home).mcp;
    // 名前付きアカウントの起動と同じ設定フォルダと、アプリに登録した定義を読む。
    let id = match provider { Provider::Claude => "claude", Provider::Codex => "codex" };
    let profile = crate::providers::account_profiles::selected(home, location, id, account).map_err(|error| error.to_string())?;
    let added = if let Some(profile) = profile {
        match provider {
            Provider::Claude => paths.claude_config = Some(profile.host),
            Provider::Codex => paths.codex_home = Some(profile.host),
        }
        let entries = managed::read(home).unwrap_or_default();
        managed::profile_definitions(&paths, provider, &entries, &Preferences::default())
    } else {
        Vec::new()
    };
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
            let mut sources = ClaudeSources::read(&paths);
            for (server, definition) in added {
                if !sources.definitions.keys().any(|known| known.name == server.name) {
                    sources.definitions.insert(server, definition);
                }
            }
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
                let state = if state(server) == State::Off {
                    State::Off
                } else if !seen.insert(server.name.clone()) {
                    State::Shadowed
                } else if sources.rejected.contains(&server.name) {
                    State::Disabled
                } else {
                    State::On
                };
                out.push(SessionServer { server: server.clone(), state, transport, target });
            }
            for server in &sources.connectors {
                let state = if prefs.claude_ai { state(server) } else { State::ConnectorsOff };
                out.push(SessionServer { server: server.clone(), state, transport: None, target: None });
            }
        }
        Provider::Codex => {
            let mut config = CodexConfig::read(&paths);
            for (server, _) in added {
                if !config.inventory.iter().any(|known| known.name == server.name) {
                    config.inventory.insert(server);
                }
            }
            let plugins = prefs.codex_off.iter().filter(|server| server.codex_plugin().is_some()).cloned();
            for server in config.inventory.iter().cloned().chain(plugins) {
                let state = if config.winners.get(&server.name).is_some_and(|source| *source != server.source) {
                    State::Shadowed
                } else if config.servers().and_then(|defs| defs.get(&server.name))
                    .and_then(|def| def.get("enabled")).and_then(toml::Value::as_bool) == Some(false)
                {
                    State::Disabled
                } else {
                    state(&server)
                };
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
    let managed_entries = managed::read(home).unwrap_or_else(|_| {
        crate::dlog::err("mcp.credentials", "store unreadable");
        Vec::new()
    });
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
        // Forward only servers explicitly registered for this project.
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
        for (server, definition) in managed::profile_definitions(&paths, Provider::Claude, &managed_entries, &prefs) {
            if config["mcpServers"].get(&server.name).is_none() && project["mcpServers"].get(&server.name).is_none() {
                selected.insert(server.name, definition);
            }
        }
        let sources = ClaudeSources::read(&paths);
        let mut effective = sources.selected(&prefs);
        effective.extend(selected.clone());
        launch.env.extend(managed::credentials_for(home, &paths, Provider::Claude, &managed_entries, &effective, None));
        // Preserve native filtering of explicitly disabled servers even when
        // the named profile has no local MCP definitions.
        let disabled = sources.definitions.keys()
            .chain(sources.connectors.iter())
            .filter(|server| !prefs.enabled(Provider::Claude, server));
        let denied = sources.denied(&prefs, disabled, own.is_some(), &mut selected);
        add_config(&mut launch, &paths, selected, own)?;
        deny(&mut launch, denied);
        return Ok(launch);
    }
    if prefs.claude_off.is_empty() && managed_entries.is_empty() {
        if own.is_some() {
            let paths = Paths::resolve(home, location, None)?;
            add_config(&mut launch, &paths, Map::new(), own)?;
        }
        return Ok(launch);
    }
    let paths = Paths::resolve(home, location, Some(cwd))?;
    let sources = ClaudeSources::read(&paths);
    let mut selected = sources.selected(&prefs);
    launch.env.extend(managed::credentials_for(home, &paths, Provider::Claude, &managed_entries, &selected, None));
    if prefs.claude_off.is_empty()
        || (!prefs.claude_ai
            && prefs.claude_off.iter().all(|server| server.source == Source::ClaudeAi))
    {
        add_config(&mut launch, &paths, Map::new(), own)?;
        return Ok(launch);
    }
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
        .collect();
    if disabled.is_empty() {
        add_config(&mut launch, &paths, Map::new(), own)?;
        return Ok(launch);
    }
    // Strict mode also removes live account connectors. Let Claude resolve and
    // authenticate those itself, and retain plugin-managed secrets and policy.
    let native_filter = prefs.claude_ai
        || sources.native_filter
        || selected
            .values()
            .any(|def| def.to_string().contains("${user_config."));
    if native_filter {
        let mut forwarded = Map::new();
        let denied = sources.denied(&prefs, disabled.into_iter(), own.is_some(), &mut forwarded);
        deny(&mut launch, denied);
        add_config(&mut launch, &paths, forwarded, own)?;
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

fn deny(launch: &mut ClaudeLaunch, names: BTreeSet<&str>) {
    if names.is_empty() { return }
    let rules: Vec<_> = names.into_iter().map(|name| json!({"serverName": name})).collect();
    launch.args.extend(["--settings".into(), json!({"deniedMcpServers": rules}).to_string()]);
}

/// Adds servers and hisyocode's own one alongside the agent's own MCP configuration.
fn add_config(
    launch: &mut ClaudeLaunch,
    paths: &Paths,
    mut servers: Map<String, Value>,
    own: Option<&LaunchEndpoint>,
) -> Result<(), AgentError> {
    if let Some(endpoint) = own {
        servers.insert(HISYOCODE_SERVER.into(), hisyocode_definition(endpoint));
    }
    if servers.is_empty() { return Ok(()) }
    let bytes = serde_json::to_vec(&json!({"mcpServers": servers})).map_err(launch_error)?;
    let config = private_config(paths, &bytes).map_err(launch_error)?;
    launch.args.extend(["--mcp-config".into(), paths.cli_path(&config)]);
    launch.config = Some(config);
    Ok(())
}

pub(crate) fn codex_launch(
    home: &Path,
    location: &Location,
    cwd: &Path,
    profile_home: Option<&Path>,
    endpoint: Option<&LaunchEndpoint>,
) -> Result<(Vec<String>, Vec<(String, String)>), AgentError> {
    let prefs = crate::ui_prefs::load(home).mcp;
    // Dotted keys add hisyocode without replacing the user's own server table.
    let mut own: Vec<String> = endpoint.into_iter().flat_map(|endpoint| [
        "-c".to_owned(),
        format!("mcp_servers.{HISYOCODE_SERVER}.url={}", toml::Value::String(endpoint.url.clone())),
        "-c".to_owned(),
        format!("mcp_servers.{HISYOCODE_SERVER}.bearer_token_env_var={}", toml::Value::String(HISYOCODE_TOKEN_ENV.into())),
        // 同じ名前のユーザー定義をオフにしていても、こちらは使う。
        "-c".to_owned(),
        format!("mcp_servers.{HISYOCODE_SERVER}.enabled=true"),
    ]).collect();
    let entries = managed::read(home).unwrap_or_else(|_| {
        crate::dlog::err("mcp.credentials", "store unreadable");
        Vec::new()
    });
    if prefs.codex_off.is_empty() && profile_home.is_none() && entries.is_empty() {
        return Ok((own, Vec::new()));
    }
    let mut paths = Paths::resolve(home, location, Some(cwd))?;
    if let Some(profile_home) = profile_home { paths.codex_home = Some(profile_home.into()); }
    let mut config = CodexConfig::read(&paths);
    let inventory = std::mem::take(&mut config.inventory);
    if profile_home.is_some() {
        for (Server { name, .. }, definition) in managed::profile_definitions(&paths, Provider::Codex, &entries, &prefs) {
            if !inventory.iter().any(|server| server.name == name) {
                if let Ok(definition) = toml::Value::try_from(definition) {
                    own.extend(["-c".into(), format!("mcp_servers.{name}={definition}")]);
                    merge_codex_config(&mut config.effective, toml::Table::from_iter([
                        ("mcp_servers".into(), toml::Value::Table(toml::Table::from_iter([(name, definition)]))),
                    ]));
                }
            }
        }
    }
    let names: BTreeSet<_> = inventory.into_iter()
        .filter(|server| config.winners.get(&server.name) == Some(&server.source)
            && !prefs.enabled(Provider::Codex, server))
        .map(|server| server.name)
        .collect();
    let mut args = Vec::new();
    if !names.is_empty() {
        if let Some(servers) = config.effective.get_mut("mcp_servers").and_then(toml::Value::as_table_mut) {
            for name in &names {
                if let Some(definition) = servers.get_mut(name).and_then(toml::Value::as_table_mut) {
                    definition.insert("enabled".into(), toml::Value::Boolean(false));
                }
            }
        }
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
    let env = if config.readable {
        let definitions = config.servers().into_iter().flat_map(|servers| servers.iter())
            .filter_map(|(name, def)| Some((name.clone(), serde_json::to_value(def).ok()?))).collect();
        managed::credentials_for(home, &paths, Provider::Codex, &entries, &definitions, Some(&config))
    } else {
        Vec::new()
    };
    if !env.is_empty() {
        exclude_shell_credentials(&mut args, &config.effective, &env);
    }
    Ok((args, env))
}

fn exclude_shell_credentials(args: &mut Vec<String>, config: &toml::Table, env: &[(String, String)]) {
    let policy = config.get("shell_environment_policy").and_then(toml::Value::as_table);
    if let Some(filters) = policy.and_then(|policy| policy.get("filters")).and_then(toml::Value::as_table) {
        let mut filters = filters.clone();
        for (alias, _) in env {
            filters.retain(|pattern, _| !pattern.eq_ignore_ascii_case(alias));
            filters.insert(alias.clone(), toml::Value::String("exclude".into()));
        }
        args.extend(["-c".into(), format!("shell_environment_policy.filters={}", toml::Value::Table(filters))]);
    } else {
        let mut excludes = policy.and_then(|policy| policy.get("exclude"))
            .and_then(toml::Value::as_array).cloned().unwrap_or_default();
        for (alias, _) in env {
            let alias = toml::Value::String(alias.clone());
            if !excludes.contains(&alias) { excludes.push(alias); }
        }
        args.extend(["-c".into(), format!("shell_environment_policy.exclude={}", toml::Value::Array(excludes))]);
    }
}

#[cfg(test)]
fn codex_args(
    home: &Path, location: &Location, cwd: &Path, profile_home: Option<&Path>, endpoint: Option<&LaunchEndpoint>,
) -> Result<Vec<String>, AgentError> {
    codex_launch(home, location, cwd, profile_home, endpoint).map(|(args, _)| args)
}

fn launch_error(error: impl std::fmt::Display) -> AgentError {
    AgentError::Io {
        message: format!("MCP の起動設定を読み込めません（{error}）"),
    }
}

/// 前の常駐サーバーが消せずに終わった設定ファイルを片付ける。中には接続のトークンが入っている。
/// 動いているプロセスが作ったものは残す。
pub fn remove_stale_configs(home: &Path) {
    let Ok(dir) = fs::read_dir(home.join(".hisyocode/mcp-config")) else { return };
    for entry in dir.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str().and_then(|name| name.strip_prefix("claude-")) else { continue };
        let owner = name.split_once('-').and_then(|(pid, _)| pid.parse().ok());
        if owner.is_none_or(|pid| crate::sys::pid_state(pid) == crate::sys::PidState::Dead) {
            if let Err(error) = fs::remove_file(entry.path()) {
                crate::dlog::err("mcp.config.cleanup", &error.to_string());
            }
        }
    }
}

fn private_config(paths: &Paths, bytes: &[u8]) -> io::Result<tempfile::TempPath> {
    let dir = paths.home.join(".hisyocode/mcp-config");
    if let Location::Wsl { distro } = &paths.location {
        let mut file = wsl_mcp_tempfile(distro, &paths.cli_path(&dir))?;
        file.write_all(bytes)?;
        return Ok(file.into_temp_path());
    }
    fs::create_dir_all(&dir)?;
    let mut file = tempfile::Builder::new()
        .prefix(&format!("claude-{}-", std::process::id()))
        .suffix(".json")
        .tempfile_in(dir)?;
    #[cfg(windows)]
    restrict_windows_file(file.path())?;
    file.write_all(bytes)?;
    Ok(file.into_temp_path())
}

pub(crate) fn wsl_mcp_tempfile(distro: &str, linux_dir: &str) -> io::Result<tempfile::NamedTempFile> {
    // Create the file on Linux so that the mode is set before writing over UNC.
    let args = [
        "-d", distro, "--exec", "bash", "-c",
        r#"umask 077; mkdir -p -- "$1" && mktemp --suffix=.json -- "$1/mcp.XXXXXXXXXX""#,
        "mcp-config", linux_dir,
    ].map(str::to_owned);
    let stdout = location::capture_wsl(&args).map_err(io::Error::other)?;
    let name = location::decode_wsl_text(&stdout);
    let path = location::wsl_unc(name.trim(), distro).map_err(io::Error::other)?;
    let temp = tempfile::TempPath::try_from_path(path)?;
    let file = fs::OpenOptions::new().write(true).open(&temp)?;
    Ok(tempfile::NamedTempFile::from_parts(file, temp))
}

#[cfg(windows)]
pub(crate) fn restrict_windows_file(path: &Path) -> io::Result<()> {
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
mod tests;

#[cfg(test)]
mod wsl_paths_cache_tests {
    use super::*;

    #[test]
    fn caches_wsl_user_paths_success_only_and_expires_after_ttl() {
        let cache = WslUserPathsCache::default();
        let expected = (
            PathBuf::from(r"\\wsl.localhost\Ubuntu\home\me"),
            Some(PathBuf::from(r"\\wsl.localhost\Ubuntu\home\me\.claude")),
            None,
        );
        // Failures are never negative-cached.
        assert!(cached_wsl_user_paths_in(&cache, "Ubuntu", || Err(launch_error("timeout"))).is_err());
        let calls = std::cell::Cell::new(0);
        let got = cached_wsl_user_paths_in(&cache, "Ubuntu", || {
            calls.set(calls.get() + 1);
            Ok(expected.clone())
        })
        .unwrap();
        assert_eq!(got, expected);
        assert_eq!(
            cached_wsl_user_paths_in(&cache, "ubuntu", || panic!("cached WSL paths hit")).unwrap(),
            expected,
        );
        assert_eq!(calls.get(), 1);

        // Expired success retries; a failure clears instead of caching the error.
        let entry = cache.lock().unwrap().get("ubuntu").unwrap().clone();
        entry.lock().unwrap().as_mut().unwrap().0 -= WSL_PATHS_TTL;
        assert!(cached_wsl_user_paths_in(&cache, "Ubuntu", || Err(launch_error("transient"))).is_err());
        let got = cached_wsl_user_paths_in(&cache, "Ubuntu", || {
            calls.set(calls.get() + 1);
            Ok(expected.clone())
        })
        .unwrap();
        assert_eq!(got, expected);
        assert_eq!(calls.get(), 2);
    }
}
