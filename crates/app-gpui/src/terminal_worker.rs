use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::task::{Poll, Waker};
use std::time::{Duration, Instant};

use hisyocode_core::dlog;
use hisyocode_core::terminal::{
    ProjectTerminal, SearchOptions, TerminalColor, TerminalCursorShape, TerminalFlags,
    TerminalLink, TerminalMode, TerminalNamedColor,
};

use super::project_terminal::CitationDestination;

const PROJECT_TICK: Duration = Duration::from_millis(40);
const ACTIVE_PROJECT_TICK: Duration = Duration::from_millis(12);
const INPUT_POLL_DELAY: Duration = Duration::from_millis(2);
const PROJECT_FRAME_INTERVAL: Duration = Duration::from_nanos(16_666_667);
const SAVE_QUIET: Duration = Duration::from_secs(2);
const SAVE_MAX_DELAY: Duration = Duration::from_secs(10);

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Target {
    Panel(Option<String>, usize),
    Login(usize),
}

pub(super) struct Message {
    pub target: Target,
    pub event: Event,
}

pub(super) enum Event {
    Started(Started),
    StartFailed(String),
    Frame(Frame),
    Error(String),
    Closed(Result<(), String>),
    Exited(i32),
    Selection(Option<String>),
    Excerpt((CitationDestination, Result<String, String>)),
    /// 検索の現在位置と一致の数。`invalid` は正規表現が正しくないとき。
    Search { status: Option<(usize, usize)>, invalid: bool },
    Link(TerminalLink),
    LoginUrl(Option<String>),
}

pub(super) enum Started {
    Project(String, bool),
    GitLogin(String),
    Login {
        key: String,
        note: Option<String>,
        title: String,
    },
}

pub(super) enum Command {
    Draw,
    Key(Vec<u8>),
    Write(Vec<u8>),
    Paste(String),
    Layout {
        colors: (u32, u32),
        size: Option<(u16, u16, u16, u16)>,
    },
    Scroll(i32),
    Select(usize, usize, bool, bool),
    Copy,
    Cite(CitationDestination, String),
    Search(String, SearchOptions),
    SearchStep(bool),
    SearchClear,
    /// 押したときに開けるリンクの下線。`None` で消す。
    Hover(Option<(usize, usize)>),
    OpenLink(usize, usize),
    PersistProject { home: PathBuf, key: String },
    Poll,
    Close,
}

#[derive(Default)]
pub(crate) struct Wakeup(Mutex<WakeupState>);

#[derive(Default)]
struct WakeupState {
    posted: bool,
    closed: bool,
    waiter: Option<Waker>,
}

impl Wakeup {
    pub(crate) fn signal(&self, closed: bool) {
        let waiter = {
            let mut state = self.0.lock().unwrap();
            state.posted = true;
            state.closed |= closed;
            state.waiter.take()
        };
        if let Some(waiter) = waiter {
            waiter.wake();
        }
    }

    pub async fn wait(&self) -> bool {
        std::future::poll_fn(|cx| {
            let mut state = self.0.lock().unwrap();
            if state.closed {
                Poll::Ready(false)
            } else if std::mem::take(&mut state.posted) {
                Poll::Ready(true)
            } else {
                state.waiter = Some(cx.waker().clone());
                Poll::Pending
            }
        }).await
    }
}

pub(super) struct Workers {
    sender: Sender<Message>,
    pub events: Receiver<Message>,
    next_id: usize,
    wakeup: Arc<Wakeup>,
    pub event_driven: bool,
    saves: Arc<Mutex<()>>,
}

impl Default for Workers {
    fn default() -> Self {
        let (sender, events) = mpsc::channel();
        Self {
            sender,
            events,
            next_id: 0,
            wakeup: Arc::default(),
            event_driven: false,
            saves: Arc::default(),
        }
    }
}

impl Drop for Workers {
    fn drop(&mut self) {
        self.wakeup.signal(true);
    }
}

impl Workers {
    pub fn enable_wakeup(&mut self) -> Arc<Wakeup> {
        self.event_driven = true;
        self.wakeup.clone()
    }

    pub fn id(&mut self) -> usize {
        let id = self.next_id;
        self.next_id += 1;
        id
    }

    pub fn start(
        &self,
        target: Target,
        start: impl FnOnce() -> Result<(ProjectTerminal, Option<Started>), String> + Send + 'static,
    ) -> Result<Handle, String> {
        let (commands, receiver) = mpsc::channel();
        let canceled = Arc::new(AtomicBool::new(false));
        let worker = Worker {
            input: commands.clone(),
            output: self.sender.clone(),
            target,
            canceled: canceled.clone(),
            saves: self.saves.clone(),
            wakeup: self.wakeup.clone(),
        };
        std::thread::Builder::new()
            .name("hisyocode-terminal".into())
            .spawn(move || worker.run(receiver, start))
            .map_err(|error| error.to_string())?;
        Ok(Handle {
            commands,
            canceled,
            drawing: false,
        })
    }
}

pub(super) struct Handle {
    commands: Sender<Command>,
    canceled: Arc<AtomicBool>,
    drawing: bool,
}

impl Handle {
    pub fn send(&self, command: Command) {
        let _ = self.commands.send(command);
    }

