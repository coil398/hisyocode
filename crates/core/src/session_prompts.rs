//! Instruction sources and recorded prompt context for the selected session.

use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock};
use std::time::SystemTime;

use pulldown_cmark::{Event, Parser, Tag, TagEnd};
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::agent::location::{self, Location};
use crate::scan::{self, decode_message_entities, injected_user_turn};
use crate::session::{AgentKind, HookContext};
use crate::session_hooks::{wsl_link_target, Filesystem, Provider as HookProvider};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Provider {
    Claude,
    Codex,
    Cursor,
    Antigravity,
    OpenCode,
    Grok,
    Devin,
}

impl Provider {
    pub fn for_id(id: &str) -> Option<Self> {
        match id {
            "claude" => Some(Self::Claude),
            "codex" => Some(Self::Codex),
            "cursor" => Some(Self::Cursor),
            "agy" | "antigravity" => Some(Self::Antigravity),
            "opencode" => Some(Self::OpenCode),
            "grok" => Some(Self::Grok),
            "devin" => Some(Self::Devin),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Query {
    pub provider: Provider,
    pub location: Location,
    pub cwd: Option<PathBuf>,
    pub thread: String,
    pub native_id: Option<String>,
}

impl Query {
    pub fn provider(agent: &AgentKind) -> Option<Provider> {
        match agent {
            AgentKind::Claude => Some(Provider::Claude),
            AgentKind::Codex => Some(Provider::Codex),
            AgentKind::Cursor => Some(Provider::Cursor),
            AgentKind::OpenCode => Some(Provider::OpenCode),
            AgentKind::Grok => Some(Provider::Grok),
            AgentKind::Devin => Some(Provider::Devin),
            AgentKind::Other(id) => Provider::for_id(id),
        }
    }
}

#[derive(Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Prompts {
    pub instructions: Arc<Vec<Instruction>>,
    pub turns: Arc<Vec<InjectedTurn>>,
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Instruction {
    pub source: String,
    pub text: Arc<str>,
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct InjectedTurn {
    pub number: usize,
    pub timestamp: Option<String>,
    pub context: Vec<InjectedPrompt>,
}

#[derive(Clone, Debug, Hash, PartialEq, Eq, Serialize, Deserialize)]
pub enum InjectedPrompt {
    Text(String),
    Hook(HookContext),
}

impl InjectedPrompt {
    pub fn text(&self) -> &str {
        match self {
            Self::Text(text) | Self::Hook(HookContext { text, .. }) => text,
        }
    }
}

type Stamp = (Option<SystemTime>, u64);

#[derive(Default)]
struct RecordedPrompts {
    instructions: Option<Arc<Vec<Instruction>>>,
    turns: Arc<Vec<InjectedTurn>>,
}

struct CachedTranscript {
    path: PathBuf,
    stamp: Stamp,
    provider: Provider,
    prompts: Arc<RecordedPrompts>,
}

#[derive(Default)]
pub struct Reader {
    files: HashMap<PathBuf, (Stamp, Arc<str>)>,
    transcript: Option<CachedTranscript>,
}

impl Reader {
    pub fn read(&mut self, home: &Path, query: &Query, filesystem: &Filesystem) -> Prompts {
        let _span = crate::dlog::slow("session_prompts.read");
        let paths = SessionPaths::new(query, filesystem);
        let recorded = transcript_path(home, query, &paths)
            .and_then(|path| self.recorded(&path, query.provider).ok())
            .unwrap_or_default();
        let instructions = recorded
            .instructions
            .clone()
            .unwrap_or_else(|| Arc::new(self.instructions(query.provider, &paths)));
        let turns = recorded.turns.clone();
        crate::dlog::kv(
            "session_prompts.read",
            &[
                ("provider", &format!("{:?}", query.provider)),
                ("config", &paths.config.to_string_lossy()),
                (
                    "cwd",
                    &paths
                        .cwd
                        .as_deref()
                        .map(Path::to_string_lossy)
                        .unwrap_or_default(),
                ),
                ("instructions", &instructions.len().to_string()),
                ("turns", &turns.len().to_string()),
            ],
        );
        Prompts {
            instructions,
            turns,
        }
    }

    fn instructions(&mut self, provider: Provider, paths: &SessionPaths) -> Vec<Instruction> {
        let mut out = Vec::new();
        match provider {
            Provider::Claude => {
                let mut discovered = ClaudeMemory {
                    reader: self,
                    paths,
                    out: &mut out,
                    seen: HashSet::new(),
                };
                if let Some(managed) = &paths.managed {
                    discovered.add(&managed.join("CLAUDE.md"), 0, None);
                    let settings = managed.join("managed-settings.json");
                    if let Some((_, raw)) = discovered.reader.file(&settings) {
                        if let Ok(managed) = serde_json::from_str::<Value>(&raw) {
                            if let Some(text) = managed["claudeMd"]
                                .as_str()
                                .filter(|s| !s.trim().is_empty())
                            {
                                discovered.out.push(instruction(&settings, text));
                            }
                        }
                    }
                }
                discovered.add(&paths.config.join("CLAUDE.md"), 0, None);
                if let Some(cwd) = &paths.cwd {
                    let chain = directory_chain(cwd, true);
                    let boundary = (!discovered.external_imports_approved(&chain))
                        .then(|| cwd.canonicalize().unwrap_or_else(|_| cwd.to_owned()));
                    for dir in chain {
                        for name in ["CLAUDE.md", ".claude/CLAUDE.md", "CLAUDE.local.md"] {
                            discovered.add(&dir.join(name), 0, boundary.as_deref());
                        }
                    }
                }
            }
            Provider::Codex => {
                const NAMES: [&str; 2] = ["AGENTS.override.md", "AGENTS.md"];
                if let Some((path, text)) = self.first_file(&paths.config, NAMES) {
                    out.push(instruction(&path, &text));
                }
                if let Some(cwd) = &paths.cwd {
                    let settings: CodexSettings = self
                        .file(&paths.config.join("config.toml"))
                        .and_then(|(_, raw)| toml::from_str(&raw).ok())
                        .unwrap_or_default();
                    let mut remaining = settings.project_doc_max_bytes.unwrap_or(32 * 1024);
                    for dir in directory_chain(cwd, false) {
                        if remaining == 0 {
                            break;
                        }
                        let names = NAMES.into_iter().chain(
                            settings
                                .project_doc_fallback_filenames
                                .iter()
                                .map(String::as_str)
                                .filter(|name| {
                                    !name.is_empty()
                                        && !name.contains(['/', '\\'])
                                        && !matches!(*name, "." | "..")
                                }),
                        );
                        if let Some((path, text)) = self.first_file(dir, names) {
                            remaining = remaining.saturating_sub(text.trim().len());
                            out.push(instruction(&path, &text));
                        }
                    }
                }
            }
            Provider::Antigravity => {
                if let Some(cwd) = &paths.cwd {
                    let mut seen = HashSet::new();
                    for dir in directory_chain(cwd, false) {
                        for name in ["GEMINI.md", "AGENTS.md"] {
                            let path = dir.join(name);
                            if let Some((target, raw)) = self.file(&path) {
                                if !raw.trim().is_empty() && seen.insert(target) {
                                    out.push(instruction(&path, &raw));
                                }
                            }
                        }
                    }
                }
            }
            Provider::Cursor => {
                let mut files = rule_files(&paths.config, "mdc", usize::MAX);
                if let Some(cwd) = &paths.cwd {
                    let dirs = directory_chain(cwd, false);
                    files.extend(rule_files(&dirs[0].join(".cursor"), "mdc", usize::MAX));
                    files.push(dirs[0].join("CLAUDE.md"));
                    files.extend(dirs.into_iter().map(|dir| dir.join("AGENTS.md")));
                }
                return self.instruction_files(files);
            }
            Provider::OpenCode => {
                let mut files = vec![paths.config.join("AGENTS.md")];
                if let Some(cwd) = &paths.cwd {
                    if cwd.starts_with(&paths.home) {
                        files.extend(
                            cwd.ancestors()
                                .take_while(|dir| *dir != paths.home.as_path())
                                .map(|dir| dir.join("AGENTS.md")),
                        );
                    } else {
                        let dirs = directory_chain(cwd, false);
                        if dirs[0].join(".git").exists() {
                            files.extend(dirs.into_iter().rev().map(|dir| dir.join("AGENTS.md")));
                        }
                    }
                }
                return self.instruction_files(files);
            }
            Provider::Grok => {
                let mut files = vec![paths.config.join("AGENTS.md")];
                files.extend(rule_files(&paths.config, "md", 1));
                if let Some(cwd) = &paths.cwd {
                    for dir in directory_chain(cwd, false) {
                        files.push(dir.join("AGENTS.md"));
                        files.extend(rule_files(&dir.join(".grok"), "md", 1));
                    }
                }
                return self.instruction_files(files);
            }
            Provider::Devin => {
                let mut files = vec![paths.config.join("AGENTS.md")];
                if let Some(cwd) = &paths.cwd {
                    for dir in directory_chain(cwd, false) {
                        files.push(dir.join("AGENTS.md"));
                    }
                }
                return self.instruction_files(files);
            }
        }
        out
    }

    fn instruction_files(&mut self, files: Vec<PathBuf>) -> Vec<Instruction> {
        let mut seen = HashSet::new();
        files
            .into_iter()
            .filter_map(|path| {
                let (target, text) = self.file(&path)?;
                (!text.trim().is_empty() && seen.insert(target)).then(|| instruction(&path, &text))
            })
            .collect()
    }

    fn first_file<'a>(
        &mut self,
        dir: &Path,
        names: impl IntoIterator<Item = &'a str>,
    ) -> Option<(PathBuf, Arc<str>)> {
        names.into_iter().find_map(|name| {
            let path = dir.join(name);
            let (_, text) = self.file(&path)?;
            (!text.trim().is_empty()).then_some((path, text))
        })
    }

    fn file(&mut self, path: &Path) -> Option<(PathBuf, Arc<str>)> {
        let (target, stamp) = readable_file(path)
            .inspect_err(|error| {
                if error.kind() != io::ErrorKind::NotFound {
                    log_file_error("session_prompts.file_error", path, error);
                }
            })
            .ok()?;
        if let Some((_, text)) = self.files.get(&target).filter(|(old, _)| *old == stamp) {
            return Some((target, text.clone()));
        }
        let text: Arc<str> = fs::read_to_string(&target)
            .inspect_err(|error| log_file_error("session_prompts.file_error", path, error))
            .ok()?
            .into();
        self.files.insert(target.clone(), (stamp, text.clone()));
        Some((target, text))
    }

    fn recorded(&mut self, path: &Path, provider: Provider) -> io::Result<Arc<RecordedPrompts>> {
        let result =
            (|| {
                let (target, stamp) = readable_file(path)?;
                if let Some(old) = self.transcript.as_ref().filter(|old| {
                    old.path == target && old.stamp == stamp && old.provider == provider
                }) {
                    return Ok(old.prompts.clone());
                }
                let reader = BufReader::new(File::open(&target)?);
                let prompts = Arc::new(if provider == Provider::Devin {
                    read_devin_transcript(reader)?
                } else {
                    read_transcript(reader, provider)?
                });
                self.transcript = Some(CachedTranscript {
                    path: target,
                    stamp,
                    provider,
                    prompts: prompts.clone(),
                });
                Ok(prompts)
            })();
        result.inspect_err(|error| log_file_error("session_prompts.transcript_error", path, error))
    }
}

fn log_file_error(event: &str, path: &Path, error: &io::Error) {
    crate::dlog::kv(
        event,
        &[
            ("path", &path.to_string_lossy()),
            ("error", &format!("{:?}", error.kind())),
        ],
    );
}

struct SessionPaths {
    home: PathBuf,
    cwd: Option<PathBuf>,
    config: PathBuf,
    managed: Option<PathBuf>,
}

impl SessionPaths {
    fn new(query: &Query, filesystem: &Filesystem) -> Self {
        let home = filesystem.home();
        let native_setting = |key| {
            (query.location == Location::Native && home == crate::sys::home_dir())
                .then(|| std::env::var_os(key))
                .flatten()
                .map(PathBuf::from)
                .filter(|path| path.is_absolute())
        };
        let (config, managed) = match query.provider {
            Provider::Claude | Provider::Codex => {
                let (provider, directory) = if query.provider == Provider::Claude {
                    (HookProvider::Claude, ".claude")
                } else {
                    (HookProvider::Codex, ".codex")
                };
                let config = filesystem
                    .config_override(provider)
                    .unwrap_or_else(|| home.join(directory));
                (config, filesystem.system(provider))
            }
            Provider::Antigravity => (home.join(".gemini/antigravity-cli"), None),
            Provider::Cursor => (home.join(".cursor"), None),
            Provider::Grok => (home.join(".grok"), None),
            Provider::OpenCode => {
                let config = native_setting("OPENCODE_CONFIG_DIR").unwrap_or_else(|| {
                    native_setting("XDG_CONFIG_HOME")
                        .unwrap_or_else(|| home.join(".config"))
                        .join("opencode")
                });
                (config, None)
            }
            Provider::Devin => {
                let config = if cfg!(windows) && query.location == Location::Native {
                    native_setting("APPDATA").unwrap_or_else(|| home.join("AppData/Roaming"))
                } else {
                    home.join(".config")
                };
                (config.join("devin"), None)
            }
        };
        Self {
            home: home.to_owned(),
            cwd: query
                .cwd
                .as_deref()
                .and_then(|cwd| filesystem.project(cwd, &query.location)),
            config,
            managed,
        }
    }
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct CodexSettings {
    project_doc_max_bytes: Option<usize>,
    project_doc_fallback_filenames: Vec<String>,
}

fn directory_chain(cwd: &Path, claude: bool) -> Vec<&Path> {
    let mut dirs = vec![cwd];
    if !cwd.join(".git").exists() {
        for dir in cwd.ancestors().skip(1) {
            dirs.push(dir);
            if dir.join(".git").exists() {
                break;
            }
        }
        if !claude && dirs.last().is_some_and(|dir| !dir.join(".git").exists()) {
            dirs.truncate(1);
        }
    }
    dirs.reverse();
    dirs
}

fn rule_files(config: &Path, extension: &str, depth: usize) -> Vec<PathBuf> {
    walkdir::WalkDir::new(config.join("rules"))
        .min_depth(1)
        .max_depth(depth)
        .sort_by_file_name()
        .into_iter()
        .filter_entry(|entry| !credential_path(&entry.path().to_string_lossy()))
        .filter_map(Result::ok)
        .filter(|entry| {
            (entry.file_type().is_file() || entry.path_is_symlink())
                && entry
                    .path()
                    .extension()
                    .is_some_and(|suffix| suffix == extension)
        })
        .map(walkdir::DirEntry::into_path)
        .collect()
}

struct ClaudeMemory<'a> {
    reader: &'a mut Reader,
    paths: &'a SessionPaths,
    out: &'a mut Vec<Instruction>,
    seen: HashSet<PathBuf>,
}

impl ClaudeMemory<'_> {
    fn external_imports_approved(&mut self, chain: &[&Path]) -> bool {
        let Ok(raw) = fs::read_to_string(self.paths.home.join(".claude.json")) else {
            return false;
        };
        let Ok(config) = serde_json::from_str::<Value>(&raw) else {
            return false;
        };
        chain
            .iter()
            .rev()
            .find_map(|dir| {
                config["projects"][source_path(dir)]["hasClaudeMdExternalIncludesApproved"]
                    .as_bool()
            })
            .unwrap_or(false)
    }

    fn add(&mut self, path: &Path, depth: u8, boundary: Option<&Path>) {
        // Check the resolved path before reading an unapproved external import.
        if depth > 0
            && boundary
                .is_some_and(|root| path.canonicalize().map_or(true, |p| !p.starts_with(root)))
        {
            return;
        }
        let Some((target, raw)) = self.reader.file(path) else {
            return;
        };
        if raw.trim().is_empty() || !self.seen.insert(target.clone()) {
            return;
        }
        // The source file is shown whole, followed by its imports in reference order.
        self.out
            .push(instruction(if depth == 0 { path } else { &target }, &raw));
        // Claude documents a maximum of four hops from the original memory file.
        if depth < 4 {
            for import in imports(&raw) {
                self.add(&self.resolve(path, &import), depth + 1, boundary);
            }
        }
    }

    fn resolve(&self, source: &Path, import: &str) -> PathBuf {
        if let Some(relative) = import.strip_prefix("~/") {
            return self.paths.home.join(relative);
        }
        if import.starts_with('/') {
            if let Some((distro, _)) = location::unc_linux(&self.paths.home.to_string_lossy()) {
                if let Ok(path) = location::wsl_unc(import, &distro) {
                    return PathBuf::from(path);
                }
            }
        }
        source.parent().unwrap_or(&self.paths.home).join(import)
    }
}

fn imports(text: &str) -> Vec<String> {
    static IMPORT: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r#"(?m)(?:^|[\s(\[])@((?:\\ |[^\s`"'<>|])+)"#).unwrap());
    let mut ignored = Vec::new();
    let mut block = None;
    for (event, range) in Parser::new(text).into_offset_iter() {
        match event {
            Event::Start(Tag::CodeBlock(_) | Tag::HtmlBlock) => block = Some(range.start),
            Event::End(TagEnd::CodeBlock | TagEnd::HtmlBlock) => {
                if let Some(start) = block.take() {
                    ignored.push(start..range.end);
                }
            }
            Event::Code(_) => ignored.push(range),
            _ => {}
        }
    }
    IMPORT
        .captures_iter(text)
        .filter_map(|capture| {
            let path = capture.get(1)?;
            (!ignored.iter().any(|range| range.contains(&path.start()))).then(|| {
                path.as_str()
                    .trim_end_matches([',', ';', '.', ')', ']'])
                    .replace("\\ ", " ")
            })
        })
        .collect()
}

fn source_path(path: &Path) -> String {
    let display = path.to_string_lossy();
    let display = if let Some(unc) = display.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{unc}").into()
    } else if let Some(drive) = display.strip_prefix(r"\\?\") {
        drive.to_owned().into()
    } else {
        display
    };
    location::unc_linux(&display).map_or_else(|| display.into_owned(), |(_, linux)| linux)
}

fn instruction(path: &Path, text: &str) -> Instruction {
    Instruction {
        source: redact(&source_path(path)),
        text: redact(text).into(),
    }
}

fn readable_file(path: &Path) -> io::Result<(PathBuf, Stamp)> {
    let denied = || io::Error::from(io::ErrorKind::PermissionDenied);
    if credential_path(&path.to_string_lossy()) {
        return Err(denied());
    }
    let target = path.canonicalize().or_else(|error| {
        wsl_link_target(path).map_or(Err(error), |target| target.canonicalize())
    })?;
    if credential_path(&target.to_string_lossy()) {
        return Err(denied());
    }
    let meta = target.metadata()?;
    if !meta.is_file() {
        return Err(io::Error::from(io::ErrorKind::InvalidInput));
    }
    Ok((target, (meta.modified().ok(), meta.len())))
}

fn credential_path(path: &str) -> bool {
    path.split(['/', '\\', ':']).any(|part| {
        let part = part.to_ascii_lowercase();
        matches!(
            part.as_str(),
            ".aws"
                | ".ssh"
                | ".gnupg"
                | "gcloud"
                | "keyrings"
                | "credentials"
                | ".credentials"
                | "secrets"
                | ".secrets"
                | "auth.json"
                | ".claude.json"
                | "oauth.json"
                | "oauth_creds.json"
                | "tokens.json"
                | "hosts.yml"
                | "login data"
                | ".netrc"
                | "_netrc"
                | ".npmrc"
                | ".pypirc"
                | ".git-credentials"
                | "login.keychain-db"
                | "shadow"
                | "gshadow"
        ) || part.starts_with(".env.")
            || part == ".env"
            || part.starts_with("credentials.")
            || part.starts_with(".credentials.")
            || part.ends_with("_credentials.json")
            || part.starts_with("secrets.")
            || part.starts_with("id_rsa")
            || part.starts_with("id_ed25519")
            || part.starts_with("id_ecdsa")
            || [".pem", ".key", ".p12", ".pfx", ".kdbx"]
                .iter()
                .any(|suffix| part.ends_with(suffix))
    })
}

fn redact(text: &str) -> String {
    static PRIVATE_KEY: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
            r"(?s)-----BEGIN [^\r\n-]*PRIVATE KEY-----.*?(?:-----END [^\r\n-]*PRIVATE KEY-----|\z)",
        )
        .unwrap()
    });
    static TOKEN: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?i)\b(?:sk-[a-z0-9_-]{10,}|(?:gh[pousr]_|github_pat_|xox[baprs]-|AIza|AKIA|ASIA|ya29\.|eyJ)[a-z0-9_.-]{12,})\b").unwrap()
    });
    static ASSIGNMENT: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r#"(?i)(\b(?:[a-z0-9_-]*(?:api[_-]?key|token|secret|password|passwd|credential|private[_-]?key)|cookie|set-cookie|authorization)["']?\s*[:=][ \t]*)(?:"(?:\\.|[^"\\\r\n])*"|'(?:\\.|[^'\\\r\n])*'|(?:bearer|basic)[ \t]+[^\s,;<>]+|[^\s,;<>]+)"#).unwrap()
    });
    static AUTH: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?i)\b(bearer|basic)[ \t]+[a-z0-9_./+=-]{12,}").unwrap());
    static URL_AUTH: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?i)([a-z][a-z0-9+.-]*://)[^/\s:@]+:[^/\s@]+@").unwrap());
    static COOKIE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?im)^([ \t]*(?:set-cookie|cookie)[ \t]*:[ \t]*).+").unwrap()
    });
    let private = PRIVATE_KEY.replace_all(text, "[伏字]");
    let cookies = COOKIE.replace_all(&private, "${1}[伏字]");
    let named = ASSIGNMENT.replace_all(&cookies, "${1}[伏字]");
    let auth = AUTH.replace_all(&named, "${1} [伏字]");
    let url = URL_AUTH.replace_all(&auth, "${1}[伏字]@");
    TOKEN.replace_all(&url, "[伏字]").into_owned()
}

