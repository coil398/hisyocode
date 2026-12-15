use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, Sender};
use std::time::{Duration, Instant};

use alacritty_terminal::event::{Event, EventListener, WindowSize};
use alacritty_terminal::grid::{Dimensions, Scroll};
use alacritty_terminal::index::{Column, Line, Point, Side};
use alacritty_terminal::selection::{Selection, SelectionType};
use alacritty_terminal::term::{
    viewport_to_point, Config, Osc52, RenderableContent, TermMode, MIN_COLUMNS, MIN_SCREEN_LINES,
};
use alacritty_terminal::vte::ansi::{Color, NamedColor, Processor, Rgb};
use alacritty_terminal::Term;

use crate::agent::location::{location_cwd, unc_linux, HostOs, Location};

use super::links::{separator as is_url_separator, starts_url};
use super::{
    find_last_url, find_link, list_shells_on, render::palette, ShellChoice, ShellIo, TerminalFlags, TerminalLink, MAX_LINES,
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProjectDirectory {
    pub cwd: PathBuf,
    pub location: Location,
}

impl ProjectDirectory {
    pub fn with_default_location(cwd: &Path, default: Location) -> Result<Self, String> {
        let location = unc_linux(&cwd.to_string_lossy()).map_or(default, |(distro, _)| Location::Wsl { distro });
        Self::new(cwd, location)
    }

    pub fn new(cwd: &Path, location: Location) -> Result<Self, String> {
        let raw = cwd.to_string_lossy();
        if raw.is_empty() {
            return Err("フォルダを選んでください".into());
        }
        let location = match location {
            Location::Native => {
                unc_linux(&raw).map_or(Location::Native, |(distro, _)| Location::Wsl { distro })
            }
            location => location,
        };
        let cwd = match &location {
            Location::Native => cwd.components().collect(),
            Location::Wsl { .. } => location_cwd(&raw, &location, HostOs::Windows)
                .map(PathBuf::from)
                .map_err(|err| err.to_string())?,
        };
        Ok(Self { cwd, location })
    }

    pub fn key(&self) -> String {
        match &self.location {
            Location::Native => format!("native:{}", self.cwd.display()),
            Location::Wsl { distro } => {
                format!("wsl:{}:{}", distro.to_ascii_lowercase(), self.cwd.display())
            }
        }
    }

    /// このフォルダで開けるシェル。WSL のフォルダはそのディストリビューションの一つだけ。
    pub fn shells(&self) -> Result<Vec<ShellChoice>, String> {
        let host = HostOs::current();
        if let Location::Wsl { distro } = &self.location {
            if host == HostOs::Windows {
                return Ok(list_shells_on(host, std::slice::from_ref(distro))
                    .into_iter()
                    .filter(|choice| choice.location == self.location)
                    .collect());
            }
            let local = std::env::var("WSL_DISTRO_NAME").unwrap_or_default();
            if !local.eq_ignore_ascii_case(distro) {
                return Err(format!("この PC から WSL の {distro} を開けません"));
            }
        }
        Ok(list_shells_on(host, &[]))
    }

    pub fn shell(&self) -> Result<ShellChoice, String> {
        self.shell_with(None)
    }

    /// `preferred` の id があればそのシェル、なければ先頭のシェル。
    pub fn shell_with(&self, preferred: Option<&str>) -> Result<ShellChoice, String> {
        let mut choices = self.shells()?;
        let index = preferred.and_then(|id| choices.iter().position(|choice| choice.id == id)).unwrap_or(0);
        if index >= choices.len() {
            return Err(if matches!(self.location, Location::Wsl { .. }) { "WSL のシェルがありません" } else { "シェルがありません" }.into());
        }
        Ok(choices.swap_remove(index))
    }
}

struct TerminalEvents(Sender<Event>);

impl EventListener for TerminalEvents {
    fn send_event(&self, event: Event) {
        if matches!(event, Event::PtyWrite(_) | Event::ColorRequest(..) | Event::TextAreaSizeRequest(_)) {
            let _ = self.0.send(event);
        }
    }
}

/// 出力が流れ続けるあいだ、検索の一致を数え直す間隔。
const SEARCH_INTERVAL: Duration = Duration::from_millis(200);

#[derive(Clone, Copy)]
struct GridSize(WindowSize);

impl Dimensions for GridSize {
    fn total_lines(&self) -> usize {
        self.screen_lines()
    }

    fn screen_lines(&self) -> usize {
        usize::from(self.0.num_lines)
    }

    fn columns(&self) -> usize {
        usize::from(self.0.num_cols)
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SearchOptions {
    pub regex: bool,
    pub case_sensitive: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Found {
    line: i32,
    start: usize,
    end: usize,
}

struct Search {
    query: String,
    options: SearchOptions,
    found: Vec<Found>,
    current: usize,
}

/// 押したところにある URL かパスと、画面で下線を引く範囲（表示行・開始列・終了列）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LinkHit {
    pub link: TerminalLink,
    pub spans: Vec<(usize, usize, usize)>,
}

/// An interactive terminal tab backed by the application's PTY transport.
pub struct ProjectTerminal {
    term: Term<TerminalEvents>,
    parser: Processor,
    events: Receiver<Event>,
    size: GridSize,
    foreground: u32,
    background: u32,
    search: Option<Search>,
    /// 出力が増えたあと、一致を数え直していない。
    search_stale: bool,
    searched_at: Instant,
    io: Option<Box<dyn ShellIo + Send>>,
}

impl ProjectTerminal {
    pub fn new(io: Box<dyn ShellIo + Send>) -> Self {
        Self::with_io(Some(io))
    }

    pub fn from_output(bytes: &[u8]) -> Self {
        let mut terminal = Self::with_io(None);
        let mut start = 0;
        for (index, &byte) in bytes.iter().enumerate() {
            if byte == b'\n' && (index == 0 || bytes[index - 1] != b'\r') {
                terminal.parser.advance(&mut terminal.term, &bytes[start..index]);
                terminal.parser.advance(&mut terminal.term, b"\r");
                start = index;
            }
        }
        terminal.parser.advance(&mut terminal.term, &bytes[start..]);
        terminal.parser.stop_sync(&mut terminal.term);
        terminal.promote_conpty_url_wraps();
        terminal
    }

    fn with_io(io: Option<Box<dyn ShellIo + Send>>) -> Self {
        let (sender, events) = mpsc::channel();
        let size = GridSize(WindowSize {
            num_cols: 80,
            num_lines: 24,
            cell_width: 0,
            cell_height: 0,
        });
        let term = Term::new(
            Config {
                scrolling_history: MAX_LINES,
                osc52: Osc52::Disabled,
                ..Config::default()
            },
            &size,
            TerminalEvents(sender),
        );
        Self {
            term,
            parser: Processor::new(),
            events,
            size,
            foreground: 0xd4d4d4,
            background: 0x151515,
            search: None,
            search_stale: false,
            searched_at: Instant::now(),
            io,
        }
    }

    pub fn content(&self) -> RenderableContent<'_> {
        self.term.renderable_content()
    }

    pub fn set_default_colors(&mut self, foreground: u32, background: u32) {
        self.foreground = foreground;
        self.background = background;
    }

    pub fn color(&self, color: Color) -> u32 {
        match color {
            Color::Spec(rgb) => u32::from_be_bytes([0, rgb.r, rgb.g, rgb.b]),
            Color::Indexed(index) => self.indexed_color(usize::from(index)),
            Color::Named(name) => self.indexed_color(name as usize),
        }
    }

    fn indexed_color(&self, index: usize) -> u32 {
        if let Some(rgb) = self.term.colors()[index] {
            return self.color(Color::Spec(rgb));
        }
        match index {
            0..=255 => palette(index as u16),
            index if index == NamedColor::Background as usize => self.background,
            _ => self.foreground,
        }
    }

    pub fn application_cursor(&self) -> bool {
        self.term.mode().contains(TermMode::APP_CURSOR)
    }

    pub fn resize(&mut self, cols: u16, rows: u16, cell_width: u16, cell_height: u16) -> Result<(), String> {
        let cols = cols.max(MIN_COLUMNS as u16);
        let rows = rows.max(MIN_SCREEN_LINES as u16);
        let size = GridSize(WindowSize {
            num_cols: cols,
            num_lines: rows,
            cell_width,
            cell_height,
        });
        if (cols, rows) != (self.size.0.num_cols, self.size.0.num_lines) {
            if let Some(io) = &mut self.io {
                io.resize(cols, rows)?;
            }
            self.term.resize(size);
        }
        self.size = size;
        Ok(())
    }

    pub fn poll_changed(&mut self) -> Result<bool, String> {
        let Some(io) = &mut self.io else {
            return Ok(false);
        };
        let mut read = 0;
        while read < super::MAX_POLL_BYTES {
            let bytes = io.read()?;
            if bytes.is_empty() {
                break;
            }
            read += bytes.len();
            self.parser.advance(&mut self.term, &bytes);
        }
        let mut changed = read > 0;
        if changed {
            self.promote_conpty_url_wraps();
            if self.search.is_some() {
                self.search_stale = true;
            }
        }
        if self.search_stale && self.searched_at.elapsed() >= SEARCH_INTERVAL {
            self.refresh_search();
            changed = true;
        }
        if self.parser.sync_timeout().sync_timeout().is_some_and(|until| until <= Instant::now()) {
            self.parser.stop_sync(&mut self.term);
            changed = true;
        }
        while let Ok(event) = self.events.try_recv() {
            let reply = match event {
                Event::PtyWrite(reply) => reply,
                Event::ColorRequest(index, format) => {
                    let [_, r, g, b] = self.indexed_color(index).to_be_bytes();
                    format(Rgb { r, g, b })
                }
                Event::TextAreaSizeRequest(format) => format(self.size.0),
                _ => continue,
            };
            if let Some(io) = &mut self.io {
                io.write(reply.as_bytes())?;
            }
        }
        Ok(changed)
    }

    pub fn write(&mut self, bytes: &[u8]) -> Result<(), String> {
        if let Some(io) = &mut self.io {
            io.write(bytes)?;
            self.term.scroll_display(Scroll::Bottom);
            self.term.selection = None;
        }
        Ok(())
    }

    /// Whether a successful write will clear the visible selection or return to the live output.
    pub fn input_resets_view(&self) -> bool {
        self.running() && (self.term.grid().display_offset() != 0 || self.term.selection.is_some())
    }

    pub fn paste(&mut self, text: &str) -> Result<(), String> {
        if self.term.mode().contains(TermMode::BRACKETED_PASTE) {
            let text = text.replace(['\x1b', '\x03'], "");
            self.write(format!("\x1b[200~{text}\x1b[201~").as_bytes())
        } else {
            self.write(text.replace("\r\n", "\r").replace('\n', "\r").as_bytes())
        }
    }

    pub fn scroll(&mut self, lines: i32) {
        self.term.scroll_display(Scroll::Delta(lines));
    }

    pub fn select(&mut self, row: usize, col: usize, right_half: bool, extend: bool) {
        let viewport = Point::new(
            row.min(self.size.screen_lines() - 1),
            Column(col.min(self.size.columns() - 1)),
        );
        let point = viewport_to_point(self.term.grid().display_offset(), viewport);
        let side = if right_half { Side::Right } else { Side::Left };
        if extend {
            if let Some(selection) = &mut self.term.selection {
                selection.update(point, side);
            }
        } else {
            self.term.selection = Some(Selection::new(SelectionType::Simple, point, side));
        }
    }

    pub fn text(&self) -> String {
        self.term.bounds_to_string(
            Point::new(self.term.topmost_line(), Column(0)),
            Point::new(self.term.bottommost_line(), self.term.last_column()),
        )
    }

    /// Extract up to the last `max_lines` logical lines, including the live screen.
    pub fn tail_text(&self, max_lines: usize) -> String {
        if max_lines == 0 {
            return String::new();
        }
        let topmost = self.term.topmost_line().0;
        let bottom = self.term.bottommost_line().0;
        let last_col = self.term.last_column();
        let mut logical_lines = 0;
        let mut top = topmost;
        for line in (topmost..=bottom).rev() {
            let starts_logical_line = line == topmost
                || !self.term.grid()[Line(line - 1)][last_col].flags.contains(TerminalFlags::WRAPLINE);
            if starts_logical_line {
                logical_lines += 1;
                if logical_lines == max_lines {
                    top = line;
                    break;
                }
                top = line;
            }
        }
        self.term.bounds_to_string(
            Point::new(Line(top), Column(0)),
            Point::new(Line(bottom), last_col),
        )
    }

    /// 前回の出力を安全な文字列として初期バッファへ戻す。
    pub fn restore_scrollback(&mut self, saved: &str) {
        let saved = saved.trim_end_matches(|c: char| c.is_whitespace());
        let saved = saved.trim_end_matches("--- 前回の出力 ---").trim_end();
        if saved.trim().is_empty() { return; }
        let safe: String = saved.chars().filter(|c| !c.is_control() || matches!(c, '\r' | '\n' | '\t')).collect();
        if safe.trim().is_empty() { return; }
        let normalized = safe.replace('\r', "").replace('\n', "\r\n");
        self.parser.advance(&mut self.term, normalized.as_bytes());
        self.parser.advance(&mut self.term, "\r\n--- 前回の出力 ---\r\n".as_bytes());
    }

    pub fn is_alt_screen(&self) -> bool {
        self.term.mode().contains(TermMode::ALT_SCREEN)
    }

    pub fn selection(&self) -> Option<String> {
        self.term.selection_to_string()
    }

    /// 一行ぶんの文字と、その文字が置かれた列と幅。2 桁目の空き（全角の後ろ）は含めない。
    fn line_chars(&self, line: i32) -> Vec<(char, usize, usize)> {
        let row = &self.term.grid()[Line(line)];
        let mut chars = Vec::new();
        for col in 0..self.size.columns() {
            let cell = &row[Column(col)];
            if cell.flags.intersects(TerminalFlags::WIDE_CHAR_SPACER | TerminalFlags::LEADING_WIDE_CHAR_SPACER) {
                continue;
            }
            let width = if cell.flags.contains(TerminalFlags::WIDE_CHAR) { 2 } else { 1 };
            chars.push((cell.c, col, width));
        }
        chars
    }

    /// 検索語を設定して一致を数える。空の語は一致なし。正規表現が不正なら `Err`。
    pub fn set_search(&mut self, query: &str, options: SearchOptions) -> Result<(), String> {
        let found = Self::compile(query, options).map(|regex| self.scan(regex.as_ref()));
        let (found, result) = match found {
            Ok(found) => (found, Ok(())),
            Err(error) => (Vec::new(), Err(error)),
        };
        let current = found.len().saturating_sub(1);
        if let Some(last) = found.last() {
            self.reveal(last.line);
        }
        self.search = Some(Search { query: query.to_owned(), options, found, current });
        result
    }

    pub fn clear_search(&mut self) {
        self.search = None;
    }

    /// 次（`forward`）か前の一致へ進み、画面に出す。
    pub fn step_search(&mut self, forward: bool) {
        let Some(search) = &mut self.search else { return };
        let count = search.found.len();
        if count == 0 {
            return;
        }
        search.current = if forward { (search.current + 1) % count } else { (search.current + count - 1) % count };
        let line = search.found[search.current].line;
        self.reveal(line);
    }

    /// 現在の一致の番号（1 から）と一致の数。検索していなければ `None`。
    pub fn search_status(&self) -> Option<(usize, usize)> {
        self.search.as_ref().map(|search| (usize::from(!search.found.is_empty()) * (search.current + 1), search.found.len()))
    }

    /// 一致した範囲（行・開始列・終了列・現在の一致か）。
    pub fn search_found(&self) -> Vec<(i32, usize, usize, bool)> {
        self.search.as_ref().map_or_else(Vec::new, |search| {
            search.found.iter().enumerate()
                .map(|(index, found)| (found.line, found.start, found.end, index == search.current))
                .collect()
        })
    }

    fn compile(query: &str, options: SearchOptions) -> Result<Option<regex::Regex>, String> {
        if query.is_empty() {
            return Ok(None);
        }
        let pattern = if options.regex { query.to_owned() } else { regex::escape(query) };
        regex::RegexBuilder::new(&pattern)
            .case_insensitive(!options.case_sensitive)
            .size_limit(1 << 20)
            .build()
            .map(Some)
            .map_err(|_| "正規表現が正しくありません".to_owned())
    }

    fn scan(&self, regex: Option<&regex::Regex>) -> Vec<Found> {
        let Some(regex) = regex else { return Vec::new() };
        let mut found = Vec::new();
        for line in self.term.topmost_line().0..=self.term.bottommost_line().0 {
            let chars = self.line_chars(line);
            let text: String = chars.iter().map(|(ch, ..)| *ch).collect();
            if text.trim().is_empty() {
                continue;
            }
            let starts: Vec<usize> = text.char_indices().map(|(byte, _)| byte).collect();
            for hit in regex.find_iter(&text).filter(|hit| !hit.is_empty()) {
                let (Ok(first), Ok(last)) = (
                    starts.binary_search(&hit.start()),
                    starts.binary_search(&(hit.end() - text[..hit.end()].chars().next_back().map_or(1, char::len_utf8))),
                ) else {
                    continue;
                };
                found.push(Found { line, start: chars[first].1, end: chars[last].1 + chars[last].2 });
            }
        }
        found
    }

    fn refresh_search(&mut self) {
        self.search_stale = false;
        self.searched_at = Instant::now();
        let Some(search) = &self.search else { return };
        let Ok(regex) = Self::compile(&search.query, search.options) else { return };
        let previous = search.found.get(search.current).copied();
        let found = self.scan(regex.as_ref());
        let current = previous
            .and_then(|previous| found.iter().position(|item| item.line == previous.line && item.start == previous.start))
            .unwrap_or_else(|| found.len().saturating_sub(1));
        if let Some(search) = &mut self.search {
            search.found = found;
            search.current = current;
        }
    }

    fn reveal(&mut self, line: i32) {
        let screen = self.size.screen_lines() as i32;
        let offset = self.term.grid().display_offset() as i32;
        if line >= -offset && line < screen - offset {
            return;
        }
        let target = (screen / 2 - line).clamp(0, self.term.history_size() as i32);
        self.term.scroll_display(Scroll::Delta(target - offset));
    }

    fn wrapped(&self, line: i32) -> bool {
        self.term.grid()[Line(line)][Column(self.size.columns() - 1)]
            .flags.contains(TerminalFlags::WRAPLINE)
    }

    fn promote_conpty_url_wraps(&mut self) {
        let last_column = Column(self.size.columns() - 1);
        for line in self.term.topmost_line().0..self.term.bottommost_line().0 {
            if !self.wrapped(line) && self.continues_wrapped_url(line) {
                self.term.grid_mut()[Line(line)][last_column].flags.insert(TerminalFlags::WRAPLINE);
            }
        }
    }

    /// ConPTY can move to the next row with CUP without setting WRAPLINE.
    fn continues_wrapped_url(&self, line: i32) -> bool {
        let grid = self.term.grid();
        let columns = self.size.columns();
        if line >= self.term.bottommost_line().0
            || is_url_separator(grid[Line(line)][Column(columns - 1)].c)
            || is_url_separator(grid[Line(line + 1)][Column(0)].c)
        {
            return false;
        }

        // Retain the first eight characters of the trailing token, even when
        // it spans multiple rows. A separator on a row ends the backward scan.
        let mut prefix = [' '; 8];
        for current in (self.term.topmost_line().0..=line).rev() {
            let row = &grid[Line(current)];
            for col in (0..columns).rev() {
                let ch = row[Column(col)].c;
                if is_url_separator(ch) {
                    return starts_url(&prefix);
                }
                prefix.rotate_right(1);
                prefix[0] = ch;
            }
        }
        starts_url(&prefix)
    }

    pub fn latest_url(&self) -> Option<String> {
        let mut latest = None;
        let mut chars = Vec::new();
        let bottom = self.term.bottommost_line().0;
        for line in self.term.topmost_line().0..=bottom {
            chars.extend(self.line_chars(line).into_iter().map(|(ch, _, _)| ch));
            if line == bottom || !self.wrapped(line) {
                if let Some(url) = find_last_url(&chars) {
                    latest = Some(url);
                }
                chars.clear();
            }
        }
        latest
    }

    /// 表示中の (`row`, `col`) にある URL かパス。折り返した行は一続きとして読む。
    pub fn link_at(&self, row: usize, col: usize) -> Option<LinkHit> {
        let columns = self.size.columns();
        let offset = self.term.grid().display_offset() as i32;
        let line = row.min(self.size.screen_lines() - 1) as i32 - offset;
        let (top, bottom) = (self.term.topmost_line().0, self.term.bottommost_line().0);
        let mut first = line;
        while first > top && self.wrapped(first - 1) {
            first -= 1;
        }
        let mut last = line;
        while last < bottom && self.wrapped(last) {
            last += 1;
        }
        let mut chars = Vec::new();
        let mut cells = Vec::new();
        for current in first..=last {
            for (ch, column, width) in self.line_chars(current) {
                chars.push(ch);
                cells.push((current, column, width));
            }
        }
        let col = col.min(columns - 1);
        let at = cells.iter().position(|(current, column, width)| *current == line && (*column..*column + *width).contains(&col))?;
        let hit = find_link(&chars, at)?;
        let mut spans: Vec<(usize, usize, usize)> = Vec::new();
        for (current, column, width) in &cells[hit.range] {
            let row = current + offset;
            if !(0..self.size.screen_lines() as i32).contains(&row) {
                continue;
            }
            let row = row as usize;
            match spans.last_mut() {
                Some(span) if span.0 == row => span.2 = column + width,
                _ => spans.push((row, *column, column + width)),
            }
        }
        Some(LinkHit { link: hit.link, spans })
    }

    /// 子プロセスが終わったことを画面の最後に書く。入力は受け付けない。
    pub fn announce_exit(&mut self, code: i32) {
        self.parser.stop_sync(&mut self.term);
        self.parser.advance(&mut self.term, format!("\r\n終了しました（コード {code}）\r\n").as_bytes());
        self.term.scroll_display(Scroll::Bottom);
    }

    pub fn finish_with_error(&mut self, error: &str) {
        let _ = self.close();
        self.parser.stop_sync(&mut self.term);
        self.parser.advance(&mut self.term, format!("\r\n{error}\r\n").as_bytes());
        self.term.scroll_display(Scroll::Bottom);
    }

    pub fn close(&mut self) -> Result<(), String> {
        self.io.take().map_or(Ok(()), |mut io| io.close())
    }

    pub fn running(&self) -> bool {
        self.io.is_some()
    }

    pub fn exit_code(&mut self) -> Result<Option<i32>, String> {
        self.io.as_mut().map_or(Ok(None), |io| io.exit_code())
    }
}

pub fn save_project_scrollback(home: &Path, project_key: &str, text: &str) -> Result<(), String> {
    use std::{fs, io};
    let (dir, dest) = scrollback_path(home, project_key);
    let mut lines: Vec<&str> = text.lines().collect();
    while lines.last().is_some_and(|line| line.trim().is_empty()) { lines.pop(); }
    if lines.is_empty() { return Ok(()); }
    let mut output = lines.join("\n");
    while output.ends_with("--- 前回の出力 ---") { output.truncate(output.trim_end_matches("--- 前回の出力 ---").trim_end().len()); }
    let mut lines: Vec<&str> = output.lines().collect();
    if lines.len() > 500 { lines.drain(..lines.len() - 500); }
    output = lines.join("\n");
    while output.len() > 64 * 1024 {
        if let Some(pos) = output.find('\n') { output.drain(..=pos); }
        else { let mut boundary = output.len() - (64 * 1024); while !output.is_char_boundary(boundary) { boundary += 1; } output.drain(..boundary); }
    }
    if output.trim().is_empty() { return Ok(()); }
    fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    crate::events::save_atomic(&dir, &dest, output.as_bytes()).map_err(|e| io::Error::other(e).to_string())
}

pub fn load_project_scrollback(home: &Path, project_key: &str) -> Option<String> {
    let (_, path) = scrollback_path(home, project_key);
    let text = std::fs::read_to_string(path).ok()?;
    (!text.trim().is_empty()).then_some(text)
}

fn scrollback_path(home: &Path, project_key: &str) -> (std::path::PathBuf, std::path::PathBuf) {
    use std::hash::Hasher;
    struct Stable(u64);
    impl Hasher for Stable { fn finish(&self) -> u64 { self.0 } fn write(&mut self, bytes: &[u8]) { for byte in bytes { self.0 = (self.0 ^ u64::from(*byte)).wrapping_mul(0x100000001b3); } } }
    let mut hash = Stable(0xcbf29ce484222325); hash.write(project_key.as_bytes());
    let dir = home.join(".hisyocode/terminal-scrollback");
    let path = dir.join(format!("{:016x}.txt", hash.finish()));
    (dir, path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tail_text_matches_full_scrollback_suffix() {
        let mut terminal = ProjectTerminal::new(Box::new(super::super::MemoryShell::default()));
        let text = (0..1_200).map(|line| format!("行 {line:04}")).collect::<Vec<_>>().join("\r\n");
        terminal.parser.advance(&mut terminal.term, text.as_bytes());
        let full = terminal.text();
        let lines = full.split_inclusive('\n').collect::<Vec<_>>();
        assert!(lines.len() >= 1_000);
        let tail = terminal.tail_text(500);
        assert_eq!(tail.lines().count(), 500);
        assert!(tail.starts_with("行 0700\n") && tail.ends_with("行 1199"));
        assert!(full.ends_with(&tail));
        assert!(terminal.tail_text(usize::MAX) == full);
        assert!(terminal.tail_text(0).is_empty());
    }

    #[test]
    fn tail_text_counts_wrapped_rows_as_logical_lines() {
        let mut terminal = ProjectTerminal::new(Box::new(super::super::MemoryShell::default()));
        terminal.resize(20, 24, 8, 16).unwrap();
        let text = (0..600)
            .map(|line| format!("{line:04}-{}", "x".repeat(45)))
            .collect::<Vec<_>>()
            .join("\r\n");
        terminal.parser.advance(&mut terminal.term, text.as_bytes());
        let full = terminal.text();
        let tail = terminal.tail_text(500);
        assert!(full.ends_with(&tail));
        assert_eq!(tail.lines().count(), 500);
        assert!(tail.starts_with("0100-"));
    }

    #[test]
    fn project_scrollback_roundtrip_preserves_existing_on_empty_and_trims_limits() {
        let home = tempfile::tempdir().unwrap();
        save_project_scrollback(home.path(), "../日本語", "one\ntwo\n").unwrap();
        assert_eq!(load_project_scrollback(home.path(), "../日本語").as_deref(), Some("one\ntwo"));
        save_project_scrollback(home.path(), "../日本語", "\n  \n").unwrap();
        assert_eq!(load_project_scrollback(home.path(), "../日本語").as_deref(), Some("one\ntwo"));
        let long = (0..600).map(|n| format!("行{n}")).collect::<Vec<_>>().join("\n");
        save_project_scrollback(home.path(), "../日本語", &long).unwrap();
        let saved = load_project_scrollback(home.path(), "../日本語").unwrap();
        assert!(saved.lines().count() <= 500);
        assert!(saved.len() <= 64 * 1024);
        save_project_scrollback(home.path(), "bytes", &"日".repeat(30_000)).unwrap();
        let saved = load_project_scrollback(home.path(), "bytes").unwrap();
        assert!(saved.len() <= 64 * 1024);
        assert!(std::str::from_utf8(saved.as_bytes()).is_ok());
    }

    #[test]
    fn restored_scrollback_is_safe_searchable_and_does_not_duplicate_separator() {
        let mut terminal = ProjectTerminal::new(Box::new(super::super::MemoryShell::default()));
        terminal.restore_scrollback("以前の日本語\x1b[31m\u{7}表示\r\n--- 前回の出力 ---\r\n");
        let text = terminal.text();
        assert!(text.contains("以前の日本語[31m表示"), "{text:?}");
        assert!(text.contains("--- 前回の出力 ---"));
        assert!(!text.contains('\u{1b}'));
        assert!(!text.contains('\u{7}'));
        assert_eq!(text.matches("--- 前回の出力 ---").count(), 1);
        terminal.set_search("以前の日本語", SearchOptions::default()).unwrap();
        assert_eq!(terminal.search_status().map(|(_, count)| count), Some(1));
    }

    #[test]
    fn saved_multiline_scrollback_restores_each_line_at_column_zero() {
        let home = tempfile::tempdir().unwrap();
        save_project_scrollback(home.path(), "project", "one\ntwo\nthree").unwrap();
        let saved = load_project_scrollback(home.path(), "project").unwrap();
        let mut terminal = ProjectTerminal::new(Box::new(super::super::MemoryShell::default()));
        terminal.restore_scrollback(&saved);
        let text = terminal.text();
        let lines: Vec<_> = text.lines().map(str::trim_end).filter(|line| !line.is_empty()).collect();
        assert_eq!(lines, ["one", "two", "three", "--- 前回の出力 ---"]);
    }

    #[test]
    fn alt_screen_state_is_reported() {
        let mut terminal = ProjectTerminal::new(Box::new(super::super::MemoryShell { incoming: b"\x1b[?1049h".to_vec(), ..Default::default() }));
        terminal.poll_changed().unwrap();
        assert!(terminal.is_alt_screen());
    }

    #[test]
    fn ansi_updates_cells_attributes_and_cursor_across_reads() {
        let mut terminal = ProjectTerminal::new(Box::new(super::super::MemoryShell::default()));
        terminal.parser.advance(&mut terminal.term, b"\x1b[2;3H\x1b[1;31;");
        terminal.parser.advance(&mut terminal.term, b"48;2;10;20;30mX\x1b[0m");
        let mut content = terminal.content();
        let cell = content.display_iter
            .find(|cell| cell.point == Point::new(1.into(), Column(2)))
            .unwrap();
        assert_eq!(cell.c, 'X');
        assert_eq!(cell.fg, Color::Named(NamedColor::Red));
        assert_eq!(cell.bg, Color::Spec(Rgb { r: 10, g: 20, b: 30 }));
        assert!(cell.flags.contains(super::super::TerminalFlags::BOLD));
        assert_eq!(content.cursor.point, Point::new(1.into(), Column(3)));
    }

    #[test]
    fn alternate_screen_and_scroll_region_preserve_the_main_grid() {
        let input = b"one\r\ntwo\r\nthree\x1b[?1049h\x1b[1;1Hkeep\x1b[2;3r\x1b[2;1Hfirst\r\nlast\r\nnew";
        let mut terminal = ProjectTerminal::new(Box::new(super::super::MemoryShell {
            incoming: input.to_vec(),
            ..Default::default()
        }));
        terminal.resize(12, 4, 7, 18).unwrap();
        assert!(terminal.poll_changed().unwrap());
        assert!(terminal.content().mode.contains(TermMode::ALT_SCREEN));
        assert_eq!(terminal.text().trim_end(), "keep\nlast\nnew");
        terminal.parser.advance(&mut terminal.term, b"\x1b[?1049l");
        assert!(!terminal.content().mode.contains(TermMode::ALT_SCREEN));
        assert_eq!(terminal.text().trim_end(), "one\ntwo\nthree");
        assert_eq!(terminal.content().cursor.point, Point::new(2.into(), Column(5)));
    }

    #[test]
    fn terminal_disconnect_is_visible_during_synchronized_output() {
        let mut terminal = ProjectTerminal::new(Box::new(super::super::MemoryShell {
            incoming: b"\x1b[?2026hworking".to_vec(),
            ..Default::default()
        }));
        assert!(terminal.poll_changed().unwrap());
        assert!(!terminal.text().contains("working"));

        terminal.finish_with_error("接続が切れました");

        assert!(terminal.text().contains("working\n接続が切れました"));
    }

    #[test]
    fn wide_cells_combining_marks_and_selection_keep_their_columns() {
        use super::super::TerminalFlags;

        let mut terminal = ProjectTerminal::new(Box::new(super::super::MemoryShell::default()));
        terminal.parser.advance(&mut terminal.term, "日本語e\u{301}!".as_bytes());
        let content = terminal.content();
        let cells: Vec<_> = content.display_iter.take(8).collect();
        assert_eq!(cells[0].c, '日');
        assert!(cells[0].flags.contains(TerminalFlags::WIDE_CHAR));
        assert!(cells[1].flags.contains(TerminalFlags::WIDE_CHAR_SPACER));
        assert_eq!(cells[2].c, '本');
        assert_eq!(cells[4].c, '語');
        assert_eq!(cells[6].zerowidth(), Some(['\u{301}'].as_slice()));
        assert_eq!(cells[7].c, '!');
        assert_eq!(content.cursor.point.column, Column(8));

        terminal.select(0, 0, false, false);
        terminal.select(0, 5, true, true);
        assert_eq!(terminal.selection().as_deref(), Some("日本語"));
    }

    #[test]
    fn resize_reaches_pty_and_grid_and_queries_use_current_size() {
        use std::sync::{Arc, Mutex};

        #[derive(Default)]
        struct Calls {
            resize: Vec<(u16, u16)>,
            written: Vec<u8>,
        }
        struct Spy {
            input: Vec<u8>,
            calls: Arc<Mutex<Calls>>,
        }
        impl ShellIo for Spy {
            fn read(&mut self) -> Result<Vec<u8>, String> {
                Ok(std::mem::take(&mut self.input))
            }
            fn write(&mut self, data: &[u8]) -> Result<(), String> {
                self.calls.lock().unwrap().written.extend_from_slice(data);
                Ok(())
            }
            fn close(&mut self) -> Result<(), String> {
                Ok(())
            }
            fn resize(&mut self, cols: u16, rows: u16) -> Result<(), String> {
                self.calls.lock().unwrap().resize.push((cols, rows));
                Ok(())
            }
        }

        let calls = Arc::new(Mutex::new(Calls::default()));
        let mut terminal = ProjectTerminal::new(Box::new(Spy {
            input: b"\x1b[18t\x1b[6n\x1b[?2004h".to_vec(),
            calls: calls.clone(),
        }));
        terminal.resize(96, 18, 7, 18).unwrap();
        assert!(terminal.poll_changed().unwrap());
        assert_eq!(terminal.content().display_iter.count(), 96 * 18);
        terminal.paste("日本語\n次の行").unwrap();
        let calls = calls.lock().unwrap();
        assert_eq!(calls.resize, [(96, 18)]);
        assert_eq!(calls.written, "\x1b[8;18;96t\x1b[1;1R\x1b[200~日本語\n次の行\x1b[201~".as_bytes());
    }

    #[test]
    fn poll_reads_multiple_pty_chunks_until_empty() {
        use std::sync::{Arc, Mutex};

        struct ChunkedSpy {
            input: Vec<u8>,
            remaining: Arc<Mutex<usize>>,
        }
        impl ShellIo for ChunkedSpy {
            fn read(&mut self) -> Result<Vec<u8>, String> {
                let len = self.input.len().min(4096);
                let bytes: Vec<_> = self.input.drain(..len).collect();
                *self.remaining.lock().unwrap() = self.input.len();
                Ok(bytes)
            }
            fn write(&mut self, _data: &[u8]) -> Result<(), String> {
                Ok(())
            }
            fn close(&mut self) -> Result<(), String> {
                Ok(())
            }
        }

        let mut input = vec![b'x'; 20 * 1024];
        input.extend_from_slice(b"\r\nFINAL\r\n");
        let remaining = Arc::new(Mutex::new(input.len()));
        let mut terminal = ProjectTerminal::new(Box::new(ChunkedSpy {
            input,
            remaining: remaining.clone(),
        }));

        assert!(terminal.poll_changed().unwrap());
        assert!(terminal.text().contains("FINAL"));
        assert_eq!(*remaining.lock().unwrap(), 0);
    }

    #[test]
    fn search_counts_matches_and_steps_through_scrollback() {
        let mut lines = String::new();
        for n in 0..30 {
            lines.push_str(&format!("row {n} Needle\r\n"));
        }
        let mut terminal = ProjectTerminal::new(Box::new(super::super::MemoryShell {
            incoming: lines.into_bytes(),
            ..Default::default()
        }));
        terminal.resize(40, 5, 7, 18).unwrap();
        terminal.poll_changed().unwrap();
        terminal.set_search("needle", SearchOptions::default()).unwrap();
        assert_eq!(terminal.search_status(), Some((30, 30)));
        terminal.step_search(true);
        assert_eq!(terminal.search_status(), Some((1, 30)));
        let visible = terminal.search_found().into_iter().find(|found| found.3).unwrap();
        let offset = terminal.content().display_offset as i32;
        assert!(visible.0 + offset >= 0 && visible.0 + offset < 5, "current match is scrolled into view");
        terminal.set_search("needle", SearchOptions { case_sensitive: true, ..Default::default() }).unwrap();
        assert_eq!(terminal.search_status(), Some((0, 0)));
        terminal.set_search(r"row (\d)\b", SearchOptions { regex: true, case_sensitive: true }).unwrap();
        assert_eq!(terminal.search_status().unwrap().1, 10);
        assert!(terminal.set_search("(", SearchOptions { regex: true, ..Default::default() }).is_err());
        assert_eq!(terminal.search_status(), Some((0, 0)));
        terminal.clear_search();
        assert_eq!(terminal.search_status(), None);
    }

    #[test]
    fn link_at_reads_wrapped_urls_and_reports_cells() {
        let mut terminal = ProjectTerminal::new(Box::new(super::super::MemoryShell {
            incoming: b"go https://example.com/abcdefghij now src/lib.rs:3\r\n".to_vec(),
            ..Default::default()
        }));
        terminal.resize(20, 5, 7, 18).unwrap();
        terminal.poll_changed().unwrap();
        let hit = terminal.link_at(0, 5).unwrap();
        assert_eq!(hit.link, TerminalLink::Url("https://example.com/abcdefghij".into()));
        assert_eq!(hit.spans, [(0, 3, 20), (1, 0, 13)]);
        assert!(terminal.link_at(1, 14).is_none());
        let hit = terminal.link_at(2, 4).unwrap();
        assert_eq!(hit.link, TerminalLink::Path { path: "src/lib.rs".into(), line: Some(3) });
    }

    #[test]
    fn long_oauth_url_survives_automatic_and_conpty_wraps() {
        let url = format!("https://example.com/oauth?state={}&redirect_uri=app%3A%2F%2Fcallback", "a".repeat(190));
        let line = format!("Open {url}");
        let conpty = line.as_bytes().chunks(80).enumerate().map(|(row, chunk)| {
            format!("\x1b[{};1H{}", row + 2, std::str::from_utf8(chunk).unwrap())
        }).collect::<String>();
        for output in [
            format!("http://old.example\n{line}\nDone"),
            format!("http://old.example{conpty}\nDone"),
        ] {
            let terminal = ProjectTerminal::from_output(output.as_bytes());
            assert!(!terminal.running());
            assert!(terminal.wrapped(1));
            assert_eq!(terminal.latest_url().as_deref(), Some(url.as_str()));
            for (row, col) in [(1, 5), (2, 0), (3, 0)] {
                assert_eq!(terminal.link_at(row, col).unwrap().link, TerminalLink::Url(url.clone()));
            }
        }
    }

    #[test]
    fn conpty_wrapped_oauth_url_survives_widening_and_narrowing() {
        let url = format!("https://example.com/oauth?state={}&redirect_uri=app%3A%2F%2Fcallback", "a".repeat(190));
        let output = format!("Open {url}").as_bytes().chunks(80).enumerate().map(|(row, chunk)| {
            format!("\x1b[{};1H{}", row + 1, std::str::from_utf8(chunk).unwrap())
        }).collect::<String>();

        for cols in [100, 60] {
            let mut terminal = ProjectTerminal::new(Box::new(super::super::MemoryShell {
                incoming: output.as_bytes().to_vec(),
                ..Default::default()
            }));
            assert!(terminal.poll_changed().unwrap());
            assert!(terminal.wrapped(0));
            assert!(terminal.wrapped(1));
            terminal.resize(cols, 24, 7, 18).unwrap();
            assert_eq!(terminal.latest_url().as_deref(), Some(url.as_str()), "{cols} columns");
            for (row, col) in [(0, 5), (1, 0), (2, 0)] {
                assert_eq!(terminal.link_at(row, col).unwrap().link, TerminalLink::Url(url.clone()), "{cols} columns");
            }
        }
    }

    #[test]
    fn conpty_wrapped_url_at_resized_right_edge_keeps_next_line_separate() {
        for (cols, state_len) in [(100, 63), (60, 83)] {
            let url = format!("https://example.com/oauth?state={}", "a".repeat(state_len));
            let line = format!("Open {url}");
            assert_eq!(line.len() % usize::from(cols), 0);
            let (first, rest) = line.split_at(80);
            let output = format!("{first}\x1b[2;1H{rest}\x1b[3;1HDone");
            let mut terminal = ProjectTerminal::from_output(output.as_bytes());

            terminal.resize(cols, 24, 7, 18).unwrap();

            assert_eq!(terminal.latest_url().as_deref(), Some(url.as_str()), "{cols} columns");
            let last_row = line.len() / usize::from(cols) - 1;
            for (row, col) in [(0, 5), (last_row, usize::from(cols) - 1)] {
                assert_eq!(terminal.link_at(row, col).unwrap().link, TerminalLink::Url(url.clone()), "{cols} columns");
            }
            assert!(terminal.link_at(last_row + 1, 0).is_none(), "{cols} columns");
        }
    }

    #[test]
    fn cursor_positioned_prose_does_not_join_an_earlier_url() {
        let prose = "x".repeat(80);
        let terminal = ProjectTerminal::from_output(
            format!("https://example.com\r\n{prose}\x1b[3;1Hordinary text").as_bytes(),
        );
        assert!(!terminal.wrapped(1));
        assert_eq!(terminal.latest_url().as_deref(), Some("https://example.com"));
        assert!(terminal.link_at(2, 0).is_none());
    }

    #[test]
    fn announce_exit_writes_below_the_last_output() {
        let mut terminal = ProjectTerminal::new(Box::new(super::super::MemoryShell::default()));
        terminal.parser.advance(&mut terminal.term, b"bye");
        terminal.announce_exit(3);
        assert!(terminal.text().contains("bye\n終了しました（コード 3）"));
    }

    #[test]
    fn project_key_uses_directory_and_wsl_distro() {
        let native = ProjectDirectory::new(Path::new("/home/me/app/."), Location::Native).unwrap();
        assert_eq!(native.cwd, Path::new("/home/me/app"));
        assert!(native.key().starts_with("native:"));

        let ubuntu = Location::Wsl {
            distro: "Ubuntu".into(),
        };
        let wsl = ProjectDirectory::new(Path::new("/home/me/app"), ubuntu).unwrap();
        let unc = ProjectDirectory::new(
            Path::new(r"\\wsl.localhost\ubuntu\home\me\app\"),
            Location::Native,
        )
        .unwrap();
        assert_eq!(wsl.cwd, Path::new("/home/me/app"));
        assert_eq!(wsl.key(), unc.key());
        assert_ne!(wsl.key(), native.key());
        let debian =
            ProjectDirectory::new(Path::new(r"\\wsl$\Debian\home\me\app"), Location::Native)
                .unwrap();
        assert_ne!(wsl.key(), debian.key());
    }
}
