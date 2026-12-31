use super::*;
use crate::search::{self, Query, SessionHit};
use std::fs::{File, Metadata};
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom};
use std::ops::Range;
use std::sync::Arc;
use std::time::SystemTime;

pub const RECENT_TURNS: usize = 4;
const SELECTED_RECENT_ITEM_BUDGET: usize = 512;
const INITIAL_HEAD_BYTES: u64 = 256 * 1024;
const INITIAL_TAIL_BYTES: u64 = 256 * 1024;

pub struct InitialSummary {
    pub summary: Session,
    pub process_started_seq: Option<u64>,
    pub activity: Option<crate::desktop::notify::Activity>,
    pub title_input: crate::session::titles::Input,
    pub meta: Option<ThreadMeta>,
    pub marker: Option<(u64, u64)>,
}

/// Hook items of evicted turns, by turn position.
pub type ArchivedHooks = BTreeMap<usize, Arc<[TurnItem]>>;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TurnStub {
    pub items: usize,
    pub title: Option<String>,
    pub usage_limited: bool,
    pub reports: Vec<crate::subagents::Report>,
    pub hook_count: usize,
    shell_calls: Arc<[crate::subagents::external::Call]>,
    user_message: bool,
    attachment: Option<std::path::PathBuf>,
    timed_out: bool,
    child_preview: Option<TurnItem>,
}

struct LogVersion {
    identity: (u64, u64),
    modified: Option<SystemTime>,
    len: u64,
}

impl LogVersion {
    fn read(file: &File) -> io::Result<Self> {
        let meta = file.metadata()?;
        Ok(Self {
            identity: file_identity(file, &meta)?,
            modified: meta.modified().ok(),
            len: meta.len(),
        })
    }
}

#[cfg(unix)]
pub(crate) fn file_identity(_: &File, meta: &Metadata) -> io::Result<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    Ok((meta.dev(), meta.ino()))
}

#[cfg(windows)]
pub(crate) fn file_identity(file: &File, _: &Metadata) -> io::Result<(u64, u64)> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        GetFileInformationByHandle, BY_HANDLE_FILE_INFORMATION,
    };
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok((
        info.dwVolumeSerialNumber.into(),
        (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow),
    ))
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct MetaStamp {
    len: u64,
    modified: Option<SystemTime>,
    file: u64,
}

fn read_meta_stamp(base: &Path, id: &str) -> Option<MetaStamp> {
    let path = meta_path(base, id).ok()?;
    let meta = fs::metadata(path).ok()?;
    #[cfg(unix)]
    let file = std::os::unix::fs::MetadataExt::ino(&meta);
    #[cfg(windows)]
    let file = std::os::windows::fs::MetadataExt::creation_time(&meta);
    Some(MetaStamp {
        len: meta.len(),
        modified: meta.modified().ok(),
        file,
    })
}

/// A reducer and cursor for a single append-only log. Turn positions and usage
/// survive eviction so appends have the same semantics as a cold replay.
pub struct History {
    base: PathBuf,
    id: String,
    meta: Option<ThreadMeta>,
    meta_stamp: Option<Option<MetaStamp>>,
    version: Option<LogVersion>,
    offset: u64,
    anchor: Vec<u8>,
    seq: Option<u64>,
    activity: Option<crate::desktop::notify::Activity>,
    replay: ReplayState,
    title_input: crate::session::titles::Input,
    usage_stamps: Vec<Option<UsageStamp>>,
    usage_limits: Option<crate::agent::UsageState>,
    body: BodyIndex,
    codex_images: Mutex<crate::scan::CodexImages>,
    codex_image_scan: Option<(PathBuf, async_channel::Receiver<Option<crate::scan::CodexImages>>)>,
    stubs: BTreeMap<usize, TurnStub>,
    resident: std::collections::BTreeSet<usize>,
    keep: Range<usize>,
    retain: Range<usize>,
    selected: bool,
    search: Option<ArchivedSearch>,
    hooks: BTreeMap<usize, (usize, Arc<[TurnItem]>)>,
}

struct ArchivedSearch {
    query: Query,
    hits: BTreeMap<usize, (usize, Vec<SessionHit>)>,
}

/// Events that the running process has reported after `seq`. The journal can receive them a moment later.
pub fn unread_events(supervisor: Option<&crate::agent::Supervisor>, thread_id: &str, seq: u64) -> Vec<ThreadEvent> {
    supervisor.and_then(|supervisor| supervisor.events_since(&crate::agent::ThreadId(thread_id.into()), seq).ok())
        .filter(|window| !window.truncated).map(|window| window.events).unwrap_or_default()
}

