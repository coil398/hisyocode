//! Antigravity の親に紐づいた子の記録を読む。

use std::collections::BTreeMap;
use std::fmt;
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Instant, SystemTime};

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::Status;
use crate::agent::location::{self, Location};
use crate::event_replay::file_identity;
use crate::session::{Timestamp, TokenUsage, TurnItem};

#[derive(Debug, PartialEq, Eq)]
pub struct Child {
    pub id: String,
    pub role: String,
    pub type_name: String,
    pub state: String,
    pub transcript: Arc<Transcript>,
}

/// agy は終わった子も ALIVE のまま残すので、これより動きが無ければ終わったとみなす。
pub const IDLE_AFTER_MS: Timestamp = 5 * 60 * 1000;

impl Child {
    /// 親が動いていて、子の記録が最近更新されているときだけ実行中とする。
    pub fn status(&self, now_ms: Timestamp, parent_running: bool) -> Status {
        let recent = self.transcript.updated_at
            .is_some_and(|at| now_ms.saturating_sub(at) < IDLE_AFTER_MS);
        if self.state == "SUBAGENT_STATE_ALIVE" && parent_running && recent {
            Status::Running
        } else {
            Status::Completed
        }
    }
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Transcript {
    pub model: Option<String>,
    pub task: String,
    pub started_at: Option<Timestamp>,
    pub updated_at: Option<Timestamp>,
    pub steps: u64,
    pub items: Vec<TurnItem>,
    usage: Vec<UsageStep>,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct UsageStep {
    pub at_ms: Timestamp,
    pub model: Option<String>,
    pub tokens: TokenUsage,
}

pub fn is_conversation_id(id: &str) -> bool {
    Uuid::parse_str(id).is_ok()
}

pub fn conversation_id(home: &Path, thread: &str, native_id: Option<String>) -> Option<String> {
    native_id
        .or_else(|| crate::event_replay::native_session_id(home, thread))
        .or_else(|| {
            let id = thread.strip_prefix("agy:").unwrap_or(thread);
            is_conversation_id(id).then(|| id.to_owned())
        })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum WorkerRole {
    Planner,
    Worker,
    Single,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum StepStatus {
    Pending,
    InProgress,
    Done,
    Skipped,
    Failed,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkStep {
    pub title: String,
    pub status: StepStatus,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelStats {
    pub model: String,
    pub role: WorkerRole,
    pub steps: u64,
    pub input_tokens: u64,
    pub cache_read_tokens: u64,
    pub output_tokens: u64,
    pub last_at: Option<Timestamp>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Handoff {
    pub step_index: u64,
    pub at: Option<Timestamp>,
    pub text: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkerRun {
    pub id: String,
    pub role: WorkerRole,
    pub model: String,
    pub started_at: Option<Timestamp>,
    pub updated_at: Option<Timestamp>,
    pub steps: u64,
    pub actions: Vec<String>,
    pub note: Option<String>,
    pub handoff: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkerState {
    pub orchestrator: bool,
    pub current_role: Option<WorkerRole>,
    pub current_model: Option<String>,
    pub started_at: Option<Timestamp>,
    pub updated_at: Option<Timestamp>,
    pub total_steps: u64,
    pub handoffs: u64,
    pub handbacks: u64,
    pub checklist: Vec<WorkStep>,
    pub models: Vec<ModelStats>,
    pub latest_plan: Option<Handoff>,
    pub latest_handback: Option<Handoff>,
    pub runs: Vec<WorkerRun>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum WorkerLogLinkError {
    OutsideBrain,
    Broken,
}

impl fmt::Display for WorkerLogLinkError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::OutsideBrain => "worker log link points outside the brain directory",
            Self::Broken => "worker log link target is missing",
        })
    }
}

impl std::error::Error for WorkerLogLinkError {}

pub struct Reader {
    brain: PathBuf,
    parent_id: Uuid,
    transcripts: BTreeMap<Uuid, CachedTranscript>,
    usage_transcripts: BTreeMap<Uuid, CachedUsage>,
    worker: Option<CachedWorker>,
}

#[derive(Clone)]
struct CachedTranscript {
    modified: SystemTime,
    size: u64,
    transcript: Arc<Transcript>,
}

#[derive(Default)]
struct CachedUsage {
    identity: (u64, u64),
    modified: Option<SystemTime>,
    size: u64,
    pending: Vec<u8>,
    anchor: Vec<u8>,
    usage: Vec<UsageStep>,
}

impl CachedUsage {
    fn anchor_matches(&self, file: &mut File) -> io::Result<bool> {
        if self.anchor.is_empty() || self.size < self.anchor.len() as u64 {
            return Ok(false);
        }
        let mut bytes = [0; 128];
        let bytes = &mut bytes[..self.anchor.len()];
        file.seek(SeekFrom::Start(self.size - bytes.len() as u64))?;
        file.read_exact(bytes)?;
        Ok(bytes == self.anchor)
    }

    fn read(&mut self, file: &mut File, size: u64) -> io::Result<()> {
        file.seek(SeekFrom::Start(self.size))?;
        let mut reader = BufReader::new(file.take(size - self.size));
        loop {
            let len = reader.read_until(b'\n', &mut self.pending)?;
            if len == 0 {
                break;
            }
            let tail = &self.pending[self.pending.len() - len.min(128)..];
            let discard = (self.anchor.len() + tail.len()).saturating_sub(128);
            self.anchor.drain(..discard);
            self.anchor.extend_from_slice(tail);
            if self.pending.last() != Some(&b'\n') {
                break;
            }
            self.usage.extend(parse_usage(&self.pending));
            self.pending.clear();
        }
        if reader.get_ref().limit() != 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "usage transcript shrank while reading",
            ));
        }
        self.size = size;
        Ok(())
    }
}

struct CachedWorker {
    path: PathBuf,
    identity: (u64, u64),
    modified: Option<SystemTime>,
    size: u64,
    pending: Vec<u8>,
    anchor: Vec<u8>,
    progress: WorkerProgress,
    state: Option<Arc<WorkerState>>,
}

impl CachedWorker {
    fn anchor_matches(&self, file: &mut File) -> io::Result<bool> {
        let mut bytes = [0; 128];
        let bytes = &mut bytes[..self.anchor.len()];
        file.seek(SeekFrom::Start(self.size - bytes.len() as u64))?;
        file.read_exact(bytes)?;
        Ok(bytes == self.anchor)
    }

    fn read(&mut self, file: &mut File, size: u64) -> io::Result<()> {
        file.seek(SeekFrom::Start(self.size))?;
        let mut reader = BufReader::new(file.take(size - self.size));
        let mut changed = false;
        loop {
            let len = reader.read_until(b'\n', &mut self.pending)?;
            if len == 0 {
                break;
            }
            let tail = &self.pending[self.pending.len() - len.min(128)..];
            let discard = (self.anchor.len() + tail.len()).saturating_sub(128);
            self.anchor.drain(..discard);
            self.anchor.extend_from_slice(tail);
            if self.pending.last() != Some(&b'\n') {
                break;
            }
            if let Ok(step) = serde_json::from_slice(&self.pending) {
                self.progress.apply(step);
                changed = true;
            }
            self.pending.clear();
        }
        if reader.get_ref().limit() != 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "worker log shrank while reading",
            ));
        }
        self.size = size;
        if changed {
            self.state = self.progress.snapshot().map(Arc::new);
        }
        Ok(())
    }
}

impl Reader {
    pub fn open(home: &Path, location: &Location, parent_id: &str) -> Result<Self, String> {
        let _span = crate::dlog::slow("agy.subagents.open");
        let parent_id = Uuid::parse_str(parent_id).map_err(|error| error.to_string())?;
        let home = match location {
            Location::Native => home.to_owned(),
            Location::Wsl { distro } => {
                let home = location::wsl_home(distro).map_err(|error| error.to_string())?;
                PathBuf::from(location::wsl_unc(&home, distro).map_err(|error| error.to_string())?)
            }
        };
        Ok(Self {
            brain: home.join(".gemini/antigravity-cli/brain"),
            parent_id,
            transcripts: BTreeMap::new(),
            usage_transcripts: BTreeMap::new(),
            worker: None,
        })
    }

