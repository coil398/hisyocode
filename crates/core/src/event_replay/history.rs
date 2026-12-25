use super::*;
use crate::search::{self, Query, SessionHit};
use std::fs::{File, Metadata};
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom};
use std::ops::Range;
use std::sync::Arc;
use std::time::SystemTime;

pub const RECENT_TURNS: usize = 4;

/// Hook items of evicted turns, by turn position.
pub type ArchivedHooks = BTreeMap<usize, Arc<[TurnItem]>>;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TurnStub {
    pub items: usize,
    pub title: Option<String>,
    pub usage_limited: bool,
    pub reports: Vec<crate::subagents::Report>,
    pub hook_count: usize,
    shell_calls: Vec<crate::subagents::external::Call>,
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

/// A reducer and cursor for a single append-only log. Turn positions and usage
/// survive eviction so appends have the same semantics as a cold replay.
pub struct History {
    base: PathBuf,
    id: String,
    meta: Option<ThreadMeta>,
    version: Option<LogVersion>,
    offset: u64,
    anchor: Vec<u8>,
    seq: Option<u64>,
    activity: Option<crate::notify::Activity>,
    replay: ReplayState,
    title_input: crate::titles::Input,
    usage_stamps: Vec<Option<UsageStamp>>,
    body: BodyIndex,
    codex_images: Mutex<crate::scan::CodexImages>,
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
    pub fn new(base: &Path, id: &str) -> Self {
        Self {
            base: base.to_owned(),
            id: id.to_owned(),
            meta: None,
            version: None,
            offset: 0,
            anchor: Vec::new(),
            seq: None,
            activity: None,
            replay: ReplayState::new(id, None),
            title_input: Default::default(),
            usage_stamps: Vec::new(),
            body: BodyIndex::default(),
            codex_images: Mutex::default(),
            stubs: BTreeMap::new(),
            resident: Default::default(),
            keep: 0..0,
            retain: 0..0,
            selected: false,
            search: None,
            hooks: BTreeMap::new(),
        }
    }

    pub fn is_loaded(&self) -> bool {
        self.version.is_some()
    }

    /// Read complete JSONL records since the previous cursor. A writer can have
    /// written the JSON but not its terminating newline when the watcher fires.
    pub fn refresh(&mut self) -> Result<bool, String> {
        self.refresh_observing(|_| {})
    }

    pub fn refresh_observing(&mut self, observe: impl FnMut(&ThreadEvent)) -> Result<bool, String> {
        self.refresh_log(observe).map_err(|error| {
            self.version = None;
            format!("{}: {error}", self.id)
        })
    }

    fn refresh_log(&mut self, mut observe: impl FnMut(&ThreadEvent)) -> io::Result<bool> {
        let _timer = crate::dlog::slow("events.tail");
        let path = log_path(&self.base, &self.id).map_err(io::Error::other)?;
        let mut file = File::open(path)?;
        let version = LogVersion::read(&file)?;
        let meta = load_meta(&self.base, &self.id);
        let seed = (self.meta != meta).then(|| ReplayState::new(&self.id, meta.as_ref()));
        let mut rebuild = seed.as_ref().is_some_and(|seed| {
            (seed.session.agent == AgentKind::Claude)
                != (self.replay.session.agent == AgentKind::Claude)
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
            self.replay = ReplayState::new(&self.id, meta.as_ref());
            self.title_input = Default::default();
            self.activity = None;
            self.usage_stamps.clear();
            self.body = BodyIndex::default();
            self.search = None;
            self.hooks.clear();
            self.stubs.clear();
            self.resident.clear();
            events.sort_by_key(|(event, _)| event.seq);
            events.dedup_by(|(a, _), (b, _)| a.seq == b.seq && a.event == b.event);
        } else if let Some(seed) = seed {
            self.replay.rebase_meta(seed);
        }
        for (event, source) in &events {
            if let Some(activity) = crate::notify::Activity::from_event(event) {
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
        self.meta = meta;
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
        self.selected = false;
        self.codex_images = Mutex::default();
        self.search = None;
        self.hooks.clear();
        self.keep = 0..0;
        self.retain = 0..0;
        self.evict();
    }

    fn recent(&self) -> Range<usize> {
        let turns = &self.replay.session.turns;
        // Keep the streaming tail ready for the next delta even when the thread is in the sidebar.
        let count = if self.selected {
            RECENT_TURNS
        } else {
            usize::from(turns.last().is_some_and(|turn| turn.status.is_active()))
        };
        turns.len().saturating_sub(count)..turns.len()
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
                TurnItem::UserMessage { text } => crate::titles::from_prompt(text),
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
            self.stubs.insert(
                pos,
                TurnStub {
                    items: turn.items.len(),
                    title,
                    usage_limited,
                    reports,
                    hook_count: turn.items.iter().filter(|item| is_hook(item)).count(),
                    shell_calls: crate::subagents::external::Call::in_turn(turn).collect(),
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

    pub fn activity(&self) -> Option<crate::notify::Activity> {
        self.activity
    }

    pub fn shell_calls(&self) -> Vec<crate::subagents::external::Call> {
        self.replay.session.turns.iter().enumerate().flat_map(|(pos, turn)| {
            self.stubs.get(&pos).map_or_else(
                || crate::subagents::external::Call::in_turn(turn).collect(),
                |stub| stub.shell_calls.clone(),
            )
        }).collect()
    }

    /// Project the fields needed to list or reconnect a thread.
    pub fn title_input(&self) -> &crate::titles::Input {
        &self.title_input
    }

    pub fn summary(&self, supervisor: Option<&crate::agent::Supervisor>) -> Session {
        let (mut session, process_started_seq) = self.summary_raw();
        finish_summary(&self.base, &self.id, supervisor, &mut session, process_started_seq);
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
                    user_message_sends: Default::default(),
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
                .then(|| crate::tool_view::latest_activity_item(turn, 0..turn.items.len()))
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
                user_message_sends: Default::default(),
                tool_updates,
                event_ids,
                reported_usage: Vec::new(),
                item_times,
                checkpoint: None,
            });
        }
        (session, self.replay.process_started_seq)
    }

    pub fn thread_usage(&self) -> crate::usage_history::ThreadUsage {
        crate::usage_history::ThreadUsage::from_stamps(&self.replay.session, &self.usage_stamps, 0)
    }

    pub fn snapshot(
        &self,
        supervisor: Option<&crate::agent::Supervisor>,
    ) -> (Session, BTreeMap<usize, TurnStub>) {
        let (mut session, stubs, process_started_seq) = self.snapshot_raw();
        finish_live(supervisor, &self.id, &mut session, process_started_seq);
        (session, stubs)
    }

    /// A snapshot whose open turns still need `finish_live`.
    pub fn snapshot_raw(&self) -> (Session, BTreeMap<usize, TurnStub>, Option<u64>) {
        let mut session = self.replay.header();
        session.turns.clone_from(&self.replay.session.turns);
        finish_replay(&self.base, &self.id, &mut session, self.legacy_prompt_end(), |pos| {
            !self.stubs.contains_key(&pos)
        }, &mut self.codex_images.lock().unwrap_or_else(|e| e.into_inner()));
        (session, self.stubs.clone(), self.replay.process_started_seq)
    }

    /// Read a page from the existing index without changing the desktop's retained window.
    /// Returns the turn total and the sequence that `finish_live` needs.
    pub fn snapshot_page(&self, before: Option<u64>, limit: usize) -> Result<(Session, usize, Option<u64>), String> {
        self.page_of(&self.replay, &self.stubs.keys().copied().collect(), before, limit)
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
mod tests {
    use super::*;
    use crate::agent::{ApprovalKind, ApprovalRequest, ThreadId};
    use crate::subagents::Status;
    use std::io::Write;

    const ID: &str = "history";

    fn fixture() -> (tempfile::TempDir, PathBuf, History) {
        let home = tempfile::tempdir().unwrap();
        let path = log_path(home.path(), ID).unwrap();
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        File::create(&path).unwrap();
        let history = History::new(home.path(), ID);
        (home, path, history)
    }

    fn append(path: &Path, records: &[ThreadEvent]) {
        let mut file = fs::OpenOptions::new().append(true).open(path).unwrap();
        for event in records {
            serde_json::to_writer(&mut file, event).unwrap();
            writeln!(file).unwrap();
        }
    }

    fn events() -> Vec<ThreadEvent> {
        let item = |id: &str, kind: ItemKind, text: &str| AgentEvent::Item {
            turn_id: "native".into(),
            item_id: id.into(),
            phase: ItemPhase::Completed,
            kind,
            text: text.into(),
            exit_code: None,
            outcome: None,
        };
        let delta = |id: &str, stream, text: &str| AgentEvent::Delta {
            turn_id: "native".into(),
            item_id: id.into(),
            stream,
            text: text.into(),
        };
        let mut events = vec![
            AgentEvent::Started {
                native_session_id: "native".into(),
                model: "model".into(),
            },
            AgentEvent::Attachment {
                path: "old.png".into(),
            },
        ];
        for index in 0..12 {
            let turn_id = format!("turn-{index}");
            events.extend([
                AgentEvent::TurnStarted {
                    turn_id: turn_id.clone(),
                },
                item("prompt", ItemKind::UserMessage, &format!("prompt {index}")),
                delta("reason", DeltaStream::Reasoning, "first"),
                item(&format!("command-{index}"), ItemKind::Command, "echo test"),
                delta("reason", DeltaStream::Reasoning, "second"),
                item("reason", ItemKind::Reasoning, "firstsecond"),
                item("files", ItemKind::FileChange, "one.rs\ntwo.rs"),
                AgentEvent::Usage {
                    usage: TokenUsage {
                        input: index + 1,
                        ..Default::default()
                    },
                },
            ]);
            if index == 0 {
                events.push(AgentEvent::Subagent {
                    id: "child".into(),
                    title: None,
                    status: Status::Running,
                    summary: String::new(),
                    started: true,
                });
                events.push(AgentEvent::Approval {
                    request: ApprovalRequest {
                        id: "approve-command".into(),
                        item_id: Some("command-0".into()),
                        kind: ApprovalKind::Command {
                            command: "echo test".into(),
                            cwd: "/tmp".into(),
                        },
                        turn_id: turn_id.clone(),
                        detail: None, reason: None, diff: None,
                    },
                });
            }
            events.push(AgentEvent::TurnCompleted {
                turn_id,
                outcome: TurnOutcome::Completed,
            });
        }
        events.extend([
            AgentEvent::Subagent {
                id: "child".into(),
                title: Some("child ended".into()),
                status: Status::Completed,
                summary: "late result".into(),
                started: false,
            },
            AgentEvent::ApprovalResolved {
                approval_id: "approve-command".into(),
                decision: Some(ApprovalDecision::Decline),
            },
            AgentEvent::Delta {
                turn_id: "turn-0".into(),
                item_id: "command-0".into(),
                stream: DeltaStream::CommandOutput,
                text: "late output".into(),
            },
            AgentEvent::TurnReverted {
                before_turn_id: "turn-7".into(),
                native_session_id: Some("reverted".into()),
            },
            AgentEvent::TurnStarted {
                turn_id: "new".into(),
            },
            AgentEvent::Error {
                message: "fatal".into(),
                fatal: true,
            },
            AgentEvent::Exited { code: Some(1) },
        ]);
        events
            .into_iter()
            .enumerate()
            .map(|(i, event)| ThreadEvent {
                thread_id: ThreadId(ID.into()),
                seq: i as u64 + 1,
                at_ms: i as u64 + 1,
                event,
            })
            .collect()
    }

    #[test]
    fn large_journal_appends_without_reloading_or_losing_the_first_turn() {
        let (home, path, mut history) = fixture();
        let records = |seq: u64, event| ThreadEvent {
            thread_id: ThreadId(ID.into()), seq, at_ms: seq, event,
        };
        let first = records(1, AgentEvent::TurnStarted { turn_id: "first".into() });
        let mut padding = vec![first.clone()];
        let data = "x".repeat(crate::agent::ITEM_TEXT_MAX_BYTES);
        for seq in 2..=520 {
            padding.push(records(seq, AgentEvent::Delta {
                turn_id: "first".into(),
                item_id: "answer".into(),
                stream: DeltaStream::Message,
                text: data.clone(),
            }));
        }
        append(&path, &padding);
        assert!(fs::metadata(&path).unwrap().len() > 8 * 1024 * 1024);
        history.refresh().unwrap();
        history.set_window(0..1).unwrap();
        let identity = history.version.as_ref().unwrap().identity;
        let start = history.snapshot(None).0.turns[0].clone();

        for seq in 521..=524 {
            crate::events::append(home.path(), &records(seq, AgentEvent::Status {
                status: crate::agent::RunStatus::Running,
            })).unwrap();
            assert!(history.refresh().unwrap());
            assert_eq!(history.version.as_ref().unwrap().identity, identity);
            assert_eq!(history.snapshot(None).0.turns[0], start);
        }
        let stored = crate::events::load(home.path(), ID).unwrap();
        assert_eq!(stored.len(), 524);
        assert_eq!(stored[0], first);
    }

    #[test]
    fn archived_shell_calls_receive_late_output() {
        let (_home, path, mut history) = fixture();
        let records = [
            AgentEvent::TurnStarted { turn_id: "turn".into() },
            AgentEvent::Item {
                turn_id: "turn".into(), item_id: "shell".into(),
                phase: ItemPhase::Started, kind: ItemKind::CommandIn { cwd: "/project".into() },
                text: "codex exec 'one task'".into(), exit_code: None, outcome: None,
            },
            AgentEvent::TurnCompleted { turn_id: "turn".into(), outcome: TurnOutcome::Completed },
            AgentEvent::Delta {
                turn_id: "turn".into(), item_id: "shell".into(), stream: DeltaStream::CommandOutput,
                text: "thread id: 019d9ae1-9afe-7d92-8d3d-9d372536083a".into(),
            },
        ].into_iter().enumerate().map(|(i, event)| ThreadEvent {
            thread_id: ThreadId(ID.into()), seq: i as u64 + 1, at_ms: i as u64 + 1, event,
        }).collect::<Vec<_>>();
        append(&path, &records[..3]);
        history.refresh().unwrap();
        let before = history.shell_calls();
        assert!(history.stubs.contains_key(&0));
        assert_eq!(before.len(), 1);
        append(&path, &records[3..]);
        history.refresh().unwrap();
        let after = history.shell_calls();
        assert_eq!(after.len(), 1);
        assert_ne!(after, before);
        assert_eq!(expanded(&history, &path).turns.iter().flat_map(crate::subagents::external::Call::in_turn)
            .collect::<Vec<_>>(), after);
    }

    fn expanded(history: &History, path: &Path) -> Session {
        let (mut session, stubs) = history.snapshot(None);
        let mut file = File::open(path).unwrap();
        for pos in stubs.into_keys() {
            session.turns[pos] = history
                .body
                .restore(pos, &mut file, &session.turns[pos])
                .unwrap();
        }
        session
    }

    #[test]
    fn incremental_append_matches_full_replay_across_fixture_chunkings() {
        let actual: Vec<ThreadEvent> = include_str!("../../tests/fixtures/agy/progress.jsonl")
            .lines()
            .filter_map(|line| serde_json::from_str(line).ok())
            .collect();
        for (records, sizes) in [(events(), [1, 7, 29]), (actual, [53, 137, 431])] {
            for size in sizes {
                let (home, path, mut history) = fixture();
                for chunk in records.chunks(size) {
                    append(&path, chunk);
                    assert!(history.refresh().unwrap());
                    let expected = replay(home.path(), ID).unwrap();
                    assert_eq!(
                        expanded(&history, &path),
                        expected,
                        "chunk={size} seq={}",
                        chunk.last().unwrap().seq
                    );
                }
            }
        }
    }

    #[test]
    fn window_restores_subagent_after_untagged_output_on_evicted_turn() {
        let (home, path, mut history) = fixture();
        let error = |message: &str| AgentEvent::Error { message: message.into(), fatal: false };
        let subagent = |started| AgentEvent::Subagent {
            id: "child".into(),
            title: None,
            status: if started { Status::Running } else { Status::Completed },
            summary: String::new(),
            started,
        };
        let records: Vec<_> = [
            AgentEvent::TurnStarted { turn_id: "first".into() },
            error("one"),
            error("two"),
            error("three"),
            AgentEvent::TurnCompleted { turn_id: "first".into(), outcome: TurnOutcome::Completed },
            AgentEvent::Item {
                turn_id: String::new(),
                item_id: String::new(),
                phase: ItemPhase::Completed,
                kind: ItemKind::AgentMessage,
                text: "late output".into(),
                exit_code: None,
                outcome: None,
            },
            subagent(true),
            subagent(false),
        ]
        .into_iter()
        .enumerate()
        .map(|(index, event)| {
            let seq = index as u64 + 1;
            ThreadEvent { thread_id: ThreadId(ID.into()), seq, at_ms: seq, event }
        })
        .collect();

        append(&path, &records[..5]);
        history.refresh().unwrap();
        assert_eq!(history.stubs[&0].items, 3);
        append(&path, &records[5..]);
        history.refresh().unwrap();
        history.set_window(0..1).unwrap();

        let (restored, _) = history.snapshot(None);
        assert_eq!(restored, replay(home.path(), ID).unwrap());
        assert!(matches!(&restored.turns[0].items[4], TurnItem::ProviderSubagent(report)
            if report.status == Status::Completed));
    }

    #[test]
    fn window_reports_invalid_update_slots_and_rebuilds_on_next_read() {
        let (home, path, mut history) = fixture();
        append(&path, &events());
        history.refresh().unwrap();
        let mut file = File::open(path).unwrap();
        let len = file.metadata().unwrap().len();
        let records = read_records(&mut file, 0, len).unwrap();
        let (_, source) = records.events.last().unwrap();
        let keep = 0..1;
        let expected = replay(home.path(), ID).unwrap();

        for change in [
            Change::Subagent(usize::MAX),
            Change::Hook { slot: usize::MAX, started_at: None },
            Change::Reject(usize::MAX),
        ] {
            history.deselect();
            assert!(history.stubs.contains_key(&0));
            history.body.record(0, *source, change);
            assert_eq!(history.set_window(keep.clone()).unwrap_err(), "event log changed during history read");
            history.set_window(keep.clone()).unwrap();
            assert_eq!(history.snapshot(None).0.turns[0], expected.turns[0]);
        }
    }

    #[test]
    fn evicted_turn_restores_late_hooks_and_automatic_compaction() {
        let (home, path, mut history) = fixture();
        let hook = |phase, status, text: &str| AgentEvent::Item {
            turn_id: "startup".into(),
            item_id: "startup-hook".into(),
            phase,
            kind: ItemKind::Hook { event: "SessionStart".into(), label: "hook".into(), status, source: None, duration_ms: None },
            text: text.into(),
            exit_code: None,
            outcome: None,
        };
        let mut input = vec![
            AgentEvent::Attachment { path: "input.png".into() },
            hook(ItemPhase::Started, crate::agent::HookStatus::Running, ""),
            AgentEvent::Item {
                turn_id: "startup".into(),
                item_id: "startup-context".into(),
                phase: ItemPhase::Completed,
                kind: ItemKind::HookContext { event: "SessionStart".into() },
                text: "startup context".into(),
                exit_code: None,
                outcome: None,
            },
            AgentEvent::TurnStarted { turn_id: "first".into() },
            AgentEvent::TurnCompleted { turn_id: "first".into(), outcome: TurnOutcome::Completed },
            AgentEvent::CacheCompactionStarted,
            AgentEvent::AutoCompactionStarted { used_percent: 90.5, threshold_percent: 80 },
        ];
        for index in 0..RECENT_TURNS + 2 {
            let turn_id = format!("later-{index}");
            input.push(AgentEvent::TurnStarted { turn_id: turn_id.clone() });
            input.push(AgentEvent::TurnCompleted { turn_id, outcome: TurnOutcome::Completed });
        }
        input.push(hook(ItemPhase::Updated, crate::agent::HookStatus::Running, "late hook output"));
        input.push(AgentEvent::Exited { code: None });
        let records: Vec<_> = input.into_iter().enumerate().map(|(index, event)| {
            let seq = index as u64 + 1;
            ThreadEvent { thread_id: ThreadId(ID.into()), seq, at_ms: seq, event }
        }).collect();

        for record in &records {
            append(&path, std::slice::from_ref(record));
            history.refresh().unwrap();
        }
        let (visible, stubs) = history.snapshot(None);
        assert!(stubs.contains_key(&0));
        assert!(visible.turns[0].items.is_empty());
        let restored = expanded(&history, &path);
        assert_eq!(restored, replay(home.path(), ID).unwrap());
        let [
            TurnItem::Attachment { .. }, TurnItem::Hook(run), TurnItem::HookContext(context),
            TurnItem::Notice { .. }, TurnItem::Notice { text: auto_compaction },
        ] =
            restored.turns[0].items.as_slice() else { panic!("missing restored startup items") };
        assert_eq!(run.output, "late hook output");
        assert_eq!(run.status, crate::agent::HookStatus::Unknown);
        assert_eq!(context.text, "startup context");
        assert_eq!(auto_compaction, "自動圧縮を開始（使用率 90.5%・設定 80%）");
        assert_eq!(stubs[&0].hook_count, 2);
        assert_eq!(&*history.archived_hooks(true).unwrap()[&0], &restored.turns[0].items[1..3]);
    }

    #[test]
    fn hooks_of_evicted_turns_are_read_when_listed_and_reread_only_after_a_change() {
        let (_home, path, mut history) = fixture();
        let mut seq = 0;
        let mut write = |events: Vec<AgentEvent>| append(&path, &events.into_iter().map(|event| {
            seq += 1;
            ThreadEvent { thread_id: ThreadId(ID.into()), seq, at_ms: seq, event }
        }).collect::<Vec<_>>());
        let hook = |turn: usize, index: usize| AgentEvent::Item {
            turn_id: format!("turn-{turn}"), item_id: format!("hook-{index}"), phase: ItemPhase::Completed,
            kind: ItemKind::Hook {
                event: "PreToolUse".into(), label: "hook".into(), status: crate::agent::HookStatus::Succeeded,
                source: None, duration_ms: None,
            },
            text: format!("output {index}"), exit_code: Some(0), outcome: None,
        };
        for turn in 0..RECENT_TURNS + 3 {
            write(vec![AgentEvent::TurnStarted { turn_id: format!("turn-{turn}") }]);
            write((0..if turn == 0 { 1000 } else { 1 }).map(|index| hook(turn, index)).collect());
            write(vec![AgentEvent::TurnCompleted { turn_id: format!("turn-{turn}"), outcome: TurnOutcome::Completed }]);
        }
        history.refresh().unwrap();
        history.set_window(0..0).unwrap();
        assert_eq!(history.stubs[&0].hook_count, 1000);
        assert!(history.hooks.is_empty());

        let listed = history.archived_hooks(true).unwrap();
        assert_eq!(listed.len(), 3);
        let outputs: Vec<_> = listed[&0].iter().map(|item| match item {
            TurnItem::Hook(run) => run.output.clone(),
            _ => panic!("only hooks are listed"),
        }).collect();
        assert_eq!(outputs, (0..1000).map(|index| format!("output {index}")).collect::<Vec<_>>());

        // A late hook changes one old turn. The others keep the items already read.
        write(vec![hook(1, 1)]);
        history.refresh().unwrap();
        let again = history.archived_hooks(true).unwrap();
        assert!(Arc::ptr_eq(&listed[&0], &again[&0]));
        assert_eq!((listed[&1].len(), again[&1].len()), (1, 2));
        history.archived_hooks(false).unwrap();
        assert!(history.hooks.is_empty());
    }

    #[test]
    fn partial_append_truncate_and_rotate_rebuild_the_cursor() {
        let (home, path, mut history) = fixture();
        let records = events();
        append(&path, &records[..12]);
        assert!(history.refresh().unwrap());
        let mut file = fs::OpenOptions::new().append(true).open(&path).unwrap();
        serde_json::to_writer(&mut file, &records[12]).unwrap();
        assert!(!history.refresh().unwrap());
        writeln!(file).unwrap();
        drop(file);
        assert!(history.refresh().unwrap());
        assert_eq!(expanded(&history, &path), replay(home.path(), ID).unwrap());

        fs::write(&path, "").unwrap();
        append(&path, &records[15..18]);
        assert!(history.refresh().unwrap());
        assert_eq!(expanded(&history, &path), replay(home.path(), ID).unwrap());

        let rotated = path.with_extension("rotating");
        File::create(&rotated).unwrap();
        append(&rotated, &records[20..]);
        fs::rename(rotated, &path).unwrap();
        assert!(history.refresh().unwrap());
        assert_eq!(expanded(&history, &path), replay(home.path(), ID).unwrap());
    }

    #[test]
    fn pages_include_events_the_journal_index_has_not_read() {
        use crate::agent::{FakeAdapter, FakeRule, FakeScript, ProviderId, StartParams, Supervisor, TurnOutcome};

        let home = tempfile::tempdir().unwrap();
        let mut script = FakeScript::new("native");
        script.rules = (0..7).map(|index| {
            let turn_id = format!("turn-{index}");
            FakeRule { text: format!("prompt {index}"), events: vec![
                AgentEvent::TurnStarted { turn_id: turn_id.clone() },
                AgentEvent::TurnCompleted { turn_id, outcome: TurnOutcome::Completed },
            ] }
        }).collect();
        let supervisor = Supervisor::new(vec![std::sync::Arc::new(FakeAdapter::new(script))]);
        persist_supervised(home.path().to_owned(), &supervisor);
        let id = supervisor.start(&ProviderId("fake".into()), StartParams {
            project: None, side_session: false, account_profile: None, cwd: home.path().to_owned(),
            additional_folders: Vec::new(), model: None, permission_mode: crate::session::PermissionMode::Supervised,
            initial_prompt: None, resume_native_id: None, service_tier: None, fork_from_native_id: None,
            effort: None, location: Location::Native,
        }).unwrap();
        let settled = |count: usize| {
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            while replay(home.path(), &id.0).map_or(0, |session| {
                session.turns.iter().filter(|turn| turn.completed_at.is_some()).count()
            }) < count {
                assert!(std::time::Instant::now() < deadline);
                std::thread::sleep(Duration::from_millis(5));
            }
        };
        for index in 0..6 {
            supervisor.send(&id, &format!("prompt {index}")).unwrap();
            settled(index + 1);
        }
        let mut history = History::new(home.path(), &id.0);
        history.refresh().unwrap();
        let page = |history: &History| {
            let unread = unread_events(Some(&supervisor), &id.0, history.seq());
            history.snapshot_page_with(&unread, None, 2).unwrap()
        };
        let before = page(&history);
        supervisor.send(&id, "prompt 6").unwrap();
        settled(7);

        let (stale, total, _) = page(&history);
        assert_eq!(total, before.1 + 1);
        let mut fresh = History::new(home.path(), &id.0);
        fresh.refresh().unwrap();
        assert_eq!(stale.turns, page(&fresh).0.turns);
        supervisor.shutdown();
    }

    #[test]
    fn scroll_restores_only_requested_turns_and_eviction_preserves_usage_and_find() {
        let (home, path, mut history) = fixture();
        let records = events();
        let end = records
            .iter()
            .position(|event| matches!(event.event, AgentEvent::TurnReverted { .. }))
            .unwrap();
        append(&path, &records[..end - 3]);
        assert!(history.refresh().unwrap());
        let saved = replay(home.path(), ID).unwrap();
        assert!(history.resident.is_empty());
        assert_eq!(history.summary(None).usage.input, 78);

        history.set_window(0..3).unwrap();
        let (visible, stubs) = history.snapshot(None);
        assert_eq!(visible.turns[..3], saved.turns[..3]);
        assert_eq!(stubs.keys().copied().collect::<Vec<_>>(), [3, 4, 5, 6, 7]);
        let usage_before = visible
            .turns
            .iter()
            .map(|turn| (&turn.usage, &turn.reported_usage))
            .collect::<Vec<_>>();

        history.set_window_retaining(4..7, 0..3).unwrap();
        assert!(history.resident.contains(&0));
        assert!(!history.snapshot(None).1.contains_key(&0));
        history.set_window_retaining(4..7, 4..7).unwrap();
        let (visible_after, stubs) = history.snapshot(None);
        assert!(stubs.contains_key(&0));
        assert_eq!(visible_after.turns[4..7], saved.turns[4..7]);
        assert_eq!(visible_after.usage, visible.usage);
        assert_eq!(
            visible_after
                .turns
                .iter()
                .map(|turn| (&turn.usage, &turn.reported_usage))
                .collect::<Vec<_>>(),
            usage_before
        );
        let query = Query::parse("late output");
        assert!(history.search_archived(query.clone()).unwrap().is_empty());

        append(&path, &records[end - 3..end]);
        assert!(history.refresh().unwrap());
        assert_eq!(history.search_archived(query).unwrap()[0].turn, 0);
        assert_eq!(
            history.snapshot(None).1[&0].reports[0].status,
            Status::Completed
        );
        assert_eq!(expanded(&history, &path), replay(home.path(), ID).unwrap());
        history.deselect();
        assert!(history.resident.is_empty());
        assert_eq!(history.summary(None).usage, saved.usage);
    }
}
