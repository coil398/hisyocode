//! Instruction sources and recorded prompt context for the selected session.

use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock};
use std::time::SystemTime;

use pulldown_cmark::{Event, Parser, Tag, TagEnd};
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::agent::location::{self, Location};
use crate::event_replay::file_identity;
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
            AgentKind::DeepSeek | AgentKind::Sakana => None,
            AgentKind::Other(id) => Provider::for_id(id),
        }
    }
}

#[derive(Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Prompts {
    pub instructions: Arc<Vec<Instruction>>,
    pub turns: Arc<Vec<Arc<InjectedTurn>>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_breakdown: Option<ContextBreakdown>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ContextBreakdownSource {
    /// Breakdown reported by the provider.
    Reported,
    /// Estimate from the locally recorded transcript.
    Transcript,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContextCategory {
    pub id: String,
    pub label: String,
    pub tokens: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContextBreakdown {
    pub source: ContextBreakdownSource,
    pub categories: Vec<ContextCategory>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window_tokens: Option<u64>,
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
    turns: Arc<Vec<Arc<InjectedTurn>>>,
    context: ContextTally,
}

struct CachedTranscript {
    path: PathBuf,
    stamp: Stamp,
    provider: Provider,
    rows: TranscriptRows,
    prompts: Arc<RecordedPrompts>,
}

/// The state after the complete rows read so far. Later reads continue at `offset`.
#[derive(Default)]
struct TranscriptRows {
    identity: (u64, u64),
    offset: u64,
    anchor: Vec<u8>,
    transcript: Transcript,
}

impl TranscriptRows {
    /// Whether `file` still holds the rows already read.
    fn continue_in(&self, file: &mut File, identity: (u64, u64)) -> io::Result<bool> {
        if self.identity != identity || file.metadata()?.len() < self.offset {
            return Ok(false);
        }
        let mut bytes = vec![0; self.anchor.len()];
        file.seek(SeekFrom::Start(self.offset - bytes.len() as u64))?;
        file.read_exact(&mut bytes)?;
        Ok(bytes == self.anchor)
    }

    fn read(&mut self, mut reader: impl BufRead, provider: Provider) -> io::Result<RecordedPrompts> {
        let mut line = Vec::new();
        loop {
            line.clear();
            let len = reader.read_until(b'\n', &mut line)?;
            if line.last() != Some(&b'\n') {
                break;
            }
            self.transcript.record(&line, provider);
            self.offset += len as u64;
            self.anchor.clear();
            self.anchor.extend_from_slice(&line[line.len().saturating_sub(128)..]);
        }
        // The last row can still be growing and the last turn can still be open.
        let mut transcript = self.transcript.clone();
        transcript.record(&line, provider);
        Ok(transcript.finish())
    }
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
        let global_rules = source_path(&paths.config.join("rules"));
        let startup = instructions.iter().filter(|file| {
            let path = Path::new(&file.source);
            let condition = if query.provider == Provider::Claude && path.starts_with(&global_rules) {
                rule_application(&file.text, false, true)
            } else {
                application(path, &file.text)
            };
            !matches!(condition, Application::Paths(_))
        });
        let context_breakdown = recorded.context.breakdown(startup);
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
                ("context_records", &recorded.context.records.to_string()),
                ("context_source", match context_breakdown.as_ref().map(|data| data.source) {
                    Some(ContextBreakdownSource::Reported) => "reported",
                    Some(ContextBreakdownSource::Transcript) => "transcript",
                    None => "unavailable",
                }),
            ],
        );
        Prompts {
            instructions,
            turns,
            context_breakdown,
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
                for path in rule_files(&paths.config, "md", usize::MAX) {
                    discovered.add(&path, 0, None);
                }
                if let Some(cwd) = &paths.cwd {
                    let chain = directory_chain(cwd, true);
                    let boundary = (!discovered.external_imports_approved(&chain))
                        .then(|| cwd.canonicalize().unwrap_or_else(|_| cwd.to_owned()));
                    for dir in chain {
                        for name in ["CLAUDE.md", ".claude/CLAUDE.md", "CLAUDE.local.md"] {
                            discovered.add(&dir.join(name), 0, boundary.as_deref());
                        }
                        for path in rule_files(&dir.join(".claude"), "md", usize::MAX) {
                            discovered.add(&path, 0, boundary.as_deref());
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
                let mut file = File::open(&target)?;
                let identity = file_identity(&file, &file.metadata()?)?;
                let mut rows = match self.transcript.take() {
                    Some(old) if old.path == target && old.provider == provider && old.stamp.1 < stamp.1
                        && old.rows.continue_in(&mut file, identity)? => old.rows,
                    _ => TranscriptRows { identity, ..Default::default() },
                };
                file.seek(SeekFrom::Start(rows.offset))?;
                let reader = BufReader::new(file);
                let prompts = Arc::new(if provider == Provider::Devin {
                    read_devin_transcript(reader)?
                } else {
                    rows.read(reader, provider)?
                });
                self.transcript = Some(CachedTranscript {
                    path: target,
                    stamp,
                    provider,
                    rows,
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

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Application {
    Always,
    Paths(Vec<String>),
    Description(String),
    Manual,
    Unknown,
}

pub fn application(path: &Path, text: &str) -> Application {
    let cursor = path.extension().is_some_and(|ext| ext == "mdc");
    let claude = path.components().any(|part| part.as_os_str() == ".claude")
        && path.components().any(|part| part.as_os_str() == "rules");
    rule_application(text, cursor, claude)
}

fn rule_application(text: &str, cursor: bool, claude: bool) -> Application {
    use yaml_rust2::{Yaml, YamlLoader};
    if !cursor && !claude {
        return Application::Always;
    }
    let mut lines = text.trim_start_matches('\u{feff}').lines();
    let yaml = if lines.next().is_some_and(|line| line.trim_end() == "---") {
        let mut body = String::new();
        loop {
            match lines.next() {
                Some(line) if line.trim_end() == "---" => break,
                Some(line) => {
                    body.push_str(line);
                    body.push('\n');
                }
                None => return Application::Unknown,
            }
        }
        let parsed = YamlLoader::load_from_str(&body).or_else(|error| {
            if !cursor {
                return Err(error);
            }
            let mut quoted = String::new();
            for line in body.lines() {
                let key = line.trim_start();
                if let Some(pattern) = key.strip_prefix("globs:").map(str::trim_start)
                    .filter(|value| value.starts_with('*'))
                {
                    let end = pattern.match_indices('#')
                        .find(|(i, _)| pattern[..*i].ends_with(char::is_whitespace))
                        .map(|(i, _)| i)
                        .unwrap_or(pattern.len());
                    let (value, comment) = pattern.split_at(end);
                    let indent = &line[..line.len() - key.len()];
                    quoted.push_str(&format!("{indent}globs: '{}' {comment}", value.trim_end().replace('\'', "''")));
                } else {
                    quoted.push_str(line);
                }
                quoted.push('\n');
            }
            YamlLoader::load_from_str(&quoted)
        });
        match parsed {
            Ok(mut docs) => docs.pop().unwrap_or(Yaml::Null),
            Err(_) => return Application::Unknown,
        }
    } else {
        Yaml::Null
    };
    if cursor && yaml["alwaysApply"].as_bool() == Some(true) {
        return Application::Always;
    }
    let patterns = &yaml[if cursor { "globs" } else { "paths" }];
    let paths = match patterns {
        Yaml::String(pattern) if !pattern.trim().is_empty() => vec![pattern.clone()],
        Yaml::Array(patterns) => patterns.iter().filter_map(Yaml::as_str)
            .filter(|pattern| !pattern.trim().is_empty()).map(str::to_owned).collect(),
        _ => Vec::new(),
    };
    if !paths.is_empty() {
        Application::Paths(paths)
    } else if !cursor {
        Application::Always
    } else if let Some(description) = yaml["description"].as_str().filter(|text| !text.trim().is_empty()) {
        Application::Description(description.to_owned())
    } else {
        Application::Manual
    }
}

#[derive(Clone, Debug)]
pub struct InstructionFolder {
    pub folder: PathBuf,
    pub global: bool,
    pub files: Vec<crate::config_edit::Target>,
    pub create: Vec<InstructionKind>,
    anchor: PathBuf,
    provider: Provider,
}

#[derive(Clone, Copy, Debug)]
pub enum InstructionKind {
    Agents,
    Claude,
    ClaudeRule,
    CursorRule,
}

impl InstructionKind {
    pub fn label(self) -> &'static str {
        match self {
            Self::Agents => "AGENTS.md",
            Self::Claude => "CLAUDE.md",
            Self::ClaudeRule => ".claude/rules/*.md",
            Self::CursorRule => ".cursor/rules/*.mdc",
        }
    }

    pub fn rule(self) -> bool {
        matches!(self, Self::ClaudeRule | Self::CursorRule)
    }

    pub fn template(self) -> &'static str {
        match self {
            Self::Agents | Self::Claude => "# Instructions\n\n",
            Self::ClaudeRule => "---\npaths: []\n---\n\n",
            Self::CursorRule => "---\ndescription: \"\"\nglobs: \"\"\nalwaysApply: false\n---\n\n",
        }
    }
}

impl InstructionFolder {
    pub fn application(&self, path: &Path, text: &str) -> Application {
        if self.provider == Provider::Claude && self.global && path.starts_with(self.folder.join("rules")) {
            rule_application(text, false, true)
        } else {
            application(path, text)
        }
    }

    pub fn target(&self, kind: InstructionKind, name: &str) -> Result<crate::config_edit::Target, crate::config_edit::Error> {
        let path = match kind {
            InstructionKind::Agents | InstructionKind::Claude => self.folder.join(kind.label()),
            InstructionKind::ClaudeRule | InstructionKind::CursorRule => {
                if name.is_empty() || !name.chars().all(|c| c.is_alphanumeric() || matches!(c, '_' | '-')) {
                    return Err(crate::config_edit::Error::Format);
                }
                let (directory, extension) = match (kind, self.global) {
                    (InstructionKind::ClaudeRule, false) => (".claude/rules", "md"),
                    (InstructionKind::CursorRule, false) => (".cursor/rules", "mdc"),
                    (InstructionKind::ClaudeRule, true) => ("rules", "md"),
                    _ => return Err(crate::config_edit::Error::Boundary),
                };
                self.folder.join(directory).join(format!("{name}.{extension}"))
            }
        };
        Ok(if self.global {
            crate::config_edit::Target::global(&self.anchor, path)
        } else {
            crate::config_edit::Target::new(&self.anchor, path)
        })
    }
}

pub fn instruction_folders(query: &Query, filesystem: &Filesystem) -> Vec<InstructionFolder> {
    let paths = SessionPaths::new(query, filesystem);
    let mut folders = Vec::new();
    let discovered = if query.provider == Provider::Codex {
        Reader::default().instructions(query.provider, &paths)
    } else {
        Vec::new()
    };
    let mut add = |folder: &Path, anchor: &Path, global: bool, allow_create: bool| {
        use InstructionKind::*;
        let mut create = match (query.provider, global) {
            (Provider::Claude, _) => vec![Claude, ClaudeRule],
            (Provider::Cursor, false) => vec![Agents, Claude, CursorRule],
            (Provider::Codex | Provider::OpenCode | Provider::Grok, _) |
            (Provider::Devin | Provider::Antigravity, false) => vec![Agents],
            _ => Vec::new(),
        };
        let names: &[&str] = match query.provider {
            Provider::Claude if global => &["CLAUDE.md"],
            Provider::Claude => &["CLAUDE.md", ".claude/CLAUDE.md", "CLAUDE.local.md"],
            Provider::Codex => &["AGENTS.md", "AGENTS.override.md"],
            Provider::Cursor => &["AGENTS.md", "CLAUDE.md", ".cursorrules"],
            Provider::Antigravity => &["AGENTS.md", "GEMINI.md"],
            _ => &["AGENTS.md"],
        };
        let mut candidates = names.iter().map(|name| folder.join(name)).collect::<Vec<_>>();
        match (query.provider, global) {
            (Provider::Claude, true) => candidates.extend(rule_files(folder, "md", usize::MAX)),
            (Provider::Claude, false) => candidates.extend(rule_files(&folder.join(".claude"), "md", usize::MAX)),
            (Provider::Cursor, true) => candidates.extend(rule_files(folder, "mdc", usize::MAX)),
            (Provider::Cursor, false) => candidates.extend(rule_files(&folder.join(".cursor"), "mdc", usize::MAX)),
            (Provider::Grok, true) => candidates.extend(rule_files(folder, "md", 1)),
            (Provider::Grok, false) => candidates.extend(rule_files(&folder.join(".grok"), "md", 1)),
            _ => {}
        }
        // Include configured fallback filenames when the scanner selected them.
        if query.provider == Provider::Codex {
            candidates.extend(discovered.iter().map(|entry| PathBuf::from(&entry.source))
                .filter(|path| path.is_absolute() && path.parent() == Some(folder)));
        }
        candidates.sort();
        candidates.dedup();
        create.retain(|kind| allow_create && (kind.rule() || !candidates.iter()
            .any(|path| path == &folder.join(kind.label()) && fs::symlink_metadata(path).is_ok())));

        let files = candidates.into_iter()
            .filter(|path| fs::symlink_metadata(path).is_ok())
            .map(|path| {
                if global {
                    crate::config_edit::Target::global(anchor, path)
                } else {
                    crate::config_edit::Target::new(anchor, path)
                }
            })
            .collect();
        folders.push(InstructionFolder { folder: folder.to_owned(), anchor: anchor.to_owned(), global, files, create, provider: query.provider });
    };
    let global_anchor = if paths.config.starts_with(&paths.home) {
        paths.home.as_path()
    } else {
        paths.config.ancestors().skip(1).find(|dir| dir.is_dir()).unwrap_or(&paths.home)
    };
    add(&paths.config, global_anchor, true, true);
    if let Some(cwd) = &paths.cwd {
        let project = cwd.ancestors().find(|dir| dir.join(".git").exists()).unwrap_or(cwd);
        let chain = if query.provider == Provider::OpenCode && cwd.starts_with(&paths.home) {
            cwd.ancestors().take_while(|dir| *dir != paths.home).collect()
        } else {
            directory_chain(cwd, query.provider == Provider::Claude)
        };
        for folder in chain {
            let inside_project = folder.starts_with(project);
            let anchor = if inside_project { project } else { folder };
            add(folder, anchor, false, inside_project);
        }
    }
    folders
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

pub(crate) fn redact(text: &str) -> String {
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
        Provider::Codex => crate::agent::codex::transcript_path(&paths.config, id, None),
        _ => None,
    }
}

fn estimate_tokens(text: &str) -> u64 {
    if text.trim().is_empty() {
        return 0;
    }
    let mut ascii = 0;
    let mut non_ascii = 0;
    for ch in text.chars() {
        if ch.is_ascii() {
            ascii += 1;
        } else {
            non_ascii += 1;
        }
    }
    (ascii / 4 + non_ascii * 2 / 3).max(1)
}

#[derive(Clone, Default)]
struct ContextTally {
    records: usize,
    instructions: u64,
    base_instructions: u64,
    prompt_snapshot: u64,
    turn_instructions: u64,
    messages: u64,
    reasoning: u64,
    tool_calls: u64,
    tool_results: u64,
    reported: Option<ContextBreakdown>,
}

impl ContextTally {
    fn compact(&mut self) {
        self.reported = None;
        self.prompt_snapshot = 0;
        self.turn_instructions = 0;
        self.messages = 0;
        self.reasoning = 0;
        self.tool_calls = 0;
        self.tool_results = 0;
    }

    fn breakdown<'a>(&self, instructions: impl IntoIterator<Item = &'a Instruction>) -> Option<ContextBreakdown> {
        if let Some(reported) = &self.reported {
            return Some(reported.clone());
        }
        if self.records == 0 {
            return None;
        }
        let startup: u64 = instructions.into_iter().map(|file| estimate_tokens(&file.text)).sum();
        let categories: Vec<_> = [
            ("instructions", "指示", startup + self.instructions + self.base_instructions
                + self.prompt_snapshot + self.turn_instructions),
            ("messages", "会話", self.messages),
            ("reasoning", "思考", self.reasoning),
            ("tool_calls", "ツール呼び出し", self.tool_calls),
            ("tool_results", "ツール結果", self.tool_results),
        ].into_iter().filter(|(_, _, tokens)| *tokens > 0)
            .map(|(id, label, tokens)| ContextCategory { id: id.into(), label: label.into(), tokens })
            .collect();
        (!categories.is_empty()).then(|| ContextBreakdown {
            source: ContextBreakdownSource::Transcript,
            total_tokens: Some(categories.iter().map(|category| category.tokens).sum()),
            categories,
            window_tokens: None,
        })
    }

    fn claude_text(&mut self, text: &str, tool_result: bool, instruction: bool) {
        self.turn_instructions += REMINDER.find_iter(text)
            .map(|part| estimate_tokens(part.as_str())).sum::<u64>();
        let text = REMINDER.replace_all(text, "");
        let tokens = estimate_tokens(&text);
        if tool_result {
            self.reported = None;
            self.tool_results += tokens;
        } else if instruction {
            self.turn_instructions += tokens;
        } else if tokens > 0 {
            self.reported = None;
            self.messages += tokens;
        }
    }
}

static ANSI: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\x1b(?:\[[0-?]*[ -/]*[@-~]|\][^\x07\x1b]*(?:\x07|\x1b\\))").unwrap()
});
static CONTEXT_TOTAL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)([0-9][0-9,]*(?:\.[0-9]+)?[km]?)\s*/\s*([0-9][0-9,]*(?:\.[0-9]+)?[km]?)\b").unwrap()
});
static CONTEXT_ROW: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^(.+?)(?:\s*:\s*|\s+)([0-9][0-9,]*(?:\.[0-9]+)?[km]?)(?:\s+tokens?)?(?:\s+\(?[0-9.]+%\)?)?$").unwrap()
});