    pub fn read_worker(&mut self) -> io::Result<Option<Arc<WorkerState>>> {
        let started = Instant::now();
        let previous = self.worker.take();
        let Some((path, mut file)) = self.open_worker_log()? else {
            return Ok(None);
        };
        let meta = file.metadata()?;
        let size = meta.len();
        let modified = meta.modified().ok();
        let identity = file_identity(&file, &meta)?;
        let previous = previous.filter(|previous| {
            previous.path == path && previous.identity == identity
        });
        let mut cache = match previous {
            Some(previous) if size == previous.size && modified == previous.modified => {
                let state = previous.state.clone();
                self.worker = Some(previous);
                return Ok(state);
            }
            // The prior bytes at the append boundary must survive a truncate and regrow.
            Some(previous) if size > previous.size && previous.anchor_matches(&mut file)? => previous,
            _ => CachedWorker {
                path,
                identity,
                modified,
                size: 0,
                pending: Vec::new(),
                anchor: Vec::new(),
                progress: WorkerProgress::default(),
                state: None,
            },
        };
        let start = cache.size;
        cache.read(&mut file, size)?;
        cache.modified = modified;
        let state = cache.state.clone();
        self.worker = Some(cache);
        crate::dlog::kv("agy.worker.loaded", &[
            ("conversation", &self.parent_id.to_string()),
            ("read_from", &start.to_string()),
            ("bytes_read", &(size - start).to_string()),
            ("steps", &state.as_ref().map_or(0, |state| state.total_steps).to_string()),
            ("ms", &started.elapsed().as_millis().to_string()),
        ]);
        Ok(state)
    }