impl History {
    /// Build the fields needed for the first list paint without retaining a partial History.
    /// Long logs replay a small head for the original title and a tail for current state.
    pub fn initial_summary(base: &Path, id: &str) -> Result<Option<InitialSummary>, String> {
        let path = log_path(base, id).map_err(str::to_owned)?;
        let mut file = File::open(path).map_err(|error| format!("{id}: {error}"))?;
        let version = LogVersion::read(&file).map_err(|error| format!("{id}: {error}"))?;
        if version.len <= INITIAL_HEAD_BYTES + INITIAL_TAIL_BYTES { return Ok(None); }
        let meta = load_meta(base, id);

        let mut sample = |start, end| -> Result<Vec<ThreadEvent>, String> {
            let mut events = read_records(&mut file, start, end).map_err(|error| format!("{id}: {error}"))?
                .events.into_iter().map(|(event, _)| event).collect::<Vec<_>>();
            events::order_generations(&mut events, |event| event);
            events.dedup_by(|a, b| a.seq == b.seq && a.event == b.event);
            Ok(events)
        };
        let head = sample(0, INITIAL_HEAD_BYTES.min(version.len))?;
        let mut head_state = ReplayState::new(id, meta.as_ref());
        for event in &head { head_state.apply(event, None, None); }
        let tail_start = version.len.saturating_sub(INITIAL_TAIL_BYTES);
        let mut tail = sample(tail_start, version.len)?;
        let mut tail_state = ReplayState::new(id, meta.as_ref());
        for event in &tail { tail_state.apply(event, None, None); }
        // Keep cold list reads bounded; detail reads replay the full log.
        if tail.iter().any(|event| matches!(event.event, AgentEvent::TurnReverted { .. })) {
            return Ok(None);
        }
        if tail_state.session.turns.is_empty() {
            let start = version.len.saturating_sub(16 * 1024 * 1024);
            tail = sample(start, version.len)?;
            if tail.iter().any(|event| matches!(event.event, AgentEvent::TurnReverted { .. })) {
                return Ok(None);
            }
            tail_state = ReplayState::new(id, meta.as_ref());
            for event in &tail { tail_state.apply(event, None, None); }
        }
        let mut activity = None;
        for event in &tail {
            if let Some(next) = crate::desktop::notify::Activity::from_event(event) {
                if activity.is_none_or(|previous: crate::desktop::notify::Activity| next.marker() > previous.marker()) { activity = Some(next); }
            }
        }
        let head_prompt_title = head_state.prompt_title.clone();
        let head_title_from_event = head_state.title_from_event;
        let head_session = head_state.into_session();
        let process_started_seq = tail_state.process_started_seq;
        let tail_title_from_provider = tail_state.header().title_from_provider;
        let (title, title_from_provider) = if let Some(title) = meta.as_ref().and_then(|meta| meta.title.clone()) {
            let provider = if tail_state.title_from_event && tail_state.session.title.as_ref() == Some(&title) {
                tail_title_from_provider
            } else if head_title_from_event && head_session.title.as_ref() == Some(&title) {
                head_session.title_from_provider
            } else {
                head_prompt_title.as_ref().is_some_and(|prompt| prompt != &title)
            };
            (Some(title), provider)
        } else if tail_state.title_from_event {
            (tail_state.session.title.clone(), tail_title_from_provider)
        } else {
            (head_session.title.clone(), head_session.title_from_provider)
        };
        let mut history = Self::new(base, id);
        history.activity = activity;
        history.replay = tail_state;
        if history.replay.session.id.0 == id && head_session.id.0 != id {
            history.replay.session.id = head_session.id.clone();
        }
        if history.replay.session.model.model.is_none() {
            history.replay.session.model = head_session.model.clone();
        }
        history.replay.session.title = title;
        history.replay.session.started_at = head_session.started_at.or(history.replay.session.started_at);
        let (mut summary, _) = history.summary_raw();
        summary.title_from_provider = title_from_provider;
        let mut title_input = crate::session::titles::Input::default();
        title_input.observe(&head_session.turns);
        let marker = tail.iter().map(|event| (event.at_ms, event.seq)).max();
        Ok(Some(InitialSummary { summary, process_started_seq, activity, title_input, meta, marker }))
    }

    pub fn new(base: &Path, id: &str) -> Self {
        Self {
            base: base.to_owned(),
            id: id.to_owned(),
            meta: None,
            meta_stamp: None,
            version: None,
            offset: 0,
            anchor: Vec::new(),
            seq: None,
            activity: None,
            replay: ReplayState::new(id, None),
            title_input: Default::default(),
            usage_stamps: Vec::new(),
            usage_limits: None,
            body: BodyIndex::default(),
            codex_images: Mutex::default(),
            codex_image_scan: None,
            stubs: BTreeMap::new(),
            resident: Default::default(),
            keep: 0..0,
            retain: 0..0,
            selected: false,
            search: None,
            hooks: BTreeMap::new(),
        }
    }

    pub fn meta(&self) -> Option<&ThreadMeta> {
        self.meta.as_ref()
    }

    pub fn is_loaded(&self) -> bool {
        self.version.is_some()
    }

    pub fn is_complete(&self) -> bool {
        self.version.as_ref().is_some_and(|version| self.offset == version.len)
    }

    /// Read complete JSONL records since the previous cursor. A writer can have
    /// written the JSON but not its terminating newline when the watcher fires.
    pub fn refresh(&mut self) -> Result<bool, String> {
        self.refresh_observing(|_| {})
    }

    pub fn refresh_observing(&mut self, observe: impl FnMut(&ThreadEvent)) -> Result<bool, String> {
        self.refresh_log(observe).map_err(|error| {
            self.version = None;
            self.meta_stamp = None;
            format!("{}: {error}", self.id)
        })
    }