fn context_token_count(text: &str) -> Option<u64> {
    let text = text.trim().trim_matches(|ch| matches!(ch, '*' | '\x60'));
    let (number, multiplier) = match text.as_bytes().last()? {
        b'k' | b'K' => (&text[..text.len() - 1], 1_000.),
        b'm' | b'M' => (&text[..text.len() - 1], 1_000_000.),
        _ => (text, 1.),
    };
    let tokens = number.replace(',', "").parse::<f64>().ok()? * multiplier;
    (tokens.is_finite() && tokens >= 0. && tokens < u64::MAX as f64).then(|| tokens.round() as u64)
}

fn context_category(label: &str, tokens: u64) -> Option<(ContextCategory, bool)> {
    let label = label.trim().trim_matches('*').trim();
    let normalized = label.split('(').next().unwrap_or(label).trim().to_ascii_lowercase();
    let known = match normalized.as_str() {
        "system prompt" => Some(("system_prompt", "システム指示")),
        "system tools" => Some(("system_tools", "標準ツール")),
        "mcp tools" => Some(("mcp_tools", "MCP ツール")),
        "mcp server instructions" => Some(("mcp_instructions", "MCP サーバー指示")),
        "custom agents" => Some(("custom_agents", "カスタムエージェント")),
        "memory files" | "memory" => Some(("memory", "メモリ")),
        "skills" => Some(("skills", "スキル")),
        "messages" => Some(("messages", "会話")),
        "compact buffer" | "autocompact buffer" => Some(("autocompact_buffer", "自動圧縮の余白")),
        _ => None,
    };
    let (id, label) = known.map_or_else(
        || (normalized.split(|ch: char| !ch.is_alphanumeric()).filter(|word| !word.is_empty())
            .collect::<Vec<_>>().join("_"), label.to_owned()),
        |(id, label)| (id.into(), label.into()),
    );
    (!id.is_empty()).then_some((ContextCategory { id, label, tokens }, known.is_some()))
}