    pub fn draw(&mut self) {
        if !self.drawing {
            self.drawing = self.commands.send(Command::Draw).is_ok();
        }
    }

    pub fn drew(&mut self) {
        self.drawing = false;
    }

    pub fn close(&self) {
        if !self.canceled.swap(true, Ordering::AcqRel) {
            self.send(Command::Close);
        }
    }
}

impl Drop for Handle {
    fn drop(&mut self) {
        self.close();
    }
}

struct Worker {
    input: Sender<Command>,
    output: Sender<Message>,
    target: Target,
    canceled: Arc<AtomicBool>,
    saves: Arc<Mutex<()>>,
    wakeup: Arc<Wakeup>,
}

impl Worker {
    fn post(&self, event: Event) {
        if self.output.send(Message {
            target: self.target.clone(),
            event,
        }).is_ok() {
            self.wakeup.signal(false);
        }
    }

    fn post_search(&self, terminal: &ProjectTerminal, posted: &mut Option<(Option<(usize, usize)>, bool)>, invalid: bool) {
        let status = terminal.search_status();
        // 正規表現の誤りは検索語を変えたときだけ伝える。出力が増えても同じ表示を送り直さない。
        if posted.is_some_and(|(old, was_invalid)| old == status && was_invalid == invalid) {
            return;
        }
        *posted = Some((status, invalid));
        self.post(Event::Search { status, invalid });
    }

