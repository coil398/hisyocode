//! Preview and manage local AI bundles. Source files are data until an explicit install.
mod edit;
mod source;

use std::{
    collections::BTreeSet,
    fs, io,
    path::{Path, PathBuf},
    sync::LazyLock,
};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use edit::{Edit, Transaction};

const MAX_BYTES: usize = 16 * 1024 * 1024;
const MAX_FILES: usize = 2048;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum Ai {
    Claude,
    Codex,
    OpenCode,
    Cursor,
    Secretary,
}

impl Ai {
    pub fn label(self) -> &'static str {
        match self {
            Self::Claude => "Claude Code",
            Self::Codex => "Codex",
            Self::OpenCode => "OpenCode",
            Self::Cursor => "Cursor",
            Self::Secretary => "秘書",
        }
    }
}

const AIS: [Ai; 5] = [
    Ai::Claude,
    Ai::Codex,
    Ai::OpenCode,
    Ai::Cursor,
    Ai::Secretary,
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Kind {
    Skill,
    Hook,
    Rule,
    Mcp,
}

impl Kind {
    pub fn label(self) -> &'static str {
        match self {
            Self::Skill => "スキル",
            Self::Hook => "フック",
            Self::Rule => "ルール・指示",
            Self::Mcp => "MCP",
        }
    }
}

#[derive(Debug, Clone)]
pub struct Item {
    pub kind: Kind,
    pub name: String,
    pub detail: String,
    pub ais: Vec<Ai>,
    pub runs_commands: bool,
}

#[derive(Debug)]
pub struct Preview {
    pub name: String,
    pub items: Vec<Item>,
    files: source::Files,
    components: Vec<Component>,
}

