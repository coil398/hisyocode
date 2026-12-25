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
pub(in crate::root) enum Target {
    Panel(Option<String>, usize),
    Login(usize),
}

pub(in crate::root) struct Message {
    pub target: Target,
    pub event: Event,
}

pub(in crate::root) enum Event {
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

pub(in crate::root) enum Started {
    Project(String, bool),
    GitLogin(String),
    Login {
        key: String,
        note: Option<String>,
        title: String,
    },
}

pub(in crate::root) enum Command {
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

pub(in crate::root) struct Workers {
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

pub(in crate::root) struct Handle {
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

pub(in crate::root) fn excerpt(text: &str, fallback: &str) -> Result<String, String> {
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

pub(in crate::root) enum Frame {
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
pub(in crate::root) enum Mark {
    None,
    Found,
    Current,
    Link,
}

#[derive(PartialEq, Eq)]
pub(in crate::root) struct Cell {
    pub text: char,
    pub marks: Option<Box<[char]>>,
    pub fg: u32,
    pub bg: u32,
    pub flags: TerminalFlags,
    pub selected: bool,
    pub mark: Mark,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(in crate::root) struct Cursor {
    pub row: i32,
    pub col: usize,
    pub shape: TerminalCursorShape,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(in crate::root) struct GridStyle {
    pub mouse: TerminalMode,
    pub cursor: Cursor,
    pub cursor_color: u32,
    pub background: u32,
}

#[derive(Default)]
pub(in crate::root) struct Grid {
    pub rows: Vec<Arc<[Cell]>>,
    pub style: Option<GridStyle>,
}

pub(in crate::root) struct GridPatch {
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
mod tests;