    fn refresh_log(&mut self, mut observe: impl FnMut(&ThreadEvent)) -> io::Result<bool> {
        let _timer = crate::dlog::slow("events.tail");
        let path = log_path(&self.base, &self.id).map_err(io::Error::other)?;
        let mut file = File::open(path)?;
        let version = LogVersion::read(&file)?;
        let next_meta_stamp = read_meta_stamp(&self.base, &self.id);
        let fetched_meta = (self.meta_stamp.as_ref() != Some(&next_meta_stamp))
            .then(|| next_meta_stamp.and_then(|_| load_meta(&self.base, &self.id)));
        let meta = match &fetched_meta {
            Some(meta) => meta.as_ref(),
            None => self.meta.as_ref(),
        };
        let seed = fetched_meta.as_ref()
            .filter(|next| &self.meta != *next)
            .map(|next| ReplayState::new(&self.id, next.as_ref()));
        let mut rebuild = seed.as_ref().is_some_and(|seed| {
            (seed.session.agent == AgentKind::Claude)
                != (self.replay.session.agent == AgentKind::Claude)
                || self.meta.as_ref().and_then(|meta| meta.model.as_ref()) != seed.session.model.model.as_ref()
                || (self.replay.native_seed_used
                    && self
                        .meta
                        .as_ref()
                        .and_then(|meta| meta.native_session_id.as_ref())
                        != seed.native.as_ref())
        }) || self.version.as_ref().is_none_or(|previous| {
            previous.identity != version.identity
                || version.len < previous.len
                || (version.len == previous.len && version.modified != previous.modified)
        });
        if !rebuild
            && seed.is_none()
            && self
                .version
                .as_ref()
                .is_some_and(|previous| version.len == previous.len)
        {
            if fetched_meta.is_some() {
                self.meta_stamp = Some(next_meta_stamp);
            }
            return Ok(false);
        }
        if !rebuild {
            // Detect an in-place truncate followed by a fast regrowth.
            rebuild = !self.anchor_matches(&mut file)?;
        }
        let start = if rebuild { 0 } else { self.offset };
        let Records {
            mut events,
            mut offset,
            mut anchor,
        } = read_records(&mut file, start, version.len)?;
        if !rebuild
            && (events.windows(2).any(|pair| pair[0].0.seq >= pair[1].0.seq)
                || events
                    .first()
                    .is_some_and(|event| self.seq.is_some_and(|seq| event.0.seq <= seq)))
        {
            rebuild = true;
            Records {
                events,
                offset,
                anchor,
            } = read_records(&mut file, 0, version.len)?;
        }
        let changed = rebuild || seed.is_some() || !events.is_empty();
        let records_read = events.len();
        if rebuild {
            self.replay = ReplayState::new(&self.id, meta);
            self.codex_images = Mutex::default();
            self.codex_image_scan = None;
            self.title_input = Default::default();
            self.activity = None;
            self.usage_stamps.clear();
            self.usage_limits = None;
            self.body = BodyIndex::default();
            self.search = None;
            self.hooks.clear();
            self.stubs.clear();
            self.resident.clear();
            events::order_generations(&mut events, |(event, _)| event);
            events.dedup_by(|(a, _), (b, _)| a.seq == b.seq && a.event == b.event);
        } else if let Some(seed) = seed {
            self.replay.rebase_meta(seed);
        }
        for (event, source) in &events {
            crate::usage::usage_history::observe_limits(&mut self.usage_limits, event);
            if let Some(activity) = crate::desktop::notify::Activity::from_event(event) {
                if self.activity.is_none_or(|previous| activity.marker() > previous.marker()) {
                    self.activity = Some(activity);
                }
            }
            // A late update needs only the body of the affected turn.
            for pos in self
                .replay
                .content_target(&event.event)
                .into_iter()
                .flatten()
            {
                self.restore(pos, &mut file)?;
            }
            if matches!(event.event, AgentEvent::Exited { .. }) {
                let hook_turns: Vec<_> = self.replay.hook_runs.values().flatten().map(|run| run.turn).collect();
                for pos in hook_turns {
                    self.restore(pos, &mut file)?;
                }
            }
            let before = self.replay.session.turns.len();
            let source = Record {
                order: self.replay.index,
                ..*source
            };
            self.replay
                .apply(event, Some(&mut self.usage_stamps), Some((source, &mut self.body)));
            let after = self.replay.session.turns.len();
            if after < before {
                self.body.truncate(after);
                if let Some(search) = &mut self.search {
                    search.hits.split_off(&after);
                }
                self.hooks.split_off(&after);
                self.stubs.split_off(&after);
                self.resident.split_off(&after);
            } else {
                self.resident.extend(before..after);
            }
        }
        for pos in self.recent() {
            self.restore(pos, &mut file)?;
        }
        if rebuild {
            crate::dlog::kv(
                "events.reload",
                &[
                    ("thread", &self.id),
                    ("records", &events.len().to_string()),
                    ("duplicate_seqs", &(records_read - events.len()).to_string()),
                    ("bytes", &offset.to_string()),
                ],
            );
        }
        if let Some((last, _)) = events.last() {
            self.seq = Some(last.seq);
        } else if rebuild {
            self.seq = None;
        }
        if offset != start || rebuild {
            self.anchor = anchor;
        }
        self.offset = offset;
        self.version = Some(version);
        if let Some(meta) = fetched_meta {
            self.meta = meta;
            self.meta_stamp = Some(next_meta_stamp);
        }
        self.title_input.observe(&self.replay.session.turns);
        self.evict();
        for (event, _) in &events {
            observe(event);
        }
        Ok(changed)
    }

    /// Keep a scroll window in addition to the recent streaming turns.
    pub fn set_window(&mut self, keep: Range<usize>) -> Result<(), String> {
        self.set_window_retaining(keep, 0..0)
    }

    /// Like `set_window`, but resident turns in `retain` stay loaded without restoring its stubs.
    /// The viewport can return to the previous window before this one is shown.
    pub fn set_window_retaining(&mut self, keep: Range<usize>, retain: Range<usize>) -> Result<(), String> {
        if self.version.is_none() {
            self.refresh()?;
        }
        let was_selected = std::mem::replace(&mut self.selected, true);
        let recent = self.recent();
        let result = if self.stubs.range(keep.clone()).next().is_some()
            || self.stubs.range(recent.clone()).next().is_some()
        {
            let _timer = crate::dlog::slow("events.history.window");
            self.open_indexed().and_then(|mut file| {
                for pos in keep.clone().chain(recent) {
                    self.restore(pos, &mut file)
                        .map_err(|error| error.to_string())?;
                }
                Ok(())
            })
        } else {
            Ok(())
        };
        if result.is_ok() {
            self.keep = keep;
            self.retain = retain;
        } else {
            self.selected = was_selected;
            self.version = None;
        }
        self.evict();
        result
    }

    fn open_indexed(&self) -> Result<File, String> {
        let mut file =
            File::open(log_path(&self.base, &self.id)?).map_err(|error| error.to_string())?;
        let version = LogVersion::read(&file).map_err(|error| error.to_string())?;
        if self.version.as_ref().is_none_or(|before| {
            before.identity != version.identity
                || version.len < before.len
                || (version.len == before.len && version.modified != before.modified)
        }) || !self
            .anchor_matches(&mut file)
            .map_err(|error| error.to_string())?
        {
            return Err("event history changed".into());
        }
        Ok(file)
    }