impl Preview {
    pub fn targets(&self, scope: &Scope) -> Vec<Ai> {
        AIS.into_iter()
            .filter(|ai| self.items.iter().any(|item| item.supports(*ai, scope)))
            .collect()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Scope {
    Global,
    Project(PathBuf),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Installed {
    pub id: String,
    pub name: String,
    pub ai: Ai,
    pub scope: Scope,
    pub enabled: bool,
    edits: Vec<Edit>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error {
    Source,
    UnsafePath,
    TooLarge,
    InvalidBundle,
    NoItems,
    Incompatible,
    Conflict,
    Read,
    Write,
}

impl Error {
    pub fn label(self) -> &'static str {
        match self {
            Self::Source => "バンドルの取得元を開けませんでした",
            Self::UnsafePath => "バンドルのパスを安全に開けませんでした",
            Self::TooLarge => "バンドルが大きすぎて読み込めませんでした",
            Self::InvalidBundle => "バンドルの形式を読み込めませんでした",
            Self::NoItems => "導入できる項目はありません",
            Self::Incompatible => "選んだ AI と範囲に導入できませんでした",
            Self::Conflict => "既存のファイルや設定と重なるため変更できませんでした",
            Self::Read => "バンドルの設定を読み込めませんでした",
            Self::Write => "バンドルの設定を保存できませんでした",
        }
    }
}

type Result<T> = std::result::Result<T, Error>;

#[derive(Debug)]
enum Component {
    Skill(PathBuf),
    Hook(String, Value),
    Rule(PathBuf),
    Mcp(String, Value),
}

pub fn preview(input: &str) -> Result<Preview> {
    let _timer = crate::dlog::slow("bundles.preview");
    let result =
        source::load(input).and_then(|(name, files, manifest)| parse(name, files, manifest));
    match &result {
        Ok(preview) => crate::dlog::kv(
            "bundles.preview.loaded",
            &[
                ("files", &preview.files.len().to_string()),
                ("items", &preview.items.len().to_string()),
            ],
        ),
        Err(error) => crate::dlog::kv("bundles.preview.failed", &[("reason", error.label())]),
    }
    result
}

fn parse(fallback: String, files: source::Files, manifest: Option<PathBuf>) -> Result<Preview> {
    let manifest = manifest.or_else(|| {
        [
            "hisyocode-bundle.json",
            ".claude-plugin/plugin.json",
            ".cursor-plugin/plugin.json",
            ".codex-plugin/plugin.json",
            "plugin.json",
        ]
        .into_iter()
        .map(PathBuf::from)
        .find(|path| files.contains_key(path))
    });
    let provider = match manifest
        .as_deref()
        .and_then(Path::to_str)
        .map(|path| path.replace('\\', "/"))
        .as_deref()
    {
        Some(".claude-plugin/plugin.json") => Some(Ai::Claude),
        Some(".cursor-plugin/plugin.json") => Some(Ai::Cursor),
        Some(".codex-plugin/plugin.json") => Some(Ai::Codex),
        _ => None,
    };
    let config = manifest
        .map(|path| read_json(&files, &path))
        .transpose()?
        .unwrap_or(json!({}));
    if !config.is_object() {
        return Err(Error::InvalidBundle);
    }
    let name = config["name"]
        .as_str()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or(&fallback)
        .to_owned();
    let declared = config
        .get("targets")
        .map(|targets| {
            targets
                .as_array()
                .ok_or(Error::InvalidBundle)?
                .iter()
                .map(|target| match target.as_str() {
                    Some("claude" | "claude-code") => Ok(Ai::Claude),
                    Some("codex") => Ok(Ai::Codex),
                    Some("opencode") => Ok(Ai::OpenCode),
                    Some("cursor") => Ok(Ai::Cursor),
                    Some("secretary") => Ok(Ai::Secretary),
                    _ => Err(Error::InvalidBundle),
                })
                .collect::<Result<BTreeSet<_>>>()
        })
        .transpose()?;
    let mut items = Vec::new();
    let mut components = Vec::new();
    let mut add = |component, kind, name, detail, mut ais: Vec<Ai>, runs_commands| {
        ais.retain(|ai| {
            declared
                .as_ref()
                .is_none_or(|declared| declared.contains(ai))
                && provider.is_none_or(|provider| provider == *ai)
        });
        items.push(Item {
            kind,
            name,
            detail,
            ais,
            runs_commands,
        });
        components.push(component);
    };

    let skill_paths = paths(&config, "skills", "skills")?;
    let rule_paths = paths(&config, "rules", "rules")?;
    for (path, file) in &files {
        if path.file_name().is_some_and(|n| n == "SKILL.md")
            && (path == Path::new("SKILL.md") || skill_paths.iter().any(|p| path.starts_with(p)))
        {
            let parent = path.parent().unwrap();
            let raw = std::str::from_utf8(&file.bytes).map_err(|_| Error::InvalidBundle)?;
            let (detail, hooks) = crate::secretary::skills::bundle_details(raw);
            add(
                Component::Skill(parent.to_owned()),
                Kind::Skill,
                parent
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or(&name)
                    .into(),
                detail,
                AIS.to_vec(),
                hooks,
            );
        } else if matches!(
            path.extension().and_then(|s| s.to_str()),
            Some("md" | "mdc")
        ) && (rule_paths.iter().any(|p| path.starts_with(p))
            || matches!(path.to_str(), Some("AGENTS.md" | "CLAUDE.md")))
        {
            let raw = std::str::from_utf8(&file.bytes).map_err(|_| Error::InvalidBundle)?;
            let ais = match path.to_str() {
                Some("CLAUDE.md") => vec![Ai::Claude],
                Some("AGENTS.md") => vec![Ai::Codex, Ai::OpenCode],
                _ if path.extension().is_some_and(|ext| ext == "mdc") => vec![Ai::Cursor],
                _ => vec![Ai::Claude, Ai::Codex, Ai::OpenCode, Ai::Cursor],
            };
            add(
                Component::Rule(path.clone()),
                Kind::Rule,
                path.display().to_string(),
                raw.to_owned(),
                ais,
                false,
            );
        }
    }

    for hooks in definitions(
        &config,
        &files,
        "hooks",
        &["hooks/hooks.json", "hooks.json"],
    )? {
        let hooks = hooks.get("hooks").unwrap_or(&hooks);
        for (event, groups) in hooks.as_object().ok_or(Error::InvalidBundle)? {
            for group in groups.as_array().ok_or(Error::InvalidBundle)? {
                let mut add_hook = |definition: Value, ais: Vec<Ai>| -> Result<()> {
                    let detail = serde_json::to_string_pretty(&definition)
                        .map_err(|_| Error::InvalidBundle)?;
                    let supported = !ais.is_empty();
                    add(
                        Component::Hook(event.clone(), definition),
                        Kind::Hook,
                        event.clone(),
                        detail,
                        ais,
                        supported,
                    );
                    Ok(())
                };
                if let Some(entries) = group["hooks"].as_array() {
                    let mut commands = Vec::new();
                    for entry in entries {
                        if entry["type"] == "command" {
                            validate_hook_command(entry)?;
                            commands.push(entry.clone());
                        } else if entry["type"].is_string() {
                            let mut unsupported = group.clone();
                            unsupported["hooks"] = json!([entry]);
                            add_hook(unsupported, Vec::new())?;
                        } else {
                            return Err(Error::InvalidBundle);
                        }
                    }
                    if !commands.is_empty() {
                        let mut supported = group.clone();
                        supported["hooks"] = json!(commands);
                        let mut compatible = vec![Ai::Claude];
                        if CODEX_HOOK_EVENTS.contains(&event.as_str()) {
                            compatible.push(Ai::Codex);
                        }
                        add_hook(supported, compatible)?;
                    }
                } else if group["type"].as_str().is_some_and(|kind| kind != "command") {
                    add_hook(group.clone(), Vec::new())?;
                } else {
                    validate_hook_command(group)?;
                    add_hook(group.clone(), vec![Ai::Cursor])?;
                }
            }
        }
    }

    for mcp in definitions(&config, &files, "mcpServers", &[".mcp.json", "mcp.json"])? {
        let servers = mcp.get("mcpServers").unwrap_or(&mcp);
        for (name, value) in servers.as_object().ok_or(Error::InvalidBundle)? {
            let mut ais = Vec::new();
            if value["command"]
                .as_str()
                .is_some_and(|s| !s.trim().is_empty())
                || value["url"].as_str().is_some_and(|s| !s.trim().is_empty())
            {
                ais.extend([Ai::Claude, Ai::Cursor, Ai::OpenCode]);
                if value["type"] != "sse" {
                    ais.push(Ai::Codex);
                }
            }
            let detail = serde_json::to_string_pretty(value).map_err(|_| Error::InvalidBundle)?;
            add(
                Component::Mcp(name.clone(), value.clone()),
                Kind::Mcp,
                name.clone(),
                detail,
                ais,
                true,
            );
        }
    }

    if items.is_empty() {
        return Err(Error::NoItems);
    }
    Ok(Preview {
        name,
        items,
        components,
        files,
    })
}

fn validate_hook_command(hook: &Value) -> Result<()> {
    hook["command"]
        .as_str()
        .filter(|command| !command.trim().is_empty())
        .map(|_| ())
        .ok_or(Error::InvalidBundle)
}

fn read_json(files: &source::Files, path: &Path) -> Result<Value> {
    serde_json::from_slice(&files.get(path).ok_or(Error::InvalidBundle)?.bytes)
        .map_err(|_| Error::InvalidBundle)
}

fn paths(config: &Value, key: &str, default: &str) -> Result<Vec<PathBuf>> {
    let mut paths = vec![PathBuf::from(default)];
    if let Some(value) = config.get(key) {
        for value in value
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or(std::slice::from_ref(value))
        {
            let path = value.as_str().ok_or(Error::InvalidBundle)?;
            paths.push(source::relative(path)?);
        }
    }
    Ok(paths)
}

fn definitions(
    config: &Value,
    files: &source::Files,
    key: &str,
    defaults: &[&str],
) -> Result<Vec<Value>> {
    let mut values = Vec::new();
    let mut paths = BTreeSet::new();
    for default in defaults {
        let path = PathBuf::from(default);
        if files.contains_key(&path) {
            paths.insert(path);
        }
    }
    if let Some(value) = config.get(key) {
        for value in value
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or(std::slice::from_ref(value))
        {
            if let Some(path) = value.as_str() {
                paths.insert(source::relative(path)?);
            } else {
                values.push(value.clone());
            }
        }
    }
    for path in paths {
        values.push(read_json(files, &path)?);
    }
    Ok(values)
}

#[derive(Serialize, Deserialize, Default)]
struct Ledger {
    installed: Vec<Installed>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pending: Vec<edit::Change>,
}

pub struct Store {
    home: PathBuf,
}

impl Store {
    pub fn new(home: PathBuf) -> Self {
        Self { home }
    }

    pub fn list(&self) -> Result<Vec<Installed>> {
        let home = edit::root(&self.home)?;
        let path = edit::safe_path(&home, Path::new(".hisyocode/bundles.json"), false, false)?;
        match fs::symlink_metadata(path) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(_) => return Err(Error::Read),
            Ok(_) => {}
        }
        self.with_ledger(|_, ledger| Ok(ledger.installed))
    }

    pub fn install(&self, preview: &Preview, ai: Ai, scope: Scope) -> Result<()> {
        let scope = match scope {
            Scope::Project(path) => Scope::Project(edit::root(&path)?),
            Scope::Global => Scope::Global,
        };
        if !preview.targets(&scope).contains(&ai) {
            return Err(Error::Incompatible);
        }
        self.with_ledger(|path, mut ledger| {
            let id = uuid::Uuid::new_v4().simple().to_string();
            let home = edit::root(&self.home)?;
            let root = match &scope {
                Scope::Global => home,
                Scope::Project(path) => path.clone(),
            };
            let mut edits = placement(preview, &id, ai, &scope, &root)?;
            inherit_created_files(&mut edits, &ledger.installed);
            let changes = Transaction::plan(&mut edits, true, scope == Scope::Global, None)?;
            let mut installed = ledger.installed.clone();
            installed.push(Installed {
                id,
                name: preview.name.clone(),
                ai,
                scope,
                enabled: true,
                edits,
            });
            commit(path, &mut ledger, installed, changes)
        })
    }

    pub fn set_enabled(&self, id: &str, enabled: bool) -> Result<()> {
        self.update(id, Some(enabled))
    }

    pub fn remove(&self, id: &str) -> Result<()> {
        self.update(id, None)
    }

    fn update(&self, id: &str, enabled: Option<bool>) -> Result<()> {
        self.with_ledger(|path, mut ledger| {
            let index = ledger
                .installed
                .iter()
                .position(|item| item.id == id)
                .ok_or(Error::Conflict)?;
            let mut installed = ledger.installed.clone();
            let item = &mut installed[index];
            let target = enabled.unwrap_or(false);
            let changes = if enabled.is_none() || item.enabled != target {
                if target {
                    inherit_created_files(&mut item.edits, &ledger.installed);
                    let package = Path::new(BUNDLE_FILES).join(id);
                    Transaction::plan(
                        &mut item.edits,
                        true,
                        item.scope == Scope::Global,
                        Some(&package),
                    )?
                } else {
                    let mut owned: Vec<_> = item
                        .edits
                        .iter()
                        .filter(|edit| {
                            !ledger.installed.iter().enumerate().any(|(i, other)| {
                                i != index
                                    && other.enabled
                                    && other.edits.iter().any(|active| {
                                        active.root == edit.root
                                            && active.path == edit.path
                                            && active.patch == edit.patch
                                    })
                            })
                        })
                        .cloned()
                        .collect();
                    let package = Path::new(BUNDLE_FILES).join(id);
                    Transaction::plan(
                        &mut owned,
                        false,
                        item.scope == Scope::Global,
                        Some(&package),
                    )?
                }
            } else {
                Vec::new()
            };
            item.enabled = target;
            if enabled.is_none() {
                installed.remove(index);
            }
            commit(path, &mut ledger, installed, changes)
        })
    }

    fn with_ledger<T>(&self, operation: impl FnOnce(&Path, Ledger) -> Result<T>) -> Result<T> {
        let _timer = crate::dlog::slow("bundles.store");
        let home = edit::root(&self.home)?;
        let lease = edit::safe_path(&home, Path::new(".hisyocode/bundles.lease"), true, false)?;
        let mut options = fs::OpenOptions::new();
        options.read(true).write(true).create(true).truncate(false);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600).custom_flags(libc::O_NOFOLLOW);
        }
        let lock = options.open(lease).map_err(|_| Error::Write)?;
        lock.lock().map_err(|_| Error::Write)?;
        let path = edit::safe_path(&home, Path::new(".hisyocode/bundles.json"), false, false)?;
        let mut ledger: Ledger = match fs::read(&path) {
            Ok(bytes) => serde_json::from_slice(&bytes).map_err(|_| Error::Read)?,
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ledger::default(),
            Err(_) => return Err(Error::Read),
        };
        if !ledger.pending.is_empty() {
            Transaction::rollback(&ledger.pending);
            ledger.pending.clear();
            save(&path, &ledger)?;
        }
        for item in &mut ledger.installed {
            if let Scope::Project(path) = &mut item.scope {
                *path = crate::git::checkpoint::strip_verbatim(std::mem::take(path));
            }
            for edit in &mut item.edits {
                edit.root = crate::git::checkpoint::strip_verbatim(std::mem::take(&mut edit.root));
            }
        }
        let result = operation(&path, ledger);
        if let Err(error) = &result {
            crate::dlog::kv("bundles.store.failed", &[("reason", error.label())]);
        }
        result
    }
}