    fn run(
        self,
        commands: Receiver<Command>,
        start: impl FnOnce() -> Result<(ProjectTerminal, Option<Started>), String>,
    ) {
        if self.canceled.load(Ordering::Acquire) {
            self.post(Event::Closed(Ok(())));
            return;
        }
        let launched = {
            let _span = dlog::slow("terminal.worker.start");
            start()
        };
        let (mut terminal, started) = match launched {
            Ok(launched) => launched,
            Err(error) => {
                self.post(Event::StartFailed(error));
                self.post(Event::Closed(Ok(())));
                return;
            }
        };
        let login = matches!(self.target, Target::Login(_));
        let mut watch_login = matches!(&started, Some(Started::Login { .. }));
        if let Some(started) = started {
            self.post(Event::Started(started));
        }

        let mut next_poll = terminal.running().then(|| Instant::now() + PROJECT_TICK);
        let mut next_frame = Instant::now();
        let mut active_ticks = 0u8;
        let mut view = View::default();
        let mut drawing = false;
        let mut project_save: Option<(PathBuf, String)> = None;
        let mut save_output: Option<(Instant, Instant)> = None;
        let saving_project = Arc::new(AtomicBool::new(false));
        let mut project_interacted = false;
        let mut url_dirty = login;
        let mut posted_url = None;
        let mut search = false;
        let mut posted_search = None;
        let mut search_invalid = false;
        while !self.canceled.load(Ordering::Acquire) {
            if next_poll.is_some_and(|deadline| Instant::now() >= deadline) {
                // A poll can generate PTY writes. Queue it behind input and resizes
                // already submitted, even when the previous operation ran long.
                let _ = self.input.send(Command::Poll);
                next_poll = None;
            }
            if std::mem::take(&mut url_dirty) {
                let url = terminal.latest_url();
                if posted_url != url {
                    posted_url = url.clone();
                    self.post(Event::LoginUrl(url));
                }
            }
            if drawing && Instant::now() >= next_frame {
                if let Some(frame) = view.draw(&terminal) {
                    drawing = false;
                    next_frame = Instant::now() + PROJECT_FRAME_INTERVAL;
                    self.post(Event::Frame(frame));
                }
            }
            let frame_due = (drawing && view.dirty).then_some(next_frame);
            let deadline = next_poll.into_iter().chain(frame_due).min();
            let received = match deadline {
                Some(deadline) => {
                    commands.recv_timeout(deadline.saturating_duration_since(Instant::now()))
                }
                None => commands.recv().map_err(|_| RecvTimeoutError::Disconnected),
            };
            let command = match received {
                Ok(command) => command,
                Err(RecvTimeoutError::Timeout) => continue,
                Err(RecvTimeoutError::Disconnected) => break,
            };
            if self.canceled.load(Ordering::Acquire) || matches!(command, Command::Close) {
                break;
            }
            match command {
                Command::Poll => {
                    let result = poll_terminal(&mut terminal);
                    let drained = matches!(result, Ok(false));
                    match result {
                        Ok(changed) => {
                            view.dirty |= changed;
                            url_dirty |= login && changed;
                            if changed {
                                active_ticks = 3;
                                if project_save.is_some() && project_interacted {
                                    let now = Instant::now();
                                    save_output.get_or_insert((now, now)).1 = now;
                                }
                            } else {
                                active_ticks = active_ticks.saturating_sub(1);
                            }
                        }
                        Err(error) => {
                            let _span = dlog::slow("terminal.worker.close");
                            terminal.finish_with_error(&error);
                            if login {
                                self.post(Event::Error(error));
                            }
                            url_dirty |= login;
                            view.dirty = true;
                        }
                    }
                    if let (Some((home, key)), Some((first, latest))) = (&project_save, save_output) {
                        if terminal.is_alt_screen() {
                            if !terminal.running() {
                                save_output = None;
                            }
                        } else if (latest.elapsed() >= SAVE_QUIET || first.elapsed() >= SAVE_MAX_DELAY)
                            && !saving_project.swap(true, Ordering::AcqRel)
                        {
                            let text = terminal.tail_text(600);
                            let (home, key) = (home.clone(), key.clone());
                            let (saves, canceled, saving) = (self.saves.clone(), self.canceled.clone(), saving_project.clone());
                            let spawned = std::thread::Builder::new()
                                .name("hisyocode-terminal-save".into())
                                .spawn(move || {
                                    let _span = dlog::slow("terminal.worker.project_save");
                                    let _save = saves.lock().unwrap_or_else(|error| error.into_inner());
                                    if !canceled.load(Ordering::Acquire) {
                                        if let Err(error) = hisyocode_core::terminal::save_project_scrollback(&home, &key, &text) {
                                            dlog::err("terminal.worker.project_save", &error);
                                        }
                                    }
                                    saving.store(false, Ordering::Release);
                                });
                            match spawned {
                                Ok(_) => save_output = None,
                                Err(error) => {
                                    dlog::err("terminal.worker.project_save", &error.to_string());
                                    saving_project.store(false, Ordering::Release);
                                    save_output = None;
                                }
                            }
                        }
                    }
                    if search {
                        self.post_search(&terminal, &mut posted_search, search_invalid);
                    }
                    if drained && terminal.running() {
                        match terminal.exit_code() {
                            Ok(Some(code)) => {
                                // 空の読み出しの後に書いて終了した分を、閉じる前に読み切る。
                                while matches!(poll_terminal(&mut terminal), Ok(true)) {
                                    view.dirty = true;
                                    url_dirty |= login;
                                    if project_save.is_some() && project_interacted {
                                        let now = Instant::now();
                                        save_output.get_or_insert((now, now)).1 = now;
                                    }
                                }
                                if !login || code != 0 {
                                    terminal.announce_exit(code);
                                    url_dirty |= login;
                                    view.dirty = true;
                                }
                                if let Err(error) = terminal.close() {
                                    self.post(Event::Error(error));
                                }
                                if std::mem::take(&mut watch_login) {
                                    self.post(Event::Exited(code));
                                }
                            }
                            Err(error) if std::mem::take(&mut watch_login) => {
                                self.post(Event::Error(error));
                            }
                            _ => {}
                        }
                    }
                    let tick = if active_ticks > 0 { ACTIVE_PROJECT_TICK } else { PROJECT_TICK };
                    next_poll = (terminal.running() || save_output.is_some())
                        .then(|| Instant::now() + tick);
                }
                Command::Draw => drawing = true,
                Command::Copy => {
                    let _span = dlog::slow("terminal.worker.selection");
                    self.post(Event::Selection(terminal.selection()));
                }
                Command::Cite(destination, fallback) => {
                    let _span = dlog::slow("terminal.worker.excerpt");
                    let result = match terminal.selection().filter(|selected| !selected.trim().is_empty()) {
                        Some(selected) => excerpt_selected(&selected),
                        None => excerpt_tail(&terminal.text(), &fallback),
                    };
                    self.post(Event::Excerpt((destination, result)));
                }
                Command::Search(query, options) => {
                    search_invalid = terminal.set_search(&query, options).is_err();
                    search = true;
                    view.dirty = true;
                    self.post_search(&terminal, &mut posted_search, search_invalid);
                }
                Command::SearchStep(forward) => {
                    terminal.step_search(forward);
                    view.dirty = true;
                    self.post_search(&terminal, &mut posted_search, search_invalid);
                }
                Command::SearchClear => {
                    terminal.clear_search();
                    search = false;
                    posted_search = None;
                    view.dirty = true;
                }
                Command::Hover(cell) => {
                    let spans = cell.and_then(|(row, col)| terminal.link_at(row, col)).map(|hit| hit.spans).unwrap_or_default();
                    if spans != view.link {
                        view.link = spans;
                        view.dirty = true;
                    }
                }
                Command::OpenLink(row, col) => {
                    if let Some(hit) = terminal.link_at(row, col) {
                        self.post(Event::Link(hit.link));
                    }
                }
                Command::PersistProject { home, key } => { project_save = Some((home, key)); }
                command => {
                    let _span = dlog::slow("terminal.worker.input");
                    let writes = matches!(command, Command::Key(_) | Command::Write(_) | Command::Paste(_));
                    let resets_view = writes && terminal.input_resets_view();
                    url_dirty |= login && matches!(command, Command::Layout { size: Some(_), .. });
                    match terminal_input(&mut terminal, command) {
                        Ok(()) => view.dirty |= !writes || resets_view,
                        Err(error) => self.post(Event::Error(error)),
                    }
                    if writes {
                        project_interacted |= project_save.is_some();
                        if terminal.running() {
                            let soon = Instant::now() + INPUT_POLL_DELAY;
                            next_poll = Some(next_poll.map_or(soon, |deadline| deadline.min(soon)));
                        }
                    }
                }
            }
        }

        let _span = dlog::slow("terminal.worker.close");
        if project_interacted {
            if let Some((home, key)) = &project_save {
                let _save = self.saves.lock().unwrap_or_else(|error| error.into_inner());
                if !terminal.is_alt_screen() {
                    if let Err(error) = hisyocode_core::terminal::save_project_scrollback(home, key, &terminal.text()) {
                        dlog::err("terminal.worker.project_save", &error);
                    }
                }
            }
        }
        self.post(Event::Closed(terminal.close()));
    }
}