fn structured_context(usage: &Value) -> Option<ContextBreakdown> {
    let categories: Vec<_> = usage["categories"].as_array()?.iter().filter_map(|row| {
        let name = row["name"].as_str().or_else(|| row["label"].as_str())?;
        if let Some(kind) = row.get("kind") {
            if kind != "used" && kind != "buffer" {
                return None;
            }
        } else {
            let name = name.to_ascii_lowercase();
            if name.contains("(deferred)") || name.contains("free space") {
                return None;
            }
        }
        let tokens = row["tokens"].as_u64()?;
        context_category(name, tokens).map(|(category, _)| category)
    }).collect();
    if categories.is_empty() {
        return None;
    }
    Some(ContextBreakdown {
        source: ContextBreakdownSource::Reported,
        categories,
        total_tokens: usage["total_tokens"].as_u64(),
        window_tokens: usage["raw_max_tokens"].as_u64().filter(|window| *window > 0),
    })
}

fn context_table_columns(line: &str) -> Option<(&str, &str)> {
    let mut columns = line.strip_prefix('|')?.split('|').map(str::trim);
    columns.next().zip(columns.next())
}

fn reported_context(text: &str) -> Option<ContextBreakdown> {
    let stdout = text.split_once("local-command-stdout").map(|(_, stdout)| {
        stdout.trim_start_matches('>').split("</local-command-stdout>").next().unwrap_or_default()
    });
    let wrapped = stdout.is_some();
    let stdout = ANSI.replace_all(stdout.unwrap_or(text), "");
    let context_heading = stdout.lines().any(|line| {
        line.trim().trim_start_matches('#').trim().eq_ignore_ascii_case("context usage")
    });
    let lines = stdout.lines().map(str::trim);
    let table = lines.clone().position(|line| {
        context_table_columns(line).is_some_and(|(label, tokens)| {
            label.eq_ignore_ascii_case("category") && tokens.eq_ignore_ascii_case("tokens")
        })
    });
    if !wrapped && !context_heading && table.is_none() {
        return None;
    }
    let mut total_tokens = None;
    let mut window_tokens = None;
    let mut free_space = None;
    let mut categories = Vec::new();
    let mut known_category = false;
    for (index, line) in lines.enumerate() {
        let in_table = table.is_some_and(|header| index > header);
        let row = if in_table {
            let Some((label, tokens)) = context_table_columns(line) else { break };
            if tokens.contains('-') && tokens.bytes().all(|byte| matches!(byte, b'-' | b':')) {
                continue;
            }
            let Some(tokens) = context_token_count(tokens) else { break };
            Some((label, tokens))
        } else {
            if line.starts_with('#') {
                continue;
            }
            let line = line.trim_start_matches(|ch: char| !ch.is_alphanumeric() && ch != '|');
            let metadata = line.to_ascii_lowercase();
            if metadata.starts_with("model:") {
                continue;
            }
            if let Some(header) = CONTEXT_TOTAL.captures(line) {
                if total_tokens.is_none() {
                    total_tokens = context_token_count(&header[1]);
                    window_tokens = context_token_count(&header[2]).filter(|window| *window > 0);
                }
                continue;
            }
            if table.is_some() || line.starts_with('|') || metadata.starts_with("tokens:") {
                continue;
            }
            CONTEXT_ROW.captures(line.trim_end_matches('*')).and_then(|row| {
                Some((row.get(1)?.as_str(), context_token_count(row.get(2)?.as_str())?))
            })
        };
        let Some((label, tokens)) = row else { continue };
        let name = label.trim_matches('*').trim().to_ascii_lowercase();
        if name.contains("(deferred)") || name.starts_with("model:") || name.starts_with("tokens:") {
            continue;
        }
        if name.split('(').next().is_some_and(|name| name.trim() == "free space") {
            free_space = Some(tokens);
        } else if let Some((category, known)) = context_category(label, tokens) {
            known_category |= known;
            categories.push(category);
        }
    }
    if categories.is_empty() || !(known_category || context_heading || table.is_some()) {
        return None;
    }
    window_tokens = window_tokens.or_else(|| free_space.map(|free| {
        let used = total_tokens.unwrap_or_else(|| categories.iter()
            .fold(0u64, |sum, category| sum.saturating_add(category.tokens)));
        used.saturating_add(free)
    })).filter(|window| *window > 0);
    Some(ContextBreakdown { source: ContextBreakdownSource::Reported, categories, total_tokens, window_tokens })
}