fn inherit_created_files(edits: &mut [Edit], installed: &[Installed]) {
    let created: BTreeSet<_> = installed
        .iter()
        .filter(|bundle| bundle.enabled)
        .flat_map(|bundle| &bundle.edits)
        .filter(|edit| edit.remove_empty)
        .map(|edit| (&edit.root, &edit.path))
        .collect();
    for edit in edits {
        edit.remove_empty = matches!(edit.patch, edit::Patch::Text { .. })
            && created.contains(&(&edit.root, &edit.path));
    }
}

fn save(path: &Path, ledger: &Ledger) -> Result<()> {
    let bytes = serde_json::to_vec(ledger).map_err(|_| Error::Write)?;
    edit::persist(path, &bytes)
}

fn commit(
    path: &Path,
    ledger: &mut Ledger,
    installed: Vec<Installed>,
    changes: Vec<edit::Change>,
) -> Result<()> {
    ledger.pending = changes;
    if !ledger.pending.is_empty() {
        save(path, ledger)?;
    }
    let result = Transaction::apply(&ledger.pending).and_then(|()| {
        save(
            path,
            &Ledger {
                installed,
                pending: Vec::new(),
            },
        )
        .map_err(|error| (error, ledger.pending.len()))
    });
    if let Err((error, applied)) = result {
        Transaction::rollback(&ledger.pending[..applied]);
        ledger.pending.clear();
        save(path, ledger)?;
        return Err(error);
    }
    crate::dlog::kv(
        "bundles.store.updated",
        &[("files", &ledger.pending.len().to_string())],
    );
    Ok(())
}