    fn anchor_matches(&self, file: &mut File) -> io::Result<bool> {
        let mut bytes = [0; 128];
        let bytes = &mut bytes[..self.anchor.len()];
        file.seek(SeekFrom::Start(self.offset - bytes.len() as u64))?;
        file.read_exact(bytes)?;
        Ok(bytes == self.anchor)
    }

    fn restore(&mut self, pos: usize, file: &mut File) -> io::Result<()> {
        if self.stubs.contains_key(&pos) {
            let turn = self
                .body
                .restore(pos, file, &self.replay.session.turns[pos])?;
            self.replay.session.turns[pos] = turn;
            self.stubs.remove(&pos);
            self.resident.insert(pos);
        }
        Ok(())
    }

    pub fn search_archived(&mut self, query: Query) -> Result<Vec<SessionHit>, String> {
        if query.terms.is_empty() || self.stubs.is_empty() {
            self.search = None;
            return Ok(Vec::new());
        }
        let _timer = crate::dlog::slow("events.history.find");
        let mut search = self
            .search
            .take()
            .filter(|search| search.query == query)
            .unwrap_or_else(|| ArchivedSearch {
                query,
                hits: BTreeMap::new(),
            });
        let mut file = None;
        let mut native_prompts = None;
        let legacy_end = self.legacy_prompt_end();
        let mut hits = Vec::new();
        for &pos in self.stubs.keys() {
            let revision = self.body.revision(pos);
            if search
                .hits
                .get(&pos)
                .is_none_or(|(before, _)| *before != revision)
            {
                if file.is_none() {
                    file = Some(self.open_indexed()?);
                }
                let mut turn = self
                    .body
                    .restore(pos, file.as_mut().unwrap(), &self.replay.session.turns[pos])
                    .map_err(|error| error.to_string())?;
                let session = &self.replay.session;
                if session.agent == AgentKind::Claude && pos < legacy_end {
                    let prompts = native_prompts.get_or_insert_with(|| {
                        let (Some(cwd), Some(native)) = (&session.cwd, &self.replay.native) else {
                            return None;
                        };
                        crate::agent::claude::native_turns(
                            &self.base,
                            &session.location.clone().unwrap_or_default(),
                            cwd,
                            native,
                            self.meta.as_ref().and_then(|m| m.account_profile.as_deref()),
                        )
                        .ok()
                    });
                    if let Some(prompt) = prompts.as_ref().and_then(|native| legacy_native_prompt(&session.turns, pos, native)) {
                        turn.prepend_user_message(prompt.to_owned());
                    }
                }
                let found = search::hits_in_turns(std::slice::from_ref(&turn), &search.query);
                search.hits.insert(pos, (revision, found));
            }
            hits.extend(search.hits[&pos].1.iter().cloned());
        }
        self.search = Some(search);
        Ok(hits)
    }

    /// Read the hook items of evicted turns, and release them once they are no longer wanted.
    pub fn archived_hooks(&mut self, wanted: bool) -> Result<ArchivedHooks, String> {
        if !wanted {
            self.hooks.clear();
            return Ok(ArchivedHooks::new());
        }
        let _timer = crate::dlog::slow("events.history.hooks");
        let mut file = None;
        let mut found = ArchivedHooks::new();
        for (&pos, _) in self.stubs.iter().filter(|(_, stub)| stub.hook_count > 0) {
            let revision = self.body.revision(pos);
            let known = self.hooks.get(&pos).filter(|(before, _)| *before == revision);
            let items = if let Some((_, items)) = known {
                items.clone()
            } else {
                if file.is_none() {
                    file = Some(self.open_indexed()?);
                }
                let turn = self.body
                    .restore(pos, file.as_mut().unwrap(), &self.replay.session.turns[pos])
                    .map_err(|error| error.to_string())?;
                let items: Arc<[TurnItem]> = turn.items.into_iter().filter(is_hook).collect();
                self.hooks.insert(pos, (revision, items.clone()));
                items
            };
            found.insert(pos, items);
        }
        Ok(found)
    }

    pub fn deselect(&mut self) {
        // Background readers also release the window after every page. Only leaving
        // a desktop selection should discard the incremental Codex image index.
        if self.selected {
            self.codex_images = Mutex::default();
            self.codex_image_scan = None;
            self.selected = false;
        }
        self.search = None;
        self.hooks.clear();
        self.keep = 0..0;
        self.retain = 0..0;
        self.evict();
    }

    fn recent(&self) -> Range<usize> {
        let turns = &self.replay.session.turns;
        // Keep the streaming tail ready for the next delta even when the thread is in the sidebar.
        if !self.selected {
            let count = usize::from(turns.last().is_some_and(|turn| turn.status.is_active()));
            return turns.len().saturating_sub(count)..turns.len();
        }
        let Some(last) = turns.len().checked_sub(1) else { return 0..0 };
        // Keep the newest turn regardless of size, then retain up to three prior turns within a soft
        // item budget that covers a normal conversation view without loading huge historical turns.
        let mut items = self.stubs.get(&last).map_or(turns[last].items.len(), |stub| stub.items);
        let mut start = last;
        for pos in (0..last).rev().take(RECENT_TURNS.saturating_sub(1)) {
            let count = self.stubs.get(&pos).map_or(turns[pos].items.len(), |stub| stub.items);
            if items.saturating_add(count) > SELECTED_RECENT_ITEM_BUDGET {
                break;
            }
            items += count;
            start = pos;
        }
        start..turns.len()
    }