fn transcript_path(home: &Path, query: &Query, paths: &SessionPaths) -> Option<PathBuf> {
    if matches!(
        query.provider,
        Provider::Cursor | Provider::OpenCode | Provider::Grok
    ) {
        return None;
    }
    let native_id = query
        .native_id
        .clone()
        .or_else(|| crate::event_replay::native_session_id(home, &query.thread));
    let id = native_id.as_deref().unwrap_or(&query.thread);
    let runtime = match query.provider {
        Provider::Claude => "claude",
        Provider::Codex => "codex",
        Provider::Antigravity => {
            let id = uuid::Uuid::parse_str(id).ok()?;
            return Some(
                paths
                    .config
                    .join("brain")
                    .join(id.to_string())
                    .join(".system_generated/logs/transcript.jsonl"),
            )
            .filter(|path| path.is_file());
        }
        Provider::Devin => {
            if id.is_empty()
                || !id
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
            {
                return None;
            }
            let path = paths
                .home
                .join(".local/share/devin/cli/transcripts")
                .join(format!("{id}.json"));
            return path.is_file().then_some(path);
        }
        Provider::Cursor | Provider::OpenCode | Provider::Grok => return None,
    };
    let in_location = |path: &Path| {
        let unc = location::unc_linux(&path.to_string_lossy());
        path.is_absolute()
            && match &query.location {
                Location::Native => unc.is_none(),
                Location::Wsl { distro } => {
                    unc.is_some_and(|(found, _)| found.eq_ignore_ascii_case(distro))
                }
            }
    };
    if let Some(path) =
        scan::transcript_path(runtime, id, in_location).filter(|path| path.is_file())
    {
        return Some(path);
    }
    match query.provider {
        Provider::Claude => crate::agent::claude::transcript_path(
            &paths.config.join("projects"),
            paths.cwd.as_deref().map(source_path).as_deref(),
            id,
        ),
        Provider::Codex => {
            let id = uuid::Uuid::parse_str(id).ok()?;
            let suffix = format!("-{id}.jsonl");
            ["sessions", "archived_sessions"]
                .into_iter()
                .find_map(|dir| {
                    let mut visited = HashMap::new();
                    walkdir::WalkDir::new(paths.config.join(dir))
                        .max_depth(4)
                        .follow_links(true)
                        .into_iter()
                        .filter_entry(|entry| !entry.file_type().is_dir()
                            || scan::visit_session_dir(entry.path(), entry.depth(), &mut visited))
                        .filter_map(Result::ok)
                        .find(|entry| {
                            entry.file_name().to_string_lossy().ends_with(&suffix)
                                && entry.path().is_file()
                        })
                        .map(walkdir::DirEntry::into_path)
                })
        }
        _ => None,
    }
}

