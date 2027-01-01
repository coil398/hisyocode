//! External child sessions read from provider transcripts on a background worker.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock};
use std::time::{Instant, UNIX_EPOCH};

use regex::Regex;

use super::Status;
use crate::agent::location::{self, Location};
use crate::providers::provider_paths::ProviderPaths;
use crate::scan::{self, Agent};
use crate::session::{CommandEnd, Session, Timestamp, Turn, TurnItem, TurnStatus};

mod shell;

const START_WINDOW_MS: u64 = 30_000;
type FileStamp = (u64, std::time::SystemTime);

pub(crate) fn output_images(
    command: &str,
    cwd: Option<&Path>,
    home: &Path,
) -> Vec<crate::session::conversation_image::ConversationImage> {
    if !command.contains("open") {
        return Vec::new();
    }
    shell::open_images(command, cwd.map(Path::to_owned), home)
        .into_iter()
        .map(|path| {
            crate::session::conversation_image::ConversationImage::reference(&path.to_string_lossy(), "")
        })
        .collect()
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Call {
    Shell {
        command: String,
        cwd: Option<PathBuf>,
        at: Option<Timestamp>,
        output_ids: Vec<String>,
    },
    ClaudeAgent(String),
}

impl Call {
    pub fn in_turn(turn: &Turn) -> impl Iterator<Item = Self> + '_ {
        turn.items.iter().filter_map(|item| match item {
            TurnItem::Command {
                command,
                context,
                output,
                end,
                ..
            } if *end != CommandEnd::Rejected && shell::mentions_cli(command) => Some(Self::Shell {
                command: command.clone(),
                cwd: context.cwd.clone(),
                at: context.started_at,
                output_ids: output.as_deref().map(output_ids).unwrap_or_default(),
            }),
            TurnItem::ProviderSubagent(report) => Some(Self::ClaudeAgent(report.id.clone())),
            _ => None,
        })
    }
}

fn output_ids(output: &str) -> Vec<String> {
    static IDS: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
        r#"(?im)(?:^\s*|[{" ,])(?:thread[ _-]?id|session[ _-]?id|conversation[ _-]?id|OBSERVATION_ROLLOUT_THREAD_ID)"?\s*[:=]\s*"?([a-z0-9_-]{8,})"#
    ).unwrap()
    });
    let mut ids: Vec<_> = IDS
        .captures_iter(output)
        .map(|capture| capture[1].to_owned())
        .collect();
    ids.extend(output.lines().filter_map(|line| {
        uuid::Uuid::try_parse(line.trim())
            .ok()
            .map(|id| id.to_string())
    }));
    ids.dedup();
    ids
}

#[derive(Clone)]
struct Launch {
    provider: String,
    cwd: Option<PathBuf>,
    at: Option<Timestamp>,
    id: Option<String>,
    runner: Option<Runner>,
    model: Option<String>,
    output_ids: Vec<String>,
}

#[derive(Clone, PartialEq, Eq, Hash)]
struct Runner {
    directory: PathBuf,
    run_id: String,
    provider: String,
}

#[derive(Default, Clone)]
struct RunnerState {
    id: Option<String>,
    cwd: Option<PathBuf>,
    done: Option<(i32, Option<Timestamp>)>,
    started_at: Option<Timestamp>,
}

impl Runner {
    fn artifact_path(&self, location: &Location, name: &str) -> Option<PathBuf> {
        Some(
            host_path(&self.directory, location)?
                .join(format!("{}-{}-{name}", self.provider, self.run_id)),
        )
    }

    fn state_stamp(&self, location: &Location) -> Option<FileStamp> {
        let path = self.artifact_path(location, "state.txt")?;
        let file = fs::symlink_metadata(path).ok()?;
        file.is_file().then_some((file.len(), file.modified().ok()?))
    }