fn value_tokens(value: &Value) -> u64 {
    match value {
        Value::Null => 0,
        Value::String(text) => estimate_tokens(text),
        _ => estimate_tokens(&value.to_string()),
    }
}

fn text_tokens(value: &Value) -> u64 {
    text_blocks(value).into_iter().map(estimate_tokens).sum()
}

#[derive(Clone, Default)]
struct Transcript {
    number: usize,
    timestamp: Option<String>,
    context: Vec<InjectedPrompt>,
    seen: HashSet<InjectedPrompt>,
    turns: Vec<Arc<InjectedTurn>>,
    instructions: Option<Arc<Vec<Instruction>>>,
    assistant_seen: bool,
    awaiting_user: bool,
    codex_compacted: bool,
    tally: ContextTally,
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
            self.turns.push(Arc::new(InjectedTurn {
                number: self.number.max(1),
                timestamp: self.timestamp.take(),
                context: std::mem::take(&mut self.context),
            }));
        }
        self.seen.clear();
        self.timestamp = None;
        self.assistant_seen = false;
    }

    fn finish(mut self) -> RecordedPrompts {
        self.finish_turn();
        RecordedPrompts {
            instructions: self.instructions,
            turns: self.turns.into(),
            context: self.tally,
        }
    }

    fn record(&mut self, line: &[u8], provider: Provider) {
        let Ok(record) = serde_json::from_slice::<Value>(line) else { return };
        if !record.is_object() {
            return;
        }
        self.tally.records += 1;
        let at = record["timestamp"]
            .as_str()
            .or_else(|| record["created_at"].as_str())
            .filter(|at| recorded_timestamp(at));
        match provider {
            Provider::Claude => claude_record(&record, at, self),
            Provider::Codex => codex_record(&record, at, self),
            Provider::Antigravity => match record["type"].as_str() {
                Some("USER_INPUT") => {
                    self.start(at);
                    self.tally.messages += text_tokens(&record["content"]);
                }
                Some("SYSTEM_MESSAGE") => {
                    if let Some(text) = record["content"].as_str() {
                        self.add(text, at);
                        self.tally.instructions += estimate_tokens(text);
                    }
                }
                Some("PLANNER_RESPONSE") => {
                    self.tally.messages += text_tokens(&record["content"]);
                    self.tally.reasoning += text_tokens(&record["thinking"]);
                    for call in record["tool_calls"].as_array().into_iter().flatten() {
                        self.tally.tool_calls += text_tokens(&call["name"])
                            + value_tokens(call.get("args").or_else(|| call.get("arguments")).unwrap_or(&Value::Null));
                    }
                }
                Some("GENERIC" | "TOOL_RESULT") => {
                    self.tally.tool_results += text_tokens(&record["content"]);
                }
                _ => {}
            },
            Provider::Cursor | Provider::OpenCode | Provider::Grok | Provider::Devin => {}
        }
    }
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
        transcript.tally.records += 1;
        let at = recorded_timestamp(&step.timestamp).then_some(step.timestamp.as_str());
        let tokens = estimate_tokens(&step.message);
        match step.source.as_str() {
            "user" => {
                transcript.start(at);
                transcript.tally.messages += tokens;
            }
            "agent" => {
                if transcript.number == 0 {
                    transcript.start(None);
                }
                transcript.tally.messages += tokens;
            }
            "system" => {
                transcript.add(&step.message, at);
                transcript.tally.instructions += tokens;
            }
            "tool" => transcript.tally.tool_results += tokens,
            _ => {}
        }
    }
    Ok(transcript.finish())
}

fn claude_record(record: &Value, at: Option<&str>, transcript: &mut Transcript) {
    let kind = record["type"].as_str();
    let content = record["message"].get("content").unwrap_or(&record["content"]);
    if kind == Some("system") && record["subtype"] == "compact_boundary" {
        transcript.tally.compact();
    }
    match kind.filter(|_| record["isVisibleInTranscriptOnly"] != true) {
        Some("user") => {
            let blocks = content.as_array().into_iter().flatten();
            let tool_result = record.get("toolUseResult").is_some()
                || blocks.clone().any(|block| block["type"] == "tool_result");
            let meta = record["isMeta"] == true
                || record["turnCompanion"] == true
                || record["isCompactSummary"] == true;
            let strings = text_blocks(content);
            if blocks.clone().any(|block| matches!(block["type"].as_str(), Some("image" | "document" | "tool_result")))
                || tool_result
            {
                transcript.tally.reported = None;
            }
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
                if !text.contains("local-command-stdout") && !text.contains("local-command-stderr")
                    && !text.starts_with("<command-name>") && !text.starts_with("<local-command-caveat>")
                {
                    let instruction = record["isCompactSummary"] != true
                        && (meta || label.is_some() || text.starts_with("<task-notification>"));
                    transcript.tally.claude_text(text, tool_result, instruction);
                }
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
                    transcript.tally.claude_text(text, true, false);
                    reminders(text, at, transcript);
                }
            }
        }
        Some("assistant") => {
            transcript.assistant_seen = true;
            for text in text_blocks(content) {
                transcript.tally.claude_text(text, false, false);
            }
            for block in content.as_array().into_iter().flatten() {
                match block["type"].as_str() {
                    Some("thinking") => {
                        transcript.tally.reported = None;
                        transcript.tally.reasoning += text_tokens(&block["thinking"]);
                    }
                    Some("tool_use" | "server_tool_use") => {
                        transcript.tally.reported = None;
                        transcript.tally.tool_calls += text_tokens(&block["name"]) + value_tokens(&block["input"]);
                    }
                    _ => {}
                }
            }
        }
        Some("attachment") if record["attachment"]["type"] != "hook_additional_context" => {
            let before = transcript.context.len();
            claude_attachment(record, at, transcript);
            let tokens: u64 = transcript.context[before..].iter().map(|part| estimate_tokens(part.text())).sum();
            if record["attachment"]["type"] == "prompt_snapshot" {
                transcript.tally.prompt_snapshot = text_tokens(&record["attachment"]["systemPrompt"]);
            } else {
                transcript.tally.turn_instructions += tokens;
            }
        }
        Some("attachment" | "system") => {
            for (context, additional_context) in claude_recorded_hook_contexts(record) {
                if context.event == "SessionStart" {
                    transcript.session_start();
                }
                if additional_context {
                    transcript.tally.turn_instructions += estimate_tokens(&context.text);
                }
                transcript.add_prompt(InjectedPrompt::Hook(context), at);
            }
        }
        _ => {}
    }
    let local_command = kind == Some("system") && record["subtype"] == "local_command";
    if kind == Some("user") || local_command {
        let reported = structured_context(&record["contextUsage"])
            .or_else(|| structured_context(&record["data"]["contextUsage"]))
            .or_else(|| text_blocks(content).into_iter()
                .filter(|text| local_command || text.contains("local-command-stdout"))
                .filter_map(reported_context).last());
        if let Some(reported) = reported {
            transcript.tally.reported = Some(reported);
        }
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
    claude_recorded_hook_contexts(record).into_iter().map(|(context, _)| context).collect()
}