#[derive(Default)]
struct Transcript {
    number: usize,
    timestamp: Option<String>,
    context: Vec<InjectedPrompt>,
    seen: HashSet<InjectedPrompt>,
    turns: Vec<InjectedTurn>,
    instructions: Option<Arc<Vec<Instruction>>>,
    assistant_seen: bool,
    awaiting_user: bool,
}

impl Transcript {
    fn start(&mut self, at: Option<&str>) {
        if self.awaiting_user {
            self.awaiting_user = false;
        } else if self.number != 0 {
            self.finish_turn();
            self.number += 1;
        } else {
            self.number = 1;
        }
        if let Some(at) = at {
            self.timestamp = Some(at.to_owned());
        }
    }

    fn session_start(&mut self) {
        if self.assistant_seen {
            self.finish_turn();
            self.number += 1;
            self.awaiting_user = true;
        }
    }

    fn add(&mut self, text: &str, at: Option<&str>) {
        let text = redact(&decode_message_entities(text.trim()));
        self.add_prompt(InjectedPrompt::Text(text), at);
    }

    fn add_prompt(&mut self, prompt: InjectedPrompt, at: Option<&str>) {
        if !prompt.text().is_empty() && self.seen.insert(prompt.clone()) {
            if self.timestamp.is_none() {
                self.timestamp = at.map(str::to_owned);
            }
            self.context.push(prompt);
        }
    }

