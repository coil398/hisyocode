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
use crate::session::session_hooks::{wsl_link_target, Filesystem, Provider as HookProvider};

mod context;
mod files;
mod transcript;

use context::{estimate_tokens, reported_context, structured_context, text_tokens, value_tokens, ContextTally};
use files::{
    ClaudeMemory, CodexSettings, credential_path, directory_chain, instruction, readable_file,
    rule_files, source_path, transcript_path,
};
pub use files::{InstructionFolder, InstructionKind, instruction_folders};
pub(crate) use files::redact;
use transcript::{REMINDER, Transcript, read_devin_transcript, text_blocks};
pub(crate) use transcript::{claude_hook_contexts, codex_hook_contexts, recorded_hook_context};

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

const TRANSCRIPT_CACHE_LIMIT: usize = 8;
const TRANSCRIPT_BUF_CAPACITY: usize = 256 * 1024;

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

    fn snapshot(&self) -> RecordedPrompts {
        let mut turns = self.transcript.turns.clone();
        if !self.transcript.context.is_empty() {
            turns.push(Arc::new(InjectedTurn {
                number: self.transcript.number.max(1),
                timestamp: self.transcript.timestamp.clone(),
                context: self.transcript.context.clone(),
            }));
        }
        RecordedPrompts {
            instructions: self.transcript.instructions.clone(),
            turns: turns.into(),
            context: self.transcript.tally.clone(),
        }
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
        if line.is_empty() || !serde_json::from_slice::<Value>(&line).is_ok_and(|value| value.is_object()) {
            return Ok(self.snapshot());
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
    transcripts: Vec<CachedTranscript>,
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
        let result = (|| {
            let (target, stamp) = readable_file(path)?;
            let existing = self
                .transcripts
                .iter()
                .position(|old| old.path == target && old.provider == provider)
                .map(|index| self.transcripts.remove(index));
            if let Some(old) = existing.as_ref().filter(|old| old.stamp == stamp) {
                let prompts = old.prompts.clone();
                if let Some(old) = existing {
                    self.transcripts.push(old);
                }
                return Ok(prompts);
            }
            let mut file = File::open(&target)?;
            let identity = file_identity(&file, &file.metadata()?)?;
            let (mut rows, reused) = match existing {
                Some(old) if old.stamp.1 <= stamp.1 && old.rows.continue_in(&mut file, identity)? => {
                    let reused = (provider != Provider::Devin && old.rows.offset == stamp.1)
                        .then_some(old.prompts);
                    (old.rows, reused)
                }
                _ => (TranscriptRows { identity, ..Default::default() }, None),
            };
            let prompts = if let Some(prompts) = reused {
                prompts
            } else {
                file.seek(SeekFrom::Start(rows.offset))?;
                let reader = BufReader::with_capacity(TRANSCRIPT_BUF_CAPACITY, file);
                Arc::new(if provider == Provider::Devin {
                    read_devin_transcript(reader)?
                } else {
                    rows.read(reader, provider)?
                })
            };
            if self.transcripts.len() >= TRANSCRIPT_CACHE_LIMIT {
                self.transcripts.remove(0);
            }
            self.transcripts.push(CachedTranscript {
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

#[cfg(test)]
mod tests;

#[cfg(test)]
mod instruction_editor_tests;
