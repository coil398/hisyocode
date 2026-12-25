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
use crate::{agent::location::Location, providers::codex_config_file};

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
    let Some(program) = crate::providers::provider_login::windows_stdio_program(program) else { return 1 };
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
mod tests;