    fn artifact(&self, location: &Location, name: &str) -> Option<(String, Option<Timestamp>)> {
        let path = self.artifact_path(location, name)?;
        let metadata = fs::symlink_metadata(&path).ok()?;
        if !metadata.is_file() {
            return None;
        }
        let mut bytes = Vec::new();
        fs::File::open(path)
            .ok()?
            .take(256 * 1024)
            .read_to_end(&mut bytes)
            .ok()?;
        let timestamp = metadata
            .modified()
            .ok()
            .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
            .map(|time| time.as_millis() as u64);
        Some((String::from_utf8_lossy(&bytes).into_owned(), timestamp))
    }

    fn read(&self, location: &Location, done: Option<(i32, Option<Timestamp>)>) -> RunnerState {
        let mut result = RunnerState::default();
        let mut ended = None;
        if let Some((state, _)) = self.artifact(location, "state.txt") {
            for (key, value) in state.lines().filter_map(|line| line.split_once('=')) {
                match key {
                    "OBSERVATION_ROLLOUT_THREAD_ID" | "SESSION_ID"
                        if uuid::Uuid::try_parse(value).is_ok() =>
                    {
                        result.id = Some(value.to_owned());
                    }
                    "OBSERVED_CWD" | "CWD"
                        if Path::new(value).is_absolute() || value.starts_with('/') =>
                    {
                        result.cwd = Some(PathBuf::from(value));
                    }
                    "STARTED_AT" => result.started_at = scan::datetime_ms(value),
                    "ENDED_AT" | "HELPER_ENDED_AT" => ended = scan::datetime_ms(value),
                    _ => {}
                }
            }
        }
        result.done = done.map(|(code, modified)| (code, ended.or(modified)));
        result
    }
}

fn host_path(path: &Path, location: &Location) -> Option<PathBuf> {
    match location {
        Location::Native => Some(path.to_owned()),
        Location::Wsl { distro } => location::windows_view(path.to_str()?, distro)
            .ok()
            .map(PathBuf::from),
    }
}

fn location_key(location: &Location) -> String {
    match location {
        Location::Native => String::new(),
        Location::Wsl { distro } => distro.to_ascii_lowercase(),
    }
}

fn normalized(path: &Path) -> PathBuf {
    let Ok(path) = std::path::absolute(path) else {
        return path.to_owned();
    };
    let mut out = PathBuf::new();
    for part in path.components() {
        match part {
            std::path::Component::ParentDir if out.file_name().is_some() => {
                out.pop();
            }
            std::path::Component::CurDir => {}
            other => out.push(other.as_os_str()),
        }
    }
    out
}