    fn evict(&mut self) {
        let recent = self.recent();
        let evict: Vec<_> = self
            .resident
            .range(..recent.start)
            .copied()
            .filter(|pos| !self.keep.contains(pos) && !self.retain.contains(pos))
            .collect();
        for pos in evict {
            self.resident.remove(&pos);
            let turn = &mut self.replay.session.turns[pos];
            let title = turn.items.iter().find_map(|item| match item {
                TurnItem::UserMessage { text } => crate::session::titles::from_prompt(text),
                _ => None,
            });
            let usage_limited = turn.items.iter().any(|item| {
                matches!(
                    item,
                    TurnItem::Error {
                        class: crate::session::ErrorClass::UsageLimit,
                        ..
                    }
                )
            });
            let reports = turn
                .items
                .iter()
                .filter_map(|item| match item {
                    TurnItem::ProviderSubagent(report) => Some(report.clone()),
                    _ => None,
                })
                .collect();
            let user_message = turn
                .items
                .iter()
                .any(|item| matches!(item, TurnItem::UserMessage { .. }));
            let attachment = turn.items.iter().find_map(|item| match item {
                TurnItem::Attachment { path } => Some(path.clone()),
                _ => None,
            });
            let timed_out = turn.items.iter().any(
                |item| matches!(item, TurnItem::Error { message, .. } if message == "timeout"),
            );
            let child_preview = self
                .replay
                .session
                .parent
                .as_ref()
                .and_then(|_| child_preview(turn));
            turn.remember_user_messages();
            self.stubs.insert(
                pos,
                TurnStub {
                    items: turn.items.len(),
                    title,
                    usage_limited,
                    reports,
                    hook_count: turn.items.iter().filter(|item| is_hook(item)).count(),
                    shell_calls: crate::subagents::external::Call::in_turn(turn).collect::<Vec<_>>().into(),
                    user_message,
                    attachment,
                    timed_out,
                    child_preview,
                },
            );
            turn.items = Vec::new();
            turn.item_times.clear();
            turn.tool_updates.clear();
            turn.event_ids.work_items.clear();
            turn.event_ids.image_items.clear();
        }
    }

    pub fn activity(&self) -> Option<crate::desktop::notify::Activity> {
        self.activity
    }

    pub fn shell_calls(session: &Session, stubs: &BTreeMap<usize, TurnStub>) -> Arc<[crate::subagents::external::Call]> {
        let mut calls = Vec::new();
        for (pos, turn) in session.turns.iter().enumerate() {
            if let Some(stub) = stubs.get(&pos) {
                calls.extend_from_slice(&stub.shell_calls);
            } else {
                calls.extend(crate::subagents::external::Call::in_turn(turn));
            }
        }
        calls.into()
    }

    /// Project the fields needed to list or reconnect a thread.
    pub fn title_input(&self) -> &crate::session::titles::Input {
        &self.title_input
    }

    pub fn summary(&self, supervisor: Option<&crate::agent::Supervisor>) -> Session {
        let (mut session, process_started_seq) = self.summary_raw();
        finish_summary(&self.base, &self.id, self.meta.as_ref(), supervisor, &mut session, process_started_seq);
        session
    }

    /// Project the replay state without reading provider files or probing the runtime.
    pub fn summary_raw(&self) -> (Session, Option<u64>) {
        let mut session = self.replay.header();
        let turns = &self.replay.session.turns;
        // OpenCode's separate usage database maps timestamps onto the original turn boundaries.
        if session.agent == AgentKind::OpenCode && turns.len() > 1 {
            session
                .turns
                .extend(turns[..turns.len() - 1].iter().map(|turn| Turn {
                    index: turn.index,
                    status: turn.status.clone(),
                    started_at: turn.started_at,
                    completed_at: turn.completed_at,
                    items: Vec::new(),
                    usage: turn.usage.clone(),
                    user_message_sends: Default::default(), user_message_texts: Default::default(),
                    tool_updates: Default::default(),
                    event_ids: Default::default(),
                    reported_usage: Vec::new(),
                    item_times: Default::default(),
                    checkpoint: None,
                }));
        }
        if let Some(turn) = self.replay.session.turns.last() {
            let stub = self.stubs.get(&(self.replay.session.turns.len() - 1));
            let mut items = Vec::new();
            let mut tool_updates = BTreeMap::new();
            let mut item_times = BTreeMap::new();
            let mut event_ids = TurnEventIds { turn: turn.event_ids.turn, ..Default::default() };
            if stub.is_some_and(|stub| stub.user_message)
                || turn
                    .items
                    .iter()
                    .any(|item| matches!(item, TurnItem::UserMessage { .. }))
            {
                items.push(TurnItem::UserMessage {
                    text: String::new(),
                });
            }
            if let Some(path) = stub.and_then(|stub| stub.attachment.as_ref()).or_else(|| {
                turn.items.iter().find_map(|item| match item {
                    TurnItem::Attachment { path } => Some(path),
                    _ => None,
                })
            }) {
                items.push(TurnItem::Attachment { path: path.clone() });
            }
            if stub.is_some_and(|stub| stub.timed_out)
                || turn.items.iter().any(
                    |item| matches!(item, TurnItem::Error { message, .. } if message == "timeout"),
                )
            {
                let message = "timeout".to_owned();
                items.push(TurnItem::Error {
                    class: crate::scan::classify_error(&message),
                    message,
                });
            }
            if let Some((index, _)) = turn
                .status
                .is_active()
                .then(|| crate::session::tool_view::latest_activity_item(turn, 0..turn.items.len()))
                .flatten()
            {
                if let Some(update) = turn.tool_updates.get(&index) {
                    tool_updates.insert(items.len(), crate::session::ToolUpdate { output: None, ..update.clone() });
                }
                if let Some(id) = turn.event_ids.work_items.get(&index) {
                    event_ids.work_items.insert(items.len(), *id);
                }
                if let Some(time) = turn.item_times.get(&index) {
                    item_times.insert(items.len(), *time);
                }
                items.push(tool_preview(&turn.items[index]));
            }
            if let Some(preview) = stub
                .and_then(|stub| stub.child_preview.clone())
                .or_else(|| {
                    self.replay
                        .session
                        .parent
                        .as_ref()
                        .and_then(|_| child_preview(turn))
                })
            {
                // The child row takes its preview from the last displayable item.
                items.push(preview);
            }
            session.turns.push(Turn {
                index: turn.index,
                status: turn.status.clone(),
                started_at: turn.started_at,
                completed_at: turn.completed_at,
                items,
                usage: turn.usage.clone(),
                user_message_sends: Default::default(), user_message_texts: Default::default(),
                tool_updates,
                event_ids,
                reported_usage: Vec::new(),
                item_times,
                checkpoint: None,
            });
        }
        (session, self.replay.process_started_seq)
    }