    fn open_worker_log(&self) -> io::Result<Option<(PathBuf, File)>> {
        let logs = self.brain.join(self.parent_id.to_string()).join(".system_generated/logs");
        // The short transcript truncates plans and handback reasons inside tool arguments.
        for name in ["transcript_full.jsonl", "transcript.jsonl"] {
            let path = logs.join(name);
            let entry = match path.symlink_metadata() {
                Ok(entry) if entry.is_file() || entry.is_symlink() => entry,
                Ok(_) => continue,
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                Err(error) => return Err(error),
            };
            let target = match path.canonicalize() {
                Ok(target) => target,
                Err(error) if entry.is_symlink() && error.kind() == io::ErrorKind::NotFound => {
                    return Err(io::Error::new(
                        io::ErrorKind::NotFound,
                        WorkerLogLinkError::Broken,
                    ));
                }
                Err(error) => return Err(error),
            };
            if !target.starts_with(self.brain.canonicalize()?) {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    WorkerLogLinkError::OutsideBrain,
                ));
            }
            if entry.is_file() || target.metadata()?.is_file() {
                let file = File::open(&target)?;
                return Ok(Some((target, file)));
            }
        }
        Ok(None)
    }

    pub(crate) fn open_usage(home: &Path, location: &Location, parent_id: &str) -> Result<Self, String> {
        Self::open(home, location, parent_id)
    }

    pub fn read(&mut self) -> io::Result<Vec<Child>> {
        let _span = crate::dlog::slow("agy.subagents.read");
        let started = Instant::now();
        let mut children = Vec::new();
        let mut cached = BTreeMap::new();
        let (descriptors, skipped) = self.descriptors(self.parent_id)?;
        for (id, descriptor) in descriptors {
            let transcript = match self.read_cached(id, &mut cached) {
                Ok(transcript) => transcript,
                Err(error) => {
                    crate::dlog::err("agy.subagents.transcript", &format!("child={id} {error}"));
                    Arc::default()
                }
            };
            children.push(Child {
                id: descriptor.conversation_id,
                role: descriptor.subagent_descriptor.role,
                type_name: descriptor.subagent_descriptor.type_name,
                state: descriptor.state,
                transcript,
            });
        }
        let reread = cached
            .iter()
            .filter(|(id, current)| {
                self.transcripts
                    .get(id)
                    .is_none_or(|previous| !Arc::ptr_eq(&current.transcript, &previous.transcript))
            })
            .count();
        self.transcripts = cached;
        children.sort_by(|a, b| {
            b.transcript
                .updated_at
                .cmp(&a.transcript.updated_at)
                .then(a.id.cmp(&b.id))
        });
        if reread > 0 || skipped > 0 {
            crate::dlog::kv(
                "agy.subagents.read",
                &[
                    ("parent", &self.parent_id.to_string()),
                    ("children", &children.len().to_string()),
                    ("transcripts_read", &reread.to_string()),
                    ("descriptors_skipped", &skipped.to_string()),
                    ("ms", &started.elapsed().as_millis().to_string()),
                ],
            );
        }
        Ok(children)
    }

    pub(crate) fn read_usage(&mut self, mut record: impl FnMut(&UsageStep)) {
        let mut pending = vec![self.parent_id];
        let mut visited = std::collections::BTreeSet::new();
        let mut cached = BTreeMap::new();
        while let Some(id) = pending.pop() {
            if !visited.insert(id) {
                continue;
            }
            match self.read_usage_cached(id) {
                Ok(Some(entry)) => {
                    entry.usage.iter().for_each(&mut record);
                    cached.insert(id, entry);
                }
                Ok(None) => {}
                Err(error) => crate::dlog::err("agy.usage.transcript", &format!("conversation={id} {error}")),
            }
            match self.descriptors(id) {
                Ok((children, skipped)) => {
                    pending.extend(children.into_iter().map(|(child, _)| child));
                    if skipped > 0 {
                        crate::dlog::kv("agy.usage.descriptors_skipped", &[
                            ("conversation", &id.to_string()),
                            ("count", &skipped.to_string()),
                        ]);
                    }
                }
                Err(error) => crate::dlog::err("agy.usage.subagents", &format!("conversation={id} {error}")),
            }
        }
        self.usage_transcripts = cached;
    }

    fn read_usage_cached(&mut self, id: Uuid) -> io::Result<Option<CachedUsage>> {
        let path = self.brain.join(id.to_string()).join(".system_generated/logs/transcript.jsonl");
        let started = Instant::now();
        let mut file = match File::open(&path) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error),
        };
        let meta = file.metadata()?;
        if !meta.is_file() {
            return Ok(None);
        }
        let size = meta.len();
        let modified = meta.modified().ok();
        let identity = file_identity(&file, &meta)?;
        let previous = self.usage_transcripts.remove(&id);
        if previous.as_ref().is_some_and(|entry| {
            entry.identity == identity && entry.size == size && entry.modified == modified
        }) {
            return Ok(previous);
        }

        let mut entry = match previous {
            Some(entry) if entry.identity == identity && size > entry.size && entry.anchor_matches(&mut file)? => entry,
            _ => CachedUsage { identity, ..CachedUsage::default() },
        };
        let start = entry.size;
        entry.read(&mut file, size)?;
        entry.modified = modified;
        crate::dlog::kv("agy.usage.read", &[
            ("conversation", &id.to_string()),
            ("bytes", &size.to_string()),
            ("read_from", &start.to_string()),
            ("bytes_read", &(size - start).to_string()),
            ("steps", &entry.usage.len().to_string()),
            ("ms", &started.elapsed().as_millis().to_string()),
        ]);
        Ok(Some(entry))
    }

    fn descriptors(&self, id: Uuid) -> io::Result<(Vec<(Uuid, Descriptor)>, usize)> {
        let directory = self.brain.join(id.to_string()).join(".system_generated/subagents");
        let entries = match fs::read_dir(directory) {
            Ok(entries) => entries,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok((Vec::new(), 0)),
            Err(error) => return Err(error),
        };
        let mut children = Vec::new();
        let mut skipped = 0;
        for entry in entries {
            let entry = entry?;
            let path = entry.path();
            if path.extension().and_then(|ext| ext.to_str()) != Some("json")
                || !path.is_file()
            {
                continue;
            }
            let Some(id) = path.file_stem().and_then(|stem| stem.to_str())
                .and_then(|stem| Uuid::parse_str(stem).ok())
            else {
                continue;
            };
            let descriptor = fs::read(&path)
                .and_then(|bytes| serde_json::from_slice::<Descriptor>(&bytes).map_err(io::Error::from));
            match descriptor {
                Ok(descriptor) if descriptor.conversation_id == id.to_string() => {
                    children.push((id, descriptor));
                }
                _ => skipped += 1,
            }
        }
        Ok((children, skipped))
    }

    fn read_cached(
        &self,
        id: Uuid,
        cache: &mut BTreeMap<Uuid, CachedTranscript>,
    ) -> io::Result<Arc<Transcript>> {
        let path = self.brain.join(id.to_string()).join(".system_generated/logs/transcript.jsonl");
        let meta = match fs::metadata(&path) {
            Ok(meta) if meta.is_file() => meta,
            Ok(_) => return Ok(Arc::default()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Arc::default()),
            Err(error) => return Err(error),
        };
        let size = meta.len();
        let modified = meta.modified().ok();
        if let Some(previous) = self
            .transcripts
            .get(&id)
            .filter(|previous| Some(previous.modified) == modified && previous.size == size)
        {
            cache.insert(id, previous.clone());
            return Ok(previous.transcript.clone());
        }
        let transcript = Arc::new(read_transcript(File::open(path)?, false)?);
        if let Some(modified) = modified {
            cache.insert(
                id,
                CachedTranscript {
                    modified,
                    size,
                    transcript: transcript.clone(),
                },
            );
        }
        Ok(transcript)
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Descriptor {
    conversation_id: String,
    subagent_descriptor: Role,
    state: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Role {
    #[serde(default)]
    type_name: String,
    #[serde(default)]
    role: String,
}

#[derive(Deserialize)]
struct Step {
    step_index: u64,
    #[serde(rename = "type")]
    kind: String,
    created_at: Option<String>,
    content: Option<String>,
    model: Option<String>,
    tool_calls: Option<Vec<ParentToolCall>>,
}

#[derive(Deserialize)]
struct UsageFields {
    #[serde(rename = "type")]
    kind: String,
    created_at: Option<String>,
    model: Option<String>,
    input_tokens: Option<u64>,
    output_tokens: Option<u64>,
    cache_read_tokens: Option<u64>,
}

pub(super) fn read_shell_session(agent: &crate::scan::Agent, session: &mut crate::session::Session) {
    let Some(root) = Path::new(&agent.path).parent().and_then(Path::parent) else { return };
    let Ok(id) = Uuid::parse_str(&agent.session_id) else { return };
    let path = root.join("brain").join(id.to_string()).join(".system_generated/logs/transcript.jsonl");
    let Ok(file) = File::open(path) else { return };
    let Ok(transcript) = read_transcript(file, true) else { return };
    session.model.model = transcript.model;
    session.updated_at = session.updated_at.max(transcript.updated_at);
    if let Some(turn) = session.turns.last_mut() {
        replace_turn_items(turn, transcript.items);
        let mut usage = TokenUsage::default();
        for step in &transcript.usage {
            usage.add(&step.tokens);
        }
        if usage != TokenUsage::default() {
            session.usage = usage.clone();
            if transcript.usage.iter().all(|step| step.model == session.model.model) {
                turn.usage = Some(usage);
            }
        }
    }
}

fn replace_turn_items(turn: &mut crate::session::Turn, items: Vec<TurnItem>) {
    turn.item_times.clear();
    turn.items = items;
}

fn read_transcript(file: File, shell_session: bool) -> io::Result<Transcript> {
    let mut out = Transcript::default();
    let mut saw_system = false;
    let mut saw_planner = false;
    let mut reader = BufReader::new(file);
    let mut line = Vec::new();
    while reader.read_until(b'\n', &mut line)? != 0 {
        // agy が追記中の行は次の読み込みで拾う。
        if shell_session {
            out.usage.extend(parse_usage(&line));
        }
        let parsed = serde_json::from_slice::<Step>(&line);
        line.clear();
        let Ok(step) = parsed else { continue };
        let at = step
            .created_at
            .as_deref()
            .and_then(crate::scan::datetime_ms);
        out.started_at = out.started_at.or(at);
        out.updated_at = out.updated_at.max(at);
        out.steps = out.steps.max(step.step_index.saturating_add(1));
        let content = step.content.as_deref().unwrap_or_default().trim();
        match step.kind.as_str() {
            "SYSTEM_MESSAGE" if !saw_system => {
                out.task = content.to_owned();
                saw_system = true;
            }
            "USER_INPUT" if shell_session && !content.is_empty() => {
                out.items.push(TurnItem::UserMessage { text: content.to_owned() });
            }
            "PLANNER_RESPONSE" => {
                if !saw_planner {
                    out.model = step.model;
                    saw_planner = true;
                }
                if !content.is_empty() {
                    out.items.push(TurnItem::AssistantMessage {
                        text: content.to_owned(),
                    });
                }
                out.items.extend(
                    step.tool_calls
                        .into_iter()
                        .flatten()
                        .map(|call| {
                            if shell_session && call.name == "run_command" {
                                let args = call.args.as_ref().or(call.arguments.as_ref());
                                if let Some(command) = args.and_then(|args| args.get("CommandLine")).and_then(decode_arg_str) {
                                    return TurnItem::Command {
                                        command,
                                        context: crate::session::CommandContext {
                                            started_at: at,
                                            cwd: args.and_then(|args| args.get("Cwd")).and_then(decode_arg_str).map(PathBuf::from),
                                        },
                                        exit_code: None, output: None, end: Default::default(),
                                    };
                                }
                            }
                            TurnItem::OtherTool { name: call.name }
                        }),
                );
            }
            _ => {}
        }
    }
    Ok(out)
}

fn parse_usage(line: &[u8]) -> Option<UsageStep> {
    let fields: UsageFields = serde_json::from_slice(line).ok()?;
    if fields.kind != "PLANNER_RESPONSE" {
        return None;
    }
    let at_ms = crate::scan::datetime_ms(fields.created_at.as_deref()?)?;
    let tokens = TokenUsage {
        input: fields.input_tokens.unwrap_or_default(),
        cached_input: fields.cache_read_tokens.unwrap_or_default(),
        output: fields.output_tokens.unwrap_or_default(),
        ..TokenUsage::default()
    };
    (tokens != TokenUsage::default()).then_some(UsageStep {
        at_ms,
        model: fields.model.filter(|model| !model.trim().is_empty()),
        tokens,
    })
}

#[derive(Deserialize)]
struct ParentStep {
    step_index: u64,
    #[serde(rename = "type")]
    kind: String,
    created_at: Option<String>,
    content: Option<String>,
    model: Option<String>,
    input_tokens: Option<u64>,
    cache_read_tokens: Option<u64>,
    output_tokens: Option<u64>,
    tool_calls: Option<Vec<ParentToolCall>>,
}

#[derive(Deserialize)]
struct ParentToolCall {
    name: String,
    #[serde(default)]
    args: Option<serde_json::Value>,
    #[serde(default)]
    arguments: Option<serde_json::Value>,
}

#[derive(Deserialize)]
struct RawWorkStep {
    title: String,
    status: String,
}

const WORKER_RUN_LIMIT: usize = 24;

#[derive(Default)]
struct WorkerProgress {
    out: WorkerState,
    models: BTreeMap<(WorkerRole, String), ModelStats>,
    saw_plan_switch: bool,
    in_execution: bool,
    continue_run: bool,
}

impl WorkerProgress {
    fn apply(&mut self, step: ParentStep) {
        let out = &mut self.out;
        let runs = &mut out.runs;

        let at = step
            .created_at
            .as_deref()
            .and_then(crate::scan::datetime_ms);
        out.started_at = out.started_at.or(at);
        out.updated_at = out.updated_at.max(at);
        out.total_steps = out.total_steps.max(step.step_index.saturating_add(1));

        match step.kind.as_str() {
            "USER_INPUT" => {
                self.in_execution = false;
                self.continue_run = false;
                out.current_role = None;
                out.current_model = None;
            }
            "PLANNER_RESPONSE" => {
                let response_model = step
                    .model
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                let model = response_model.unwrap_or("—").to_owned();
                let lower = model.to_ascii_lowercase();
                let role = if lower.contains("orchestrator") {
                    WorkerRole::Planner
                } else if lower.contains("worker") || self.in_execution {
                    WorkerRole::Worker
                } else if self.saw_plan_switch {
                    WorkerRole::Planner
                } else {
                    WorkerRole::Single
                };

                let entry = self.models
                    .entry((role, model.clone()))
                    .or_insert_with(|| ModelStats {
                        model: model.clone(),
                        role,
                        steps: 0,
                        input_tokens: 0,
                        cache_read_tokens: 0,
                        output_tokens: 0,
                        last_at: None,
                    });
                entry.steps += 1;
                entry.input_tokens = entry
                    .input_tokens
                    .saturating_add(step.input_tokens.unwrap_or(0));
                entry.cache_read_tokens = entry
                    .cache_read_tokens
                    .saturating_add(step.cache_read_tokens.unwrap_or(0));
                entry.output_tokens = entry
                    .output_tokens
                    .saturating_add(step.output_tokens.unwrap_or(0));
                entry.last_at = entry.last_at.max(at);

                let same_run = self.continue_run
                    && runs
                        .last()
                        .is_some_and(|run| run.role == role && run.model == model);
                if !same_run {
                    if runs.len() == WORKER_RUN_LIMIT {
                        runs.remove(0);
                    }
                    runs.push(WorkerRun {
                        id: step.step_index.to_string(),
                        role,
                        model: model.clone(),
                        started_at: at,
                        updated_at: at,
                        steps: 0,
                        actions: Vec::new(),
                        note: None,
                        handoff: None,
                    });
                }
                self.continue_run = true;

                if let Some(run) = runs.last_mut() {
                    run.updated_at = run.updated_at.max(at);
                    run.steps += 1;
                    if let Some(content) = step
                        .content
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                    {
                        run.note = Some(clip_chars(content, 400));
                    }
                }

                out.current_role = Some(role);
                out.current_model = response_model.map(str::to_owned);

                for call in step.tool_calls.into_iter().flatten() {
                    let args = call.args.as_ref().or(call.arguments.as_ref());
                    match call.name.as_str() {
                        "update_steps" => {
                            if let Some(steps) = args
                                .and_then(|map| map.get("steps"))
                                .and_then(parse_work_steps)
                            {
                                out.checklist = steps;
                            }
                            if let Some(run) = runs.last_mut() {
                                push_action(&mut run.actions, "手順を更新".to_owned());
                            }
                        }
                        "exit_plan_mode" => {
                            self.saw_plan_switch = true;
                            self.in_execution = true;
                            self.continue_run = false;
                            out.handoffs += 1;
                            out.current_role = Some(WorkerRole::Worker);
                            out.current_model = None;
                            let plan_text = args
                                .and_then(|map| map.get("plan"))
                                .and_then(decode_arg_str)
                                .map(|s| s.trim().to_owned())
                                .filter(|s| !s.is_empty());
                            out.latest_plan = plan_text.map(|text| {
                                if let Some(run) = runs.last_mut() {
                                    run.handoff = Some(text.clone());
                                }
                                Handoff { step_index: step.step_index, at, text }
                            });
                        }
                        "enter_plan_mode" => {
                            self.saw_plan_switch = true;
                            self.in_execution = false;
                            self.continue_run = false;
                            out.handbacks += 1;
                            out.current_role = Some(WorkerRole::Planner);
                            out.current_model = None;
                            let reason_text = args
                                .and_then(|map| map.get("reason"))
                                .and_then(decode_arg_str)
                                .map(|s| s.trim().to_owned())
                                .filter(|s| !s.is_empty());
                            out.latest_handback = reason_text.map(|text| {
                                if let Some(run) = runs.last_mut() {
                                    run.handoff = Some(text.clone());
                                }
                                Handoff { step_index: step.step_index, at, text }
                            });
                        }
                        _ => {
                            if let Some(run) = runs.last_mut() {
                                push_action(&mut run.actions, format_tool_action(&call.name, args));
                            }
                        }
                    }
                }
            }
            _ => {}
        }
    }

    fn snapshot(&self) -> Option<WorkerState> {
        if self.out.total_steps == 0 {
            return None;
        }

        let mut out = self.out.clone();
        let mut models = self.models.clone();
        let has_worker = models.keys().any(|(role, _)| *role == WorkerRole::Worker);
        if self.saw_plan_switch || has_worker {
            for run in &mut out.runs {
                if run.role == WorkerRole::Single {
                    run.role = WorkerRole::Planner;
                }
            }
            let mut merged: BTreeMap<(WorkerRole, String), ModelStats> = BTreeMap::new();
            for ((role, name), stats) in models {
                let role = if role == WorkerRole::Single {
                    WorkerRole::Planner
                } else {
                    role
                };
                let entry = merged.entry((role, name.clone())).or_insert_with(|| ModelStats {
                    model: name,
                    role,
                    steps: 0,
                    input_tokens: 0,
                    cache_read_tokens: 0,
                    output_tokens: 0,
                    last_at: None,
                });
                entry.steps = entry.steps.saturating_add(stats.steps);
                entry.input_tokens = entry.input_tokens.saturating_add(stats.input_tokens);
                entry.cache_read_tokens = entry
                    .cache_read_tokens
                    .saturating_add(stats.cache_read_tokens);
                entry.output_tokens = entry.output_tokens.saturating_add(stats.output_tokens);
                entry.last_at = entry.last_at.max(stats.last_at);
            }
            models = merged;
            if out.current_role == Some(WorkerRole::Single) {
                out.current_role = Some(WorkerRole::Planner);
            }
        }

        out.models = models.into_values().collect();
        out.models.sort_by(|a, b| {
            a.role
                .cmp(&b.role)
                .then_with(|| b.steps.cmp(&a.steps))
                .then_with(|| a.model.cmp(&b.model))
        });
        out.orchestrator = self.saw_plan_switch
            || out.models.iter().any(|m| m.role != WorkerRole::Single)
            || out.handoffs > 0
            || out.handbacks > 0;
        out.runs.reverse();

        Some(out)
    }
}

fn push_action(actions: &mut Vec<String>, action: String) {
    actions.push(action);
    if actions.len() > 24 {
        let excess = actions.len() - 24;
        actions.drain(0..excess);
    }
}

fn decode_arg_str(val: &serde_json::Value) -> Option<String> {
    match val {
        serde_json::Value::String(raw) => {
            if raw.starts_with('"') && raw.ends_with('"') {
                if let Ok(inner) = serde_json::from_str::<String>(raw) {
                    return Some(inner);
                }
            }
            Some(raw.clone())
        }
        _ => None,
    }
}

fn parse_work_steps(val: &serde_json::Value) -> Option<Vec<WorkStep>> {
    let raw_steps: Vec<RawWorkStep> = match val {
        serde_json::Value::Array(_) => serde_json::from_value(val.clone()).ok()?,
        serde_json::Value::String(raw) => {
            if let Ok(steps) = serde_json::from_str::<Vec<RawWorkStep>>(raw) {
                steps
            } else {
                let inner = serde_json::from_str::<String>(raw).ok()?;
                serde_json::from_str::<Vec<RawWorkStep>>(&inner).ok()?
            }
        }
        _ => return None,
    };
    Some(
        raw_steps
            .into_iter()
            .filter_map(|raw| {
                let title = raw.title.trim().to_owned();
                if title.is_empty() {
                    return None;
                }
                let status = match raw.status.trim() {
                    "in_progress" => StepStatus::InProgress,
                    "done" => StepStatus::Done,
                    "skipped" => StepStatus::Skipped,
                    "failed" => StepStatus::Failed,
                    _ => StepStatus::Pending,
                };
                Some(WorkStep { title, status })
            })
            .collect(),
    )
}

fn format_tool_action(name: &str, args: Option<&serde_json::Value>) -> String {
    let str_arg = |key: &str| {
        args.and_then(|map| map.get(key))
            .and_then(decode_arg_str)
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
    };
    match name {
        "run_command" => {
            if let Some(summary) = str_arg("toolSummary").or_else(|| str_arg("CommandLine")) {
                format!("コマンド · {}", clip_one_line(&summary, 64))
            } else {
                "コマンド".to_owned()
            }
        }
        "edit_file" => {
            if let Some(path) = str_arg("Path") {
                format!("編集 · {}", file_basename(&path))
            } else {
                "編集".to_owned()
            }
        }
        "write_file" => {
            if let Some(path) = str_arg("Path") {
                format!("作成 · {}", file_basename(&path))
            } else {
                "作成".to_owned()
            }
        }
        "read_file" => {
            if let Some(path) = str_arg("Path") {
                format!("閲覧 · {}", file_basename(&path))
            } else {
                "閲覧".to_owned()
            }
        }
        "search_web" => {
            if let Some(query) = str_arg("query") {
                format!("検索 · {}", clip_one_line(&query, 64))
            } else {
                "検索".to_owned()
            }
        }
        "invoke_subagent" => {
            if let Some(role) = str_arg("Role").or_else(|| str_arg("TypeName")) {
                format!("サブ起動 · {}", clip_one_line(&role, 64))
            } else {
                "サブ起動".to_owned()
            }
        }
        _ => format!("ツール · {name}"),
    }
}

fn file_basename(path: &str) -> String {
    let name = Path::new(path)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(path);
    clip_one_line(name, 48)
}

fn clip_one_line(text: &str, max_chars: usize) -> String {
    let single = text.split_whitespace().collect::<Vec<_>>().join(" ");
    clip_chars(&single, max_chars)
}

fn clip_chars(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_owned();
    }
    let end = text
        .char_indices()
        .nth(max_chars)
        .map_or(text.len(), |(idx, _)| idx);
    format!("{}…", &text[..end])
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    const PARENT: &str = "11111111-1111-4111-8111-111111111111";
    const CHILD: &str = "22222222-2222-4222-8222-222222222222";
    const NEW_CHILD: &str = "33333333-3333-4333-8333-333333333333";

    #[test]
    fn replacing_shell_items_clears_old_item_times() {
        let mut turn = crate::session::Turn {
            index: 0,
            status: crate::session::TurnStatus::Completed,
            started_at: None,
            completed_at: None,
            items: vec![TurnItem::Reasoning { text: "old".into() }],
            user_message_sends: Default::default(),
            tool_updates: Default::default(),
            event_ids: Default::default(),
            item_times: [(0, crate::session::ItemTime { started_at: 1, updated_at: 2 })].into(),
            usage: None,
            reported_usage: Vec::new(),
            checkpoint: None,
        };
        replace_turn_items(&mut turn, vec![TurnItem::AssistantMessage { text: "new".into() }]);
        assert_eq!(turn.items, [TurnItem::AssistantMessage { text: "new".into() }]);
        assert!(turn.item_times.is_empty());
    }

    fn descriptor(id: &str, state: &str) -> serde_json::Value {
        serde_json::json!({
            "conversationId": id,
            "subagentDescriptor": {"role": "Auditor", "typeName": "research"},
            "state": state,
            "spawnStepIndex": 12,
            "workspaceUris": ["file:///example"],
        })
    }

    fn worker_fixture() -> (tempfile::TempDir, Reader, PathBuf) {
        let home = tempfile::tempdir().unwrap();
        let reader = Reader::open(home.path(), &Location::Native, PARENT).unwrap();
        let log = reader.brain.join(PARENT).join(".system_generated/logs/transcript.jsonl");
        fs::create_dir_all(log.parent().unwrap()).unwrap();
        (home, reader, log)
    }

    fn usage_row(tokens: u64) -> String {
        format!("{{\"type\":\"PLANNER_RESPONSE\",\"created_at\":\"2026-01-01T00:00:00Z\",\"model\":\"test\",\"input_tokens\":{tokens}}}\n")
    }

    fn usage_inputs(reader: &mut Reader) -> Vec<u64> {
        let mut inputs = Vec::new();
        reader.read_usage(|step| inputs.push(step.tokens.input));
        inputs
    }

    #[test]
    fn usage_append_retains_the_previous_steps() {
        let (_home, mut reader, log) = worker_fixture();
        fs::write(&log, usage_row(10)).unwrap();
        assert_eq!(usage_inputs(&mut reader), [10]);
        reader.usage_transcripts.get_mut(&reader.parent_id).unwrap().usage.reserve(128);

        let mut file = fs::OpenOptions::new().append(true).open(&log).unwrap();
        file.write_all(usage_row(20).as_bytes()).unwrap();
        assert_eq!(usage_inputs(&mut reader), [10, 20]);
        assert!(reader.usage_transcripts[&reader.parent_id].usage.capacity() >= 129);
        assert_eq!(usage_inputs(&mut reader), [10, 20]);
    }

    #[test]
    fn usage_waits_for_a_partial_line_to_finish() {
        let (_home, mut reader, log) = worker_fixture();
        let row = usage_row(20);
        let (first, rest) = row.split_at(row.len() / 2);
        fs::write(&log, usage_row(10) + first).unwrap();
        assert_eq!(usage_inputs(&mut reader), [10]);

        let mut file = fs::OpenOptions::new().append(true).open(&log).unwrap();
        file.write_all(rest.trim_end().as_bytes()).unwrap();
        assert_eq!(usage_inputs(&mut reader), [10]);
        file.write_all(b"\n").unwrap();
        assert_eq!(usage_inputs(&mut reader), [10, 20]);
        assert_eq!(usage_inputs(&mut reader), [10, 20]);
    }

    #[cfg(unix)]
    #[test]
    fn usage_reloads_replacement_with_same_size_and_mtime() {
        use std::os::unix::fs::MetadataExt;

        let (_home, mut reader, log) = worker_fixture();
        fs::write(&log, usage_row(10)).unwrap();
        let original = log.metadata().unwrap();
        assert_eq!(usage_inputs(&mut reader), [10]);

        let mut replacement = tempfile::NamedTempFile::new_in(log.parent().unwrap()).unwrap();
        replacement.write_all(usage_row(20).as_bytes()).unwrap();
        replacement.as_file().set_modified(original.modified().unwrap()).unwrap();
        replacement.persist(&log).unwrap();
        let replaced = log.metadata().unwrap();
        assert_ne!(replaced.ino(), original.ino());
        assert_eq!(replaced.len(), original.len());
        assert_eq!(replaced.modified().unwrap(), original.modified().unwrap());
        assert_eq!(usage_inputs(&mut reader), [20]);
    }

    #[test]
    fn usage_rebuilds_after_truncate_or_same_size_rewrite() {
        let (_home, mut reader, log) = worker_fixture();
        fs::write(&log, usage_row(10) + &usage_row(20)).unwrap();
        assert_eq!(usage_inputs(&mut reader), [10, 20]);
        fs::write(&log, usage_row(30)).unwrap();
        assert_eq!(usage_inputs(&mut reader), [30]);

        fs::write(&log, usage_row(40)).unwrap();
        File::options().write(true).open(&log).unwrap()
            .set_modified(SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1)).unwrap();
        assert_eq!(usage_inputs(&mut reader), [40]);
    }

    #[cfg(unix)]
    #[test]
    fn worker_log_links_distinguish_outside_and_missing_targets() {
        use std::os::unix::fs::symlink;

        let (home, mut reader, log) = worker_fixture();
        assert!(reader.read_worker().unwrap().is_none());
        let row = "{\"step_index\":0,\"type\":\"PLANNER_RESPONSE\",\"model\":\"linked-model\"}\n";
        let local = reader.brain.join("linked.jsonl");
        fs::write(&local, row).unwrap();
        symlink("../../../linked.jsonl", &log).unwrap();
        assert_eq!(reader.read_worker().unwrap().unwrap().current_model.as_deref(), Some("linked-model"));

        fs::remove_file(&local).unwrap();
        let error = reader.read_worker().unwrap_err();
        assert_eq!(error.get_ref().unwrap().downcast_ref::<WorkerLogLinkError>(), Some(&WorkerLogLinkError::Broken));

        let outside = home.path().join("outside.jsonl");
        fs::write(&outside, row).unwrap();
        symlink(&outside, &local).unwrap();
        let error = reader.read_worker().unwrap_err();
        assert_eq!(error.get_ref().unwrap().downcast_ref::<WorkerLogLinkError>(), Some(&WorkerLogLinkError::OutsideBrain));

        fs::remove_file(&local).unwrap();
        fs::write(&local, row).unwrap();
        assert_eq!(reader.read_worker().unwrap().unwrap().total_steps, 1);
    }

    #[cfg(unix)]
    #[test]
    fn reads_linked_descriptor_and_transcript() {
        use std::os::unix::fs::symlink;

        let home = tempfile::tempdir().unwrap();
        let mut reader = Reader::open(home.path(), &Location::Native, PARENT).unwrap();
        let descriptors = reader.brain.join(PARENT).join(".system_generated/subagents");
        let logs = reader.brain.join(CHILD).join(".system_generated/logs");
        let descriptor_path = reader.brain.join("linked-descriptor.json");
        let transcript_path = reader.brain.join("linked-transcript.jsonl");
        fs::create_dir_all(&descriptors).unwrap();
        fs::create_dir_all(&logs).unwrap();
        fs::write(&descriptor_path, descriptor(CHILD, "SUBAGENT_STATE_ALIVE").to_string()).unwrap();
        fs::write(&transcript_path, r#"{"step_index":1,"type":"PLANNER_RESPONSE","model":"linked-model","content":"Done"}"#).unwrap();
        symlink(&descriptor_path, descriptors.join(format!("{CHILD}.json"))).unwrap();
        symlink(&transcript_path, logs.join("transcript.jsonl")).unwrap();

        let children = reader.read().unwrap();
        assert_eq!(children.len(), 1);
        assert_eq!(children[0].id, CHILD);
        assert_eq!(children[0].transcript.model.as_deref(), Some("linked-model"));
        assert_eq!(children[0].transcript.items, [TurnItem::AssistantMessage { text: "Done".into() }]);
    }

    #[test]
    fn reads_and_refreshes_descriptors_and_transcripts() {
        let home = tempfile::tempdir().unwrap();
        let mut reader = Reader::open(home.path(), &Location::Native, PARENT).unwrap();
        assert!(reader.read().unwrap().is_empty());
        let dir = reader
            .brain
            .join(PARENT)
            .join(".system_generated/subagents");
        fs::create_dir_all(&dir).unwrap();
        let child_descriptor = dir.join(format!("{CHILD}.json"));
        fs::write(
            &child_descriptor,
            descriptor(CHILD, "SUBAGENT_STATE_ALIVE").to_string(),
        )
        .unwrap();
        fs::write(
            dir.join(format!("{NEW_CHILD}.json")),
            descriptor(NEW_CHILD, "SUBAGENT_STATE_ALIVE").to_string(),
        )
        .unwrap();
        let path = reader
            .brain
            .join(CHILD)
            .join(".system_generated/logs/transcript.jsonl");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, concat!(
            "{\"step_index\":0,\"type\":\"SYSTEM_MESSAGE\",\"created_at\":\"2026-11-28T00:00:01.234Z\",\"content\":\"  Review the fixtures.\\n\"}\n",
            "{\"step_index\":1,\"type\":\"PLANNER_RESPONSE\",\"created_at\":\"2026-11-28T00:00:02Z\",\"model\":\"example-model\",\"tool_calls\":[{\"name\":\"read_file\",\"args\":{\"path\":\"fixture\"}}]}\n",
            "{\"step_index\":2,\"type\":\"GENERIC\",\"created_at\":\"2026-11-28T00:00:03Z\",\"content\":\"tool output\"}\n",
            "{\"step_index\":3,\"type\":\"SYSTEM_MESSAGE\",\"content\":\"later message\"}\n",
            "{\"step_index\":4,\"type\":\"PLANNER_RESPONSE\",\"created_at\":\"2026-11-28T00:00:04Z\",\"model\":\"other-model\",\"content\":\"  Done.  \"}\n",
            "{\"step_index\":5",
        )).unwrap();

        let children = reader.read().unwrap();
        assert_eq!(children.len(), 2);
        let child = &children[0];
        assert_eq!(child.id, CHILD);
        assert_eq!(child.role, "Auditor");
        assert_eq!(child.type_name, "research");
        let fresh = 1_795_824_004_000 + 60_000;
        assert_eq!(child.status(fresh, true), Status::Running);
        // agy は終わった子も ALIVE のまま残す。親が止まっているか、しばらく動きが無ければ終わったとみなす。
        assert_eq!(child.status(fresh, false), Status::Completed);
        assert_eq!(child.status(1_795_824_004_000 + IDLE_AFTER_MS, true), Status::Completed);
        assert_eq!(child.transcript.model.as_deref(), Some("example-model"));
        assert_eq!(child.transcript.task, "Review the fixtures.");
        assert_eq!(child.transcript.started_at, Some(1_795_824_001_234));
        assert_eq!(child.transcript.updated_at, Some(1_795_824_004_000));
        assert_eq!(child.transcript.steps, 5);
        assert_eq!(
            child.transcript.items,
            [
                TurnItem::OtherTool {
                    name: "read_file".into()
                },
                TurnItem::AssistantMessage {
                    text: "Done.".into()
                },
            ]
        );
        assert_eq!(*children[1].transcript, Transcript::default());
        assert!(Arc::ptr_eq(
            &child.transcript,
            &reader.read().unwrap()[0].transcript
        ));

        fs::write(
            child_descriptor,
            descriptor(CHILD, "SUBAGENT_STATE_DEAD").to_string(),
        )
        .unwrap();
        writeln!(
            fs::OpenOptions::new().append(true).open(path).unwrap(),
            r#", "type":"PLANNER_RESPONSE","content":"Follow-up"}}"#
        )
        .unwrap();
        let updated = reader.read().unwrap();
        assert_eq!(updated[0].status(fresh, true), Status::Completed);
        assert_eq!(updated[0].transcript.steps, 6);
        assert_eq!(
            updated[0].transcript.items.last(),
            Some(&TurnItem::AssistantMessage {
                text: "Follow-up".into()
            })
        );
    }

    #[test]
    fn ignores_malformed_descriptors_and_paths_outside_the_parent() {
        let home = tempfile::tempdir().unwrap();
        assert!(Reader::open(home.path(), &Location::Native, "../other").is_err());
        let mut reader = Reader::open(home.path(), &Location::Native, PARENT).unwrap();
        let dir = reader
            .brain
            .join(PARENT)
            .join(".system_generated/subagents");
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join(format!("{CHILD}.json")),
            descriptor("../../../outside", "SUBAGENT_STATE_ALIVE").to_string(),
        )
        .unwrap();
        fs::write(dir.join(format!("{NEW_CHILD}.json")), "{").unwrap();
        let other = reader
            .brain
            .join(NEW_CHILD)
            .join(".system_generated/subagents");
        fs::create_dir_all(&other).unwrap();
        fs::write(
            other.join(format!("{CHILD}.json")),
            descriptor(CHILD, "SUBAGENT_STATE_ALIVE").to_string(),
        )
        .unwrap();
        assert!(reader.read().unwrap().is_empty());
    }

    #[test]
    fn reads_parent_orchestrator_and_worker_state_with_cache() {
        let home = tempfile::tempdir().unwrap();
        assert!(is_conversation_id(PARENT));
        assert!(!is_conversation_id("not-a-uuid"));

        let mut reader = Reader::open(home.path(), &Location::Native, PARENT).unwrap();
        assert!(reader.read_worker().unwrap().is_none());

        let log = reader
            .brain
            .join(PARENT)
            .join(".system_generated/logs/transcript.jsonl");
        fs::create_dir_all(log.parent().unwrap()).unwrap();
        let initial = concat!(
            "{\"step_index\":0,\"type\":\"USER_INPUT\",\"created_at\":\"2026-11-29T10:00:00Z\",\"content\":\"修正して\"}\n",
            "{\"step_index\":1,\"type\":\"PLANNER_RESPONSE\",\"created_at\":\"2026-11-29T10:00:02Z\",\"model\":\"gemini-pro-orchestrator-neon\",\"input_tokens\":1000,\"cache_read_tokens\":200,\"output_tokens\":150,\"tool_calls\":[{\"name\":\"read_file\",\"args\":{\"Path\":\"\\\"src/main.rs\\\"\"}}]}\n",
            "{\"step_index\":2,\"type\":\"PLANNER_RESPONSE\",\"created_at\":\"2026-11-29T10:00:05Z\",\"model\":\"gemini-pro-orchestrator-neon\",\"input_tokens\":500,\"cache_read_tokens\":800,\"output_tokens\":100,\"tool_calls\":[{\"name\":\"exit_plan_mode\",\"args\":{\"plan\":\"\\\"手順1を実行\\\"\"}}]}\n",
            "{\"step_index\":3,\"type\":\"PLANNER_RESPONSE\",\"created_at\":\"2026-11-29T10:00:10Z\",\"model\":\"gemini-flash-worker-agy\",\"input_tokens\":2000,\"cache_read_tokens\":3000,\"output_tokens\":300,\"content\":\"編集した\",\"tool_calls\":[{\"name\":\"update_steps\",\"args\":{\"steps\":\"[{\\\"status\\\":\\\"done\\\",\\\"title\\\":\\\"調査する\\\"},{\\\"status\\\":\\\"in_progress\\\",\\\"title\\\":\\\"テストする\\\"}]\"}},{\"name\":\"edit_file\",\"args\":{\"Path\":\"crates/app/src/lib.rs\"}},{\"name\":\"run_command\",\"args\":{\"toolSummary\":\"\\\"Run unit tests\\\"\"}}]}\n",
            "{\"step_index\":4,\"type\":\"PLANNER_RESPONSE\",\"created_at\":\"2026-11-29T10:00:12Z\",\"model\":\"gemini-flash-worker-agy\",\"input_tokens\":400,\"cache_read_tokens\":600,\"output_tokens\":50,\"tool_calls\":[{\"name\":\"enter_plan_mode\",\"args\":{\"reason\":\"\\\"仕様確認が必要\\\"\"}}]}\n",
            "{\"step_index\":5"
        );
        fs::write(&log, initial).unwrap();

        let state = reader.read_worker().unwrap().expect("worker state");
        assert!(state.orchestrator);
        assert_eq!(state.current_role, Some(WorkerRole::Planner));
        assert_eq!(state.current_model, None);
        assert_eq!(state.total_steps, 5);
        assert_eq!(state.handoffs, 1);
        assert_eq!(state.handbacks, 1);
        assert_eq!(
            state.checklist,
            vec![
                WorkStep {
                    title: "調査する".into(),
                    status: StepStatus::Done
                },
                WorkStep {
                    title: "テストする".into(),
                    status: StepStatus::InProgress
                },
            ]
        );
        assert_eq!(
            state.latest_plan.as_ref().map(|h| h.text.as_str()),
            Some("手順1を実行")
        );
        assert_eq!(
            state.latest_handback.as_ref().map(|h| h.text.as_str()),
            Some("仕様確認が必要")
        );
        assert_eq!(state.models.len(), 2);
        assert_eq!(state.models[0].role, WorkerRole::Planner);
        assert_eq!(state.models[0].steps, 2);
        assert_eq!(state.models[0].input_tokens, 1500);
        assert_eq!(state.models[0].cache_read_tokens, 1000);
        assert_eq!(state.models[0].output_tokens, 250);
        assert_eq!(state.models[1].role, WorkerRole::Worker);
        assert_eq!(state.models[1].steps, 2);
        assert_eq!(state.models[1].input_tokens, 2400);

        assert_eq!(state.runs.len(), 2);
        assert_eq!(state.runs[0].role, WorkerRole::Worker);
        assert_eq!(state.runs[0].steps, 2);
        assert_eq!(state.runs[0].note.as_deref(), Some("編集した"));
        assert_eq!(state.runs[0].handoff.as_deref(), Some("仕様確認が必要"));
        assert_eq!(
            state.runs[0].actions,
            vec![
                "手順を更新".to_owned(),
                "編集 · lib.rs".to_owned(),
                "コマンド · Run unit tests".to_owned(),
            ]
        );
        assert_eq!(state.runs[1].role, WorkerRole::Planner);
        assert_eq!(state.runs[1].handoff.as_deref(), Some("手順1を実行"));
        assert_eq!(state.runs[1].actions, vec!["閲覧 · main.rs".to_owned()]);

        let cached = reader.read_worker().unwrap().expect("cached");
        assert!(Arc::ptr_eq(&state, &cached));

        let mut file = fs::OpenOptions::new().append(true).open(&log).unwrap();
        file.write_all(
            ",\"type\":\"PLANNER_RESPONSE\",\"created_at\":\"2026-11-29T10:00:15Z\",\"model\":\"gemini-pro-orchestrator-neon\",\"tool_calls\":[{\"name\":\"exit_plan_mode\",\"args\":{\"plan\":\"完了\"}}]}\n".as_bytes(),
        ).unwrap();
        let updated = reader.read_worker().unwrap().expect("updated");
        assert!(!Arc::ptr_eq(&state, &updated));
        assert_eq!(updated.current_role, Some(WorkerRole::Worker));
        assert_eq!(updated.current_model, None);
        assert_eq!(updated.handoffs, 2);
    }

    #[test]
    fn worker_phase_model_follows_transcript_at_each_handoff() {
        let (_home, mut reader, log) = worker_fixture();
        let records = [
            (
                r#"{"step_index":0,"type":"PLANNER_RESPONSE","model":"gemini-pro-orchestrator"}"#,
                WorkerRole::Planner,
                Some("gemini-pro-orchestrator"),
            ),
            (
                r#"{"step_index":1,"type":"PLANNER_RESPONSE","model":"gemini-pro-orchestrator","tool_calls":[{"name":"exit_plan_mode"}]}"#,
                WorkerRole::Worker,
                None,
            ),
            (
                r#"{"step_index":2,"type":"PLANNER_RESPONSE","model":"gemini-flash-worker"}"#,
                WorkerRole::Worker,
                Some("gemini-flash-worker"),
            ),
            (
                r#"{"step_index":3,"type":"PLANNER_RESPONSE","model":"gemini-flash-worker","tool_calls":[{"name":"enter_plan_mode"}]}"#,
                WorkerRole::Planner,
                None,
            ),
            (
                r#"{"step_index":4,"type":"PLANNER_RESPONSE","model":"gemini-pro-orchestrator"}"#,
                WorkerRole::Planner,
                Some("gemini-pro-orchestrator"),
            ),
        ];
        let mut file = fs::OpenOptions::new().create(true).append(true).open(log).unwrap();
        for (record, role, model) in records {
            writeln!(file, "{record}").unwrap();
            let state = reader.read_worker().unwrap().unwrap();
            assert_eq!(
                (state.current_role, state.current_model.as_deref()),
                (Some(role), model)
            );
        }
    }

    #[test]
    fn full_worker_log_preserves_plan_and_refreshes_when_removed() {
        let home = tempfile::tempdir().unwrap();
        let mut reader = Reader::open(home.path(), &Location::Native, PARENT).unwrap();
        let logs = reader.brain.join(PARENT).join(".system_generated/logs");
        fs::create_dir_all(&logs).unwrap();
        let write = |file: &str, plan: &str| {
            let row = serde_json::json!({
                "step_index": 4,
                "type": "PLANNER_RESPONSE",
                "model": "gemini-pro-orchestrator",
                "tool_calls": [{"name": "exit_plan_mode", "args": {"plan": plan}}],
            });
            fs::write(logs.join(file), format!("{row}\n")).unwrap();
        };
        write("transcript.jsonl", "短縮した計画");
        assert_eq!(reader.read_worker().unwrap().unwrap().latest_plan.as_ref().unwrap().text, "短縮した計画");
        write("transcript_full.jsonl", "詳細な計画\n2. 検証する");
        assert_eq!(reader.read_worker().unwrap().unwrap().latest_plan.as_ref().unwrap().text, "詳細な計画\n2. 検証する");
        fs::remove_file(logs.join("transcript_full.jsonl")).unwrap();
        assert_eq!(reader.read_worker().unwrap().unwrap().latest_plan.as_ref().unwrap().text, "短縮した計画");
    }

    #[test]
    fn a_new_turn_clears_the_previous_model_until_a_response() {
        let (_home, mut reader, log) = worker_fixture();
        fs::write(&log, concat!(
            "{\"step_index\":0,\"type\":\"PLANNER_RESPONSE\",\"model\":\"gemini-flash-worker\"}\n",
            "{\"step_index\":1,\"type\":\"USER_INPUT\"}\n"
        )).unwrap();
        let state = reader.read_worker().unwrap().unwrap();
        assert_eq!(state.current_model, None);
        assert_eq!(state.current_role, None);
        assert_eq!(state.models[0].role, WorkerRole::Worker);
    }

    #[test]
    fn worker_append_matches_full_read_after_split_records_and_handoff() {
        let (home, mut reader, log) = worker_fixture();
        fs::write(&log, concat!(
            "{\"step_index\":0,\"type\":\"PLANNER_RESPONSE\",\"model\":\"pro\",\"input_tokens\":11,\"cache_read_tokens\":4,\"output_tokens\":5}\n",
            "{\"step_index\":1,\"type\":\"PLANNER_RESPONSE\",\"model\":\"pro\",\"input_tokens\":23,\"cache_read_tokens\":9,\"output_tokens\":7}"
        )).unwrap();
        let cold_read = || Reader::open(home.path(), &Location::Native, PARENT).unwrap().read_worker().unwrap();
        let initial = reader.read_worker().unwrap().unwrap();
        assert_eq!(initial.total_steps, 1);
        assert_eq!(initial.models[0].input_tokens, 11);
        assert_eq!(Some(initial), cold_read());

        let mut file = fs::OpenOptions::new().append(true).open(&log).unwrap();
        file.write_all(b"\n{\"step_index\":2,\"type\":\"PLANNER_RESPONSE\",").unwrap();
        let partial = reader.read_worker().unwrap().unwrap();
        assert_eq!(partial.total_steps, 2);
        assert_eq!(partial.models[0].input_tokens, 34);
        assert_eq!(Some(partial.clone()), cold_read());

        file.write_all(b"\"model\":\"pro\",\"tool_calls\":[{\"name\":\"exit_plan_mode\"}]}").unwrap();
        assert!(Arc::ptr_eq(&reader.read_worker().unwrap().unwrap(), &partial));
        file.write_all(concat!(
            "\n{\"step_index\":3,\"type\":\"PLANNER_RESPONSE\",\"model\":\"flash\",\"input_tokens\":17,\"cache_read_tokens\":19,\"output_tokens\":3}\n",
            "{\"step_index\":4,\"type\":\"PLANNER_RESPONSE\",\"model\":\"flash\",\"input_tokens\":41,\"cache_read_tokens\":31,\"output_tokens\":2}\n"
        ).as_bytes()).unwrap();
        let finished = reader.read_worker().unwrap().unwrap();
        assert_eq!(finished.total_steps, 5);
        assert_eq!(finished.models[0].role, WorkerRole::Planner);
        assert_eq!(finished.models[0].steps, 3);
        assert_eq!((finished.models[0].input_tokens, finished.models[0].cache_read_tokens, finished.models[0].output_tokens), (34, 13, 12));
        assert_eq!(finished.models[1].role, WorkerRole::Worker);
        assert_eq!(finished.models[1].steps, 2);
        assert_eq!((finished.models[1].input_tokens, finished.models[1].cache_read_tokens, finished.models[1].output_tokens), (58, 50, 5));
        assert_eq!(Some(finished), cold_read());
    }

    #[test]
    fn worker_log_restarts_after_truncation_regrowth_and_replacement() {
        let (home, mut reader, log) = worker_fixture();
        let cold_read = || Reader::open(home.path(), &Location::Native, PARENT).unwrap().read_worker().unwrap();
        let row = |index, model, tokens| format!(
            "{{\"step_index\":{index},\"type\":\"PLANNER_RESPONSE\",\"model\":\"{model}\",\"input_tokens\":{tokens}}}\n"
        );
        let pro = row(0, "pro", 21) + &row(1, "pro", 21);
        let new = row(0, "new", 43);
        fs::write(&log, &pro).unwrap();
        assert_eq!(reader.read_worker().unwrap().unwrap().total_steps, 2);

        fs::write(&log, &new).unwrap();
        let shrunk = reader.read_worker().unwrap().unwrap();
        assert_eq!(shrunk.total_steps, 1);
        assert_eq!(shrunk.models[0].input_tokens, 43);
        assert_eq!(Some(shrunk), cold_read());

        fs::write(&log, &pro).unwrap();
        let regrown = reader.read_worker().unwrap().unwrap();
        assert_eq!(regrown.total_steps, 2);
        assert_eq!(regrown.models[0].input_tokens, 42);
        assert_eq!(Some(regrown), cold_read());

        let mut replacement = tempfile::NamedTempFile::new_in(log.parent().unwrap()).unwrap();
        replacement.write_all((new + &row(1, "new", 43)).as_bytes()).unwrap();
        replacement.as_file().set_modified(log.metadata().unwrap().modified().unwrap()).unwrap();
        replacement.persist(&log).unwrap();
        let replaced = reader.read_worker().unwrap().unwrap();
        assert_eq!(replaced.models[0].input_tokens, 86);
        assert_eq!(Some(replaced), cold_read());
    }

    #[test]
    fn reads_single_model_agy_transcript() {
        let home = tempfile::tempdir().unwrap();
        let mut reader = Reader::open(home.path(), &Location::Native, CHILD).unwrap();
        let log = reader
            .brain
            .join(CHILD)
            .join(".system_generated/logs/transcript.jsonl");
        fs::create_dir_all(log.parent().unwrap()).unwrap();
        fs::write(
            &log,
            concat!(
                "{\"step_index\":0,\"type\":\"PLANNER_RESPONSE\",\"created_at\":\"2026-11-29T10:00:02Z\",\"model\":\"gemini-2.5-pro\",\"input_tokens\":100,\"tool_calls\":[{\"name\":\"search_web\",\"args\":{\"query\":\"rust gpui\"}}]}\n",
                "{\"step_index\":1,\"type\":\"PLANNER_RESPONSE\",\"created_at\":\"2026-11-29T10:00:04Z\",\"model\":\"gemini-2.5-pro\",\"content\":\"調べた\"}\n",
            ),
        )
        .unwrap();

        let state = reader.read_worker().unwrap().expect("single state");
        assert!(!state.orchestrator);
        assert_eq!(state.current_role, Some(WorkerRole::Single));
        assert_eq!(state.models.len(), 1);
        assert_eq!(state.models[0].role, WorkerRole::Single);
        assert_eq!(state.runs.len(), 1);
        assert_eq!(state.runs[0].actions, vec!["検索 · rust gpui".to_owned()]);
        assert_eq!(state.runs[0].note.as_deref(), Some("調べた"));
    }
}