impl Item {
    pub fn supports(&self, ai: Ai, scope: &Scope) -> bool {
        self.ais.contains(&ai)
            && !matches!(
                (ai, scope, self.kind),
                (Ai::Secretary, Scope::Project(_), _) | (Ai::Cursor, Scope::Global, Kind::Rule)
            )
    }
}

const BUNDLE_FILES: &str = ".hisyocode/bundles";

fn placement(preview: &Preview, id: &str, ai: Ai, scope: &Scope, root: &Path) -> Result<Vec<Edit>> {
    use edit::Patch;
    let global = matches!(scope, Scope::Global);
    let mut edits = Vec::new();
    let mut put = |path: PathBuf, patch, execute| {
        edits.push(Edit {
            root: root.to_owned(),
            path,
            patch,
            execute,
            remove_empty: false,
        })
    };
    let adapter = match ai {
        Ai::Claude => ".claude",
        Ai::Codex => ".codex",
        Ai::OpenCode if global => ".config/opencode",
        Ai::OpenCode => ".opencode",
        Ai::Cursor => ".cursor",
        Ai::Secretary => ".hisyocode/home",
    };
    let package = Path::new(BUNDLE_FILES).join(id);
    let absolute = root.join(&package);
    let with_assets = preview
        .items
        .iter()
        .any(|item| item.supports(ai, scope) && matches!(item.kind, Kind::Hook | Kind::Mcp));
    if with_assets {
        for (path, file) in &preview.files {
            put(package.join(path), Patch::file(&file.bytes), file.execute);
        }
    }
    let mut cursor_version = false;
    let mut instructions = String::new();
    let mut codex_servers = toml::Table::new();
    for (index, (component, item)) in preview.components.iter().zip(&preview.items).enumerate() {
        if !item.supports(ai, scope) {
            continue;
        }
        match component {
            Component::Skill(directory) => {
                let name = directory
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or(&preview.name);
                let name = source::relative(name)?;
                if name.components().count() != 1 {
                    return Err(Error::UnsafePath);
                }
                let skills = if ai == Ai::Codex {
                    ".agents/skills".into()
                } else {
                    format!("{adapter}/skills")
                };
                let skill = Path::new(&skills).join(name);
                for (path, file) in preview
                    .files
                    .iter()
                    .filter(|(path, _)| path.starts_with(directory))
                {
                    let relative = path.strip_prefix(directory).unwrap();
                    let patch = if ai == Ai::Secretary && relative == Path::new("SKILL.md") {
                        let raw =
                            std::str::from_utf8(&file.bytes).map_err(|_| Error::InvalidBundle)?;
                        let enabled = crate::secretary::skills::set_frontmatter_enabled(raw, true);
                        Patch::file(enabled.as_bytes())
                    } else {
                        Patch::file(&file.bytes)
                    };
                    put(skill.join(relative), patch, file.execute);
                }
            }
            Component::Hook(event, definition) => {
                let path = Path::new(adapter).join(match ai {
                    Ai::Claude if !global => "settings.local.json",
                    Ai::Claude => "settings.json",
                    _ => "hooks.json",
                });
                if ai == Ai::Cursor && !cursor_version {
                    put(
                        path.clone(),
                        Patch::JsonDefault {
                            key: "version".into(),
                            value: json!(1),
                        },
                        0,
                    );
                    cursor_version = true;
                }
                let mut definition = definition.clone();
                if ai == Ai::Cursor {
                    expand_command(&mut definition, &absolute)?;
                } else {
                    for hook in definition["hooks"]
                        .as_array_mut()
                        .ok_or(Error::InvalidBundle)?
                    {
                        expand_command(hook, &absolute)?;
                    }
                }
                put(path, Patch::element(&["hooks", event], definition), 0);
            }
            Component::Rule(path) => {
                let bytes = &preview.files[path].bytes;
                let raw = std::str::from_utf8(bytes).map_err(|_| Error::InvalidBundle)?;
                match ai {
                    Ai::Claude | Ai::Cursor => {
                        let ext = if ai == Ai::Cursor { "mdc" } else { "md" };
                        let filename = format!(
                            "bundle-{id}-{index}-{}.{ext}",
                            path.file_stem().unwrap().to_string_lossy()
                        );
                        let bytes = if ai == Ai::Cursor
                            && path.extension().is_some_and(|ext| ext == "md")
                        {
                            format!("---\nalwaysApply: true\n---\n{raw}").into_bytes()
                        } else {
                            bytes.clone()
                        };
                        put(
                            Path::new(adapter).join("rules").join(filename),
                            Patch::file(&bytes),
                            0,
                        );
                    }
                    _ => {
                        instructions.push_str(raw);
                        instructions.push_str("\n\n");
                    }
                }
            }
            Component::Mcp(name, definition) => {
                let mut value = definition.clone();
                expand_values(&mut value, &absolute)?;
                match ai {
                    Ai::Claude | Ai::Cursor => {
                        let path = match (ai, global) {
                            (Ai::Claude, true) => ".claude.json",
                            (Ai::Claude, false) => ".mcp.json",
                            _ => ".cursor/mcp.json",
                        };
                        put(path.into(), Patch::key(&["mcpServers", name], value), 0);
                    }
                    Ai::Codex => {
                        let mut server = serde_json::Map::new();
                        for key in [
                            "command",
                            "args",
                            "env",
                            "cwd",
                            "url",
                            "bearer_token_env_var",
                            "http_headers",
                            "env_http_headers",
                        ] {
                            if let Some(value) = value.get(key) {
                                server.insert(key.into(), value.clone());
                            }
                        }
                        if let Some(headers) = value.get("headers") {
                            server
                                .entry("http_headers")
                                .or_insert_with(|| headers.clone());
                        }
                        let server = toml::Value::try_from(Value::Object(server))
                            .map_err(|_| Error::InvalidBundle)?;
                        if codex_servers.insert(name.clone(), server).is_some() {
                            return Err(Error::Conflict);
                        }
                    }
                    Ai::OpenCode => {
                        let path = if global {
                            ".config/opencode/opencode.json"
                        } else {
                            "opencode.json"
                        };
                        let alternative = Path::new(path).with_extension("jsonc");
                        let alternative_path = edit::safe_path(root, &alternative, false, global)?;
                        let path = if alternative_path.exists() {
                            alternative
                        } else {
                            path.into()
                        };
                        let mut server = if let Some(command) = value["command"].as_str() {
                            let args = value["args"].as_array().cloned().unwrap_or_default();
                            let mut argv = vec![json!(command)];
                            argv.extend(args);
                            json!({"type":"local", "command": argv, "enabled": true})
                        } else {
                            json!({"type":"remote", "url":value["url"], "enabled": true})
                        };
                        if let Some(env) = value.get("env") {
                            server["environment"] = env.clone();
                        }
                        if let Some(headers) = value.get("headers") {
                            server["headers"] = headers.clone();
                        }
                        put(path, Patch::key(&["mcp", name], server), 0);
                    }
                    Ai::Secretary => unreachable!(),
                }
            }
        }
    }
    if !instructions.is_empty() {
        let path = if global {
            Path::new(adapter).join("AGENTS.md")
        } else {
            "AGENTS.md".into()
        };
        put(path, Patch::Text {
            block: format!("\n\n<!-- hisyocode-bundle {id} -->\n{instructions}<!-- /hisyocode-bundle {id} -->\n"),
            toml: false,
        }, 0);
    }
    if !codex_servers.is_empty() {
        let text = toml::to_string(&toml::Table::from_iter([(
            "mcp_servers".into(),
            toml::Value::Table(codex_servers),
        )]))
        .map_err(|_| Error::InvalidBundle)?;
        put(
            ".codex/config.toml".into(),
            Patch::Text {
                block: format!("\n\n# hisyocode-bundle {id}\n{text}# /hisyocode-bundle {id}\n"),
                toml: true,
            },
            0,
        );
    }
    Ok(edits)
}

