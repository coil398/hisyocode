//! User-managed MCP servers and credentials. Provider files contain references only.

use std::{
    collections::{BTreeMap, BTreeSet},
    fs, io,
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use super::{Paths, Preferences, Provider, Source, claude_project_root};
use crate::{agent::location::Location, codex_config_file};

#[path = "mcp_managed_oauth.rs"]
mod oauth;

pub use oauth::CALLBACK;

pub const LOAD_ERROR: &str = "MCP 設定を読み込めませんでした";
pub const SAVE_ERROR: &str = "MCP 設定を保存できませんでした";
pub const INVALID: &str = "MCP の名前、接続先、または入力形式を確認してください";
pub const EXISTS: &str = "同じ名前の MCP サーバーがすでにあります";
pub const MISSING: &str = "MCP サーバーが見つかりませんでした";
pub const PROJECT: &str = "MCP を追加するフォルダを開いてください";
pub(crate) const ENV_PREFIX: &str = "HISYOCODE_MCP_CREDENTIAL_";

type Result<T> = std::result::Result<T, &'static str>;

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Transport {
    Stdio { command: String, args: Vec<String> },
    Http { url: String, oauth: OAuthSettings },
}

#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct OAuthSettings {
    pub client_id: String,
    pub authorization_endpoint: String,
    pub token_endpoint: String,
    pub scope: String,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Server {
    pub name: String,
    pub project: Option<PathBuf>,
    pub claude: bool,
    pub codex: bool,
    pub transport: Transport,
}

impl Server {
    pub fn enabled(&self, provider: Provider) -> bool {
        match provider {
            Provider::Claude => self.claude,
            Provider::Codex => self.codex,
        }
    }

    fn validate(&self) -> Result<()> {
        let nonempty = |s: &str| !s.trim().is_empty() && !s.contains('\0');
        if !nonempty(&self.name)
            || !self.name.bytes().all(|b| b.is_ascii_alphanumeric() || b"_-".contains(&b))
            || self.name == super::HISYOCODE_SERVER
        {
            return Err(INVALID);
        }
        match &self.transport {
            Transport::Stdio { command, args } if nonempty(command) && args.iter().all(|s| !s.contains('\0')) => Ok(()),
            Transport::Http { url, oauth: settings } => {
                oauth::resource_url(url).map_err(|_| INVALID)?;
                if settings != &OAuthSettings::default() {
                    oauth::endpoint(url).map_err(|_| INVALID)?;
                }
                for endpoint in [&settings.authorization_endpoint, &settings.token_endpoint] {
                    if !endpoint.is_empty() {
                        oauth::endpoint(endpoint).map_err(|_| INVALID)?;
                    }
                }
                Ok(())
            }
            _ => Err(INVALID),
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum AuthState {
    Unauthenticated,
    Authenticated,
    Expired,
}

#[derive(Clone)]
pub struct Summary {
    pub id: String,
    pub server: Server,
    pub secret_keys: BTreeSet<String>,
    pub auth: AuthState,
}

#[derive(Default)]
pub struct SecretEdits {
    pub remove: BTreeSet<String>,
    pub set: BTreeMap<String, String>,
}

impl std::fmt::Debug for SecretEdits {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SecretEdits")
            .field("remove_count", &self.remove.len())
            .field("set_count", &self.set.len())
            .finish()
    }
}

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct Entry {
    id: String,
    location: Location,
    server: Server,
    #[serde(default)]
    targets: BTreeMap<Provider, PathBuf>,
    #[serde(skip)]
    credentials: Credentials,
}

#[derive(Clone, Default, Serialize, Deserialize)]
struct Credentials {
    secrets: BTreeMap<String, String>,
    auth: Option<oauth::Token>,
    #[serde(default)]
    auth_attempt: Option<String>,
}

impl Entry {
    fn selection(&self) -> super::Server {
        let source = if self.server.project.is_some() { Source::Project } else { Source::User };
        super::Server { name: self.server.name.clone(), source }
    }

    fn summary(&self) -> Summary {
        Summary {
            id: self.id.clone(),
            server: self.server.clone(),
            secret_keys: self.credentials.secrets.keys().cloned().collect(),
            auth: match &self.credentials.auth {
                None => AuthState::Unauthenticated,
                Some(token) if token.expired() => AuthState::Expired,
                Some(_) => AuthState::Authenticated,
            },
        }
    }

    fn validate_secrets(&self) -> Result<()> {
        if let Transport::Http { url, .. } = &self.server.transport {
            if !self.credentials.secrets.is_empty() || self.credentials.auth.is_some() {
                oauth::endpoint(url).map_err(|_| INVALID)?;
            }
        }
        for (key, value) in &self.credentials.secrets {
            let valid = match &self.server.transport {
                Transport::Stdio { .. } => valid_env_key(key),
                Transport::Http { .. } => reqwest::header::HeaderName::from_bytes(key.as_bytes()).is_ok()
                    && reqwest::header::HeaderValue::from_str(value).is_ok(),
            };
            if !valid || value.contains('\0') {
                return Err(INVALID);
            }
        }
        Ok(())
    }

    fn alias(&self, key: &str) -> String {
        let suffix: String = key.bytes().map(|byte| format!("{byte:02X}")).collect();
        format!("{ENV_PREFIX}{}_{suffix}", self.id)
    }

    fn oauth_alias(&self) -> String {
        format!("{ENV_PREFIX}{}_OAUTH", self.id)
    }

    fn headers(&self) -> BTreeMap<String, String> {
        let mut headers: BTreeMap<_, _> = self.credentials.secrets.keys().map(|key| (key.clone(), self.alias(key))).collect();
        if self.credentials.auth.is_some() {
            headers.retain(|key, _| !key.eq_ignore_ascii_case("authorization"));
            headers.insert("Authorization".into(), self.oauth_alias());
        }
        headers
    }

    fn definition(&self, provider: Provider) -> Result<Value> {
        let def = match (&self.server.transport, provider) {
            (Transport::Http { url, .. }, Provider::Claude) => {
                let headers: BTreeMap<_, _> = self.headers().into_iter()
                    .map(|(key, alias)| (key, format!("${{{alias}:-}}"))).collect();
                json!({"type":"http","url":url,"headers":headers})
            }
            (Transport::Http { url, .. }, Provider::Codex) => {
                json!({"url":url,"env_http_headers":self.headers(),"enabled":true})
            }
            (Transport::Stdio { command, args }, Provider::Claude) => {
                let env: BTreeMap<_, _> = self.credentials.secrets.keys()
                    .map(|key| (key, format!("${{{}:-}}", self.alias(key)))).collect();
                json!({"type":"stdio","command":command,"args":args,"env":env})
            }
            (Transport::Stdio { command, args }, Provider::Codex) if self.credentials.secrets.is_empty() => {
                json!({"command":command,"args":args,"enabled":true})
            }
            (Transport::Stdio { command, args }, Provider::Codex) => {
                let vars: BTreeMap<_, _> = self.credentials.secrets.keys().map(|key| (key, self.alias(key))).collect();
                let (program, mut argv) = if cfg!(windows) && self.location == Location::Native {
                    let exe = std::env::current_exe().map_err(|_| SAVE_ERROR)?;
                    (exe.to_string_lossy().into_owned(), vec![
                        "mcp-stdio".to_owned(), vars.len().to_string(),
                    ])
                } else {
                    let mut script = String::new();
                    for (key, alias) in &vars {
                        script.push_str(&format!("export {key}=\"${alias}\"; unset {alias}; "));
                    }
                    script.push_str("exec \"$@\"");
                    ("/bin/sh".into(), vec!["-c".into(), script, "hisyocode-mcp".into()])
                };
                if cfg!(windows) && self.location == Location::Native {
                    for (key, alias) in &vars {
                        argv.extend([(*key).clone(), alias.clone()]);
                    }
                }
                argv.push(command.clone());
                argv.extend(args.iter().cloned());
                json!({"command":program,"args":argv,"env_vars":vars.values().collect::<Vec<_>>(),"enabled":true})
            }
        };
        Ok(def)
    }
}

fn valid_env_key(key: &str) -> bool {
    let mut bytes = key.bytes();
    bytes.next().is_some_and(|byte| byte.is_ascii_alphabetic() || byte == b'_')
        && bytes.all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
        && !key.starts_with(ENV_PREFIX)
}

/// The Windows stdio adapter forwards just this server's environment under the configured names.
pub(crate) fn stdio(args: &[String]) -> i32 {
    let Some(count) = args.first().and_then(|value| value.parse::<usize>().ok()) else { return 2 };
    let Some(index) = count.checked_mul(2).and_then(|count| count.checked_add(1)) else { return 2 };
    let Some(program) = args.get(index) else { return 2 };
    #[cfg(windows)]
    let Some(program) = crate::provider_login::windows_stdio_program(program) else { return 1 };
    let mut command = crate::sys::cmd(program);
    command.args(&args[index + 1..]);
    for pair in args[1..index].chunks_exact(2) {
        if !valid_env_key(&pair[0]) || !pair[1].starts_with(ENV_PREFIX) {
            return 2;
        }
        if let Some(value) = std::env::var_os(&pair[1]) {
            command.env(&pair[0], value).env_remove(&pair[1]);
        }
    }
    command.status().ok().and_then(|status| status.code()).unwrap_or(1)
}

fn store_path(home: &Path) -> PathBuf {
    home.join(".hisyocode/mcp-secrets.json")
}

fn registry_path(home: &Path) -> PathBuf {
    home.join(".hisyocode/mcp-servers.json")
}

fn lease_file(home: &Path) -> Result<fs::File> {
    let dir = home.join(".hisyocode");
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(&dir).map_err(|_| SAVE_ERROR)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let private = fs::Permissions::from_mode(0o700);
        if fs::metadata(&dir).map_err(|_| SAVE_ERROR)?.permissions().mode() & 0o777 != 0o700 {
            fs::set_permissions(&dir, private).map_err(|_| SAVE_ERROR)?;
        }
        for path in [store_path(home), pending_path(home)] {
            if let Some(meta) = path.metadata().ok() {
                if meta.permissions().mode() & 0o777 != 0o600 {
                    fs::set_permissions(path, fs::Permissions::from_mode(0o600)).map_err(|_| SAVE_ERROR)?;
                }
            }
        }
    }
    fs::OpenOptions::new().read(true).write(true).create(true).truncate(false)
        .open(dir.join("mcp-secrets.lease")).map_err(|_| SAVE_ERROR)
}

fn lease(home: &Path) -> Result<fs::File> {
    let file = lease_file(home)?;
    file.lock().map_err(|_| SAVE_ERROR)?;
    Ok(file)
}

fn read_optional(path: &Path) -> io::Result<Option<Vec<u8>>> {
    match fs::read(path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

fn pending_path(home: &Path) -> PathBuf {
    home.join(".hisyocode/mcp-pending.json")
}

#[derive(Serialize, Deserialize)]
struct Pending {
    previous: Option<(Entry, Credentials)>,
    desired: Option<(Entry, Credentials)>,
}

pub(super) fn read(home: &Path) -> Result<Vec<Entry>> {
    if !registry_path(home).try_exists().map_err(|_| LOAD_ERROR)?
        && !pending_path(home).try_exists().map_err(|_| LOAD_ERROR)?
    {
        return Ok(Vec::new());
    }
    let _lease = lease(home).map_err(|_| LOAD_ERROR)?;
    read_locked(home)
}

fn read_locked(home: &Path) -> Result<Vec<Entry>> {
    let mut entries = read_committed(home)?;
    if let Some(bytes) = read_optional(&pending_path(home)).map_err(|_| LOAD_ERROR)? {
        let pending: Pending = serde_json::from_slice(&bytes).map_err(|_| LOAD_ERROR)?;
        let restore = |(mut entry, credentials): (Entry, Credentials)| {
            entry.credentials = credentials;
            entry
        };
        let old = pending.previous.map(restore);
        let new = pending.desired.map(restore);
        let id = old.as_ref().or(new.as_ref()).ok_or(LOAD_ERROR)?.id.as_str();
        entries.retain(|entry| entry.id != id);
        entries.extend(new.iter().cloned());
        write_changes(home, &entries, old.as_ref(), new.as_ref(), true)?;
        crate::dlog::kv("mcp.save.recover", &[("result", "completed")]);
    }
    Ok(entries)
}

fn read_committed(home: &Path) -> Result<Vec<Entry>> {
    let Some(bytes) = read_optional(&registry_path(home)).map_err(|_| LOAD_ERROR)? else {
        return Ok(Vec::new());
    };
    let mut entries: Vec<Entry> = serde_json::from_slice(&bytes).map_err(|_| LOAD_ERROR)?;
    let mut credentials: BTreeMap<String, Credentials> = read_optional(&store_path(home)).map_err(|_| LOAD_ERROR)?
        .map_or_else(|| Ok(BTreeMap::new()), |bytes| serde_json::from_slice(&bytes).map_err(|_| LOAD_ERROR))?;
    for entry in &mut entries {
        entry.credentials = credentials.remove(&entry.id).unwrap_or_default();
    }
    Ok(entries)
}

pub(super) fn project_path(paths: &Paths) -> Option<PathBuf> {
    paths.cwd.as_ref().map(|path| {
        let canonical = path.canonicalize().unwrap_or_else(|_| path.clone());
        #[cfg(windows)]
        {
            let raw = canonical.to_string_lossy();
            if let Some(tail) = raw.strip_prefix(r"\\?\UNC\") {
                return PathBuf::from(format!(r"\\{tail}"));
            }
            if let Some(tail) = raw.strip_prefix(r"\\?\") {
                return PathBuf::from(tail);
            }
        }
        canonical
    })
}

pub fn list(home: &Path, location: &Location, cwd: Option<&Path>) -> Result<Vec<Summary>> {
    let paths = Paths::resolve(home, location, cwd).map_err(|_| LOAD_ERROR)?;
    let project = project_path(&paths);
    Ok(read(home)?.iter()
        .filter(|entry| &entry.location == location
            && entry.server.project.as_deref().is_none_or(|scope| {
                project.as_deref().is_some_and(|cwd| scope == cwd
                    || (entry.server.claude && claude_project_root(scope) == claude_project_root(cwd)))
            }))
        .map(Entry::summary).collect())
}

/// Prepare every replacement before publishing files. A failed publish restores
/// the prior contents of files already replaced during this edit.
fn publish(
    home: &Path, files: BTreeMap<PathBuf, (Option<Vec<u8>>, Vec<u8>)>, pending: Option<Pending>,
) -> Result<()> {
    let mut prepared = Vec::new();
    for (path, (old, new)) in files {
        if old.as_deref() == Some(&new) {
            continue;
        }
        let stage = |bytes| codex_config_file::stage(&path, bytes).map_err(|_| SAVE_ERROR);
        let replacement = stage(&new)?;
        let rollback = old.as_deref().map(stage).transpose()?;
        prepared.push((path, replacement, rollback));
    }
    prepared.sort_by_key(|(path, _, _)| {
        if *path == store_path(home) { 2 } else { usize::from(*path == registry_path(home)) }
    });
    let path = pending_path(home);
    let recovering = pending.is_none();
    if let Some(pending) = pending {
        let bytes = serde_json::to_vec(&pending).map_err(|_| SAVE_ERROR)?;
        codex_config_file::replace(&path, &bytes).map_err(|_| SAVE_ERROR)?;
    }
    let mut published = Vec::new();
    for (destination, replacement, rollback) in prepared {
        published.push((destination.clone(), rollback));
        if codex_config_file::persist(&destination, replacement).is_err() {
            let mut rolled_back = true;
            for (path, backup) in published.into_iter().rev() {
                let result = match backup {
                    Some(backup) => codex_config_file::persist(&path, backup),
                    None => match fs::remove_file(&path) {
                        Ok(()) => codex_config_file::sync_parent(&path),
                        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
                        Err(error) => Err(error),
                    },
                };
                if let Err(error) = result {
                    rolled_back = false;
                    crate::dlog::kv("mcp.save.rollback", &[("kind", &format!("{:?}", error.kind()))]);
                }
            }
            if rolled_back && !recovering {
                fs::remove_file(&path).map_err(|_| SAVE_ERROR)?;
                codex_config_file::sync_parent(&path).map_err(|_| SAVE_ERROR)?;
            }
            return Err(SAVE_ERROR);
        }
    }
    fs::remove_file(&path).map_err(|_| SAVE_ERROR)?;
    codex_config_file::sync_parent(&path).map_err(|_| SAVE_ERROR)
}

#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
enum Key {
    Claude(Option<String>, String),
    Codex(String),
}

fn target(home: &Path, entry: &Entry, provider: Provider) -> Result<(PathBuf, Key)> {
    let project = &entry.server.project;
    let path = if let Some(path) = entry.targets.get(&provider) {
        path.clone()
    } else if let (Provider::Codex, Some(project)) = (provider, project) {
        project.join(".codex/config.toml")
    } else {
        let paths = Paths::resolve(home, &entry.location, None).map_err(|_| SAVE_ERROR)?;
        match provider {
            Provider::Claude => paths.claude_config.as_ref().unwrap_or(&paths.home).join(".claude.json"),
            Provider::Codex => paths.codex_home.unwrap_or_else(|| paths.home.join(".codex")).join("config.toml"),
        }
    };
    let resolved = codex_config_file::destination(&path).map_err(|_| SAVE_ERROR)?;
    if let (Provider::Codex, Some(project)) = (provider, project) {
        let root = project.canonicalize().map_err(|_| SAVE_ERROR)?;
        if !resolved.starts_with(root) {
            return Err(SAVE_ERROR);
        }
    }
    // A recorded target is already canonical. A new link at that path is not
    // permission to edit a different file.
    if entry.targets.contains_key(&provider) && resolved != path {
        return Err(SAVE_ERROR);
    }
    Ok((resolved, definition_key(entry, provider)))
}

fn definition_key(entry: &Entry, provider: Provider) -> Key {
    let name = entry.server.name.clone();
    match provider {
        Provider::Claude => Key::Claude(entry.server.project.as_deref().map(|dir| {
            let dir = claude_project_root(dir).to_string_lossy();
            crate::agent::location::unc_linux(&dir)
                .filter(|_| matches!(entry.location, Location::Wsl { .. }))
                .map_or_else(|| dir.replace('\\', "/"), |(_, linux)| linux)
        }), name),
        Provider::Codex => Key::Codex(name),
    }
}

fn json_table<'a>(table: &'a mut Map<String, Value>, key: &str) -> Result<&'a mut Map<String, Value>> {
    table.entry(key).or_insert_with(|| json!({})).as_object_mut().ok_or(SAVE_ERROR)
}

#[derive(Default)]
struct DefinitionEdit {
    old: Option<Value>,
    new: Option<Value>,
}

fn patch_document(old: Option<&[u8]>, edits: BTreeMap<Key, DefinitionEdit>, recovering: bool) -> Result<Vec<u8>> {
    if matches!(edits.keys().next(), Some(Key::Claude(..))) {
        let mut root: Map<String, Value> = old.map_or_else(|| Ok(Map::new()), serde_json::from_slice)
            .map_err(|_| SAVE_ERROR)?;
        for (key, edit) in edits {
            let Key::Claude(project, name) = key else { return Err(SAVE_ERROR) };
            let scope = match project {
                Some(project) => json_table(json_table(&mut root, "projects")?, &project)?,
                None => &mut root,
            };
            let servers = json_table(scope, "mcpServers")?;
            if let Some(current) = servers.get(&name).filter(|_| edit.old.is_none()) {
                if recovering && Some(current) == edit.new.as_ref() { continue }
                return Err(EXISTS);
            }
            if let Some(new) = edit.new {
                let server = json_table(servers, &name)?;
                let new = new.as_object().ok_or(SAVE_ERROR)?;
                if let Some(old) = edit.old.as_ref().and_then(Value::as_object) {
                    for (key, previous) in old {
                        if !new.contains_key(key) {
                            server.remove(key);
                        } else if let (Some(previous), Some(current)) =
                            (previous.as_object(), server.get_mut(key).and_then(Value::as_object_mut))
                        {
                            current.retain(|key, _| !previous.contains_key(key));
                        }
                    }
                }
                for (key, value) in new {
                    if let Some(values) = value.as_object() {
                        json_table(server, key)?.extend(values.clone());
                    } else {
                        server.insert(key.clone(), value.clone());
                    }
                }
            } else {
                servers.remove(&name);
            }
        }
        serde_json::to_vec_pretty(&root).map_err(|_| SAVE_ERROR)
    } else {
        let parse = |value| toml::Value::try_from(value).map_err(|_| SAVE_ERROR);
        let raw = std::str::from_utf8(old.unwrap_or_default()).map_err(|_| SAVE_ERROR)?;
        let mut root: toml::Table = raw.parse().map_err(|_| SAVE_ERROR)?;
        let mut touched = BTreeSet::new();
        let servers = root.entry("mcp_servers").or_insert_with(|| toml::Value::Table(toml::Table::new()))
            .as_table_mut().ok_or(SAVE_ERROR)?;
        for (key, edit) in edits {
            let Key::Codex(name) = key else { return Err(SAVE_ERROR) };
            if let Some(current) = servers.get(&name).filter(|_| edit.old.is_none()) {
                if recovering && Some(current) == edit.new.clone().map(parse).transpose()?.as_ref() { continue }
                return Err(EXISTS);
            }
            touched.insert(name.clone());
            if let Some(new) = edit.new {
                let new = parse(new)?;
                let new = new.as_table().ok_or(SAVE_ERROR)?;
                let server = servers.entry(name).or_insert_with(|| toml::Value::Table(toml::Table::new()))
                    .as_table_mut().ok_or(SAVE_ERROR)?;
                if let Some(old) = edit.old.map(parse).transpose()? {
                    for (key, previous) in old.as_table().ok_or(SAVE_ERROR)? {
                        if !new.contains_key(key) {
                            server.remove(key);
                        } else if let (Some(previous), Some(current)) =
                            (previous.as_table(), server.get_mut(key).and_then(toml::Value::as_table_mut))
                        {
                            current.retain(|key, _| !previous.contains_key(key));
                        }
                    }
                }
                for (key, value) in new {
                    if let Some(values) = value.as_table() {
                        server.entry(key).or_insert_with(|| toml::Value::Table(toml::Table::new()))
                            .as_table_mut().ok_or(SAVE_ERROR)?.extend(values.clone());
                    } else {
                        server.insert(key.clone(), value.clone());
                    }
                }
            } else {
                servers.remove(&name);
            }
        }
        patch_codex_sections(raw, servers, &touched)
    }
}

fn patch_codex_sections(raw: &str, servers: &toml::Table, touched: &BTreeSet<String>) -> Result<Vec<u8>> {
    let mut output = String::with_capacity(raw.len());
    let mut dropping = false;
    let mut offset = 0;
    for line in raw.split_inclusive('\n') {
        let trimmed = line.trim_start();
        let header = trimmed.starts_with('[').then(|| trimmed.parse::<toml::Table>())
            .and_then(std::result::Result::ok);
        if let Some(header) = header.filter(|_| raw[..offset].parse::<toml::Table>().is_ok()) {
            dropping = header.get("mcp_servers").and_then(toml::Value::as_table)
                .is_some_and(|table| table.keys().any(|name| touched.contains(name)));
        }
        if !dropping || ((trimmed.is_empty() || trimmed.starts_with('#'))
            && raw[..offset].parse::<toml::Table>().is_ok())
        {
            output.push_str(line);
        } else if let Some((at, _)) = line.match_indices('#').find(|(at, _)| {
            raw[..offset + at].parse::<toml::Table>().is_ok()
        }) {
            // Retain trailing comments on the removed declarations as standalone lines.
            output.push_str(&line[at..]);
        }
        offset += line.len();
    }
    let remaining: toml::Table = output.parse().map_err(|_| SAVE_ERROR)?;
    if remaining.get("mcp_servers").and_then(toml::Value::as_table)
        .is_some_and(|table| table.keys().any(|name| touched.contains(name)))
    {
        // Owned entries are written as sections. Never reserialize an unrelated inline table.
        return Err(SAVE_ERROR);
    }
    let replacement: toml::Table = servers.iter().filter(|(name, _)| touched.contains(*name))
        .map(|(name, value)| (name.clone(), value.clone())).collect();
    if !replacement.is_empty() || (!remaining.contains_key("mcp_servers") && servers.is_empty()) {
        if !output.is_empty() && !output.ends_with('\n') { output.push('\n'); }
        output.push_str(&toml::to_string_pretty(&toml::Table::from_iter([
            ("mcp_servers".to_owned(), toml::Value::Table(replacement)),
        ])).map_err(|_| SAVE_ERROR)?);
    }
    let parsed: toml::Table = output.parse().map_err(|_| SAVE_ERROR)?;
    if parsed.get("mcp_servers").and_then(toml::Value::as_table) != Some(servers) {
        return Err(SAVE_ERROR);
    }
    Ok(output.into_bytes())
}

fn write(home: &Path, entries: &[Entry], old: Option<&Entry>, new: Option<&Entry>) -> Result<()> {
    write_changes(home, entries, old, new, false)
}

fn provider_changes(
    home: &Path, provider: Provider, old: Option<&Entry>, new: Option<&Entry>,
) -> Result<BTreeMap<PathBuf, BTreeMap<Key, DefinitionEdit>>> {
    // A same-named definition does not establish ownership of an unrecorded file.
    let owned = |entry: &&Entry| entry.server.enabled(provider) && entry.targets.contains_key(&provider);
    let old = old.filter(owned);
    let new = new.filter(owned);
    let before = old.map(|entry| entry.definition(provider)).transpose()?;
    let after = new.map(|entry| entry.definition(provider)).transpose()?;
    let identity = |entry: &Entry| (entry.targets[&provider].clone(), definition_key(entry, provider));
    let mut changes = BTreeMap::<_, BTreeMap<_, DefinitionEdit>>::new();
    if before == after && old.map(identity) == new.map(identity) {
        return Ok(changes);
    }
    if let Some(old) = old {
        let (path, key) = target(home, old, provider)?;
        changes.entry(path).or_default().entry(key).or_default().old = before;
    }
    if let Some(new) = new {
        let (path, key) = target(home, new, provider)?;
        changes.entry(path).or_default().entry(key).or_default().new = after;
    }
    Ok(changes)
}

fn config_update(
    path: &Path, edits: BTreeMap<Key, DefinitionEdit>, recovering: bool,
) -> Result<(Option<Vec<u8>>, Vec<u8>)> {
    let old = read_optional(path).map_err(|_| SAVE_ERROR)?;
    let new = patch_document(old.as_deref(), edits, recovering)?;
    Ok((old, new))
}

fn write_changes(
    home: &Path, entries: &[Entry], old: Option<&Entry>, new: Option<&Entry>, recovering: bool,
) -> Result<()> {
    let providers = [Provider::Claude, Provider::Codex];
    let revoking = old.is_some_and(|old| new.is_none_or(|new| {
        old.credentials.auth.is_some() && new.credentials.auth.is_none()
            && old.server == new.server && old.credentials.secrets == new.credentials.secrets
    }));
    let mut config_leases = Vec::new();
    let mut files = BTreeMap::new();
    if !revoking {
        for provider in providers {
            for (path, edits) in provider_changes(home, provider, old, new)? {
                if provider == Provider::Codex {
                    config_leases.push(codex_config_file::lease(home, &path).map_err(|_| SAVE_ERROR)?);
                }
                let replacement = config_update(&path, edits, recovering)?;
                files.insert(path, replacement);
            }
        }
    }
    if let Some(new) = new {
        let selection = new.selection();
        let activate = providers.into_iter().filter(|&provider| {
            new.server.enabled(provider) && old.is_none_or(|old| {
                !old.server.enabled(provider) || old.selection() != selection || old.location != new.location
            })
        }).collect::<Vec<_>>();
        if !activate.is_empty() {
            let path = crate::ui_prefs::path(home);
            let raw = read_optional(&path).map_err(|_| SAVE_ERROR)?;
            let mut prefs: crate::ui_prefs::UiPrefs = raw.as_deref()
                .and_then(|bytes| serde_json::from_slice(bytes).ok()).unwrap_or_default();
            let mut changed = false;
            for provider in activate {
                if !prefs.mcp.enabled(provider, &selection) {
                    prefs.mcp.set_enabled(provider, selection.clone(), true);
                    changed = true;
                }
            }
            if changed {
                let bytes = serde_json::to_vec_pretty(&prefs).map_err(|_| SAVE_ERROR)?;
                files.insert(path, (raw, bytes));
            }
        }
    }
    let registry = registry_path(home);
    let bytes = serde_json::to_vec_pretty(entries).map_err(|_| SAVE_ERROR)?;
    files.insert(registry.clone(), (read_optional(&registry).map_err(|_| LOAD_ERROR)?, bytes));
    let credentials: BTreeMap<_, _> = entries.iter().filter(|entry| {
        !entry.credentials.secrets.is_empty() || entry.credentials.auth.is_some() || entry.credentials.auth_attempt.is_some()
    }).map(|entry| (&entry.id, &entry.credentials)).collect();
    let path = store_path(home);
    let bytes = serde_json::to_vec_pretty(&credentials).map_err(|_| SAVE_ERROR)?;
    files.insert(path.clone(), (read_optional(&path).map_err(|_| LOAD_ERROR)?, bytes));
    let snapshot = |entry: &Entry| (entry.clone(), entry.credentials.clone());
    let pending = (!recovering).then(|| Pending { previous: old.map(snapshot), desired: new.map(snapshot) });
    publish(home, files, pending)?;

    // Revocation commits the ledger and credentials before best-effort cleanup.
    if revoking {
        for provider in providers {
            let cleanup = || -> Result<()> {
                for (path, edits) in provider_changes(home, provider, old, new)? {
                    let _lease = (provider == Provider::Codex)
                        .then(|| codex_config_file::lease(home, &path)).transpose().map_err(|_| SAVE_ERROR)?;
                    let (old, bytes) = config_update(&path, edits, recovering)?;
                    if old.as_deref() != Some(&bytes) {
                        codex_config_file::replace(&path, &bytes).map_err(|_| SAVE_ERROR)?;
                    }
                }
                Ok(())
            };
            if let Err(error) = cleanup() {
                crate::dlog::kv("mcp.config.cleanup", &[
                    ("result", "skipped"), ("provider", &format!("{provider:?}")), ("reason", error),
                ]);
            }
        }
    }
    Ok(())
}

pub fn save(
    home: &Path, location: &Location, id: Option<&str>, mut server: Server, secrets: SecretEdits,
) -> Result<Summary> {
    let _timer = crate::dlog::slow("mcp.save");
    server.validate()?;
    if let Some(project) = &server.project {
        let paths = Paths::resolve(home, location, Some(project)).map_err(|_| PROJECT)?;
        server.project = project_path(&paths).filter(|path| path.is_absolute() && path.is_dir());
        if server.project.is_none() {
            return Err(PROJECT);
        }
    }
    let _lease = lease(home)?;
    let mut entries = read_locked(home)?;
    let previous = id.map(|id| take(&mut entries, id)).transpose()?;
    if entries.iter().any(|entry| entry.location == *location
        && entry.server.project == server.project && entry.server.name == server.name)
    {
        return Err(EXISTS);
    }
    let mut entry = Entry {
        id: id.map_or_else(|| uuid::Uuid::new_v4().simple().to_string(), str::to_owned),
        location: location.clone(),
        server,
        targets: BTreeMap::new(),
        credentials: Credentials::default(),
    };
    if let Some(old) = &previous {
        if old.location == entry.location && old.server.project == entry.server.project {
            entry.targets.clone_from(&old.targets);
        }
        match (&old.server.transport, &entry.server.transport) {
            (Transport::Http { url: old_url, oauth: old_settings }, Transport::Http { url, oauth })
                if same_url(old_url, url) => {
                    entry.credentials.secrets.clone_from(&old.credentials.secrets);
                    if old_settings == oauth {
                        entry.credentials.auth.clone_from(&old.credentials.auth);
                        entry.credentials.auth_attempt.clone_from(&old.credentials.auth_attempt);
                    }
                }
            (Transport::Stdio { .. }, Transport::Stdio { .. }) => entry.credentials.secrets.clone_from(&old.credentials.secrets),
            _ => {}
        }
    }
    for key in secrets.remove {
        entry.credentials.secrets.remove(&key);
    }
    for (key, value) in secrets.set {
        if matches!(entry.server.transport, Transport::Http { .. }) {
            entry.credentials.secrets.retain(|existing, _| !existing.eq_ignore_ascii_case(&key));
        }
        entry.credentials.secrets.insert(key, value);
    }
    entry.validate_secrets()?;
    for provider in [Provider::Claude, Provider::Codex] {
        if entry.server.enabled(provider) && !entry.targets.contains_key(&provider) {
            let (path, _) = target(home, &entry, provider)?;
            entry.targets.insert(provider, path);
        }
    }
    entries.push(entry);
    let entry = entries.last().ok_or(SAVE_ERROR)?;
    write(home, &entries, previous.as_ref(), Some(entry))?;
    Ok(entry.summary())
}

fn take(entries: &mut Vec<Entry>, id: &str) -> Result<Entry> {
    let index = entries.iter().position(|entry| entry.id == id).ok_or(MISSING)?;
    Ok(entries.remove(index))
}

pub fn remove(home: &Path, id: &str) -> Result<()> {
    let _lease = lease(home)?;
    let mut entries = read_locked(home)?;
    let old = take(&mut entries, id)?;
    write(home, &entries, Some(&old), None)
}

pub fn logout(home: &Path, id: &str) -> Result<Summary> {
    update_auth(home, id, |entry| {
        entry.credentials.auth = None;
        entry.credentials.auth_attempt = None;
        Ok(())
    })
}

fn update_auth(home: &Path, id: &str, edit: impl FnOnce(&mut Entry) -> Result<()>) -> Result<Summary> {
    let _lease = lease(home)?;
    let mut entries = read_locked(home)?;
    let old = take(&mut entries, id)?;
    let mut new = old.clone();
    edit(&mut new)?;
    if old.credentials.auth.is_none() && new.credentials.auth.is_some()
        && [Provider::Claude, Provider::Codex].into_iter().any(|provider| {
            old.server.enabled(provider) && !old.targets.contains_key(&provider)
        })
    {
        return Err(SAVE_ERROR);
    }
    entries.push(new);
    let new = entries.last().ok_or(SAVE_ERROR)?;
    write(home, &entries, Some(&old), Some(new))?;
    Ok(new.summary())
}

pub fn login(
    home: &Path, id: &str, open_browser: impl FnOnce(&str) -> bool, language: crate::ui_prefs::UiLanguage,
) -> Result<Summary> {
    let attempt = uuid::Uuid::new_v4().simple().to_string();
    let snapshot = read(home)?.into_iter().find(|entry| entry.id == id).ok_or(MISSING)?;
    let Transport::Http { url, oauth: settings } = snapshot.server.transport else { return Err(INVALID) };
    let token = oauth::login(&url, &settings, open_browser, language, || {
        update_auth(home, id, |entry| {
            if !matches!(&entry.server.transport, Transport::Http { url: current, oauth }
                if same_url(current, &url) && oauth == &settings)
            {
                return Err(oauth::CANCELED);
            }
            entry.credentials.auth_attempt = Some(attempt.clone());
            Ok(())
        }).map(|_| ())
    })?;
    update_auth(home, id, |entry| {
        if entry.credentials.auth_attempt.as_deref() != Some(attempt.as_str()) {
            return Err(oauth::CANCELED);
        }
        entry.credentials.auth_attempt = None;
        entry.credentials.auth = Some(token);
        Ok(())
    })
}

pub fn refresh(home: &Path, id: &str) -> Result<Summary> {
    let snapshot = read(home)?.into_iter().find(|entry| entry.id == id).ok_or(MISSING)?;
    refresh_snapshot(home, &snapshot)
}

fn refresh_snapshot(home: &Path, snapshot: &Entry) -> Result<Summary> {
    let id = &snapshot.id;
    let path = home.join(".hisyocode").join(format!("mcp-refresh-{id}"));
    let _lease = codex_config_file::named_lease(&path).map_err(|_| SAVE_ERROR)?;
    let latest = read(home)?.into_iter().find(|entry| &entry.id == id).ok_or(MISSING)?;
    let current = latest.credentials.auth.as_ref().ok_or(oauth::REFRESH_ERROR)?;
    if Some(current) != snapshot.credentials.auth.as_ref() && !current.expired() {
        return Ok(latest.summary());
    }
    if current.expired() || current == snapshot.credentials.auth.as_ref().ok_or(oauth::REFRESH_ERROR)? {
        let Transport::Http { oauth: settings, .. } = &latest.server.transport else {
            return Err(oauth::REFRESH_ERROR);
        };
        let refreshed = oauth::refresh(current, settings)?;
        return update_auth(home, id, |entry| {
            if entry.credentials.auth.as_ref() != Some(current) || entry.credentials.auth_attempt != latest.credentials.auth_attempt {
                return Err(oauth::CANCELED);
            }
            entry.credentials.auth = Some(refreshed);
            Ok(())
        });
    }
    Ok(latest.summary())
}

fn same_url(a: &str, b: &str) -> bool {
    oauth::resource_url(a).ok().zip(oauth::resource_url(b).ok()).is_some_and(|(a, b)| a == b)
}

fn unix_now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs()
}

/// Named accounts have their own user config. Supply enabled definitions from
/// the application without changing the account's files or project trust.
pub(super) fn profile_definitions(
    paths: &Paths, provider: Provider, entries: &[Entry], prefs: &Preferences,
) -> Vec<(super::Server, Value)> {
    let mut defs = Vec::new();
    let project = project_path(paths);
    for scoped in [false, true] {
        for entry in entries.iter().filter(|entry| entry.location == paths.location && entry.server.enabled(provider)) {
            let include = if scoped {
                provider == Provider::Claude && project.as_deref().zip(entry.server.project.as_deref())
                    .is_some_and(|(cwd, scope)| claude_project_root(cwd) == claude_project_root(scope))
            } else {
                entry.server.project.is_none()
            };
            if include && prefs.enabled(provider, &entry.selection()) {
                if let Ok(definition) = entry.definition(provider) {
                    defs.push((entry.selection(), definition));
                }
            }
        }
    }
    defs
}

pub(super) fn credentials_for(
    home: &Path, paths: &Paths, provider: Provider, entries: &[Entry], effective: &Map<String, Value>,
    codex: Option<&super::CodexConfig>,
) -> Vec<(String, String)> {
    let project = project_path(paths);
    let mut env = Vec::new();
    for entry in entries.iter().filter(|entry| {
        entry.location == paths.location && entry.server.enabled(provider)
            && entry.server.project.as_ref().is_none_or(|scope| {
                let Some(config) = codex else {
                    return project.as_deref().is_some_and(|cwd| claude_project_root(cwd) == claude_project_root(scope));
                };
                let Ok((file, _)) = target(home, entry, provider) else { return false };
                let loaded = |source| config.sources.get(&super::Server { source, name: entry.server.name.clone() })
                    .is_some_and(|paths| paths.contains(&file));
                loaded(super::Source::Project)
                    || (project.as_ref() == Some(scope) && loaded(super::Source::User))
            })
    }) {
        let Some(definition) = effective.get(&entry.server.name) else { continue };
        if definition.get("enabled").is_some_and(|enabled| enabled.as_bool() != Some(true)) { continue }
        match &entry.server.transport {
            Transport::Http { url, .. } => {
                if definition.get("command").is_some() || oauth::endpoint(url).is_err()
                    || !definition["url"].as_str().is_some_and(|active| same_url(url, active))
                {
                    continue;
                }
                let headers = if provider == Provider::Codex { &definition["env_http_headers"] } else { &definition["headers"] };
                let uses = |key: &str, alias: &str| {
                    headers.as_object().is_some_and(|headers| headers.iter().any(|(name, value)| {
                        name.eq_ignore_ascii_case(key) && references(value, provider, alias)
                    }))
                };
                for (key, value) in &entry.credentials.secrets {
                    let alias = entry.alias(key);
                    if uses(key, &alias) { env.push((alias, value.clone())); }
                }
                let alias = entry.oauth_alias();
                if uses("Authorization", &alias) {
                    let mut token = entry.credentials.auth.clone();
                    if token.as_ref().is_some_and(oauth::Token::expired) {
                        match refresh_snapshot(home, entry).and_then(|_| read(home)) {
                            Ok(latest) => {
                                token = latest.into_iter().find(|latest| latest.id == entry.id)
                                    .and_then(|latest| latest.credentials.auth);
                            }
                            Err(_) => crate::dlog::err("mcp.credentials", "refresh failed"),
                        }
                    }
                    if let Some(token) = token.filter(|token| !token.expired() && token.for_resource(url)) {
                        env.push((alias, format!("Bearer {}", token.access_token)));
                    }
                }
            }
            Transport::Stdio { .. } => {
                if definition.get("url").is_some() { continue }
                let Ok(expected) = entry.definition(provider) else { continue };
                if definition["command"] != expected["command"] || definition["args"] != expected["args"] {
                    continue;
                }
                for (key, value) in &entry.credentials.secrets {
                    let alias = entry.alias(key);
                    let used = if provider == Provider::Codex {
                        definition["env_vars"].as_array().is_some_and(|vars| vars.iter().any(|value| references(value, provider, &alias)))
                    } else {
                        references(&definition["env"][key], provider, &alias)
                    };
                    if used { env.push((alias, value.clone())); }
                }
            }
        }
    }
    env
}

fn references(value: &Value, provider: Provider, alias: &str) -> bool {
    match provider {
        Provider::Codex => value.as_str() == Some(alias),
        Provider::Claude => value.as_str() == Some(&format!("${{{alias}:-}}")),
    }
}

#[cfg(test)]
fn launch_env(home: &Path, location: &Location, cwd: &Path, provider: Provider) -> Vec<(String, String)> {
    match provider {
        Provider::Claude => super::claude_launch(home, location, cwd, None, None).unwrap().env
            .into_iter().filter(|(name, _)| name.starts_with(ENV_PREFIX)).collect(),
        Provider::Codex => super::codex_launch(home, location, cwd, None, None).unwrap().1,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stdio(name: &str, project: Option<PathBuf>, claude: bool, codex: bool) -> Server {
        Server {
            name: name.into(), project, claude, codex,
            transport: Transport::Stdio { command: "printf".into(), args: vec!["%s".into(), "one argument".into()] },
        }
    }

    #[test]
    fn agent_mcp_merges_global_and_project_configuration_and_removes_owned_entries() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        let project = home.join("project");
        fs::create_dir_all(project.join(".codex")).unwrap();
        let other = home.join("other");
        fs::create_dir(&other).unwrap();
        let claude = home.join(".claude.json");
        fs::write(&claude, r#"{"extra":{"keep":123},"mcpServers":{"manual":{"command":"example"}}}"#).unwrap();
        let codex = home.join(".codex/config.toml");
        fs::create_dir_all(codex.parent().unwrap()).unwrap();
        fs::write(&codex, format!(
            "model = 'chosen'\n[mcp_servers.manual]\ncommand = 'existing'\n[projects.{}]\ntrust_level = 'trusted'\n",
            toml::Value::String(project.to_string_lossy().into_owned())
        )).unwrap();
        let project_config = project.join(".codex/config.toml");
        fs::write(&project_config, "approval_policy = 'on-request'\n").unwrap();

        let global = save(home, &Location::Native, None, stdio("global", None, true, false), SecretEdits::default()).unwrap();
        let scoped = save(home, &Location::Native, None, stdio("scoped", Some(project.clone()), true, true), SecretEdits::default()).unwrap();
        let discovered = super::super::discover(home, &Location::Native, Some(&project)).unwrap();
        assert!(discovered.claude.iter().any(|server| server.name == "scoped" && server.source == super::super::Source::Project));
        assert!(discovered.codex.iter().any(|server| server.name == "scoped" && server.source == super::super::Source::Project));
        assert_eq!(list(home, &Location::Native, Some(&other)).unwrap().iter().map(|entry| &entry.id).collect::<Vec<_>>(), [&global.id]);

        let mut native: Value = serde_json::from_slice(&fs::read(&claude).unwrap()).unwrap();
        native["mcpServers"]["global"]["startupOption"] = json!(true);
        native["mcpServers"]["global"]["env"]["MANUAL"] = json!("kept");
        fs::write(&claude, serde_json::to_vec(&native).unwrap()).unwrap();
        let mut updated = stdio("global", None, true, true);
        if let Transport::Stdio { args, .. } = &mut updated.transport {
            args.push("edited".into());
        }
        let result = save(home, &Location::Native, Some(&global.id), updated, SecretEdits::default()).unwrap();
        assert!(result.server.codex);
        let native: Value = serde_json::from_slice(&fs::read(&claude).unwrap()).unwrap();
        assert_eq!(native["mcpServers"]["global"]["startupOption"], true);
        assert_eq!(native["mcpServers"]["global"]["env"]["MANUAL"], "kept");
        assert_eq!(native["mcpServers"]["global"]["args"][2], "edited");
        let conflict = save(home, &Location::Native, None, stdio("manual", None, true, true), SecretEdits::default());
        assert_eq!(conflict.err(), Some(EXISTS));
        let renamed = save(home, &Location::Native, Some(&scoped.id), stdio("new-name", Some(project.clone()), false, true), SecretEdits::default()).unwrap();
        let layer: toml::Table = fs::read_to_string(&project_config).unwrap().parse().unwrap();
        assert!(layer["mcp_servers"].get("scoped").is_none());
        assert_eq!(layer["mcp_servers"]["new-name"]["command"].as_str(), Some("printf"));
        remove(home, &renamed.id).unwrap();
        remove(home, &global.id).unwrap();

        let native: Value = serde_json::from_slice(&fs::read(claude).unwrap()).unwrap();
        assert_eq!(native["extra"]["keep"], 123);
        assert_eq!(native["mcpServers"], json!({"manual":{"command":"example"}}));
        let native: toml::Table = fs::read_to_string(codex).unwrap().parse().unwrap();
        assert_eq!(native["model"].as_str(), Some("chosen"));
        assert_eq!(native["mcp_servers"].as_table().unwrap().len(), 1);
        let layer: toml::Table = fs::read_to_string(project_config).unwrap().parse().unwrap();
        assert_eq!(layer["approval_policy"].as_str(), Some("on-request"));
        assert!(layer["mcp_servers"].as_table().unwrap().is_empty());
    }

    #[test]
    fn agent_mcp_secrets_are_private_and_lease_serializes_config_edits() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::create_dir(home.join(".hisyocode")).unwrap();
            fs::set_permissions(home.join(".hisyocode"), fs::Permissions::from_mode(0o755)).unwrap();
        }
        let mut secrets = SecretEdits::default();
        secrets.set.insert("API_KEY".into(), "fixture-sensitive '$payload'".into());
        assert!(!format!("{secrets:?}").contains("fixture-sensitive"));
        let scoped = save(home, &Location::Native, None, stdio("secret", Some(home.to_owned()), true, true), secrets).unwrap();
        assert_eq!(scoped.secret_keys, BTreeSet::from(["API_KEY".into()]));
        let store = store_path(home);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(fs::metadata(&store).unwrap().permissions().mode() & 0o777, 0o600);
            assert_eq!(fs::metadata(store.parent().unwrap()).unwrap().permissions().mode() & 0o777, 0o700);
        }
        let guard = lease(home).unwrap();
        let lock_path = store.with_extension("lease");
        let check = fs::OpenOptions::new().read(true).write(true).open(lock_path).unwrap();
        assert!(matches!(check.try_lock(), Err(fs::TryLockError::WouldBlock)));
        drop(guard);
        // ほかのテストが子プロセスを起動する瞬間に lease の fd が引き継がれ、少しのあいだロックが残ることがある。
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            match check.try_lock() {
                Ok(()) => break,
                Err(fs::TryLockError::WouldBlock) if std::time::Instant::now() < deadline => {
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
                Err(error) => panic!("lease lock was not released: {error}"),
            }
        }
        drop(check);
        let env = launch_env(home, &Location::Native, home, Provider::Codex);
        assert_eq!(env.len(), 1);
        let config = fs::read_to_string(home.join(".claude.json")).unwrap();
        assert!(config.contains(&env[0].0));
        assert!(!config.contains("fixture-sensitive"));
        let config = fs::read_to_string(home.join(".codex/config.toml")).unwrap();
        assert!(config.contains(&env[0].0));
        assert!(!config.contains("fixture-sensitive"));
        #[cfg(unix)]
        {
            let table: toml::Table = config.parse().unwrap();
            let server = &table["mcp_servers"]["secret"];
            let mut cmd = crate::sys::cmd(server["command"].as_str().unwrap());
            cmd.args(server["args"].as_array().unwrap().iter().map(|arg| arg.as_str().unwrap()));
            cmd.envs(env.clone());
            assert_eq!(cmd.output().unwrap().stdout, b"one argument");
            let script = server["args"][1].as_str().unwrap();
            let output = crate::sys::cmd("/bin/sh")
                .args(["-c", script, "mcp-test", "/bin/sh", "-c", "printf %s \"$API_KEY\""])
                .envs(env).output().unwrap();
            assert_eq!(output.stdout, b"fixture-sensitive '$payload'");
        }
        let mut secrets = SecretEdits::default();
        secrets.set.insert("API_KEY".into(), "replacement".into());
        save(home, &Location::Native, Some(&scoped.id), scoped.server.clone(), secrets).unwrap();
        assert_eq!(launch_env(home, &Location::Native, home, Provider::Claude)[0].1, "replacement");
        let removed = SecretEdits { remove: BTreeSet::from(["API_KEY".into()]), ..Default::default() };
        let clean = save(home, &Location::Native, Some(&scoped.id), scoped.server, removed).unwrap();
        assert!(clean.secret_keys.is_empty());
        assert!(launch_env(home, &Location::Native, home, Provider::Claude).is_empty());
        assert!(!fs::read_to_string(store).unwrap().contains("replacement"));
        assert!(!fs::read_to_string(registry_path(home)).unwrap().contains("fixture-sensitive"));
    }

    fn http(name: &str, url: &str, project: Option<PathBuf>) -> Server {
        Server {
            name: name.into(), project, claude: true, codex: true,
            transport: Transport::Http { url: url.into(), oauth: OAuthSettings::default() },
        }
    }

    fn header() -> SecretEdits {
        SecretEdits { set: BTreeMap::from([("Authorization".into(), "Bearer fixture".into())]), ..Default::default() }
    }

    #[test]
    fn codex_secrets_follow_trusted_layers_profile_and_native_enabled_setting() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        let repo = home.join("repo");
        let sub = repo.join("src");
        let nested = sub.join("nested");
        fs::create_dir_all(nested.join(".git")).unwrap();
        fs::create_dir(repo.join(".git")).unwrap();
        for dir in [&nested, &repo] {
            fs::write(dir.join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();
        }
        let saved = save(home, &Location::Native, None, http("remote", "https://mcp.example/v1", Some(repo.clone())), header()).unwrap();
        let launch = |cwd: &Path, profile| super::super::codex_launch(home, &Location::Native, cwd, profile, None).unwrap();
        assert!(launch(&sub, None).1.is_empty());
        let config = home.join(".codex/config.toml");
        fs::create_dir_all(config.parent().unwrap()).unwrap();
        let trust = format!(
            "[shell_environment_policy]\nexclude = ['KEEP_ME']\n[projects.{}]\ntrust_level = 'trusted'\n",
            toml::Value::String(repo.to_string_lossy().into_owned()),
        );
        fs::write(&config, &trust).unwrap();
        let (args, env) = launch(&sub, None);
        assert_eq!(env, vec![(format!("{ENV_PREFIX}{}_417574686F72697A6174696F6E", saved.id), "Bearer fixture".into())]);
        assert!(args.iter().any(|arg| arg.starts_with("shell_environment_policy.exclude=")
            && arg.contains("KEEP_ME") && arg.contains(&env[0].0)));
        assert!(launch(&nested, None).1.is_empty());
        let profile = home.join("profile");
        fs::create_dir(&profile).unwrap();
        assert!(launch(&sub, Some(&profile)).1.is_empty());
        fs::write(profile.join("config.toml"), &trust).unwrap();
        assert_eq!(launch(&sub, Some(&profile)).1, env);

        let path = repo.join(".codex/config.toml");
        let raw = fs::read_to_string(&path).unwrap();
        fs::write(&path, raw.replace("enabled = true", "enabled = false")).unwrap();
        assert!(launch(&sub, None).1.is_empty());
        fs::write(&path, &raw).unwrap();
        fs::write(&config, format!("{trust}[projects.{}]\ntrust_level = 'untrusted'\n",
            toml::Value::String(sub.to_string_lossy().into_owned()),
        )).unwrap();
        assert!(launch(&sub, None).1.is_empty());
    }

    #[test]
    fn runtime_endpoint_must_match_the_secret_binding_and_use_the_alias() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        save(home, &Location::Native, None, http("remote", "https://mcp.example/", None), header()).unwrap();
        for (provider, file) in [(Provider::Codex, ".codex/config.toml"), (Provider::Claude, ".claude.json")] {
            let path = home.join(file);
            let raw = fs::read_to_string(&path).unwrap();
            fs::write(&path, raw.replace("https://mcp.example/", "https://MCP.EXAMPLE:443")).unwrap();
            assert_eq!(launch_env(home, &Location::Native, home, provider).len(), 1);
            for url in ["https://other.example/", "http://mcp.example/", "https://mcp.example/other"] {
                fs::write(&path, raw.replace("https://mcp.example/", url)).unwrap();
                assert!(launch_env(home, &Location::Native, home, provider).is_empty());
            }
            fs::write(&path, raw.replace(ENV_PREFIX, "UNRELATED_")).unwrap();
            assert!(launch_env(home, &Location::Native, home, provider).is_empty());
        }
    }

    #[test]
    fn plain_http_credentials_require_explicit_loopback() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        for url in ["http://mcp.example", "http://192.168.1.1", "http://127.0.0.2", "http://127.1", "http://2130706433"] {
            assert_eq!(save(home, &Location::Native, None, http("bad", url, None), header()).err(), Some(INVALID));
            let mut server = http("bad_oauth", url, None);
            if let Transport::Http { oauth, .. } = &mut server.transport { oauth.client_id = "public".into(); }
            assert_eq!(save(home, &Location::Native, None, server, SecretEdits::default()).err(), Some(INVALID));
        }
        for (index, url) in ["http://localhost:9876", "http://127.0.0.1", "http://[::1]/mcp"].into_iter().enumerate() {
            save(home, &Location::Native, None, http(&format!("local_{index}"), url, None), header()).unwrap();
        }
        save(home, &Location::Native, None, http("public", "http://mcp.example", None), SecretEdits::default()).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn recorded_config_path_survives_home_link_changes_and_scope_move() {
        use std::os::unix::fs::symlink;
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        let original = home.join("original");
        let switched = home.join("switched");
        let project = home.join("project");
        for dir in [&original, &switched, &project] { fs::create_dir(dir).unwrap(); }
        let link = home.join(".codex");
        symlink(&original, &link).unwrap();
        let mut saved = save(home, &Location::Native, None, stdio("same", None, false, true), SecretEdits::default()).unwrap();
        let manual = "[mcp_servers.same]\ncommand = 'manual' # keep\n";
        fs::write(switched.join("config.toml"), manual).unwrap();
        fs::remove_file(&link).unwrap();
        symlink(&switched, &link).unwrap();
        saved.server.project = Some(project.clone());
        save(home, &Location::Native, Some(&saved.id), saved.server, SecretEdits::default()).unwrap();
        assert!(fs::read_to_string(original.join("config.toml")).unwrap().parse::<toml::Table>().unwrap()["mcp_servers"].get("same").is_none());
        assert_eq!(fs::read_to_string(switched.join("config.toml")).unwrap(), manual);
        remove(home, &saved.id).unwrap();
        assert_eq!(fs::read_to_string(switched.join("config.toml")).unwrap(), manual);
    }

    #[test]
    fn removal_with_an_old_registry_does_not_infer_config_ownership() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        let saved = save(home, &Location::Native, None, stdio("same", None, true, true), SecretEdits::default()).unwrap();
        let mut entries = read(home).unwrap();
        entries[0].targets.clear();
        fs::write(registry_path(home), serde_json::to_vec(&entries).unwrap()).unwrap();
        let configs = [home.join(".claude.json"), home.join(".codex/config.toml")];
        let before = configs.each_ref().map(|path| fs::read(path).unwrap());
        remove(home, &saved.id).unwrap();
        for (path, expected) in configs.iter().zip(before) {
            assert_eq!(fs::read(path).unwrap(), expected);
        }
        assert!(list(home, &Location::Native, None).unwrap().is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn project_config_rejects_both_parent_and_file_symlink_escapes() {
        use std::os::unix::fs::symlink;
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        let project = home.join("project");
        let outside = home.join("outside");
        fs::create_dir(&project).unwrap();
        fs::create_dir(&outside).unwrap();
        let sentinel = outside.join("config.toml");
        fs::write(&sentinel, "# keep\n").unwrap();
        let codex = project.join(".codex");
        symlink(&outside, &codex).unwrap();
        let save_scoped = || save(home, &Location::Native, None, stdio("scoped", Some(project.clone()), true, true), SecretEdits::default());
        assert_eq!(save_scoped().err(), Some(SAVE_ERROR));
        fs::remove_file(&codex).unwrap();
        fs::create_dir(&codex).unwrap();
        symlink(&sentinel, codex.join("config.toml")).unwrap();
        assert_eq!(save_scoped().err(), Some(SAVE_ERROR));
        assert_eq!(fs::read_to_string(sentinel).unwrap(), "# keep\n");
        assert!(!home.join(".claude.json").exists());
    }

    #[test]
    fn pending_add_recovers_when_only_the_provider_file_was_published() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        let _guard = lease(home).unwrap();
        let mut entry = Entry {
            id: uuid::Uuid::new_v4().simple().to_string(), location: Location::Native,
            server: http("remote", "https://mcp.example/", None), targets: BTreeMap::new(),
            credentials: Credentials { secrets: header().set, ..Default::default() },
        };
        for provider in [Provider::Claude, Provider::Codex] {
            entry.targets.insert(provider, target(home, &entry, provider).unwrap().0);
        }
        let pending = Pending { previous: None, desired: Some((entry.clone(), entry.credentials.clone())) };
        fs::write(pending_path(home), serde_json::to_vec(&pending).unwrap()).unwrap();
        let (path, key) = target(home, &entry, Provider::Codex).unwrap();
        let bytes = patch_document(None, BTreeMap::from([(key, DefinitionEdit {
            old: None, new: Some(entry.definition(Provider::Codex).unwrap()),
        })]), false).unwrap();
        codex_config_file::replace(&path, &bytes).unwrap();
        drop(_guard);
        assert!(!registry_path(home).exists());
        let restored = list(home, &Location::Native, None).unwrap().pop().unwrap();
        assert_eq!(restored.id, entry.id);
        assert_eq!(fs::read(&path).unwrap(), bytes);
        assert!(!pending_path(home).exists());
        assert_eq!(launch_env(home, &Location::Native, home, Provider::Claude).len(), 1);
        assert_eq!(launch_env(home, &Location::Native, home, Provider::Codex).len(), 1);
    }

    #[test]
    fn managed_activation_clears_stale_off_and_later_panel_off_is_respected() {
        use super::super::{Server as SelectedServer, State};
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        let profile = home.join("profile");
        fs::create_dir(&profile).unwrap();
        let server = SelectedServer { source: Source::User, name: "remote".into() };
        let mut prefs = crate::ui_prefs::load(home);
        for provider in [Provider::Claude, Provider::Codex] {
            prefs.mcp.set_enabled(provider, server.clone(), false);
        }
        crate::ui_prefs::save(home, &prefs).unwrap();
        let saved = save(home, &Location::Native, None, http("remote", "https://mcp.example/", None), header()).unwrap();
        let mut prefs = crate::ui_prefs::load(home);
        for provider in [Provider::Claude, Provider::Codex] {
            assert!(prefs.mcp.enabled(provider, &server));
            assert_eq!(launch_env(home, &Location::Native, home, provider).len(), 1);
            let rows = super::super::session_servers(home, &Location::Native, Some(home), provider, None).unwrap();
            assert!(rows.iter().any(|row| row.server == server && row.state == State::On));
            prefs.mcp.set_enabled(provider, server.clone(), false);
        }
        crate::ui_prefs::save(home, &prefs).unwrap();
        save(home, &Location::Native, Some(&saved.id), saved.server.clone(), SecretEdits::default()).unwrap();
        for provider in [Provider::Claude, Provider::Codex] {
            assert!(launch_env(home, &Location::Native, home, provider).is_empty());
            let rows = super::super::session_servers(home, &Location::Native, Some(home), provider, None).unwrap();
            assert!(rows.iter().any(|row| row.server == server && row.state == State::Off));
        }
        let claude = super::super::claude_launch(home, &Location::Native, home, None, None).unwrap();
        assert!(claude.args.iter().any(|arg| arg == "--strict-mcp-config"));
        assert_eq!(super::super::read_json(&claude.config.unwrap())["mcpServers"], json!({}));
        let (args, _) = super::super::codex_launch(home, &Location::Native, home, None, None).unwrap();
        assert!(args.iter().any(|arg| arg.contains("remote") && arg.contains("enabled = false")));
        let claude = super::super::claude_launch(home, &Location::Native, home, Some(&profile), None).unwrap();
        assert!(claude.config.is_none());
        assert!(claude.env.iter().all(|(name, _)| !name.starts_with(ENV_PREFIX)));
        let (args, env) = super::super::codex_launch(home, &Location::Native, home, Some(&profile), None).unwrap();
        assert!(args.is_empty() && env.is_empty());

        let mut disabled = saved.server.clone();
        disabled.claude = false;
        save(home, &Location::Native, Some(&saved.id), disabled, SecretEdits::default()).unwrap();
        save(home, &Location::Native, Some(&saved.id), saved.server, SecretEdits::default()).unwrap();
        assert_eq!(launch_env(home, &Location::Native, home, Provider::Claude).len(), 1);
        assert!(launch_env(home, &Location::Native, home, Provider::Codex).is_empty());
    }

    #[test]
    fn claude_project_mcp_registered_in_subfolder_uses_repository_root() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        let repo = home.join("repo");
        let sub = repo.join("sub");
        let sibling = repo.join("sibling");
        fs::create_dir_all(&sub).unwrap();
        fs::create_dir(&sibling).unwrap();
        assert!(crate::sys::cmd("git").arg("init").arg("--quiet").arg(&repo).status().unwrap().success());
        let saved = save(home, &Location::Native, None, http("remote", "https://mcp.example", Some(sub.clone())), header()).unwrap();
        let config = super::super::read_json(&home.join(".claude.json"));
        let root = project_path(&Paths::resolve(home, &Location::Native, Some(&repo)).unwrap()).unwrap();
        let root = root.to_string_lossy().replace('\\', "/");
        assert!(config["projects"][root]["mcpServers"]["remote"].is_object());
        assert_eq!(config["projects"].as_object().unwrap().len(), 1);
        for cwd in [&repo, &sub, &sibling] {
            let rows = super::super::session_servers(home, &Location::Native, Some(cwd), Provider::Claude, None).unwrap();
            assert!(rows.iter().any(|row| row.server.name == "remote" && row.server.source == Source::Project));
            assert_eq!(list(home, &Location::Native, Some(cwd)).unwrap()[0].id, saved.id);
            assert_eq!(launch_env(home, &Location::Native, cwd, Provider::Claude).len(), 1);
        }
        assert!(launch_env(home, &Location::Native, home, Provider::Claude).is_empty());
    }

    #[test]
    fn codex_section_updates_preserve_other_text_and_remove_only_owned_tables() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        let path = home.join(".codex/config.toml");
        fs::create_dir(path.parent().unwrap()).unwrap();
        let manual = "# keep headers, spacing and multiline text\nprofile = '''\n[mcp_servers.remote]\n# literal\n'''\n\n[mcp_servers.manual] # keep line\ncommand = 'manual'\n[mcp_servers.manual.env]\nVALUE = 'kept' # keep inline\n[other]\nfoo = 4\n";
        fs::write(&path, manual).unwrap();
        let mut saved = save(home, &Location::Native, None, http("remote", "https://mcp.example", None), header()).unwrap();
        let mut raw = fs::read_to_string(&path).unwrap();
        raw = raw.replace("[mcp_servers.remote.env_http_headers]", "[mcp_servers.\"remote\".env_http_headers] # managed headers");
        fs::write(&path, format!("{raw}\n# keep trailing comment\n[unrelated]\nbar = 3\n")).unwrap();
        saved.server.name = "renamed".into();
        save(home, &Location::Native, Some(&saved.id), saved.server, SecretEdits::default()).unwrap();
        remove(home, &saved.id).unwrap();
        let raw = fs::read_to_string(path).unwrap();
        assert!(raw.starts_with(manual));
        assert!(raw.contains("# managed headers"));
        assert!(raw.contains("# keep trailing comment\n[unrelated]\nbar = 3"));
        let parsed: toml::Table = raw.parse().unwrap();
        assert_eq!(parsed["mcp_servers"].as_table().unwrap().len(), 1);
    }

    #[test]
    fn agent_mcp_invalid_provider_file_keeps_other_files_and_credentials_unchanged() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        let config = home.join(".codex/config.toml");
        fs::create_dir_all(config.parent().unwrap()).unwrap();
        fs::write(&config, "[invalid").unwrap();
        assert_eq!(save(home, &Location::Native, None, stdio("test", None, true, true), SecretEdits::default()).err(), Some(SAVE_ERROR));
        assert_eq!(fs::read_to_string(config).unwrap(), "[invalid");
        assert!(!home.join(".claude.json").exists());
        assert!(!store_path(home).exists());
    }
}