fn session_id(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 128
        && value
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-'))
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Source {
    scan_id: String,
    path: PathBuf,
    provider: String,
}

impl Source {
    pub fn provider(&self) -> &str {
        &self.provider
    }

    pub fn read(&self) -> Option<Session> {
        let agent = (!self.scan_id.is_empty())
            .then(|| scan::detail(&self.scan_id))
            .flatten()
            .or_else(|| scan::read_transcript(&self.path, &self.provider))?;
        Some(self.session(&agent))
    }

    fn session(&self, agent: &Agent) -> Session {
        let mut session = crate::session::from_agent(agent);
        if self.provider == "agy" {
            super::agy::read_shell_session(agent, &mut session);
        }
        session
    }
}

#[derive(Clone)]
struct Candidate {
    id: String,
    source: Source,
    // agy の一覧にある概要を使い、子の表示時に同じ DB を WSL へ問い合わせ直さない。
    agy_summary: Option<Box<Agent>>,
    started: Timestamp,
    updated: Timestamp,
    native_child: bool,
    status: String,
}

impl Candidate {
    fn from_agent(agent: &Agent) -> Self {
        Self {
            id: scan::scan_session_id(agent).to_owned(),
            source: Source {
                scan_id: agent.id.clone(),
                path: PathBuf::from(&agent.path),
                provider: agent.runtime.clone(),
            },
            agy_summary: (agent.runtime == "agy" && agent.path.ends_with(".db"))
                .then(|| Box::new(agent.clone())),
            started: agent.started_at,
            updated: agent.last_beat_at,
            native_child: scan::is_spawned_sub(agent),
            status: agent.status.clone(),
        }
    }
}

type ProviderKey = (String, String, String);
type CwdKey = (String, String, PathBuf);

/// A snapshot from the provider watcher. Lookups only visit the relevant time range.
#[derive(Default)]
pub struct Index {
    by_id: HashMap<ProviderKey, Arc<Candidate>>,
    by_cwd: HashMap<CwdKey, BTreeMap<Timestamp, Vec<Arc<Candidate>>>>,
}

impl Index {
    pub fn new(agents: &[Agent]) -> Self {
        let mut index = Self::default();
        for agent in agents {
            let candidate = Arc::new(Candidate::from_agent(agent));
            let location = transcript_environment(&candidate.source.path);
            let id = (
                agent.runtime.clone(),
                location.clone(),
                candidate.id.clone(),
            );
            if index.by_id.contains_key(&id) {
                continue;
            }
            index.by_id.insert(id, candidate.clone());
            if agent.started_at > 0 && !candidate.native_child && !agent.cwd.is_empty() {
                let key = (
                    agent.runtime.clone(),
                    location,
                    normalized(Path::new(&agent.cwd)),
                );
                index
                    .by_cwd
                    .entry(key)
                    .or_default()
                    .entry(agent.started_at)
                    .or_default()
                    .push(candidate);
            }
        }
        index
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Link {
    Id,
    Time,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Child {
    pub source: Source,
    pub id: String,
    pub title: String,
    pub model: Option<String>,
    pub status: Status,
    pub started_at: Option<Timestamp>,
    pub finished_at: Option<Timestamp>,
    pub tokens: Option<u64>,
    pub cost: Option<String>,
    pub preview: Option<String>,
    pub report_id: Option<String>,
    pub link: Link,
}

#[derive(Default)]
pub struct Reader {
    item_text: Option<fn(&TurnItem) -> Option<String>>,
    parsed: HashMap<CallKey, Vec<Launch>>,
    runners: HashMap<(String, Runner), CachedRunner>,
    transcripts: HashMap<Source, Transcript>,
    codex_paths: HashMap<PathBuf, HashMap<String, PathBuf>>,
    historical: HashMap<ProviderKey, Arc<Candidate>>,
    // Resolving two cached parents may see overlapping cwd/time ranges.
    claims: HashMap<ProviderKey, Claim>,
}

#[derive(Clone, PartialEq, Eq, Hash)]
struct CallKey {
    command: String,
    cwd: Option<PathBuf>,
    at: Option<Timestamp>,
    environment: String,
}

struct Claim {
    owner: String,
    rank: (u8, u64),
}

struct CachedRunner {
    state_stamp: Option<FileStamp>,
    done: Option<(i32, Option<Timestamp>)>,
    state: RunnerState,
}

struct Transcript {
    stamp: (Timestamp, Option<FileStamp>, Option<FileStamp>, bool),
    row: Child,
}

impl Child {
    pub fn same_session(&self, other: &Self) -> bool {
        self.id == other.id
            && self.source.provider == other.source.provider
            && transcript_environment(&self.source.path)
                == transcript_environment(&other.source.path)
    }
}

fn transcript_environment(path: &Path) -> String {
    location::unc_linux(&path.to_string_lossy())
        .map_or(String::new(), |(distro, _)| distro.to_ascii_lowercase())
}

impl Reader {
    pub fn with_item_text(item_text: fn(&TurnItem) -> Option<String>) -> Self {
        Self { item_text: Some(item_text), ..Self::default() }
    }

    pub fn read(
        &mut self,
        home: &Path,
        parent: &Session,
        native_id: &str,
        calls: &[Call],
        index: &Index,
        rates: Option<&crate::usage::Rates>,
    ) -> Vec<Child> {
        let started = Instant::now();
        let location = parent.location.clone().unwrap_or_default();
        let Ok(paths) = ProviderPaths::resolve(home, &location) else {
            return Vec::new();
        };
        let shell_home = location::unc_linux(&paths.home.to_string_lossy())
            .map_or_else(|| paths.home.clone(), |(_, linux)| PathBuf::from(linux));
        let environment = location_key(&location);
        let mut launches = Vec::new();
        let mut report_ids = HashSet::new();
        let mut runner_states = HashMap::<Runner, RunnerState>::new();
        for call in calls {
            let (command, cwd, at, output_ids) = match call {
                Call::Shell { command, cwd, at, output_ids } => (command, cwd, at, output_ids),
                Call::ClaudeAgent(id) => {
                    if parent.agent == crate::session::AgentKind::Claude {
                        report_ids.insert(id.as_str());
                    }
                    continue;
                }
            };
            let key = CallKey {
                command: command.clone(),
                cwd: cwd.clone().or_else(|| parent.cwd.clone()),
                at: *at,
                environment: environment.clone(),
            };
            let mut parsed = self
                .parsed
                .entry(key)
                .or_insert_with_key(|key| {
                    shell::launches(&key.command, key.cwd.clone(), &shell_home, key.at)
                })
                .clone();
            for launch in &mut parsed {
                launch.output_ids.clone_from(output_ids);
            }
            launches.extend(parsed);
        }
        if launches.is_empty() && report_ids.is_empty() {
            return Vec::new();
        }
        let states: Vec<_> = launches
            .iter()
            .map(|launch| {
                launch
                    .runner
                    .as_ref()
                    .map(|runner| {
                        let state = runner_states.entry(runner.clone()).or_insert_with(|| {
                            let state_stamp = runner.state_stamp(&location);
                            // Same-size exit markers can share a filesystem timestamp.
                            let done = runner.artifact(&location, "done").and_then(|(marker, modified)| {
                                let code = marker.trim().strip_prefix("EXIT=")?.parse().ok()?;
                                Some((code, modified))
                            });
                            let key = (environment.clone(), runner.clone());
                            if let Some(cached) = self
                                .runners
                                .get(&key)
                                .filter(|cached| cached.state_stamp == state_stamp && cached.done == done)
                            {
                                return cached.state.clone();
                            }
                            let state = runner.read(&location, done);
                            self.runners.insert(
                                key,
                                CachedRunner {
                                    state_stamp,
                                    done,
                                    state: state.clone(),
                                },
                            );
                            state
                        });
                        if state
                            .started_at
                            .zip(launch.at)
                            .is_some_and(|(started, at)| started.saturating_add(1_000) < at)
                        {
                            return RunnerState::default();
                        }
                        state.clone()
                    })
                    .unwrap_or_default()
            })
            .collect();

        let provider_id = |launch: &Launch, id: &str| {
            (launch.provider.clone(), environment.clone(), id.to_owned())
        };
        let owner = format!("{environment}/{}/{}", provider_for(parent), parent.id.0);
        let mut matches = vec![None; launches.len()];
        let mut used = HashSet::new();
        // Stronger evidence claims a session before output text or cwd/time.
        let mut exact = Vec::new();
        for (slot, (launch, state)) in launches.iter().zip(&states).enumerate() {
            for (id, rank) in state
                .id
                .iter()
                .map(|id| (id, 0))
                .chain(launch.id.iter().map(|id| (id, 1)))
                .chain(launch.output_ids.iter().map(|id| (id, 2)))
            {
                if id == native_id && launch.provider == provider_for(parent) {
                    continue;
                }
                let key = provider_id(launch, id);
                let candidate = index
                    .by_id
                    .get(&key)
                    .cloned()
                    .or_else(|| self.historical.get(&key).cloned())
                    .or_else(|| {
                        let candidate = self.exact_transcript(&paths, launch, id)?;
                        self.historical.insert(key.clone(), candidate.clone());
                        Some(candidate)
                    });
                let Some(candidate) = candidate else { continue };
                // An ID printed by a fresh command may refer to an older, unrelated session.
                if rank == 2
                    && launch
                        .at
                        .is_some_and(|at| candidate.started.saturating_add(1_000) < at)
                {
                    continue;
                }
                exact.push((
                    (
                        rank,
                        launch.at.map_or(0, |at| at.abs_diff(candidate.started)),
                    ),
                    slot,
                    key,
                    candidate,
                ));
            }
        }
        exact.sort_by_key(|(rank, slot, ..)| (*rank, *slot));
        for (rank, slot, key, candidate) in exact {
            if matches[slot].is_none() && !used.contains(&key) && self.claim(&key, &owner, rank) {
                used.insert(key);
                matches[slot] = Some((candidate, Link::Id));
            }
        }
        let mut nearby = Vec::new();
        for (slot, (launch, state)) in launches.iter().zip(&states).enumerate() {
            if matches[slot].is_some() || launch.id.is_some() || state.id.is_some() {
                continue;
            }
            let Some((cwd, at)) = state.cwd.as_ref().or(launch.cwd.as_ref()).zip(launch.at) else {
                continue;
            };
            let key = (
                launch.provider.clone(),
                environment.clone(),
                normalized(cwd),
            );
            if let Some(sessions) = index.by_cwd.get(&key) {
                for (&time, candidates) in sessions.range(at..=at.saturating_add(START_WINDOW_MS)) {
                    for candidate in candidates {
                        if candidate.id != native_id || launch.provider != provider_for(parent) {
                            nearby.push((time - at, slot, candidate.clone()));
                        }
                    }
                }
            }
        }
        nearby.sort_by(|a, b| a.0.cmp(&b.0).then(a.1.cmp(&b.1)).then(a.2.id.cmp(&b.2.id)));
        for (delay, slot, candidate) in nearby {
            let key = provider_id(&launches[slot], &candidate.id);
            if matches[slot].is_none()
                && !used.contains(&key)
                && self.claim(&key, &owner, (3, delay))
            {
                used.insert(key);
                matches[slot] = Some((candidate, Link::Time));
            }
        }
        self.claims
            .retain(|source, claim| claim.owner != owner || used.contains(source));

        let prefs = crate::providers::model_prefs::load_from(home);
        let mut rows: Vec<_> = matches
            .into_iter()
            .zip(states)
            .zip(launches.iter())
            .filter_map(|((matched, state), launch)| {
                let (candidate, link) = matched?;
                let mut row = self.transcript(&candidate, rates, &prefs, None)?;
                row.link = link;
                row.model = row.model.or_else(|| launch.model.clone());
                if let Some(started_at) = state.started_at {
                    row.started_at = Some(started_at);
                }
                if let Some((code, finished_at)) = state.done {
                    row.status = if code == 0 {
                        Status::Completed
                    } else {
                        Status::Attention
                    };
                    row.finished_at = finished_at.or(row.finished_at);
                    if row.preview.is_none() {
                        row.preview = launch.runner.as_ref().and_then(|runner| {
                            let (report, _) = runner.artifact(&location, "last.md")?;
                            first_line(&report)
                        });
                    }
                } else if matches!(candidate.status.as_str(), "running" | "waiting") {
                    row.status = Status::Running;
                }
                Some(row)
            })
            .collect();
        let reports = report_ids.len();
        if reports > 0 {
            let meta = crate::event_replay::load_meta(home, &parent.id.0);
            let profile = meta.as_ref().and_then(|meta| meta.account_profile.as_deref());
            if let Ok(path) = crate::agent::claude::native_transcript(
                home, &location, parent.cwd.as_deref(), native_id, profile,
            ) {
                let directory = path.with_extension("").join("subagents");
                for entry in fs::read_dir(directory).into_iter().flatten().flatten() {
                    let path = entry.path();
                    let Some(id) = path.file_stem().and_then(|stem| stem.to_str()).filter(|id| id.starts_with("agent-")) else {
                        continue;
                    };
                    if path.extension().and_then(|ext| ext.to_str()) != Some("jsonl") {
                        continue;
                    }
                    let Some(meta) = scan::claude_subagent_meta(&path) else { continue };
                    let Some(report_id) = meta["toolUseId"].as_str().filter(|id| report_ids.contains(id)) else {
                        continue;
                    };
                    let candidate = Candidate {
                        id: id.to_owned(),
                        source: Source { scan_id: String::new(), path, provider: "claude".into() },
                        agy_summary: None,
                        started: 0,
                        updated: 0,
                        native_child: true,
                        status: String::new(),
                    };
                    if let Some(row) = self.transcript(&candidate, rates, &prefs, Some(report_id)) {
                        report_ids.remove(report_id);
                        rows.push(row);
                    }
                }
            }
        }
        crate::dlog::kv(
            "subagents.shell",
            &[
                ("thread", &parent.id.0),
                ("launches", &launches.len().to_string()),
                ("reports", &reports.to_string()),
                ("unmatched_reports", &report_ids.len().to_string()),
                ("linked", &rows.len().to_string()),
                ("ms", &started.elapsed().as_millis().to_string()),
            ],
        );
        rows
    }

    fn claim(&mut self, source: &ProviderKey, owner: &str, rank: (u8, u64)) -> bool {
        if self
            .claims
            .get(source)
            .is_some_and(|claim| claim.owner != owner && claim.rank <= rank)
        {
            return false;
        }
        self.claims.insert(
            source.clone(),
            Claim {
                owner: owner.to_owned(),
                rank,
            },
        );
        true
    }

    fn exact_transcript(
        &mut self,
        paths: &ProviderPaths,
        launch: &Launch,
        id: &str,
    ) -> Option<Arc<Candidate>> {
        let path = match launch.provider.as_str() {
            "codex" => {
                let uuid = uuid::Uuid::try_parse(id).ok()?;
                let files = self
                    .codex_paths
                    .entry(paths.codex().to_owned())
                    .or_insert_with_key(|codex| {
                        let mut files = HashMap::new();
                        for root in [codex.join("sessions"), codex.join("archived_sessions")] {
                            for entry in walkdir::WalkDir::new(root)
                                .max_depth(4)
                                .into_iter()
                                .filter_map(Result::ok)
                            {
                                let name = entry.file_name().to_str().unwrap_or_default();
                                if let Some(stem) = name
                                    .strip_suffix(".jsonl")
                                    .filter(|stem| stem.starts_with("rollout-"))
                                {
                                    if let Some(id) = stem
                                        .get(stem.len().saturating_sub(36)..)
                                        .and_then(|id| uuid::Uuid::try_parse(id).ok())
                                    {
                                        files
                                            .entry(id.to_string())
                                            .or_insert_with(|| entry.into_path());
                                    }
                                }
                            }
                        }
                        files
                    });
                files.get(&uuid.to_string())?.clone()
            }
            "claude" => crate::agent::claude::transcript_path(
                &paths.claude().join("projects"),
                launch.cwd.as_deref().and_then(Path::to_str),
                id,
            )?,
            _ => return None,
        };
        // Exact lookup also covers transcripts outside the regular fleet scan's retention.
        let (native, started) = header(&path, &launch.provider)?;
        if native != id {
            return None;
        }
        Some(Arc::new(Candidate {
            id: native,
            source: Source {
                scan_id: String::new(),
                path,
                provider: launch.provider.clone(),
            },
            agy_summary: None,
            started,
            updated: 0,
            native_child: false,
            status: String::new(),
        }))
    }

    fn transcript(
        &mut self,
        candidate: &Candidate,
        rates: Option<&crate::usage::Rates>,
        prefs: &crate::providers::model_prefs::ModelPrefs,
        report_id: Option<&str>,
    ) -> Option<Child> {
        let file_stamp = |path: &Path| fs::metadata(path)
            .ok()
            .and_then(|file| Some((file.len(), file.modified().ok()?)));
        let file = file_stamp(&candidate.source.path);
        let sidecar = report_id.and_then(|_| file_stamp(&candidate.source.path.with_extension("meta.json")));
        let stamp = (candidate.updated, file, sidecar, rates.is_some());
        if let Some(cached) = self
            .transcripts
            .get(&candidate.source)
            .filter(|cached| cached.stamp == stamp && cached.row.report_id.as_deref() == report_id)
        {
            return Some(cached.row.clone());
        }
        let session = match &candidate.agy_summary {
            Some(agent) => candidate.source.session(agent),
            None => candidate.source.read()?,
        };
        let last_turn = session.turns.last();
        let status = match last_turn.map(|turn| &turn.status) {
            Some(TurnStatus::Running | TurnStatus::WaitingApproval) => Status::Running,
            Some(TurnStatus::Failed(_) | TurnStatus::Interrupted) => Status::Attention,
            _ => Status::Completed,
        };
        let preview = if let Some(item_text) = self.item_text.filter(|_| report_id.is_some()) {
            last_turn.into_iter().flat_map(|turn| turn.items.iter().rev())
                .find_map(item_text).and_then(|text| first_line(&text))
        } else {
            session
                .turns
                .iter()
                .rev()
                .flat_map(|turn| turn.items.iter().rev())
                .find_map(|item| match item {
                    TurnItem::AssistantMessage { text } | TurnItem::Error { message: text, .. } => {
                        first_line(text)
                    }
                    _ => None,
                })
        };
        let title = session
            .title
            .as_deref()
            .and_then(first_line)
            .or_else(|| crate::session::titles::suggest(&session))
            .unwrap_or_else(|| candidate.id.clone());
        let model = session.model.model.clone();
        let quote = crate::usage::usage_history::ThreadBreakdown::from_session(
            &session,
            candidate.source.provider(),
            prefs,
            rates,
        );
        let cost = quote
            .total
            .cost
            .filter(|_| !quote.total.unpriced)
            .map(|cost| {
                let amount = crate::usage::format_usage_usd(cost);
                if quote.total.estimated {
                    format!("≈{amount}")
                } else {
                    amount
                }
            });
        let tokens = quote.total.token_count();
        let tokens = if tokens == 0 {
            let usage = &session.usage;
            // Codex aggregates cache hits inside input. The other providers report them separately.
            usage
                .input
                .saturating_add(usage.output)
                .saturating_add(usage.cache_write)
                .saturating_add(if candidate.source.provider() == "codex" {
                    0
                } else {
                    usage.cached_input
                })
        } else {
            tokens
        };
        let row = Child {
            source: candidate.source.clone(),
            id: candidate.id.clone(),
            title,
            model,
            status,
            started_at: session.started_at,
            finished_at: last_turn
                .and_then(|turn| turn.completed_at)
                .or(session.updated_at),
            tokens: (tokens > 0).then_some(tokens),
            cost,
            preview,
            report_id: report_id.map(str::to_owned),
            link: Link::Id,
        };
        self.transcripts.insert(
            candidate.source.clone(),
            Transcript {
                stamp,
                row: row.clone(),
            },
        );
        Some(row)
    }
}

fn first_line(text: &str) -> Option<String> {
    text.lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .map(|line| line.chars().take(240).collect())
}

fn header(path: &Path, provider: &str) -> Option<(String, Timestamp)> {
    let file = BufReader::new(fs::File::open(path).ok()?);
    for line in file.take(256 * 1024).lines().map_while(Result::ok) {
        let Ok(row) = serde_json::from_str::<serde_json::Value>(&line) else {
            continue;
        };
        let (data, id_key) = if provider == "codex" {
            if row["type"] != "session_meta" {
                continue;
            }
            (row.get("payload")?, "id")
        } else {
            (&row, "sessionId")
        };
        if let Some(id) = data.get(id_key).and_then(serde_json::Value::as_str) {
            let start = scan::parse_time(row.get("timestamp")).or_else(|| {
                path.metadata()
                    .ok()?
                    .created()
                    .ok()?
                    .duration_since(UNIX_EPOCH)
                    .ok()
                    .map(|time| time.as_millis() as u64)
            })?;
            return Some((id.to_owned(), start));
        }
    }
    None
}

fn provider_for(session: &Session) -> &str {
    use crate::session::AgentKind;
    match &session.agent {
        AgentKind::Codex => "codex",
        AgentKind::Claude => "claude",
        AgentKind::Cursor => "cursor",
        AgentKind::Grok => "grok",
        AgentKind::OpenCode => "opencode",
        AgentKind::Devin => "devin",
        AgentKind::DeepSeek => "deepseek",
        AgentKind::Sakana => "sakana",
        AgentKind::Other(name) => name,
    }
}

#[cfg(test)]
mod tests;