    pub fn thread_usage(&self) -> crate::usage::usage_history::ThreadUsage {
        let mut usage = crate::usage::usage_history::ThreadUsage::from_stamps(&self.replay.session, &self.usage_stamps, 0);
        usage.limits.clone_from(&self.usage_limits);
        usage
    }

    pub fn snapshot(
        &self,
        supervisor: Option<&crate::agent::Supervisor>,
    ) -> (Session, BTreeMap<usize, TurnStub>) {
        let (mut session, stubs, process_started_seq) = self.snapshot_raw();
        finish_live(&self.base, supervisor, &self.id, &mut session, process_started_seq);
        (session, stubs)
    }

    /// A snapshot whose open turns still need `finish_live`.
    pub fn snapshot_raw(&self) -> (Session, BTreeMap<usize, TurnStub>, Option<u64>) {
        let (mut session, native_path) = self.snapshot_base();
        if let Some(path) = native_path {
            restore_codex_images(&mut session, &path, &mut self.codex_images.lock().unwrap_or_else(|e| e.into_inner()));
        }
        (session, self.stubs.clone(), self.replay.process_started_seq)
    }

    /// Desktop snapshot that defers only the cold native Codex image index scan.
    pub fn snapshot_desktop(&mut self, previous: Option<&Session>) -> (Session, BTreeMap<usize, TurnStub>, Option<u64>, Option<CodexImageScan>) {
        let (mut session, native_path) = self.snapshot_base();
        let mut scan_failed = false;
        if let Some((path, receiver)) = self.codex_image_scan.take() {
            if native_path.as_ref() == Some(&path) {
                match receiver.try_recv() {
                    Ok(Some(index)) if index.matches(&path) => {
                        *self.codex_images.lock().unwrap_or_else(|e| e.into_inner()) = index;
                    }
                    Ok(None) => scan_failed = true,
                    Err(async_channel::TryRecvError::Empty) => {
                        self.codex_image_scan = Some((path, receiver));
                    }
                    Err(async_channel::TryRecvError::Closed) | Ok(Some(_)) => {}
                }
            }
        }
        let mut scan = None;
        if session.turns.iter().any(|turn| !turn.event_ids.image_items.is_empty()) {
            if let Some(path) = native_path {
                let mut images = self.codex_images.lock().unwrap_or_else(|e| e.into_inner());
                if images.matches(&path) {
                    restore_codex_images(&mut session, &path, &mut images);
                } else if self.codex_image_scan.is_none() && !scan_failed {
                    let (sender, receiver) = async_channel::bounded(1);
                    self.codex_image_scan = Some((path.clone(), receiver));
                    scan = Some(CodexImageScan { path, sender });
                }
            }
        }
        Self::hide_unrestored_codex_images(&mut session, previous, self.codex_image_scan.is_some());
        (session, self.stubs.clone(), self.replay.process_started_seq, scan)
    }

    fn snapshot_base(&self) -> (Session, Option<PathBuf>) {
        let mut session = self.replay.header();
        session.turns.clone_from(&self.replay.session.turns);
        let path = finish_replay(&self.base, &self.id, self.meta.as_ref(), &mut session, self.legacy_prompt_end(), |pos| {
            !self.stubs.contains_key(&pos)
        });
        (session, path)
    }

    fn hide_unrestored_codex_images(session: &mut Session, previous: Option<&Session>, pending: bool) {
        use crate::session::conversation_image::ImageSource;

        if session.agent != AgentKind::Codex { return; }
        for (position, turn) in session.turns.iter_mut().enumerate() {
            let previous_turn = previous.and_then(|previous| previous.turns.get(position))
                .filter(|previous_turn| previous_turn.index == turn.index);
            for (&slot, id) in &turn.event_ids.image_items {
                let Some(TurnItem::OutputImages { images, tool: true }) = turn.items.get_mut(slot) else { continue };
                if images.len() != 1 || !matches!(&images[0].source, ImageSource::Reference(_)) { continue; }
                let prior = previous_turn.and_then(|previous_turn| {
                    let previous_slot = previous_turn.event_ids.image_items.iter()
                        .find_map(|(&previous_slot, previous_id)| (previous_id == id).then_some(previous_slot))?;
                    let Some(TurnItem::OutputImages { images, .. }) = previous_turn.items.get(previous_slot) else { return None };
                    images.first().filter(|image| matches!(&image.source, ImageSource::Base64(_)))
                });
                if let Some(prior) = prior {
                    images[0].source = prior.source.clone();
                } else if pending {
                    images.clear();
                }
            }
        }
    }

    /// Read a page from the existing index without changing the desktop's retained window.
    /// Returns the turn total and the sequence that `finish_live` needs.
    pub fn snapshot_page(&self, before: Option<u64>, limit: usize) -> Result<(Session, usize, Option<u64>), String> {
        self.page_of(&self.replay, &self.stubs.keys().copied().collect(), before, limit)
    }