fn claude_recorded_hook_contexts(record: &Value) -> Vec<(HookContext, bool)> {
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
                .map(|context| (context, true))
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
                .and_then(|(text, additional_context)| {
                    recorded_hook_context(event, &text).map(|context| (context, additional_context))
                })
                .into_iter().collect()
        }
        _ => Vec::new(),
    }
}

fn hook_context(output: &str, allows_stdout: bool) -> Option<(String, bool)> {
    let output = output.trim();
    if let Ok(value) = serde_json::from_str::<Value>(output) {
        return value
            .pointer("/hookSpecificOutput/additionalContext")
            .or_else(|| value.get("additionalContext"))
            .and_then(Value::as_str)
            .map(|text| (text.to_owned(), true));
    }
    (allows_stdout && !output.is_empty() && !output.starts_with('{')).then(|| (output.to_owned(), false))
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
                matches!(part["type"].as_str(), Some("text" | "input_text" | "output_text" | "summary_text" | "reasoning_text"))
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
                transcript.tally.base_instructions = estimate_tokens(text);
            }
        }
        (Some("compacted"), _) => {
            transcript.tally.compact();
            transcript.codex_compacted = true;
            if let Some(history) = payload["replacement_history"].as_array() {
                let startup = std::mem::take(&mut transcript.tally.instructions);
                for item in history {
                    codex_response_item(item, at, transcript, false);
                }
                if transcript.tally.instructions == 0 {
                    transcript.tally.instructions = startup;
                }
            }
            if let Some(summary) = payload["message"].as_str() {
                transcript.tally.messages += estimate_tokens(summary);
            }
        }
        (Some("event_msg"), Some("context_compacted")) => {
            // A notification can follow the rollout item containing the replacement history.
            if !std::mem::take(&mut transcript.codex_compacted) {
                transcript.tally.compact();
            }
        }
        (Some("event_msg"), Some("task_started" | "turn_started")) => {
            transcript.codex_compacted = false;
            transcript.start(at);
        }
        (Some("event_msg"), Some("item_completed"))
            if payload["item"]["type"] == "HookPrompt" =>
        {
            for context in codex_hook_contexts(&payload["item"]) {
                transcript.tally.turn_instructions += estimate_tokens(&context.text);
                transcript.add_prompt(InjectedPrompt::Hook(context), at);
            }
        }
        (Some("response_item"), _) => codex_response_item(payload, at, transcript, true),
        _ => {}
    }
}