pub(super) fn excerpt(text: &str, fallback: &str) -> Result<String, String> {
    let text = if text.trim().is_empty() {
        fallback
    } else {
        text
    };
    if text.trim().is_empty() {
        return Err("端末の出力がありません".into());
    }
    Ok(hisyocode_core::context_chips::terminal_excerpt(text, 240))
}

fn excerpt_tail(text: &str, fallback: &str) -> Result<String, String> {
    let text = text.trim_end();
    let truncated = text.chars().count() > 240;
    let mut tail: String = text.chars().rev().take(240).collect::<String>().chars().rev().collect();
    if truncated {
        if let Some(newline) = tail.find('\n') {
            if newline > 0 { tail.drain(..=newline); }
        }
    }
    excerpt(&tail, fallback)
}

fn excerpt_selected(text: &str) -> Result<String, String> {
    let cleaned: String = text.trim().chars().filter(|c| !c.is_control() || matches!(c, '\n' | '\t')).collect();
    if cleaned.trim().is_empty() { return Err("端末の出力がありません".into()); }
    let mut selected: String = cleaned.chars().take(8_000).collect();
    if cleaned.chars().count() > 8_000 { selected.push_str("\n…（後略）"); }
    Ok(format!("端末抜粋:\n{selected}"))
}

fn poll_terminal(terminal: &mut ProjectTerminal) -> Result<bool, String> {
    let _span = dlog::slow("terminal.worker.pty_ansi");
    terminal.poll_changed()
}

fn terminal_input(terminal: &mut ProjectTerminal, command: Command) -> Result<(), String> {
    match command {
        Command::Key(mut bytes) => {
            if terminal.application_cursor()
                && matches!(bytes.as_slice(), [27, b'[', b'A'..=b'D' | b'F' | b'H'])
            {
                bytes[1] = b'O';
            }
            terminal.write(&bytes)
        }
        Command::Write(bytes) => terminal.write(&bytes),
        Command::Paste(text) => terminal.paste(&text),
        Command::Layout { colors, size } => {
            terminal.set_default_colors(colors.0, colors.1);
            if let Some((cols, rows, width, height)) = size {
                terminal.resize(cols, rows, width, height)?;
            }
            Ok(())
        }
        Command::Scroll(lines) => {
            terminal.scroll(lines);
            Ok(())
        }
        Command::Select(row, col, right, extend) => {
            terminal.select(row, col, right, extend);
            Ok(())
        }
        _ => unreachable!("command does not apply to this terminal"),
    }
}

pub(super) enum Frame {
    Grid(GridPatch),
}

struct View {
    dirty: bool,
    grid: Grid,
    /// 下線を引くリンクの範囲（表示行・開始列・終了列）。
    link: Vec<(usize, usize, usize)>,
}

impl Default for View {
    fn default() -> Self {
        Self {
            dirty: true,
            grid: Grid::default(),
            link: Vec::new(),
        }
    }
}

impl View {
    fn draw(&mut self, terminal: &ProjectTerminal) -> Option<Frame> {
        if !std::mem::take(&mut self.dirty) {
            return None;
        }
        let _span = dlog::slow("terminal.worker.frame");
        self.grid.diff(terminal, &self.link).map(Frame::Grid)
    }
}

/// 検索の一致とリンクの印。
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Mark {
    None,
    Found,
    Current,
    Link,
}