    /// 短い履歴は詳細表示に任せ、長い履歴だけ末尾から読む。
    pub fn recent_messages(base: &Path, id: &str) -> Result<Vec<TurnItem>, String> {
        const MIN_LOG_BYTES: u64 = 256 * 1024;
        // Command-list rows do not consume the 1 MiB conversation budget; physical tail reads stop at 16 MiB.
        const CONTENT_BYTES: u64 = 1024 * 1024;
        const MAX_SCAN_BYTES: u64 = 16 * 1024 * 1024;
        let path = log_path(base, id).map_err(str::to_owned)?;
        let mut file = File::open(path).map_err(|error| error.to_string())?;
        let len = file.metadata().map_err(|error| error.to_string())?.len();
        if len <= MIN_LOG_BYTES {
            return Ok(Vec::new());
        }
        let start = len.saturating_sub(MAX_SCAN_BYTES);
        let skip_oldest_fragment = if start == 0 {
            false
        } else {
            file.seek(SeekFrom::Start(start - 1)).map_err(|error| error.to_string())?;
            let mut previous = [0; 1];
            file.read_exact(&mut previous).map_err(|error| error.to_string())?;
            previous[0] != b'\n'
        };
        let mut scanned = Vec::new();
        let mut scanned_bytes = 0u64;
        let window_bytes = len - start;
        let mut content_bytes = 0u64;
        let mut complete_messages = std::collections::BTreeSet::new();
        let mut saw_rewind = false;
        let mut latest_text_turn = None;
        let mut latest_complete = false;
        let meta = load_meta(base, id);
        crate::events::find_from_log_end_since(&mut file, len, start, |line| {
            scanned_bytes = scanned_bytes.saturating_add(line.len() as u64 + 1);
            if skip_oldest_fragment && scanned_bytes > window_bytes {
                return Some(());
            }
            let event = serde_json::from_slice::<ThreadEvent>(line).ok()?;
            if matches!(&event.event, AgentEvent::AvailableCommands { .. }) {
                return None;
            }
            content_bytes = content_bytes.saturating_add(line.len() as u64 + 1);
            if content_bytes > CONTENT_BYTES {
                return Some(());
            }
            match &event.event {
                AgentEvent::TurnReverted { .. } => saw_rewind = true,
                AgentEvent::Item { turn_id, item_id, phase: ItemPhase::Completed,
                    kind: ItemKind::AgentMessage | ItemKind::UserMessage, text, .. }
                    if !text.trim().is_empty()
                        && (!matches!(&event.event, AgentEvent::Item { kind: ItemKind::UserMessage, .. })
                            || crate::scan::injected_user_turn(text).is_none()) => {
                    if latest_text_turn.is_none() {
                        latest_complete = true;
                    }
                    complete_messages.insert((turn_id.clone(), item_id.clone()));
                    latest_text_turn.get_or_insert_with(|| turn_id.clone());
                }
                AgentEvent::Delta { turn_id, stream: DeltaStream::Message | DeltaStream::UserMessage, text, .. }
                    if !text.trim().is_empty() && crate::scan::injected_user_turn(text).is_none() => {
                    latest_text_turn.get_or_insert_with(|| turn_id.clone());
                }
                _ => {}
            }
            let reached_latest_turn_start = matches!(
                &event.event,
                AgentEvent::TurnStarted { turn_id } if latest_text_turn.as_deref() == Some(turn_id.as_str())
            );
            scanned.push(event);
            if !saw_rewind && (complete_messages.len() >= 4 || reached_latest_turn_start
                || (latest_complete && content_bytes >= 16 * 1024))
            {
                return Some(());
            }
            None
        }).map_err(|error| error.to_string())?;
        let mut events = scanned;
        events.reverse();
        events::order_generations(&mut events, |event| event);
        events.dedup_by(|left, right| left.seq == right.seq && left.event == right.event);
        let mut replay = ReplayState::new(id, meta.as_ref());
        for event in &events {
            if let AgentEvent::TurnReverted { before_turn_id, .. } = &event.event {
                if !replay.revert_index.contains_key(before_turn_id) {
                    replay = ReplayState::new(id, meta.as_ref());
                }
            }
            replay.apply(event, None, None);
        }
        let session = replay.session;
        let mut messages: Vec<_> = session.turns.iter().flat_map(|turn| turn.items.iter()).filter_map(|item| {
            match item {
                TurnItem::UserMessage { text }
                    if !text.trim().is_empty() && crate::scan::injected_user_turn(text).is_none() => Some(item.clone()),
                TurnItem::AssistantMessage { text } if !text.trim().is_empty() => Some(item.clone()),
                _ => None,
            }
        }).collect();
        let first = messages.len().saturating_sub(4);
        messages.drain(..first);
        Ok(messages)
    }

    /// The last journal event this index has read.
    pub fn seq(&self) -> u64 {
        self.seq.unwrap_or(0)
    }

    /// `snapshot_page` with `unread_events` applied on top of the journal.
    pub fn snapshot_page_with(
        &self,
        unread: &[ThreadEvent],
        before: Option<u64>,
        limit: usize,
    ) -> Result<(Session, usize, Option<u64>), String> {
        let unread = &unread[unread.partition_point(|event| event.seq <= self.seq())..];
        if unread.is_empty() {
            return self.snapshot_page(before, limit);
        }
        let (replay, evicted) = self.catch_up(unread)?;
        self.page_of(&replay, &evicted, before, limit)
    }

    fn page_of(
        &self,
        replay: &ReplayState,
        evicted: &std::collections::BTreeSet<usize>,
        before: Option<u64>,
        limit: usize,
    ) -> Result<(Session, usize, Option<u64>), String> {
        let turns = &replay.session.turns;
        let end = before.map_or(turns.len(), |before| {
            turns.partition_point(|turn| u64::from(turn.index) < before)
        });
        let page = end.saturating_sub(limit)..end;
        let legacy_end = self.legacy_prompt_end();
        if replay.session.id.0 != self.id && page.start < legacy_end {
            let events = events::load(&self.base, &self.id).map_err(|error| error.to_string())?;
            let (mut session, process_started_seq) = replay_raw(&self.base, &self.id, &events);
            let total = session.turns.len();
            session.turns = session.turns.into_iter().skip(page.start).take(page.len()).collect();
            return Ok((session, total, process_started_seq));
        }
        let mut session = replay.header();
        let mut file = evicted.range(page.clone()).next().map(|_| self.open_indexed()).transpose()?;
        for pos in page {
            let turn = if evicted.contains(&pos) {
                self.body.restore(pos, file.as_mut().unwrap(), &turns[pos]).map_err(|error| error.to_string())?
            } else {
                turns[pos].clone()
            };
            session.turns.push(turn);
        }
        if session.agent == AgentKind::Codex && session.turns.iter().any(|t| !t.event_ids.image_items.is_empty()) {
            if let Some(path) = crate::agent::codex::native_transcript(
                &self.base, session.location.as_ref().unwrap_or(&Location::Native), &session.id.0,
                self.meta.as_ref().and_then(|m| m.account_profile.as_deref()), session.started_at,
            ) {
                restore_codex_images(&mut session, &path, &mut self.codex_images.lock().unwrap_or_else(|e| e.into_inner()));
            }
        }
        Ok((session, turns.len(), replay.process_started_seq))
    }