fn codex_response_item(payload: &Value, at: Option<&str>, transcript: &mut Transcript, record_prompt: bool) {
    match payload["type"].as_str() {
        Some("message") => match payload["role"].as_str() {
            Some("developer" | "system") => {
                for text in text_blocks(&payload["content"]) {
                    if record_prompt {
                        transcript.add(text, at);
                    }
                    transcript.tally.turn_instructions += estimate_tokens(text);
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
                    let instructions = kind == Some("agents_md.instructions");
                    let environment = matches!(kind, Some("environments.environment_context" | "environment_context"))
                        || kind.is_none()
                        && text.trim_start().starts_with("<environment_context>")
                        && text.trim_end().ends_with("</environment_context>");
                    if record_prompt && (instructions || environment) {
                        transcript.add(text, at);
                    }
                    let tokens = estimate_tokens(text);
                    if instructions {
                        transcript.tally.instructions += tokens;
                    } else if environment {
                        transcript.tally.turn_instructions += tokens;
                    } else {
                        transcript.tally.messages += tokens;
                    }
                }
                if let Some(text) = payload["content"].as_str() {
                    transcript.tally.messages += estimate_tokens(text);
                }
            }
            Some("assistant") => transcript.tally.messages += text_tokens(&payload["content"]),
            _ => {}
        },
        Some("reasoning") => {
            transcript.tally.reasoning += text_tokens(&payload["summary"]) + text_tokens(&payload["content"]);
        }
        Some("function_call" | "custom_tool_call") => {
            transcript.tally.tool_calls += text_tokens(&payload["name"])
                + value_tokens(payload.get("arguments").or_else(|| payload.get("input")).unwrap_or(&Value::Null));
        }
        Some("function_call_output" | "custom_tool_call_output") => {
            transcript.tally.tool_results += text_tokens(&payload["output"]);
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn read_transcript(reader: impl BufRead, provider: Provider) -> io::Result<RecordedPrompts> {
        TranscriptRows::default().read(reader, provider)
    }

    fn tally(provider: Provider, records: &[Value]) -> ContextTally {
        let jsonl = records.iter().map(Value::to_string).collect::<Vec<_>>().join("\n");
        read_transcript(Cursor::new(jsonl), provider).unwrap().context
    }

    fn category_tokens(data: &ContextBreakdown) -> Vec<(&str, u64)> {
        data.categories.iter().map(|category| (category.id.as_str(), category.tokens)).collect()
    }

    #[test]
    fn claude_context_report_reads_tables_colors_and_token_units() {
        let data = reported_context(concat!(
            "<local-command-stdout>\x1b[1m## Context Usage\x1b[0m\n",
            "Opus · 45.2k/1.2M tokens\n",
            "| Category | Tokens | Percentage |\n| --- | --- | --- |\n",
            "| \x1b[36mSystem prompt\x1b[0m | 3.1k | 0.3% |\n",
            "| Memory Files (project) | 12,345 | 1.0% |\n",
            "| Free space | 1m | 83.3% |\n",
            "| Messages | 20k | 1.7% |\n",
            "| Other Data | 500 | 0.1% |\n",
            "</local-command-stdout>",
        )).unwrap();
        assert_eq!(data.source, ContextBreakdownSource::Reported);
        assert_eq!((data.total_tokens, data.window_tokens), (Some(45_200), Some(1_200_000)));
        assert_eq!(category_tokens(&data), [
            ("system_prompt", 3_100), ("memory", 12_345), ("messages", 20_000), ("other_data", 500),
        ]);
        assert_eq!(data.categories.iter().map(|row| row.label.as_str()).collect::<Vec<_>>(),
            ["システム指示", "メモリ", "会話", "Other Data"]);
        let inferred = reported_context("<local-command-stdout>\nSystem tools 2k 2%\nFree space: 98k tokens (98%)\n</local-command-stdout>").unwrap();
        assert_eq!(inferred.window_tokens, Some(100_000));
        assert_eq!(category_tokens(&inferred), [("system_tools", 2_000)]);
        for (header, total) in [("45k / 200k tokens", 45_000), ("12,345 / 200,000 tokens", 12_345)] {
            let data = reported_context(&format!("local-command-stdout\n{header}\nMessages: 1k tokens")).unwrap();
            assert_eq!((data.total_tokens, data.window_tokens), (Some(total), Some(200_000)));
        }
    }

    #[test]
    fn claude_local_context_report_stops_at_the_end_of_the_category_table() {
        use serde_json::json;
        let header = concat!(
            "**Model:** Opus 5.5\nModel: Opus 5.5\nTokens: 123\n",
            "**Tokens:** 45k / 200k (22.5%)\n",
            "| Category | Tokens | Percentage |\n| --- | --- | --- |\n",
            "| MCP tools | 5k | 2.5% |\n",
            "| System tools | 8k | 4% |\n",
            "| MCP server instructions | 1k | 0.5% |\n",
            "| Compact buffer | 15k | 7.5% |\n",
            "| Messages | 16k | 8% |\n",
            "| MCP tools (deferred) | 60k | 30% |\n",
            "| System tools (deferred) | 12k | 6% |\n",
        );
        let server_table = "| Server | Tools | Tokens |\n| sample-server | 23 | 60k |\n";
        for content in [
            format!("<local-command-stdout>## Context Usage\n{header}### Other MCP tools, by server\n{server_table}</local-command-stdout>"),
            format!("{header}{server_table}"),
        ] {
            let data = tally(Provider::Claude, &[json!({
                "type":"system", "subtype":"local_command", "content": content,
            })]).breakdown(&[]).unwrap();
            assert_eq!(data.source, ContextBreakdownSource::Reported);
            assert_eq!((data.total_tokens, data.window_tokens), (Some(45_000), Some(200_000)));
            assert_eq!(category_tokens(&data), [
                ("mcp_tools", 5_000), ("system_tools", 8_000), ("mcp_instructions", 1_000),
                ("autocompact_buffer", 15_000), ("messages", 16_000),
            ]);
            assert_eq!(&data.categories[2].label, "MCP サーバー指示");
            assert_eq!(&data.categories[3].label, "自動圧縮の余白");
        }
        let text_report = reported_context(concat!(
            "<local-command-stdout>## Context Usage\n",
            "**Model:** Opus 5.5\nModel: Opus 5.5\n**Tokens:** 123\nTokens: 123\n",
            "MCP tools (deferred): 60k tokens\nAutocompact buffer: 15k tokens\n",
            "</local-command-stdout>",
        )).unwrap();
        assert_eq!(category_tokens(&text_report), [("autocompact_buffer", 15_000)]);
    }

    #[test]
    fn claude_structured_context_takes_precedence_over_report_text() {
        use serde_json::json;
        let usage = json!({
            "total_tokens": 45000, "raw_max_tokens": 200000, "percentage": 22.5,
            "categories": [
                {"name":"Messages", "tokens":40000, "kind":"used"},
                {"name":"System tools", "tokens":5000, "kind":"used"},
                {"name":"MCP tools", "tokens":60000, "kind":"deferred"},
                {"name":"Free space", "tokens":155000, "kind":"free"},
                {"name":"Compact buffer", "tokens":15000, "kind":"buffer"},
                {"name":"System tools", "tokens":12000, "kind":"deferred"},
                {"name":"Free space", "tokens":155000, "kind":"free"},
                {"name":"Memory", "tokens":1000, "kind":"used"},
            ]
        });
        let text = "<local-command-stdout>9k / 100k tokens\nMessages: 9k tokens</local-command-stdout>";
        let record = json!({"type":"system", "subtype":"local_command", "contextUsage":usage, "content":text});
        let data = tally(Provider::Claude, &[record]).breakdown(&[]).unwrap();
        assert_eq!(data.source, ContextBreakdownSource::Reported);
        assert_eq!((data.total_tokens, data.window_tokens), (Some(45_000), Some(200_000)));
        assert_eq!(category_tokens(&data), [
            ("messages", 40_000), ("system_tools", 5_000),
            ("autocompact_buffer", 15_000), ("memory", 1_000),
        ]);

        let empty_categories = json!({"total_tokens":45000, "raw_max_tokens":200000, "categories":[]});
        let record = json!({"type":"system", "subtype":"local_command", "contextUsage":empty_categories});
        let user_message = json!({"type":"user", "message":{"content":"estimated transcript input"}});
        let fallback = tally(Provider::Claude, &[record, user_message]).breakdown(&[]).unwrap();
        assert_eq!(fallback.source, ContextBreakdownSource::Transcript);
        assert_eq!(category_tokens(&fallback), [("messages", 6)]);
    }

    #[test]
    fn claude_context_report_expires_on_conversation_or_compaction() {
        use serde_json::json;
        let records = [
            json!({"type":"user", "isVisibleInTranscriptOnly":true, "message":{"content":[
                {"type":"text", "text":"<local-command-stdout>\n45k / 200k tokens\nMessages: 45k tokens\n</local-command-stdout>"}
            ]}}),
            json!({"type":"system", "subtype":"turn_duration"}),
        ];
        assert_eq!(tally(Provider::Claude, &records).breakdown(&[]).unwrap().source, ContextBreakdownSource::Reported);
        for next in [
            json!({"type":"user", "message":{"content":"new message"}}),
            json!({"type":"assistant", "message":{"content":[{"type":"output_text","text":"new reply"}]}}),
            json!({"type":"assistant", "message":{"content":[{"type":"tool_use","name":"read","input":{}}]}}),
            json!({"type":"user", "message":{"content":[{"type":"tool_result","content":"output"}]}}),
            json!({"type":"system", "subtype":"compact_boundary"}),
        ] {
            let input: Vec<_> = records.iter().cloned().chain([next]).collect();
            let startup = [Instruction { source: "CLAUDE.md".into(), text: "startup file".into() }];
            let data = tally(Provider::Claude, &input).breakdown(&startup).unwrap();
            assert_eq!(data.source, ContextBreakdownSource::Transcript);
            assert_ne!(data.total_tokens, Some(45_000));
        }
    }

    #[test]
    fn claude_system_records_count_only_hook_additional_context() {
        use serde_json::json;
        let records = [
            json!({"type":"user", "message":{"content":"user message"}}),
            json!({"type":"system", "subtype":"local_command", "content":"<command-name>/help</command-name>"}),
            json!({"type":"system", "subtype":"notification", "content":"a notice"}),
            json!({"type":"system", "subtype":"hook_response", "hook_event":"SessionStart",
                "outcome":"success", "stdout":"screen notification"}),
            json!({"type":"system", "subtype":"hook_response", "hook_event":"SessionStart",
                "outcome":"success", "stdout":r#"{"hookSpecificOutput":{"additionalContext":"hook context"}}"#}),
        ];
        let before = tally(Provider::Claude, &records).breakdown(&[]).unwrap();
        assert_eq!(category_tokens(&before), [("instructions", 3), ("messages", 3)]);
        let after: Vec<_> = records.into_iter().chain([
            json!({"type":"system", "subtype":"compact_boundary"}),
            json!({"type":"user", "isCompactSummary":true, "message":{"content":"summary text"}}),
        ]).collect();
        let data = tally(Provider::Claude, &after).breakdown(&[]).unwrap();
        assert_eq!(category_tokens(&data), [("messages", 3)]);
    }

    #[test]
    fn claude_context_tally_resets_turn_content_and_keeps_startup_instructions() {
        use serde_json::json;
        let old = [
            json!({"type":"user", "message":{"content":"old user text"}}),
            json!({"type":"assistant", "message":{"content":[
                {"type":"text","text":"old reply"}, {"type":"thinking","thinking":"old thought"},
                {"type":"tool_use","name":"read","input":{"path":"old"}}
            ]}}),
            json!({"type":"user", "message":{"content":[{"type":"tool_result","content":[
                {"type":"text","text":"old output<system-reminder>old reminder</system-reminder>"}
            ]}]}}),
            json!({"type":"attachment", "attachment":{"type":"prompt_snapshot","systemPrompt":"snapshot prompt"}}),
            json!({"type":"attachment", "attachment":{"type":"invoked_skills","skills":[{"content":"a skill body"}]}}),
        ];
        let startup = [Instruction { source: "CLAUDE.md".into(), text: "startup file".into() }];
        let reminder = "<system-reminder>old reminder</system-reminder>";
        let before = tally(Provider::Claude, &old).breakdown(&startup).unwrap();
        assert_eq!(category_tokens(&before), [
            ("instructions", 3 + estimate_tokens(reminder) + 3 + 3), ("messages", 5), ("reasoning", 2),
            ("tool_calls", 4), ("tool_results", 2),
        ]);
        let input: Vec<_> = old.into_iter().chain([
            json!({"type":"system", "subtype":"compact_boundary"}),
            json!({"type":"user", "isMeta":true, "isCompactSummary":true, "message":{"content":"summary text"}}),
        ]).collect();
        assert_eq!(category_tokens(&tally(Provider::Claude, &input).breakdown(&startup).unwrap()),
            [("instructions", 3), ("messages", 3)]);
    }

    #[test]
    fn codex_compacted_replaces_prior_messages_and_instructions() {
        use serde_json::json;
        let startup = json!({
            "type":"message","role":"user",
            "content":[{"type":"input_text","text":"workspace rules"}],
            "internal_chat_message_metadata_passthrough":{"content_item_kinds":["agents_md.instructions"]}
        });
        let old = [
            json!({"type":"session_meta","payload":{"base_instructions":"base instructions"}}),
            json!({"type":"response_item","payload":startup}),
            json!({"type":"response_item","payload":{"type":"message","role":"developer","content":"old rule".repeat(1000)}}),
            json!({"type":"response_item","payload":{"type":"message","role":"user","content":"old question"}}),
        ];
        let before = tally(Provider::Codex, &old).breakdown(&[]).unwrap();
        assert_eq!(category_tokens(&before), [("instructions", 2_007), ("messages", 3)]);
        for startup_in_history in [false, true] {
            let mut history = vec![
                json!({"type":"message","role":"developer","content":"new rule"}),
                json!({"type":"message","role":"system","content":"system rules"}),
                json!({"type":"message","role":"user","content":[{"type":"input_text","text":"new question"}]}),
                json!({"type":"message","role":"assistant","content":[{"type":"output_text","text":"new reply"}]}),
                json!({"type":"reasoning","summary":[{"type":"summary_text","text":"a thought"}]}),
                json!({"type":"function_call","name":"read","arguments":"{}"}),
                json!({"type":"function_call_output","output":"file text"}),
            ];
            if startup_in_history {
                history.insert(0, startup.clone());
            }
            let input: Vec<_> = old.iter().cloned().chain([
                json!({"type":"compacted","payload":{"replacement_history":history,"message":"summary text"}}),
                json!({"type":"event_msg","payload":{"type":"context_compacted"}}),
            ]).collect();
            let after = tally(Provider::Codex, &input).breakdown(&[]).unwrap();
            assert_eq!(category_tokens(&after), [
                ("instructions", 12), ("messages", 8), ("reasoning", 2),
                ("tool_calls", 2), ("tool_results", 2),
            ]);
        }
    }

    #[test]
    fn codex_context_tally_resets_turn_content_and_keeps_base_and_agents_md() {
        use serde_json::json;
        let old = [
            json!({"type":"session_meta","payload":{"base_instructions":"base instructions"}}),
            json!({"type":"response_item","payload":{"type":"message","role":"user","content":[
                {"type":"input_text","text":"workspace rules"}, {"type":"input_text","text":"cwd info"},
                {"type":"input_text","text":"question here"}
            ],"internal_chat_message_metadata_passthrough":{"content_item_kinds":[
                "agents_md.instructions","environments.environment_context","text"
            ]}}}),
            json!({"type":"response_item","payload":{"type":"message","role":"assistant","content":[{"type":"output_text","text":"reply now"}]}}),
            json!({"type":"response_item","payload":{"type":"reasoning","summary":[{"type":"summary_text","text":"a summary"}],
                "content":[{"type":"reasoning_text","text":"a thought"}]}}),
            json!({"type":"response_item","payload":{"type":"function_call","name":"read","arguments":r#"{"path":"fixture"}"#}}),
            json!({"type":"response_item","payload":{"type":"custom_tool_call","name":"edit","input":"some text"}}),
            json!({"type":"response_item","payload":{"type":"function_call_output","output":"file text"}}),
            json!({"type":"response_item","payload":{"type":"custom_tool_call_output","output":[{"type":"input_text","text":"finished"}]}}),
        ];
        let before = tally(Provider::Codex, &old).breakdown(&[]).unwrap();
        assert_eq!(category_tokens(&before), [
            ("instructions", 9), ("messages", 5), ("reasoning", 4), ("tool_calls", 8), ("tool_results", 4),
        ]);
        for boundary in [json!({"type":"event_msg","payload":{"type":"context_compacted"}}), json!({"type":"compacted"})] {
            let input: Vec<_> = old.iter().cloned().chain([boundary, json!({"type":"response_item","payload":{
                "type":"message","role":"assistant","content":[{"type":"output_text","text":"after compact"}]
            }})]).collect();
            assert_eq!(category_tokens(&tally(Provider::Codex, &input).breakdown(&[]).unwrap()),
                [("instructions", 7), ("messages", 3)]);
        }
    }

    #[test]
    fn path_scoped_rules_stay_visible_without_counting_as_startup_tokens() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path();
        let project = home.join("repo");
        let always = "Project instructions";
        let scoped = "---\npaths: ['src/**']\n---\nCheck tests before editing.";
        write(home, "repo/CLAUDE.md", always);
        write(home, "repo/.claude/rules/project.md", scoped);
        write(home, ".claude/rules/user.md", scoped);
        let thread = uuid::Uuid::new_v4().to_string();
        write(home, &format!(".claude/projects/repo/{thread}.jsonl"),
            r#"{"type":"user","message":{"content":"Hello"}}"#);
        let fs = crate::session_hooks::Filesystems::default()
            .resolve(home.to_owned(), &Location::Native).unwrap();
        let query = Query {
            provider: Provider::Claude, location: Location::Native, cwd: Some(project),
            thread, native_id: None,
        };
        let prompts = Reader::default().read(home, &query, &fs);
        assert_eq!(prompts.instructions.iter().filter(|file| file.text.as_ref() == scoped).count(), 2);
        let breakdown = prompts.context_breakdown.unwrap();
        assert_eq!(
            category_tokens(&breakdown),
            [("instructions", estimate_tokens(always)), ("messages", estimate_tokens("Hello"))],
        );
    }

    #[test]
    fn no_context_breakdown_without_a_readable_transcript() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path();
        write(home, ".codex/AGENTS.md", "local file with instructions");
        let fs = crate::session_hooks::Filesystems::default()
            .resolve(home.to_owned(), &Location::Native).unwrap();
        let mut reader = Reader::default();
        let query = Query {
            provider: Provider::Codex, location: Location::Native, cwd: None,
            thread: "019d9ae1-9afe-7d92-8d3d-9d372536083a".into(), native_id: None,
        };
        let missing = reader.read(home, &query, &fs);
        assert!(!missing.instructions.is_empty());
        assert_eq!(missing.context_breakdown, None);
        write(home, &format!(".codex/sessions/rollout-{}.jsonl", query.thread), "");
        assert_eq!(reader.read(home, &query, &fs).context_breakdown, None);
        let serialized = serde_json::to_value(&missing).unwrap();
        assert!(serialized.get("context_breakdown").is_none());
        assert_eq!(serde_json::from_value::<Prompts>(serialized).unwrap(), missing);
    }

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
        let data = prompts.context_breakdown.as_ref().unwrap();
        assert_eq!(data.source, ContextBreakdownSource::Transcript);
        assert_eq!(category_tokens(data), [("instructions", 17), ("messages", 11)]);
        assert_eq!(
            &*prompts.turns,
            &[
                Arc::new(InjectedTurn {
                    number: 1,
                    timestamp: Some("2026-10-02T04:04:32.258323914+00:00".into()),
                    context: vec![InjectedPrompt::Text("initial instructions".into())],
                }),
                Arc::new(InjectedTurn {
                    number: 2,
                    timestamp: Some("2026-10-02T04:04:34+00:00".into()),
                    context: vec![InjectedPrompt::Text(
                        "<rules>project rules</rules>\nAPI_KEY=[伏字]".into()
                    )],
                }),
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
                "\n",
                r#"{"type":"PLANNER_RESPONSE","content":"reply","tool_calls":[{"name":"read","args":{"path":"file"}}]}"#,
                "\n",
                r#"{"type":"GENERIC","content":"tool output"}"#,
            )),
            Provider::Antigravity,
        )
        .unwrap();
        assert_eq!(agy.turns[0].number, 1);
        assert_eq!(agy.turns[0].context.iter().map(InjectedPrompt::text).collect::<Vec<_>>(), ["startup", "added context"]);
        assert_eq!(category_tokens(&agy.context.breakdown(&[]).unwrap()), [
            ("instructions", 4), ("messages", 3), ("tool_calls", 4), ("tool_results", 2),
        ]);
    }

    #[test]
    fn codex_reads_recorded_hook_prompt_fragments() {
        let recorded = read_transcript(Cursor::new(include_str!("../tests/fixtures/codex/hook-prompt.jsonl")), Provider::Codex).unwrap();
        assert_eq!(recorded.turns[0].context, [InjectedPrompt::Hook(HookContext {
            event: "UserPromptSubmit".into(),
            text: "追加の指示".into(),
        })]);
    }

    fn assert_same_as_full_read(reader: &mut Reader, path: &Path) -> Arc<RecordedPrompts> {
        let cached = reader.recorded(path, Provider::Claude).unwrap();
        let full = Reader::default().recorded(path, Provider::Claude).unwrap();
        assert_eq!(cached.turns, full.turns);
        assert_eq!(cached.instructions, full.instructions);
        assert_eq!(cached.context.records, full.context.records);
        assert_eq!(cached.context.breakdown(&[]), full.context.breakdown(&[]));
        cached
    }

    #[test]
    fn appended_transcripts_continue_from_the_last_read() {
        use std::io::Write;

        let user = |text: &str| format!("{}\n", serde_json::json!({"type":"user","message":{"content":text}}));
        let meta = |text: &str| format!("{}\n", serde_json::json!({"type":"user","isMeta":true,"message":{"content":text}}));
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("session.jsonl");
        let mut raw = user("first") + &meta("early note");
        for turn in 0..200 {
            raw += &user(&format!("prompt {turn}"));
            raw += &meta(&format!("note {turn}"));
        }
        fs::write(&path, &raw).unwrap();
        let mut reader = Reader::default();
        let before = assert_same_as_full_read(&mut reader, &path);
        assert_eq!(before.turns.len(), 201);

        // The last turn is still open. Finishing it for display must not close it for later rows.
        let mut file = fs::OpenOptions::new().append(true).open(&path).unwrap();
        file.write_all(meta("same turn").as_bytes()).unwrap();
        let after = assert_same_as_full_read(&mut reader, &path);
        assert_eq!(after.turns.last().unwrap().context.len(), 2);

        // A row can be visible before its newline, or cut in the middle.
        let row = meta("split row");
        let (start, end) = row.split_at(20);
        file.write_all(start.as_bytes()).unwrap();
        assert_same_as_full_read(&mut reader, &path);
        file.write_all(end.trim_end().as_bytes()).unwrap();
        assert_same_as_full_read(&mut reader, &path);
        file.write_all(b"\n").unwrap();
        let after = assert_same_as_full_read(&mut reader, &path);
        assert_eq!(after.turns.last().unwrap().context.len(), 3);

        // Rows already read are not parsed again: an edit that leaves the tail intact goes unnoticed.
        let mut edit = fs::OpenOptions::new().write(true).open(&path).unwrap();
        edit.seek(SeekFrom::Start(raw.find("early note").unwrap() as u64)).unwrap();
        edit.write_all(b"EDITED").unwrap();
        file.write_all(user("another").as_bytes()).unwrap();
        let resumed = reader.recorded(&path, Provider::Claude).unwrap();
        assert_eq!(resumed.turns[0].context[0].text(), "early note");

        // A shorter file and a replaced file start over.
        fs::write(&path, user("short") + &meta("rewritten")).unwrap();
        let short = assert_same_as_full_read(&mut reader, &path);
        assert_eq!(short.turns.len(), 1);
        let replacement = temp.path().join("replacement.jsonl");
        fs::write(&replacement, raw + &meta("longer than before")).unwrap();
        fs::rename(&replacement, &path).unwrap();
        assert_eq!(assert_same_as_full_read(&mut reader, &path).turns.len(), 201);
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

#[cfg(test)]
mod instruction_editor_tests {
    use super::*;

    #[test]
    fn instruction_conditions_follow_provider_frontmatter() {
        let claude = Path::new("/repo/.claude/rules/sub/checks.md");
        let cursor = Path::new("/repo/.cursor/rules/checks.mdc");
        assert_eq!(application(claude, "---\r\npaths:\r\n  - \"src/**/*.rs\"\r\n  - tests/**\r\n---\r\n"), Application::Paths(vec!["src/**/*.rs".into(), "tests/**".into()]));
        assert_eq!(application(cursor, "---\nglobs: '*.{rs,toml}' # comment\nalwaysApply: false\n---\n"), Application::Paths(vec!["*.{rs,toml}".into()]));
        assert_eq!(application(cursor, "---\nglobs: '**/*'\nalwaysApply: true\n---"), Application::Always);
        assert_eq!(application(cursor, "---\ndescription: >-\n  Review API\n  changes\n---"), Application::Description("Review API changes".into()));
        assert_eq!(application(cursor, "---\ndescription: ''\nalwaysApply: false\n---"), Application::Manual);
        assert_eq!(application(claude, "# Always"), Application::Always);
        assert_eq!(application(cursor, "---\nglobs: [\n---"), Application::Unknown);
    }

    #[test]
    fn cursor_accepts_unquoted_globs_that_look_like_yaml_aliases() {
        let path = Path::new("/repo/.cursor/rules/checks.mdc");
        for globs in ["**/*.ts", "*.ts,*.tsx"] {
            let text = format!("---\nglobs: {globs} # file patterns\nalwaysApply: false\n---\n");
            assert_eq!(application(path, &text), Application::Paths(vec![globs.into()]));
        }
        assert_eq!(
            application(path, "---\nglobs: **/*.ts\nalwaysApply: true\n---\n"),
            Application::Always,
        );
    }

    #[test]
    fn discovers_parent_global_and_new_instruction_files() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path();
        let repo = home.join("repo");
        let cwd = repo.join("child");
        fs::create_dir_all(&cwd).unwrap();
        fs::create_dir(repo.join(".git")).unwrap();
        fs::create_dir(home.join(".claude")).unwrap();
        fs::write(home.join(".claude/CLAUDE.md"), "# Global").unwrap();
        fs::write(repo.join("CLAUDE.md"), "# Project").unwrap();
        let filesystem = crate::session_hooks::Filesystems::default().resolve(home.into(), &Location::Native).unwrap();
        let mut query = Query { provider: Provider::Claude, location: Location::Native, cwd: Some(cwd.clone()), thread: String::new(), native_id: None };
        let folders = instruction_folders(&query, &filesystem);
        assert!(folders.iter().any(|folder| folder.global && folder.files[0].path().ends_with(".claude/CLAUDE.md")));
        assert!(folders.iter().any(|folder| folder.folder == repo && folder.files[0].path().ends_with("CLAUDE.md")));
        let folder = folders.iter().find(|folder| folder.folder == cwd).unwrap();
        assert!(folder.target(InstructionKind::ClaudeRule, "../outside").is_err());
        let rule = folder.target(InstructionKind::ClaudeRule, "checks").unwrap();
        let snapshot = rule.open().unwrap();
        assert!(snapshot.text().is_none());
        snapshot.save(home, "---\npaths: ['src/**']\n---\nCheck tests.\n").unwrap();
        let sources = Reader::default().read(home, &query, &filesystem);
        assert!(sources.instructions.iter().any(|instruction| instruction.source.ends_with("checks.md")));
        let folders = instruction_folders(&query, &filesystem);
        let folder = folders.iter().find(|folder| folder.folder == cwd).unwrap();
        assert_eq!(folder.files[0].path(), rule.path());
        assert_eq!(folder.application(rule.path(), rule.open().unwrap().text().unwrap()), Application::Paths(vec!["src/**".into()]));
        query.provider = Provider::Codex;
        let folders = instruction_folders(&query, &filesystem);
        let folder = folders.iter().find(|folder| folder.folder == repo).unwrap();
        let agents = folder.target(InstructionKind::Agents, "").unwrap();
        agents.open().unwrap().save(home, "# Instructions").unwrap();
        assert_eq!(fs::read_to_string(repo.join("AGENTS.md")).unwrap(), "# Instructions");
    }
}