    fn finish_turn(&mut self) {
        if !self.context.is_empty() {
            self.turns.push(InjectedTurn {
                number: self.number.max(1),
                timestamp: self.timestamp.take(),
                context: std::mem::take(&mut self.context),
            });
        }
        self.seen.clear();
        self.timestamp = None;
        self.assistant_seen = false;
    }
}

fn read_transcript(mut reader: impl BufRead, provider: Provider) -> io::Result<RecordedPrompts> {
    let mut transcript = Transcript::default();
    let mut line = Vec::new();
    while reader.read_until(b'\n', &mut line)? != 0 {
        let parsed = serde_json::from_slice::<Value>(&line);
        line.clear();
        let Ok(record) = parsed else { continue };
        let at = record["timestamp"]
            .as_str()
            .or_else(|| record["created_at"].as_str())
            .filter(|at| recorded_timestamp(at));
        match provider {
            Provider::Claude => claude_record(&record, at, &mut transcript),
            Provider::Codex => codex_record(&record, at, &mut transcript),
            Provider::Antigravity => match record["type"].as_str() {
                Some("USER_INPUT") => transcript.start(at),
                Some("SYSTEM_MESSAGE") => {
                    if let Some(text) = record["content"].as_str() {
                        transcript.add(text, at);
                    }
                }
                _ => {}
            },
            Provider::Cursor | Provider::OpenCode | Provider::Grok | Provider::Devin => {}
        }
    }
    transcript.finish_turn();
    Ok(RecordedPrompts {
        instructions: transcript.instructions,
        turns: transcript.turns.into(),
    })
}