    /// Apply events that the running process has reported but this index has not read yet.
    /// Returns the positions whose bodies are still only in the journal.
    fn catch_up(&self, tail: &[ThreadEvent]) -> Result<(ReplayState, std::collections::BTreeSet<usize>), String> {
        let mut replay = self.replay.clone();
        let mut evicted: std::collections::BTreeSet<usize> = self.stubs.keys().copied().collect();
        for event in tail {
            let event = crate::events::cap_thread_event(event);
            let mut targets: Vec<_> = replay.content_target(&event.event).into_iter().flatten().collect();
            if matches!(event.event, AgentEvent::Exited { .. }) {
                targets.extend(replay.hook_runs.values().flatten().map(|run| run.turn));
            }
            for pos in targets {
                if evicted.remove(&pos) {
                    let turn = self.body.restore(pos, &mut self.open_indexed()?, &replay.session.turns[pos])
                        .map_err(|error| error.to_string())?;
                    replay.session.turns[pos] = turn;
                }
            }
            replay.apply(&event, None, None);
            evicted.split_off(&replay.session.turns.len());
        }
        Ok((replay, evicted))
    }

    fn legacy_prompt_end(&self) -> usize {
        if self.replay.session.agent != AgentKind::Claude {
            return 0;
        }
        let turns = &self.replay.session.turns;
        turns.iter().enumerate().position(|(pos, turn)| {
            self.stubs.get(&pos).map_or_else(|| has_user_message(turn), |stub| stub.user_message)
        }).unwrap_or(turns.len())
    }
}

/// A one-shot cold scan that the desktop runs outside the replay lock.
pub struct CodexImageScan {
    path: PathBuf,
    sender: async_channel::Sender<Option<crate::scan::CodexImages>>,
}

impl CodexImageScan {
    pub fn run(self) -> bool {
        match crate::scan::CodexImages::scan_cancellable(&self.path, || self.sender.is_closed()) {
            Ok(Some(index)) => self.sender.try_send(Some(index)).is_ok(),
            Ok(None) => false,
            Err(error) => {
                crate::dlog::err("events.codex_images", &format!("image scan failed: {error}"));
                self.sender.try_send(None).is_ok()
            }
        }
    }
}

fn is_hook(item: &TurnItem) -> bool {
    matches!(item, TurnItem::Hook(_) | TurnItem::HookContext(_))
}

fn tool_preview(item: &TurnItem) -> TurnItem {
    match item {
        TurnItem::Command {
            command,
            context,
            exit_code,
            end,
            ..
        } => TurnItem::Command {
            command: command.clone(),
            context: context.clone(),
            exit_code: *exit_code,
            end: *end,
            output: None,
        },
        _ => item.clone(),
    }
}

fn child_preview(turn: &Turn) -> Option<TurnItem> {
    let item = turn.items.iter().rev().find(|item| {
        !matches!(
            item,
            TurnItem::OutputPreviews { .. } | TurnItem::OutputImages { .. } | TurnItem::Attachment { .. } | TurnItem::ProviderSubagent(_) | TurnItem::Subagent { .. }
                | TurnItem::Hook(_) | TurnItem::HookContext(_) | TurnItem::ApprovalReview(_)
        )
    })?;
    let text = match item {
        TurnItem::AssistantMessage { text }
        | TurnItem::Reasoning { text }
        | TurnItem::UserMessage { text } => text,
        // A non-tool display item must not replace the active tool in the sidebar.
        TurnItem::Command { command, .. } => command,
        TurnItem::OtherTool { name } => name,
        TurnItem::Error { message, .. } => message,
        TurnItem::FileChange { path, .. } => {
            return Some(TurnItem::AssistantMessage {
                text: path.display().to_string(),
            })
        }
        TurnItem::McpCall { server, tool } => {
            return Some(TurnItem::AssistantMessage {
                text: format!("{server} / {tool}"),
            })
        }
        TurnItem::Plan { .. } => return Some(item.clone()),
        _ => return None,
    };
    let line = text.lines().next().unwrap_or_default();
    let end = line
        .char_indices()
        .nth(256)
        .map_or(line.len(), |(offset, _)| offset);
    Some(TurnItem::AssistantMessage {
        text: line[..end].to_owned(),
    })
}

struct Records {
    events: Vec<(ThreadEvent, Record)>,
    offset: u64,
    anchor: Vec<u8>,
}

fn read_records(file: &mut File, start: u64, end: u64) -> io::Result<Records> {
    file.seek(SeekFrom::Start(start))?;
    let mut reader = BufReader::new(file.take(end - start));
    let mut events = Vec::new();
    let mut line = Vec::new();
    let mut offset = start;
    let mut anchor = Vec::new();
    loop {
        line.clear();
        let len = reader.read_until(b'\n', &mut line)?;
        if line.last() != Some(&b'\n') {
            break;
        }
        if let Ok(event) = serde_json::from_slice(&line) {
            events.push((
                event,
                Record {
                    offset,
                    len,
                    order: 0,
                },
            ));
        }
        offset += len as u64;
        anchor.clear();
        anchor.extend_from_slice(&line[line.len().saturating_sub(128)..]);
    }
    Ok(Records {
        events,
        offset,
        anchor,
    })
}

#[cfg(test)]
mod tests;