#[derive(PartialEq, Eq)]
pub(super) struct Cell {
    pub text: char,
    pub marks: Option<Box<[char]>>,
    pub fg: u32,
    pub bg: u32,
    pub flags: TerminalFlags,
    pub selected: bool,
    pub mark: Mark,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct Cursor {
    pub row: i32,
    pub col: usize,
    pub shape: TerminalCursorShape,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct GridStyle {
    pub mouse: TerminalMode,
    pub cursor: Cursor,
    pub cursor_color: u32,
    pub background: u32,
}

#[derive(Default)]
pub(super) struct Grid {
    pub rows: Vec<Arc<[Cell]>>,
    pub style: Option<GridStyle>,
}

pub(super) struct GridPatch {
    row_count: usize,
    rows: Vec<(usize, Arc<[Cell]>)>,
    style: GridStyle,
}

impl Grid {
    pub fn apply(&mut self, patch: GridPatch) {
        self.rows.resize_with(patch.row_count, Arc::default);
        for (index, row) in patch.rows {
            self.rows[index] = row;
        }
        self.style = Some(patch.style);
    }

    fn diff(&mut self, terminal: &ProjectTerminal, link: &[(usize, usize, usize)]) -> Option<GridPatch> {
        let content = terminal.content();
        let cursor = content.cursor;
        let style = GridStyle {
            mouse: content.mode & (TerminalMode::MOUSE_MODE | TerminalMode::SGR_MOUSE | TerminalMode::UTF8_MOUSE),
            cursor: Cursor {
                row: cursor.point.line.0 + content.display_offset as i32,
                col: cursor.point.column.0,
                shape: cursor.shape,
            },
            cursor_color: terminal.color(TerminalColor::Named(TerminalNamedColor::Cursor)),
            background: terminal.color(TerminalColor::Named(TerminalNamedColor::Background)),
        };
        let offset = content.display_offset as i32;
        let mut found: std::collections::HashMap<i32, Vec<(usize, usize, bool)>> = std::collections::HashMap::new();
        for (line, start, end, current) in terminal.search_found() {
            if line + offset >= 0 {
                found.entry(line + offset).or_default().push((start, end, current));
            }
        }
        let mut rows = Vec::new();
        let (mut row_count, mut row) = (0, Vec::new());
        for cell in content.display_iter {
            if cell.point.column.0 == 0 && !row.is_empty() {
                self.diff_row(row_count, &mut row, &mut rows);
                row_count += 1;
            }
            let (mut fg, mut bg) = (terminal.color(cell.fg), terminal.color(cell.bg));
            if cell.flags.contains(TerminalFlags::INVERSE) {
                std::mem::swap(&mut fg, &mut bg);
            }
            row.push(Cell {
                text: cell.c,
                marks: cell.zerowidth().map(Box::from),
                fg,
                bg,
                flags: cell.flags,
                selected: content.selection.is_some_and(|selection| {
                    selection.contains_cell(&cell, cursor.point, cursor.shape)
                }),
                mark: {
                    let col = cell.point.column.0;
                    if link.iter().any(|&(line, start, end)| line == row_count && (start..end).contains(&col)) {
                        Mark::Link
                    } else {
                        found.get(&(row_count as i32))
                            .and_then(|hits| hits.iter().find(|&&(start, end, _)| (start..end).contains(&col)))
                            .map_or(Mark::None, |found| if found.2 { Mark::Current } else { Mark::Found })
                    }
                },
            });
        }
        if !row.is_empty() {
            self.diff_row(row_count, &mut row, &mut rows);
            row_count += 1;
        }
        if rows.is_empty() && row_count == self.rows.len() && self.style == Some(style) {
            return None;
        }
        let patch = GridPatch {
            row_count,
            rows,
            style,
        };
        self.rows.truncate(row_count);
        self.style = Some(style);
        Some(patch)
    }

    fn diff_row(
        &mut self,
        index: usize,
        cells: &mut Vec<Cell>,
        changed: &mut Vec<(usize, Arc<[Cell]>)>,
    ) {
        if self
            .rows
            .get(index)
            .is_some_and(|old| old.as_ref() == cells.as_slice())
        {
            cells.clear();
            return;
        }
        let cells: Arc<[Cell]> = std::mem::take(cells).into();
        if index == self.rows.len() {
            self.rows.push(cells.clone());
        } else {
            self.rows[index] = cells.clone();
        }
        changed.push((index, cells));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hisyocode_core::terminal::{MemoryShell, ShellIo};

    const WAIT: Duration = Duration::from_secs(5);

    fn destination() -> CitationDestination {
        CitationDestination { thread: None, remote: None, fresh: false, project: None }
    }

    #[test]
    fn cite_uses_selected_text_and_falls_back_to_recent_output() {
        let workers = Workers::default();
        let worker = workers.start(Target::Panel(None, 0), || {
            let shell = MemoryShell { incoming: b"first line\r\nselected phrase\r\nlast line".to_vec(), ..Default::default() };
            Ok((ProjectTerminal::new(Box::new(shell)), None))
        }).unwrap();
        worker.send(Command::Poll);
        worker.send(Command::Select(1, 0, false, false));
        worker.send(Command::Select(1, 14, true, true));
        worker.send(Command::Cite(destination(), String::new()));
        loop {
            if let Event::Excerpt((_, result)) = workers.events.recv_timeout(WAIT).unwrap().event {
                assert_eq!(result.unwrap(), "端末抜粋:\nselected phrase");
                break;
            }
        }
        worker.close();
        let _ = workers.events.recv_timeout(WAIT);
        let mut worker = workers.start(Target::Panel(None, 1), || {
            let shell = MemoryShell { incoming: b"first line\r\nselected phrase\r\nlast line".to_vec(), ..Default::default() };
            Ok((ProjectTerminal::new(Box::new(shell)), None))
        }).unwrap();
        worker.send(Command::Poll);
        worker.draw();
        loop { if matches!(workers.events.recv_timeout(WAIT).unwrap().event, Event::Frame(_)) { break; } }
        worker.send(Command::Cite(destination(), String::new()));
        loop {
            if let Event::Excerpt((_, result)) = workers.events.recv_timeout(WAIT).unwrap().event {
                let text = result.unwrap();
                assert!(text.contains("first line"));
                assert!(text.contains("last line"));
                break;
            }
        }
        worker.close();
    }

    #[test]
    fn cite_uses_recent_tail_and_keeps_long_selection_intact() {
        let output = format!("old-start\r\n{}", "z".repeat(300));
        let workers = Workers::default();
        let mut worker = workers.start(Target::Panel(None, 2), move || {
            let shell = MemoryShell { incoming: output.into_bytes(), ..Default::default() };
            Ok((ProjectTerminal::new(Box::new(shell)), None))
        }).unwrap();
        worker.send(Command::Poll);
        worker.draw();
        loop { if matches!(workers.events.recv_timeout(WAIT).unwrap().event, Event::Frame(_)) { break; } }
        worker.send(Command::Cite(destination(), String::new()));
        loop {
            if let Event::Excerpt((_, result)) = workers.events.recv_timeout(WAIT).unwrap().event {
                let text = result.unwrap();
                assert!(!text.contains("old-start"));
                assert!(text.contains(&"z".repeat(200)));
                break;
            }
        }
        worker.close();
        let _ = workers.events.recv_timeout(WAIT);

        let selected = "x".repeat(300);
        let output = format!("old-start\r\n{selected}");
        let workers = Workers::default();
        let mut worker = workers.start(Target::Panel(None, 3), move || {
            let shell = MemoryShell { incoming: output.into_bytes(), ..Default::default() };
            Ok((ProjectTerminal::new(Box::new(shell)), None))
        }).unwrap();
        worker.send(Command::Poll);
        worker.draw();
        loop { if matches!(workers.events.recv_timeout(WAIT).unwrap().event, Event::Frame(_)) { break; } }
        worker.send(Command::Select(1, 0, false, false));
        worker.send(Command::Select(4, 59, true, true));
        worker.send(Command::Cite(destination(), String::new()));
        loop {
            if let Event::Excerpt((_, result)) = workers.events.recv_timeout(WAIT).unwrap().event {
                let text = result.unwrap();
                assert!(!text.contains("old-start"));
                assert!(text.contains(&selected));
                break;
            }
        }
        worker.close();
    }

    #[test]
    fn project_worker_persists_output_on_close_for_next_terminal_restore() {
        let home = tempfile::tempdir().unwrap();
        let workers = Workers::default();
        let mut worker = workers.start(Target::Panel(Some("project-key".into()), 0), || {
            let shell = MemoryShell { incoming: b"restored output".to_vec(), ..Default::default() };
            Ok((ProjectTerminal::new(Box::new(shell)), None))
        }).unwrap();
        worker.send(Command::PersistProject { home: home.path().into(), key: "project-key".into() });
        worker.send(Command::Write(b"run\r".to_vec()));
        worker.send(Command::Poll);
        worker.draw();
        loop {
            if matches!(workers.events.recv_timeout(WAIT).unwrap().event, Event::Frame(_)) { break; }
        }
        worker.close();
        assert!(matches!(workers.events.recv_timeout(WAIT).unwrap().event, Event::Closed(Ok(()))));
        let saved = hisyocode_core::terminal::load_project_scrollback(home.path(), "project-key").unwrap();
        let mut terminal = ProjectTerminal::new(Box::new(MemoryShell::default()));
        terminal.restore_scrollback(&saved);
        assert!(terminal.text().contains("restored output"));
    }

    #[test]
    fn prompt_without_user_input_keeps_previous_scrollback_unchanged() {
        let home = tempfile::tempdir().unwrap();
        hisyocode_core::terminal::save_project_scrollback(home.path(), "project-key", "--- 前回の出力 ---\nprompt$ ").unwrap();
        let original = hisyocode_core::terminal::load_project_scrollback(home.path(), "project-key").unwrap();
        let workers = Workers::default();
        let mut worker = workers.start(Target::Panel(Some("project-key".into()), 0), || {
            let shell = MemoryShell { incoming: b"prompt$ ".to_vec(), ..Default::default() };
            Ok((ProjectTerminal::new(Box::new(shell)), None))
        }).unwrap();
        worker.send(Command::PersistProject { home: home.path().into(), key: "project-key".into() });
        worker.send(Command::Poll);
        worker.draw();
        loop { if matches!(workers.events.recv_timeout(WAIT).unwrap().event, Event::Frame(_)) { break; } }
        worker.close();
        let _ = workers.events.recv_timeout(WAIT);
        assert_eq!(hisyocode_core::terminal::load_project_scrollback(home.path(), "project-key").as_deref(), Some(original.as_str()));
    }

    #[test]
    fn alt_screen_output_does_not_replace_project_scrollback() {
        let home = tempfile::tempdir().unwrap();
        hisyocode_core::terminal::save_project_scrollback(home.path(), "project-key", "previous output").unwrap();
        let workers = Workers::default();
        let mut worker = workers.start(Target::Panel(Some("project-key".into()), 0), || {
            let shell = MemoryShell { incoming: b"\x1b[?1049hfull screen".to_vec(), ..Default::default() };
            Ok((ProjectTerminal::new(Box::new(shell)), None))
        }).unwrap();
        worker.send(Command::PersistProject { home: home.path().into(), key: "project-key".into() });
        worker.send(Command::Write(b"input\r".to_vec()));
        worker.send(Command::Poll);
        worker.draw();
        loop { if matches!(workers.events.recv_timeout(WAIT).unwrap().event, Event::Frame(_)) { break; } }
        worker.close();
        let _ = workers.events.recv_timeout(WAIT);
        assert_eq!(hisyocode_core::terminal::load_project_scrollback(home.path(), "project-key").as_deref(), Some("previous output"));
    }

    #[test]
    fn exited_project_shell_releases_the_pty_and_keeps_its_last_output() {
        struct ExitedShell {
            output: Vec<u8>,
            closed: Sender<()>,
        }
        impl ShellIo for ExitedShell {
            fn write(&mut self, _: &[u8]) -> Result<(), String> { Ok(()) }
            fn read(&mut self) -> Result<Vec<u8>, String> { Ok(std::mem::take(&mut self.output)) }
            fn exit_code(&mut self) -> Result<Option<i32>, String> { Ok(Some(0)) }
            fn close(&mut self) -> Result<(), String> {
                self.closed.send(()).unwrap();
                Ok(())
            }
        }
        let (closed, released) = mpsc::channel();
        let workers = Workers::default();
        let mut worker = workers.start(Target::Panel(None, 0), move || {
            let shell = Box::new(ExitedShell { output: b"finished".to_vec(), closed });
            Ok((ProjectTerminal::new(shell), None))
        }).unwrap();
        released.recv_timeout(WAIT).unwrap();
        worker.draw();
        let message = workers.events.recv_timeout(WAIT).unwrap();
        let Event::Frame(Frame::Grid(patch)) = message.event else { panic!("missing final grid") };
        let mut grid = Grid::default();
        grid.apply(patch);
        assert_eq!(grid.rows[0].iter().take(8).map(|cell| cell.text).collect::<String>(), "finished");
        worker.close();
        assert!(matches!(workers.events.recv_timeout(WAIT).unwrap().event, Event::Closed(Ok(()))));
    }

    #[test]
    fn search_and_link_commands_report_back_from_the_worker() {
        let workers = Workers::default();
        let worker = workers.start(Target::Panel(None, 0), || {
            let shell = MemoryShell { incoming: b"see Needle at https://example.com/x now\r\n".to_vec(), ..Default::default() };
            Ok((ProjectTerminal::new(Box::new(shell)), None))
        }).unwrap();
        worker.send(Command::Search("needle".into(), SearchOptions::default()));
        loop {
            let message = workers.events.recv_timeout(WAIT).unwrap();
            if matches!(message.event, Event::Search { status: Some((1, 1)), invalid: false }) {
                break;
            }
        }
        worker.send(Command::OpenLink(0, 20));
        loop {
            let message = workers.events.recv_timeout(WAIT).unwrap();
            if let Event::Link(link) = message.event {
                assert_eq!(link, TerminalLink::Url("https://example.com/x".into()));
                break;
            }
        }
        worker.send(Command::Search("(".into(), SearchOptions { regex: true, case_sensitive: false }));
        loop {
            let message = workers.events.recv_timeout(WAIT).unwrap();
            if matches!(message.event, Event::Search { invalid: true, .. }) {
                break;
            }
        }
    }

    #[test]
    fn resize_pty_replies_keys_and_bracketed_paste_are_ordered() {
        #[derive(Debug, PartialEq, Eq)]
        enum Io {
            Resize(u16, u16),
            Write(Vec<u8>),
        }

        struct Spy {
            ops: Sender<Io>,
            incoming: Vec<u8>,
            unblock: Receiver<()>,
        }

        impl ShellIo for Spy {
            fn resize(&mut self, cols: u16, rows: u16) -> Result<(), String> {
                self.ops.send(Io::Resize(cols, rows)).unwrap();
                Ok(())
            }

            fn read(&mut self) -> Result<Vec<u8>, String> {
                Ok(std::mem::take(&mut self.incoming))
            }

            fn write(&mut self, bytes: &[u8]) -> Result<(), String> {
                self.ops.send(Io::Write(bytes.to_vec())).unwrap();
                if bytes == b"first" {
                    self.unblock.recv_timeout(WAIT).unwrap();
                }
                Ok(())
            }

            fn close(&mut self) -> Result<(), String> {
                Ok(())
            }
        }

        let (ops, observed) = mpsc::channel();
        let (release, unblock) = mpsc::channel();
        let (start, starting) = mpsc::channel();
        let workers = Workers::default();
        let worker = workers
            .start(Target::Panel(Some("pty".into()), 0), move || {
                starting.recv_timeout(WAIT).unwrap();
                let shell = Spy {
                    ops,
                    incoming: b"\x1b[?1h\x1b[?2004h\x1b[14t\x1b[18t".to_vec(),
                    unblock,
                };
                Ok((
                    ProjectTerminal::new(Box::new(shell)),
                    None,
                ))
            })
            .unwrap();

        worker.send(Command::Write(b"first".to_vec()));
        worker.send(Command::Layout {
            colors: (0xffffff, 0),
            size: Some((70, 12, 7, 18)),
        });
        start.send(()).unwrap();
        assert_eq!(
            observed.recv_timeout(WAIT).unwrap(),
            Io::Write(b"first".to_vec())
        );
        assert_eq!(
            observed.recv_timeout(PROJECT_TICK * 2),
            Err(RecvTimeoutError::Timeout)
        );
        release.send(()).unwrap();
        for expected in [
            Io::Resize(70, 12),
            Io::Write(b"\x1b[4;216;490t".to_vec()),
            Io::Write(b"\x1b[8;12;70t".to_vec()),
        ] {
            assert_eq!(observed.recv_timeout(WAIT).unwrap(), expected);
        }

        worker.send(Command::Key(b"\x1b[D".to_vec()));
        worker.send(Command::Paste("一\n\x1b二\x03".into()));
        worker.send(Command::Write(b"\r".to_vec()));
        for expected in [
            Io::Write(b"\x1bOD".to_vec()),
            Io::Write("\x1b[200~一\n二\x1b[201~".as_bytes().to_vec()),
            Io::Write(b"\r".to_vec()),
        ] {
            assert_eq!(observed.recv_timeout(WAIT).unwrap(), expected);
        }
    }

    #[test]
    fn closing_during_an_input_drops_queued_input_and_waits_off_the_caller() {
        struct BlockedShell {
            entered: Sender<()>,
            release: Receiver<()>,
            closed: Sender<std::thread::ThreadId>,
        }

        impl ShellIo for BlockedShell {
            fn read(&mut self) -> Result<Vec<u8>, String> {
                Ok(Vec::new())
            }

            fn write(&mut self, bytes: &[u8]) -> Result<(), String> {
                assert_eq!(bytes, b"first");
                self.entered.send(()).unwrap();
                self.release.recv_timeout(WAIT).unwrap();
                Ok(())
            }

            fn close(&mut self) -> Result<(), String> {
                self.closed.send(std::thread::current().id()).unwrap();
                Ok(())
            }
        }

        let (entered, writing) = mpsc::channel();
        let (release, unblock) = mpsc::channel();
        let (closed, done) = mpsc::channel();
        let workers = Workers::default();
        let worker = workers
            .start(Target::Panel(Some("pty".into()), 1), move || {
                let shell = BlockedShell {
                    entered,
                    release: unblock,
                    closed,
                };
                Ok((
                    ProjectTerminal::new(Box::new(shell)),
                    None,
                ))
            })
            .unwrap();
        worker.send(Command::Write(b"first".to_vec()));
        writing.recv_timeout(WAIT).unwrap();
        worker.send(Command::Write(b"discarded".to_vec()));
        worker.close();
        release.send(()).unwrap();
        assert_ne!(
            done.recv_timeout(WAIT).unwrap(),
            std::thread::current().id()
        );
        assert!(matches!(
            workers.events.recv_timeout(WAIT).unwrap().event,
            Event::Closed(Ok(()))
        ));
    }

    #[test]
    fn grid_only_replaces_changed_rows_and_keeps_scrollback_selection() {
        let mut terminal = ProjectTerminal::new(Box::new(MemoryShell {
            incoming: b"one\r\ntwo\r\nthree".to_vec(),
            ..MemoryShell::default()
        }));
        let mut base = Grid::default();
        let mut visible = Grid::default();
        visible.apply(base.diff(&terminal, &[]).unwrap());
        let before = visible.rows.clone();

        assert!(terminal.poll_changed().unwrap());
        let patch = base.diff(&terminal, &[]).unwrap();
        assert_eq!(
            patch.rows.iter().map(|(row, _)| *row).collect::<Vec<_>>(),
            vec![0, 1, 2]
        );
        visible.apply(patch);
        assert!(Arc::ptr_eq(&before[3], &visible.rows[3]));
        assert_eq!(visible.rows[1][0].text, 't');
        assert!(base.diff(&terminal, &[]).is_none());

        terminal.resize(80, 2, 7, 18).unwrap();
        terminal.scroll(1);
        terminal.select(0, 0, false, false);
        terminal.select(0, 2, true, true);
        visible.apply(base.diff(&terminal, &[]).unwrap());
        assert_eq!(terminal.selection().as_deref(), Some("one"));
        assert_eq!(visible.rows.len(), 2);
        assert!(visible.rows[0][0].selected);
    }

    #[test]
    fn login_detects_url_without_a_draw_request_and_uses_grid_selection() {
        let workers = Workers::default();
        let mut worker = workers.start(Target::Login(0), || {
            let shell = MemoryShell {
                incoming: b"open https://example.test/oauth?code=abc\r\n".to_vec(),
                ..MemoryShell::default()
            };
            Ok((ProjectTerminal::new(Box::new(shell)), None))
        }).unwrap();

        let message = workers.events.recv_timeout(WAIT).unwrap();
        assert_eq!(message.target, Target::Login(0));
        assert!(matches!(message.event, Event::LoginUrl(Some(url)) if url == "https://example.test/oauth?code=abc"));
        worker.draw();
        let message = workers.events.recv_timeout(WAIT).unwrap();
        assert!(matches!(message.event, Event::Frame(Frame::Grid(_))));
        worker.send(Command::Select(0, 0, false, false));
        worker.send(Command::Select(0, 3, true, true));
        worker.send(Command::Copy);
        let message = workers.events.recv_timeout(WAIT).unwrap();
        assert!(matches!(message.event, Event::Selection(Some(text)) if text == "open"));
    }
}