fn recorded_timestamp(at: &str) -> bool {
    at.len() <= 35
        && at
            .bytes()
            .all(|b| b.is_ascii_digit() || b"-T:.Z+ ".contains(&b))
        && scan::datetime_ms(at).is_some()
}

fn read_devin_transcript(reader: impl io::Read) -> io::Result<RecordedPrompts> {
    #[derive(Deserialize)]
    struct DevinTranscript {
        steps: Vec<DevinStep>,
    }

    #[derive(Deserialize)]
    struct DevinStep {
        source: String,
        timestamp: String,
        message: String,
    }

    let record: DevinTranscript = serde_json::from_reader(reader)?;
    let mut transcript = Transcript::default();
    for step in record.steps {
        let at = recorded_timestamp(&step.timestamp).then_some(step.timestamp.as_str());
        match step.source.as_str() {
            "user" => transcript.start(at),
            "agent" if transcript.number == 0 => transcript.start(None),
            "system" => transcript.add(&step.message, at),
            _ => {}
        }
    }
    transcript.finish_turn();
    Ok(RecordedPrompts {
        instructions: None,
        turns: transcript.turns.into(),
    })
}

fn claude_record(record: &Value, at: Option<&str>, transcript: &mut Transcript) {
    if record["isVisibleInTranscriptOnly"] == true {
        return;
    }
    match record["type"].as_str() {
        Some("user") => {
            let content = &record["message"]["content"];
            let blocks = content.as_array().into_iter().flatten();
            let tool_result = record.get("toolUseResult").is_some()
                || blocks.clone().any(|block| block["type"] == "tool_result");
            let meta = record["isMeta"] == true
                || record["turnCompanion"] == true
                || record["isCompactSummary"] == true;
            let strings = text_blocks(content);
            let starts_turn = !tool_result
                && !meta
                && (strings.iter().any(|text| {
                    let text = text.trim();
                    text.starts_with("<command-name>")
                        || (injected_user_turn(text).is_none()
                            && !REMINDER.replace_all(text, "").trim().is_empty())
                }) || blocks
                    .clone()
                    .any(|block| matches!(block["type"].as_str(), Some("image" | "document"))));
            if starts_turn {
                transcript.start(at);
            }
            for text in strings {
                let text = text.trim();
                let label = injected_user_turn(text);
                if label == Some("システムからの通知") || text.starts_with("<task-notification>")
                {
                    transcript.add(text, at);
                } else if text.starts_with("<command-name>") {
                    if let Some((name, _)) = text.split_once("</command-name>") {
                        transcript.add(&format!("{name}</command-name>"), at);
                    }
                } else if label.is_none() && meta && !tool_result {
                    transcript.add(text, at);
                } else {
                    reminders(text, at, transcript);
                }
            }
            for block in blocks.filter(|block| block["type"] == "tool_result") {
                for text in text_blocks(&block["content"]) {
                    reminders(text, at, transcript);
                }
            }
        }
        Some("assistant") => transcript.assistant_seen = true,
        Some("attachment") if record["attachment"]["type"] != "hook_additional_context" =>
            claude_attachment(record, at, transcript),
        Some("attachment" | "system") => {
            for context in claude_hook_contexts(record) {
                if context.event == "SessionStart" {
                    transcript.session_start();
                }
                transcript.add_prompt(InjectedPrompt::Hook(context), at);
            }
        }
        _ => {}
    }
}

fn claude_attachment(record: &Value, at: Option<&str>, transcript: &mut Transcript) {
    let attachment = &record["attachment"];
    let kind = attachment["type"].as_str();
    if kind == Some("instructions") {
        if let Some(files) = attachment["files"].as_array() {
            let instructions: Vec<_> = files
                .iter()
                .filter_map(|file| {
                    let path = file["path"]
                        .as_str()
                        .filter(|path| !path.is_empty() && !credential_path(path))?;
                    let text = file["content"]
                        .as_str()
                        .filter(|text| !text.trim().is_empty())?;
                    Some(Instruction {
                        source: redact(path),
                        text: redact(text).into(),
                    })
                })
                .collect();
            if transcript.instructions.is_none() {
                // The first snapshot records which startup files Claude actually loaded.
                transcript.instructions = Some(instructions.into());
            } else if transcript.instructions.as_deref() != Some(&instructions) {
                for file in instructions {
                    transcript.add(&format!("{}\n\n{}", file.source, file.text), at);
                }
            }
            return;
        }
    }
    // Rendered queued prompts can contain the entire text typed by the user.
    if kind == Some("queued_command")
        || record["renderedInHumanTurn"] == true
        || kind == Some("credential_org")
        || attachment_has_credentials(attachment)
    {
        return;
    }
    if let Some(parts) = record["rendered"]
        .as_array()
        .filter(|parts| !parts.is_empty())
    {
        for text in parts.iter().filter_map(|part| part["content"].as_str()) {
            transcript.add(text, at);
        }
        return;
    }
    let content = match kind {
        Some("prompt_snapshot") => &attachment["systemPrompt"],
        Some("silent_turn_reminder") => &attachment["text"],
        Some("file") => {
            let content = &attachment["content"];
            if content["type"] == "text" {
                if let Some(text) = content["file"]["content"].as_str() {
                    transcript.add(text, at);
                }
            }
            return;
        }
        Some("invoked_skills") => {
            for text in attachment["skills"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|skill| skill["content"].as_str())
            {
                transcript.add(text, at);
            }
            return;
        }
        _ => return,
    };
    for text in text_blocks(content) {
        transcript.add(text, at);
    }
}

fn attachment_has_credentials(value: &Value) -> bool {
    match value {
        Value::Array(items) => items.iter().any(attachment_has_credentials),
        Value::Object(fields) => fields.iter().any(|(key, field)| {
            (matches!(
                key.as_str(),
                "path" | "filePath" | "displayPath" | "filename" | "file_path"
            ) && field.as_str().is_some_and(credential_path))
                || (field.is_object() || field.is_array()) && attachment_has_credentials(field)
        }),
        _ => false,
    }
}

pub(crate) fn recorded_hook_context(event: &str, text: &str) -> Option<HookContext> {
    let text = redact(&decode_message_entities(text.trim()));
    (!event.is_empty() && !text.is_empty()).then(|| HookContext { event: event.to_owned(), text })
}