const CODEX_HOOK_EVENTS: &[&str] = &[
    "SessionStart",
    "SessionEnd",
    "SubagentStart",
    "SubagentStop",
    "UserPromptSubmit",
    "PreToolUse",
    "PermissionRequest",
    "PostToolUse",
    "PreCompact",
    "PostCompact",
    "PreModelRequest",
    "PostModelRequest",
    "Interrupt",
    "Stop",
];

const ROOT_VARS: [&str; 4] = [
    "CLAUDE_PLUGIN_ROOT",
    "CURSOR_PLUGIN_ROOT",
    "CODEX_PLUGIN_ROOT",
    "PLUGIN_ROOT",
];

static ROOT_VAR: LazyLock<regex::Regex> = LazyLock::new(|| {
    let names = ROOT_VARS.join("|");
    regex::Regex::new(&format!(r"\$(?:\{{(?:{names})\}}|(?:{names})(?-u:\b))")).unwrap()
});

fn expand_values(value: &mut Value, root: &Path) -> Result<()> {
    match value {
        Value::String(value) => {
            let path = root.to_str().ok_or(Error::UnsafePath)?;
            *value = ROOT_VAR
                .replace_all(value, regex::NoExpand(path))
                .into_owned();
            Ok(())
        }
        Value::Array(values) => values
            .iter_mut()
            .try_for_each(|value| expand_values(value, root)),
        Value::Object(values) => values
            .values_mut()
            .try_for_each(|value| expand_values(value, root)),
        _ => Ok(()),
    }
}

fn expand_command(hook: &mut Value, root: &Path) -> Result<()> {
    let command = hook["command"].as_str().ok_or(Error::InvalidBundle)?;
    if hook.get("args").is_some() {
        expand_values(&mut hook["command"], root)?;
        return expand_values(&mut hook["args"], root);
    }
    if !ROOT_VAR.is_match(command) {
        return Ok(());
    }
    let path = root.to_str().ok_or(Error::UnsafePath)?;
    hook["command"] = json!(expand_shell_command(command, path, cfg!(windows))?);
    Ok(())
}

fn expand_shell_command(command: &str, path: &str, windows: bool) -> Result<String> {
    if windows {
        // Git Bash treats backslashes in unquoted paths as escapes.
        let path = path.replace('\\', "/");
        return Ok(ROOT_VAR
            .replace_all(command, regex::NoExpand(&path))
            .into_owned());
    }
    if cfg!(unix) {
        // Keep the original command visible and let its own quoting govern expansion.
        let quoted = shlex::try_quote(path).map_err(|_| Error::UnsafePath)?;
        let exports = ROOT_VARS
            .iter()
            .map(|name| format!("{name}={quoted}"))
            .collect::<Vec<_>>()
            .join(" ");
        Ok(format!("export {exports}; {command}"))
    } else {
        Ok(ROOT_VAR
            .replace_all(command, regex::NoExpand(path))
            .into_owned())
    }
}

#[cfg(test)]
mod tests;