pub(crate) fn codex_hook_contexts(item: &Value) -> impl Iterator<Item = HookContext> + '_ {
    item["fragments"].as_array().into_iter().flatten().filter_map(|fragment| {
        // Codex stores the hook event as the prefix of the run ID.
        let (kind, _) = fragment["hookRunId"].as_str()?.split_once(':')?;
        let event = match kind {
            "session_start" => "SessionStart",
            "session_end" => "SessionEnd",
            "user_prompt_submit" => "UserPromptSubmit",
            "pre_model_request" => "PreModelRequest",
            "post_model_request" => "PostModelRequest",
            "pre_tool_use" => "PreToolUse",
            "permission_request" => "PermissionRequest",
            "post_tool_use" => "PostToolUse",
            "pre_compact" => "PreCompact",
            "post_compact" => "PostCompact",
            "subagent_start" => "SubagentStart",
            "subagent_stop" => "SubagentStop",
            "stop" => "Stop",
            "interrupt" => "Interrupt",
            _ => return None,
        };
        recorded_hook_context(event, fragment["text"].as_str()?)
    })
}

pub(crate) fn claude_hook_contexts(record: &Value) -> Vec<HookContext> {
    match record["type"].as_str() {
        Some("attachment")
            if record["attachment"]["type"] == "hook_additional_context"
                && record["isVisibleInTranscriptOnly"] != true
                && record["renderedInHumanTurn"] != true
                && !attachment_has_credentials(&record["attachment"]) =>
        {
            let attachment = &record["attachment"];
            let Some(event) = attachment["hookEvent"].as_str() else { return Vec::new() };
            text_blocks(&attachment["content"]).into_iter()
                .filter_map(|text| recorded_hook_context(event, text))
                .collect()
        }
        Some("system") if record["subtype"] == "hook_response"
            && (record["outcome"] == "success"
                || (record["outcome"].is_null() && record["exit_code"] == 0)) =>
        {
            let Some(event) = record["hook_event"].as_str() else { return Vec::new() };
            let allows_stdout = matches!(
                event, "SessionStart" | "UserPromptSubmit" | "UserPromptExpansion" | "PostModelSwitch"
            );
            record["stdout"].as_str()
                .and_then(|stdout| hook_context(stdout, allows_stdout))
                .and_then(|text| recorded_hook_context(event, &text))
                .into_iter().collect()
        }
        _ => Vec::new(),
    }
}

fn hook_context(output: &str, allows_stdout: bool) -> Option<String> {
    let output = output.trim();
    if let Ok(value) = serde_json::from_str::<Value>(output) {
        return value
            .pointer("/hookSpecificOutput/additionalContext")
            .or_else(|| value.get("additionalContext"))
            .and_then(Value::as_str)
            .map(str::to_owned);
    }
    (allows_stdout && !output.is_empty() && !output.starts_with('{')).then(|| output.to_owned())
}

static REMINDER: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?s)<system-reminder>.*?</system-reminder>|<system_reminder>.*?</system_reminder>")
        .unwrap()
});

fn reminders(text: &str, at: Option<&str>, transcript: &mut Transcript) {
    for matched in REMINDER.find_iter(text) {
        transcript.add(matched.as_str(), at);
    }
}

fn text_blocks(value: &Value) -> Vec<&str> {
    if let Some(text) = value.as_str() {
        return vec![text];
    }
    value
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|part| {
            part.as_str().or_else(|| {
                matches!(part["type"].as_str(), Some("text" | "input_text"))
                    .then(|| part["text"].as_str())
                    .flatten()
            })
        })
        .collect()
}

fn codex_record(record: &Value, at: Option<&str>, transcript: &mut Transcript) {
    let payload = &record["payload"];
    match (record["type"].as_str(), payload["type"].as_str()) {
        (Some("session_meta"), _) => {
            if let Some(text) = payload["base_instructions"].as_str() {
                transcript.add(text, at);
            }
        }
        (Some("event_msg"), Some("task_started" | "turn_started")) => transcript.start(at),
        (Some("event_msg"), Some("item_completed"))
            if payload["item"]["type"] == "HookPrompt" =>
        {
            for context in codex_hook_contexts(&payload["item"]) {
                transcript.add_prompt(InjectedPrompt::Hook(context), at);
            }
        }
        (Some("response_item"), Some("message")) => match payload["role"].as_str() {
            Some("developer" | "system") => {
                for text in text_blocks(&payload["content"]) {
                    transcript.add(text, at);
                }
            }
            Some("user") => {
                let kinds = payload
                    .pointer("/internal_chat_message_metadata_passthrough/content_item_kinds")
                    .and_then(Value::as_array);
                for (index, block) in payload["content"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .enumerate()
                {
                    let Some(text) = block["text"].as_str() else {
                        continue;
                    };
                    let kind = kinds
                        .and_then(|kinds| kinds.get(index))
                        .and_then(Value::as_str);
                    if matches!(
                        kind,
                        Some("agents_md.instructions" | "environments.environment_context")
                    ) || kind.is_none()
                        && text.trim_start().starts_with("<environment_context>")
                        && text.trim_end().ends_with("</environment_context>")
                    {
                        transcript.add(text, at);
                    }
                }
            }
            _ => {}
        },
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn write(root: &Path, name: &str, contents: &str) {
        let path = root.join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, contents).unwrap();
    }

    fn sources(rows: &[Instruction], root: &Path) -> Vec<String> {
        let root = fs::canonicalize(root).unwrap();
        rows.iter()
            .map(|row| {
                fs::canonicalize(&row.source)
                    .unwrap()
                    .strip_prefix(&root)
                    .unwrap()
                    .to_string_lossy()
                    .replace('\\', "/")
            })
            .collect()
    }

    #[test]
    fn new_providers_read_instruction_files_for_the_selected_workspace() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path();
        for file in [
            ".cursor/rules/user.mdc",
            ".cursor/rules/ignored.md",
            ".config/opencode/AGENTS.md",
            ".config/devin/AGENTS.md",
            ".grok/rules/user.md",
            ".grok/rules/nested/ignored.md",
            "work/AGENTS.md",
            "work/repo/.git",
            "work/repo/AGENTS.md",
            "work/repo/CLAUDE.md",
            "work/repo/.cursor/rules/nested/project.mdc",
            "work/repo/.grok/rules/project.md",
            "work/repo/pkg/AGENTS.md",
            "work/repo/sibling/AGENTS.md",
        ] {
            write(home, file, "instructions");
        }
        let filesystem = crate::session_hooks::Filesystems::default()
            .resolve(home.to_owned(), &Location::Native)
            .unwrap();
        let cases: [(_, _, &[&str]); 4] = [
            (
                AgentKind::Cursor,
                "cursor",
                &[
                    ".cursor/rules/user.mdc",
                    "work/repo/.cursor/rules/nested/project.mdc",
                    "work/repo/CLAUDE.md",
                    "work/repo/AGENTS.md",
                    "work/repo/pkg/AGENTS.md",
                ],
            ),
            (
                AgentKind::OpenCode,
                "opencode",
                &[
                    ".config/opencode/AGENTS.md",
                    "work/repo/pkg/AGENTS.md",
                    "work/repo/AGENTS.md",
                    "work/AGENTS.md",
                ],
            ),
            (
                AgentKind::Grok,
                "grok",
                &[
                    ".grok/rules/user.md",
                    "work/repo/AGENTS.md",
                    "work/repo/.grok/rules/project.md",
                    "work/repo/pkg/AGENTS.md",
                ],
            ),
            (
                AgentKind::Devin,
                "devin",
                &[
                    if cfg!(windows) {
                        "AppData/Roaming/devin/AGENTS.md"
                    } else {
                        ".config/devin/AGENTS.md"
                    },
                    "work/repo/AGENTS.md",
                    "work/repo/pkg/AGENTS.md",
                ],
            ),
        ];
        if cfg!(windows) {
            write(home, "AppData/Roaming/devin/AGENTS.md", "instructions");
        }
        let mut reader = Reader::default();
        for (agent, id, expected) in cases {
            let provider = Query::provider(&agent).unwrap();
            assert_eq!(Provider::for_id(id), Some(provider));
            let prompts = reader.read(
                home,
                &Query {
                    provider,
                    location: Location::Native,
                    cwd: Some(home.join("work/repo/pkg")),
                    thread: "missing".into(),
                    native_id: None,
                },
                &filesystem,
            );
            assert_eq!(sources(&prompts.instructions, home), expected);
            assert!(prompts.turns.is_empty());
        }
    }

    #[test]
    fn devin_reads_system_steps_for_the_native_session_in_turn_order() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path();
        let filesystem = crate::session_hooks::Filesystems::default()
            .resolve(home.to_owned(), &Location::Native)
            .unwrap();
        write(
            home,
            ".local/share/devin/cli/transcripts/quiet-river.json",
            r#"{
            "session_id":"quiet-river",
            "steps":[
                {"source":"system","timestamp":"2026-10-02T04:04:32.258323914+00:00","message":"initial instructions"},
                {"source":"agent","timestamp":"2026-10-02T04:04:33+00:00","message":"assistant output"},
                {"source":"user","timestamp":"2026-10-02T04:04:34+00:00","message":"typed question"},
                {"source":"system","timestamp":"2026-10-02T04:04:35+00:00","message":"<rules>project rules</rules>\nAPI_KEY=example-secret"},
                {"source":"user","timestamp":"2026-10-02T04:04:36+00:00","message":"another question"}
            ]
        }"#,
        );
        let mut reader = Reader::default();
        let mut query = Query {
            provider: Provider::Devin,
            location: Location::Native,
            cwd: None,
            thread: "h-managed".into(),
            native_id: Some("quiet-river".into()),
        };
        let prompts = reader.read(home, &query, &filesystem);
        assert_eq!(
            &*prompts.turns,
            &[
                InjectedTurn {
                    number: 1,
                    timestamp: Some("2026-10-02T04:04:32.258323914+00:00".into()),
                    context: vec![InjectedPrompt::Text("initial instructions".into())],
                },
                InjectedTurn {
                    number: 2,
                    timestamp: Some("2026-10-02T04:04:34+00:00".into()),
                    context: vec![InjectedPrompt::Text(
                        "<rules>project rules</rules>\nAPI_KEY=[伏字]".into()
                    )],
                },
            ]
        );
        query.native_id = Some("missing".into());
        assert_eq!(reader.read(home, &query, &filesystem), Prompts::default());
        query.native_id = Some("../transcripts/quiet-river".into());
        assert_eq!(reader.read(home, &query, &filesystem), Prompts::default());
    }

    #[test]
    fn claude_memory_walks_in_order_and_resolves_imports_to_four_hops() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        write(root, "managed/CLAUDE.md", "managed");
        write(
            root,
            "managed/managed-settings.json",
            r#"{"claudeMd":"managed inline rules","env":{"KEY":"ignored"}}"#,
        );
        write(root, "home/.claude/CLAUDE.md", "@~/user.md");
        write(root, "home/user.md", "user rules");
        write(root, "repo/.git", "gitdir: /worktrees/repo");
        write(root, "CLAUDE.md", "outside repo");
        write(root, "repo/CLAUDE.md", "repo rules");
        write(root, "repo/.claude/CLAUDE.md", "project rules");
        write(root, "repo/CLAUDE.local.md", "local rules");
        write(root, "repo/pkg/CLAUDE.md",
            "See @docs/instructions\\ file.md and @another.md.\n`@inline.md`\n\x60\x60\x60\n@fenced.md\n\x60\x60\x60\n@../../home/user.md\n@.env.local");
        write(
            root,
            "repo/pkg/docs/instructions file.md",
            "@b.md @../another.md",
        );
        write(root, "repo/pkg/docs/b.md", "@c.md @../CLAUDE.md");
        write(root, "repo/pkg/docs/c.md", "@d.md");
        write(root, "repo/pkg/docs/d.md", "@e.md");
        for name in ["docs/e.md", "inline.md", "fenced.md", ".env.local"] {
            write(root, &format!("repo/pkg/{name}"), "must not load");
        }
        write(root, "repo/pkg/another.md", "another rule");

        let paths = SessionPaths {
            home: root.join("home"),
            cwd: Some(root.join("repo/pkg")),
            config: root.join("home/.claude"),
            managed: Some(root.join("managed")),
        };
        let rows = Reader::default().instructions(Provider::Claude, &paths);
        assert_eq!(
            sources(&rows, root),
            [
                "managed/CLAUDE.md",
                "managed/managed-settings.json",
                "home/.claude/CLAUDE.md",
                "home/user.md",
                "repo/CLAUDE.md",
                "repo/.claude/CLAUDE.md",
                "repo/CLAUDE.local.md",
                "repo/pkg/CLAUDE.md",
                "repo/pkg/docs/instructions file.md",
                "repo/pkg/docs/b.md",
                "repo/pkg/docs/c.md",
                "repo/pkg/docs/d.md",
                "repo/pkg/another.md",
            ]
        );
    }

    #[test]
    fn codex_selects_one_nonempty_file_per_directory_and_respects_budget() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        write(root, "home/.codex/AGENTS.override.md", "global override");
        write(root, "home/.codex/AGENTS.md", "suppressed");
        write(
            root,
            "home/.codex/config.toml",
            "project_doc_fallback_filenames = ['RULES.md']\nproject_doc_max_bytes = 13",
        );
        write(root, "AGENTS.md", "outside repo");
        write(root, "repo/.git", "gitdir: /worktrees/repo");
        write(root, "repo/AGENTS.override.md", " \n");
        write(root, "repo/AGENTS.md", "root");
        write(root, "repo/a/RULES.md", "abc");
        write(
            root,
            "repo/a/b/AGENTS.override.md",
            "last source over the limit",
        );
        write(root, "repo/a/b/AGENTS.md", "suppressed");
        write(root, "repo/a/b/c/AGENTS.md", "past the limit");
        write(root, "plain/AGENTS.md", "parent without .git");
        write(root, "plain/cwd/AGENTS.md", "only the cwd");
        let mut paths = SessionPaths {
            home: root.join("home"),
            cwd: Some(root.join("repo/a/b/c")),
            config: root.join("home/.codex"),
            managed: None,
        };
        let mut reader = Reader::default();
        let rows = reader.instructions(Provider::Codex, &paths);
        assert_eq!(
            sources(&rows, root),
            [
                "home/.codex/AGENTS.override.md",
                "repo/AGENTS.md",
                "repo/a/RULES.md",
                "repo/a/b/AGENTS.override.md",
            ]
        );
        assert_eq!(&*rows[3].text, "last source over the limit");

        paths.cwd = Some(root.join("plain/cwd"));
        let rows = reader.instructions(Provider::Codex, &paths);
        assert_eq!(
            sources(&rows, root),
            ["home/.codex/AGENTS.override.md", "plain/cwd/AGENTS.md"]
        );
    }

    #[test]
    fn claude_injected_prompts_keep_turn_boundaries_and_omit_typed_text() {
        let rows = read_transcript(
            Cursor::new(include_str!(
                "../tests/fixtures/claude/injected-prompts.jsonl"
            )),
            Provider::Claude,
        )
        .unwrap();
        assert_eq!(
            rows.turns
                .iter()
                .map(|turn| turn.number)
                .collect::<Vec<_>>(),
            [1, 3]
        );
        assert_eq!(
            rows.turns[0].timestamp.as_deref(),
            Some("2026-11-28T00:00:02Z")
        );
        let events = rows.turns[0].context.iter().filter_map(|prompt| match prompt {
            InjectedPrompt::Hook(context) => Some(context.event.as_str()),
            _ => None,
        }).collect::<Vec<_>>();
        assert_eq!(events, ["SessionStart", "UserPromptSubmit"]);
        assert_eq!(
            rows.turns[0].context.iter().map(InjectedPrompt::text).collect::<Vec<_>>(),
            [
                "startup context",
                "<system-reminder>Read A & B</system-reminder>",
                "before answering",
                "skill expansion",
                "attached notes",
                "<system_reminder>nested reminder</system_reminder>",
            ]
        );
        assert_eq!(
            rows.turns[1].context.iter().map(InjectedPrompt::text).collect::<Vec<_>>(),
            [
                "<command-name>/guide</command-name>",
                "CLI system prompt",
                "Authorization: [伏字]",
                "<system-reminder>before following up</system-reminder>",
            ]
        );
    }

    #[test]
    fn claude_prefers_recorded_instruction_sources_and_groups_resume_context() {
        let recorded = read_transcript(Cursor::new(concat!(
            r#"{"type":"user","message":{"content":"first turn"}}"#, "\n",
            r#"{"type":"attachment","attachment":{"type":"instructions","files":[{"path":"/project/CLAUDE.md","content":"first source"},{"path":"/project/.env","content":"hidden"},{"path":"/home/rules.md","content":"second source"}]}}"#, "\n",
            r#"{"type":"assistant"}"#, "\n",
            r#"{"type":"attachment","attachment":{"type":"hook_additional_context","hookEvent":"SessionStart","content":["resumed"]}}"#, "\n",
            r#"{"type":"user","timestamp":"2026-11-28T00:02:00Z","message":{"content":"second turn"}}"#, "\n",
            r#"{"type":"attachment","attachment":{"type":"instructions","files":[{"path":"/project/deeper/CLAUDE.md","content":"new rules"}]}}"#,
        )), Provider::Claude).unwrap();
        let files = recorded.instructions.unwrap();
        assert_eq!(
            files
                .iter()
                .map(|file| file.source.as_str())
                .collect::<Vec<_>>(),
            ["/project/CLAUDE.md", "/home/rules.md"]
        );
        assert_eq!(recorded.turns.len(), 1);
        assert_eq!(recorded.turns[0].number, 2);
        assert_eq!(
            recorded.turns[0].timestamp.as_deref(),
            Some("2026-11-28T00:02:00Z")
        );
        assert_eq!(
            recorded.turns[0].context.iter().map(InjectedPrompt::text).collect::<Vec<_>>(),
            ["resumed", "/project/deeper/CLAUDE.md\n\nnew rules"]
        );
    }

    #[test]
    fn codex_and_antigravity_only_show_recorded_injections() {
        let codex = read_transcript(Cursor::new(concat!(
            r#"{"type":"event_msg","payload":{"type":"task_started"}}"#, "\n",
            r#"{"type":"response_item","payload":{"type":"message","role":"developer","content":[{"type":"input_text","text":"developer context"}]}}"#, "\n",
            r#"{"type":"response_item","payload":{"type":"message","role":"user","internal_chat_message_metadata_passthrough":{"content_item_kinds":["user.text","agents_md.instructions"]},"content":[{"type":"input_text","text":"user text"},{"type":"input_text","text":"repository context"}]}}"#,
        )), Provider::Codex).unwrap();
        assert_eq!(
            codex.turns[0].context.iter().map(InjectedPrompt::text).collect::<Vec<_>>(),
            ["developer context", "repository context"]
        );

        let agy = read_transcript(
            Cursor::new(concat!(
                r#"{"type":"SYSTEM_MESSAGE","content":"startup"}"#,
                "\n",
                r#"{"type":"USER_INPUT","content":"user text"}"#,
                "\n",
                r#"{"type":"SYSTEM_MESSAGE","content":"added context"}"#,
            )),
            Provider::Antigravity,
        )
        .unwrap();
        assert_eq!(agy.turns[0].number, 1);
        assert_eq!(agy.turns[0].context.iter().map(InjectedPrompt::text).collect::<Vec<_>>(), ["startup", "added context"]);
    }

    #[test]
    fn codex_reads_recorded_hook_prompt_fragments() {
        let recorded = read_transcript(Cursor::new(include_str!("../tests/fixtures/codex/hook-prompt.jsonl")), Provider::Codex).unwrap();
        assert_eq!(recorded.turns[0].context, [InjectedPrompt::Hook(HookContext {
            event: "UserPromptSubmit".into(),
            text: "追加の指示".into(),
        })]);
    }

    #[test]
    fn caches_file_content_and_checks_symlink_targets_and_credential_values() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let file = root.join("AGENTS.md");
        write(
            root,
            "AGENTS.md",
            "api_key: fake-key\nsk-ant-aaaaaaaaaaaaaaaaaa",
        );
        let mut reader = Reader::default();
        let text = reader.file(&file).unwrap().1;
        assert!(Arc::ptr_eq(&text, &reader.file(&file).unwrap().1));
        assert_eq!(redact(&text), "api_key: [伏字]\n[伏字]");
        write(root, "AGENTS.md", "updated text");
        assert_eq!(&*reader.file(&file).unwrap().1, "updated text");
        write(root, "credentials/unmarked.md", "must not read");
        assert!(reader.file(&root.join("credentials/unmarked.md")).is_none());
        #[cfg(unix)]
        {
            let link = root.join("public.md");
            std::os::unix::fs::symlink(root.join("credentials/unmarked.md"), &link).unwrap();
            assert!(reader.file(&link).is_none());
        }
    }
}
