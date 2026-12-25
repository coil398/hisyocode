use super::*;

/// ターミナルを操作中だけキーで動かす command。パレットからは常に呼べる。
pub(in crate::root) fn is_terminal_only(command: &str) -> bool {
    matches!(command, "terminal.split" | "terminal.splitDown" | "terminal.focusNext" | "terminal.search")
}

/// シェルへそのまま渡せる形にしたパス。WSL のタブでは Linux のパスに直す。
pub(super) fn terminal_path_text(path: &Path, wsl: bool) -> String {
    let raw = path.to_string_lossy().into_owned();
    let quote = |text: &str| {
        if text.chars().all(|ch| ch.is_ascii_alphanumeric() || "/._-~:@%+=,".contains(ch)) {
            text.to_owned()
        } else {
            format!("'{}'", text.replace('\'', "'\\''"))
        }
    };
    if HostOs::current() != HostOs::Windows {
        return quote(&raw);
    }
    if wsl {
        if let Some((_, linux)) = hisyocode_core::agent::location::unc_linux(&raw) {
            return quote(&linux);
        }
        let mut chars = raw.chars();
        if let (Some(drive), Some(':'), Some('\\' | '/')) = (chars.next(), chars.next(), chars.next()) {
            let rest: String = raw[3..].replace('\\', "/");
            return quote(&format!("/mnt/{}/{rest}", drive.to_ascii_lowercase()));
        }
    }
    if raw.contains(' ') { format!("\"{raw}\"") } else { raw }
}

pub(super) fn mouse_button(button: MouseButton) -> Option<u8> {
    match button {
        MouseButton::Left => Some(0),
        MouseButton::Middle => Some(1),
        MouseButton::Right => Some(2),
        MouseButton::Navigate(_) => None,
    }
}

impl Tab {
    pub(super) fn report_mouse(&self, mode: TerminalMode, button: u8, release: bool, mods: Modifiers, row: usize, col: usize) {
        let row = row.min(self.grid.rows.len().saturating_sub(1));
        let col = col.min(self.grid.rows.first().map_or(0, |cells| cells.len().saturating_sub(1)));
        let modifiers = 4 * u8::from(mods.shift) + 8 * u8::from(mods.alt) + 16 * u8::from(mods.control);
        let bytes = if mode.contains(TerminalMode::SGR_MOUSE) {
            let ending = if release { 'm' } else { 'M' };
            format!("\x1b[<{};{};{}{ending}", button + modifiers, col + 1, row + 1).into_bytes()
        } else {
            let button = if release { 3 } else { button };
            let mut bytes = vec![27, b'[', b'M', 32 + button + modifiers];
            for coord in [col, row] {
                if mode.contains(TerminalMode::UTF8_MOUSE) && coord < 2015 {
                    let ch = char::from_u32(33 + coord as u32).unwrap();
                    bytes.extend_from_slice(ch.encode_utf8(&mut [0; 4]).as_bytes());
                } else if coord < 223 {
                    bytes.push(33 + coord as u8);
                } else {
                    return;
                }
            }
            bytes
        };
        self.worker.send(Command::Write(bytes));
    }
}

pub(super) fn grid_dimensions(bounds: Size<Pixels>, cell: Size<Pixels>) -> (u16, u16, u16, u16) {
    let cols = (bounds.width / cell.width).floor().clamp(2., 32767.) as u16;
    let rows = (bounds.height / cell.height).floor().clamp(1., 32767.) as u16;
    (cols, rows, f32::from(cell.width).round() as u16, f32::from(cell.height).round() as u16)
}

pub(super) fn mouse_cell(position: Point<Pixels>, bounds: Bounds<Pixels>, cell: gpui::Size<Pixels>) -> (usize, usize, bool) {
    let x = (position.x - bounds.left()).max(px(0.)) / cell.width;
    let y = (position.y - bounds.top()).max(px(0.)) / cell.height;
    (y as usize, x as usize, x.fract() >= 0.5)
}

pub(super) type CellMetrics = ((Pixels, Pixels), gpui::Size<Pixels>);

pub(super) fn cached_cell_size(cache: &Cell<Option<CellMetrics>>, window: &Window) -> gpui::Size<Pixels> {
    let rem = window.rem_size();
    let font_size = TEXT_XS.to_pixels(rem);
    let key = (font_size, rem);
    if let Some((_, cell)) = cache.get().filter(|(cached_key, _)| *cached_key == key) {
        return cell;
    }
    let text = window.text_system();
    let font = text.resolve_font(&gpui::font(terminal_font()));
    let width = text.advance(font, font_size, 'M')
        .map_or_else(|_| text_units(7.2).to_pixels(rem), |size| size.width.max(px(1.)));
    let cell = size(width, ROW_HEIGHT.to_pixels(rem));
    cache.set(Some((key, cell)));
    cell
}

pub(super) fn terminal_font() -> &'static str {
    if cfg!(target_os = "windows") {
        "Consolas"
    } else if cfg!(target_os = "linux") {
        "DejaVu Sans Mono"
    } else {
        crate::theme::font_mono()
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct TextStyle {
    pub(super) color: u32,
    pub(super) flags: TerminalFlags,
}

pub(super) struct TextSpan {
    pub(super) start: usize,
    pub(super) end: usize,
    pub(super) style: TextStyle,
    pub(super) ascii: bool,
    pub(super) text: String,
}

#[derive(Clone, Copy, PartialEq)]
pub(super) struct PaintParams {
    pub(super) accent: u32,
    pub(super) on_accent: u32,
    pub(super) background: u32,
    pub(super) font_size: Pixels,
    pub(super) cell: gpui::Size<Pixels>,
}

#[derive(Default)]
pub(super) struct PaintCache {
    pub(super) params: Option<PaintParams>,
    pub(super) rows: Vec<(Arc<[terminal_worker::Cell]>, RowPaint)>,
    pub(super) block_row: Option<(Arc<[terminal_worker::Cell]>, usize, RowPaint)>,
    pub(super) characters: HashMap<(char, bool, bool, u32), Arc<ShapedText>>,
    #[cfg(test)]
    pub(super) row_builds: usize,
}

#[derive(Default)]
pub(super) struct RowPaint {
    pub(super) backgrounds: Vec<(usize, usize, gpui::Rgba)>,
    pub(super) text: Vec<PaintText>,
    pub(super) underlines: Vec<Decoration<UnderlineStyle>>,
    pub(super) strikes: Vec<Decoration<StrikethroughStyle>>,
}

pub(super) struct PaintText {
    pub(super) x: Pixels,
    pub(super) baseline: Pixels,
    pub(super) color: gpui::Hsla,
    pub(super) shaped: Arc<ShapedText>,
}

pub(super) struct ShapedText {
    pub(super) layout: Arc<gpui::LineLayout>,
    pub(super) glyph_sizes: Vec<gpui::Size<Pixels>>,
}

pub(super) struct Decoration<T> {
    pub(super) origin: Point<Pixels>,
    pub(super) end: Pixels,
    pub(super) style: T,
}

fn push_decoration<T: PartialEq>(runs: &mut Vec<Decoration<T>>, origin: Point<Pixels>, end: Pixels, style: T) {
    if let Some(last) = runs.last_mut().filter(|last| {
        last.style == style && last.origin.y == origin.y && (last.end - origin.x).abs() < px(0.001)
    }) {
        last.end = end;
    } else {
        runs.push(Decoration { origin, end, style });
    }
}

pub(super) struct TerminalShaper<'a> {
    pub(super) text_system: &'a gpui::WindowTextSystem,
    pub(super) params: PaintParams,
    pub(super) characters: &'a mut HashMap<(char, bool, bool, u32), Arc<ShapedText>>,
}

impl TerminalShaper<'_> {
    pub(super) fn shape(&mut self, span: &TextSpan) -> Arc<ShapedText> {
        let mut chars = span.text.chars();
        let first = chars.next().unwrap();
        let bold = span.style.flags.contains(TerminalFlags::BOLD);
        let italic = span.style.flags.contains(TerminalFlags::ITALIC);
        let key = (!span.ascii && chars.next().is_none())
            .then_some((first, bold, italic, f32::from(self.params.font_size).to_bits()));
        if let Some(shaped) = key.and_then(|key| self.characters.get(&key)) {
            return shaped.clone();
        }
        let mut font = gpui::font(terminal_font());
        font.features = FontFeatures::disable_ligatures();
        if bold {
            font.weight = FontWeight::BOLD;
        }
        if italic {
            font.style = FontStyle::Italic;
        }
        let run = TextRun {
            len: span.text.len(),
            font,
            color: gpui::black(),
            background_color: None,
            underline: None,
            strikethrough: None,
        };
        let layout = self.text_system.layout_line(
            &span.text, self.params.font_size, &[run], span.ascii.then_some(self.params.cell.width),
        );
        let glyph_sizes = layout.runs.iter().map(|run| {
            self.text_system.bounding_box(run.font_id, layout.font_size).size
        }).collect();
        let shaped = Arc::new(ShapedText { layout, glyph_sizes });
        if let Some(key) = key {
            if self.characters.len() == 4096 {
                self.characters.clear();
            }
            self.characters.insert(key, shaped.clone());
        }
        shaped
    }

    pub(super) fn row(&mut self, cells: &[terminal_worker::Cell], block_col: Option<usize>) -> RowPaint {
        let mut row = RowPaint::default();
        let mut spans: Vec<TextSpan> = Vec::new();
        for (col, cell) in cells.iter().enumerate() {
            let flags = if cell.mark == Mark::Link { cell.flags | TerminalFlags::UNDERLINE } else { cell.flags };
            let (mut fg, bg) = if cell.selected {
                (self.params.on_accent, self.params.accent)
            } else {
                (cell.fg, cell.bg)
            };
            let background = match cell.mark {
                Mark::Found if !cell.selected => Some(Theme::mix(self.params.accent, bg, 32)),
                Mark::Current if !cell.selected => {
                    fg = self.params.on_accent;
                    Some(rgb(self.params.accent))
                }
                _ => (bg != self.params.background).then(|| rgb(bg)),
            };
            if let Some(color) = background {
                if let Some(last) = row.backgrounds.last_mut().filter(|last| last.1 == col && last.2 == color) {
                    last.1 += 1;
                } else {
                    row.backgrounds.push((col, col + 1, color));
                }
            }
            let decorations = TerminalFlags::ALL_UNDERLINES | TerminalFlags::STRIKEOUT;
            if flags.intersects(TerminalFlags::WIDE_CHAR_SPACER | TerminalFlags::LEADING_WIDE_CHAR_SPACER | TerminalFlags::HIDDEN)
                || (cell.text == ' ' && cell.marks.is_none() && !flags.intersects(decorations))
            {
                continue;
            }
            let style = TextStyle {
                color: if block_col == Some(col) { bg } else { fg },
                flags: flags & (TerminalFlags::BOLD_ITALIC | TerminalFlags::DIM | decorations),
            };
            let ascii = cell.text.is_ascii() && cell.marks.is_none();
            if let Some(last) = spans.last_mut().filter(|last| ascii && last.ascii && last.end == col && last.style == style) {
                last.text.push(cell.text);
                last.end += 1;
            } else {
                let mut text = String::from(cell.text);
                if let Some(marks) = &cell.marks {
                    text.extend(marks.iter());
                }
                spans.push(TextSpan { start: col, end: col + 1, style, ascii, text });
            }
        }
        for span in spans {
            let shaped = self.shape(&span);
            let layout = &shaped.layout;
            let x = self.params.cell.width * span.start as f32;
            let baseline = (self.params.cell.height - layout.ascent - layout.descent) / 2. + layout.ascent;
            let flags = span.style.flags;
            let mut color: gpui::Hsla = rgb(span.style.color).into();
            if flags.contains(TerminalFlags::DIM) {
                color.a = 0.66;
            }
            if flags.intersects(TerminalFlags::ALL_UNDERLINES | TerminalFlags::STRIKEOUT) {
                // Match the origins and the zero-width fallback in GPUI's paint_line.
                if let Some(first) = layout.runs.first().and_then(|run| run.glyphs.first()) {
                    let left = x + first.position.x;
                    let right = left + layout.width;
                    let left = if left == right {
                        left - shaped.glyph_sizes.last().unwrap().width / 2.
                    } else {
                        left
                    };
                    if flags.intersects(TerminalFlags::ALL_UNDERLINES) {
                        push_decoration(&mut row.underlines, point(left, baseline + layout.descent * 0.618), right,
                            UnderlineStyle { color: Some(color), thickness: px(1.), wavy: flags.contains(TerminalFlags::UNDERCURL) });
                    }
                    if flags.contains(TerminalFlags::STRIKEOUT) {
                        push_decoration(&mut row.strikes, point(left, (layout.ascent * 0.5 + baseline) * 0.5), right,
                            StrikethroughStyle { color: Some(color), thickness: px(1.) });
                    }
                }
            }
            row.text.push(PaintText { x, baseline, color, shaped });
        }
        row
    }
}

impl PaintCache {
    pub(super) fn prepare(&mut self, grid: &Grid, params: PaintParams, block: Option<(usize, usize)>, window: &Window) {
        if self.params != Some(params) {
            self.rows.clear();
            self.block_row = None;
            self.params = Some(params);
        }
        self.rows.truncate(grid.rows.len());
        let mut shaper = TerminalShaper { text_system: window.text_system(), params, characters: &mut self.characters };
        for (index, cells) in grid.rows.iter().enumerate() {
            if let Some((source, row)) = self.rows.get_mut(index) {
                if !Arc::ptr_eq(source, cells) {
                    #[cfg(test)]
                    { self.row_builds += 1; }
                    *row = shaper.row(cells, None);
                    *source = cells.clone();
                }
            } else {
                #[cfg(test)]
                { self.row_builds += 1; }
                self.rows.push((cells.clone(), shaper.row(cells, None)));
            }
        }
        if let Some((row, col)) = block {
            let cells = &grid.rows[row];
            if self.block_row.as_ref().is_none_or(|(source, old_col, _)| !Arc::ptr_eq(source, cells) || *old_col != col) {
                self.block_row = Some((cells.clone(), col, shaper.row(cells, Some(col))));
            }
        }
    }
}

pub(super) fn paint_grid(
    grid: &Grid,
    cache: &mut PaintCache,
    theme: Theme,
    focused: bool,
    bounds: Bounds<Pixels>,
    cell_size: gpui::Size<Pixels>,
    window: &mut Window,
) -> GridPaintStats {
    use TerminalCursorShape::*;
    let Some(style) = grid.style else { return GridPaintStats::default() };
    let width = cell_size.width;
    let row_height = cell_size.height;
    let cursor = style.cursor;
    let cursor_cell = (cursor.shape != Hidden).then(|| usize::try_from(cursor.row).ok())
        .flatten().and_then(|row| Some((row, grid.rows.get(row)?.get(cursor.col)?)));
    let block = cursor_cell.filter(|_| cursor.shape == Block && focused).map(|(row, _)| (row, cursor.col));
    cache.prepare(grid, PaintParams {
        accent: theme.accent,
        on_accent: theme.on_accent,
        background: style.background,
        font_size: TEXT_XS.to_pixels(window.rem_size()),
        cell: cell_size,
    }, block, window);

    let mut stats = GridPaintStats::default();
    if style.background != theme.log {
        window.paint_quad(fill(bounds, rgb(style.background)));
        stats.quad();
    }
    if cache.rows.iter().any(|(_, row)| !row.backgrounds.is_empty()) {
        stats.layer();
        window.paint_layer(bounds, |window| {
            for (index, (_, row)) in cache.rows.iter().enumerate() {
                let y = row_height * index as f32;
                for &(start, end, color) in &row.backgrounds {
                    let origin = bounds.origin + point(width * start as f32, y);
                    window.paint_quad(fill(Bounds::new(origin, size(width * (end - start) as f32, row_height)), color));
                    stats.quad();
                }
            }
        });
    }

    let cursor_bounds = cursor_cell.map(|(row, cell)| {
        let origin = bounds.origin + point(width * cursor.col as f32, row_height * row as f32);
        let width = if cell.flags.contains(TerminalFlags::WIDE_CHAR) { width * 2. } else { width };
        Bounds::new(origin, size(width, row_height))
    });
    let cursor_color = rgb(style.cursor_color);
    let mask = window.content_mask().bounds;
    stats.layer();
    window.paint_layer(bounds, |window| {
        if let Some(mut cursor_bounds) = cursor_bounds.filter(|_| focused) {
            match cursor.shape {
                Beam => cursor_bounds.size.width = px(2.),
                Underline => {
                    cursor_bounds.origin.y += row_height - px(2.);
                    cursor_bounds.size.height = px(2.);
                }
                _ => {}
            }
            window.paint_quad(fill(cursor_bounds, cursor_color));
            stats.quad();
        }
        for (index, (_, row)) in cache.rows.iter().enumerate() {
            let row = if block.is_some_and(|(row, _)| index == row) {
                &cache.block_row.as_ref().unwrap().2
            } else {
                row
            };
            let origin = bounds.origin + point(px(0.), row_height * index as f32);
            for run in &row.underlines {
                window.paint_underline(origin + run.origin, run.end - run.origin.x, &run.style);
            }
            for run in &row.strikes {
                window.paint_strikethrough(origin + run.origin, run.end - run.origin.x, &run.style);
            }
            for text in &row.text {
                let layout = &text.shaped.layout;
                for (run, &glyph_size) in layout.runs.iter().zip(&text.shaped.glyph_sizes) {
                    for glyph in &run.glyphs {
                        let base = origin + point(text.x + glyph.position.x, px(0.));
                        if !Bounds::new(base, glyph_size).intersects(&mask) {
                            continue;
                        }
                        let glyph_origin = base + point(px(0.), text.baseline);
                        let _ = if glyph.is_emoji {
                            window.paint_emoji(glyph_origin, run.font_id, glyph.id, layout.font_size)
                        } else {
                            window.paint_glyph(glyph_origin, run.font_id, glyph.id, layout.font_size, text.color)
                        };
                    }
                }
            }
        }
    });
    if let Some(cursor_bounds) = cursor_bounds.filter(|_| !focused) {
        window.paint_quad(outline(cursor_bounds, cursor_color, gpui::BorderStyle::Solid));
        stats.quad();
    }
    stats
}

#[derive(Default)]
pub(super) struct GridPaintStats {
    #[cfg(test)]
    pub(super) layers: usize,
    #[cfg(test)]
    pub(super) quads: usize,
}

impl GridPaintStats {
    pub(super) fn layer(&mut self) {
        #[cfg(test)]
        { self.layers += 1; }
    }

    pub(super) fn quad(&mut self) {
        #[cfg(test)]
        { self.quads += 1; }
    }
}

pub(super) fn terminal_key(stroke: &str, application_cursor: bool) -> Option<Vec<u8>> {
    let (modifiers, key) = if let Some(prefix) = stroke.strip_suffix("--") {
        (prefix, "-")
    } else {
        stroke.rsplit_once('-').unwrap_or(("", stroke))
    };
    let mut shift = false;
    let mut alt = false;
    let mut ctrl = false;
    for modifier in modifiers.split('-').filter(|part| !part.is_empty()) {
        match modifier {
            "shift" => shift = true,
            "alt" => alt = true,
            "ctrl" => ctrl = true,
            _ => return None,
        }
    }
    let parameter = 1 + u8::from(shift) + 2 * u8::from(alt) + 4 * u8::from(ctrl);
    let letter = match key {
        "up" => Some('A'),
        "down" => Some('B'),
        "right" => Some('C'),
        "left" => Some('D'),
        "home" => Some('H'),
        "end" => Some('F'),
        "f1" => Some('P'),
        "f2" => Some('Q'),
        "f3" => Some('R'),
        "f4" => Some('S'),
        _ => None,
    };
    if let Some(letter) = letter {
        return Some(if parameter != 1 {
            format!("\x1b[1;{parameter}{letter}").into_bytes()
        } else if application_cursor || matches!(letter, 'P'..='S') {
            vec![b'\x1b', b'O', letter as u8]
        } else {
            vec![b'\x1b', b'[', letter as u8]
        });
    }

    let number = match key {
        "insert" => 2,
        "delete" => 3,
        "pageup" => 5,
        "pagedown" => 6,
        "f5" => 15,
        "f6" => 17,
        "f7" => 18,
        "f8" => 19,
        "f9" => 20,
        "f10" => 21,
        "f11" => 23,
        "f12" => 24,
        _ => 0,
    };
    if number != 0 {
        return Some(if parameter == 1 {
            format!("\x1b[{number}~").into_bytes()
        } else {
            format!("\x1b[{number};{parameter}~").into_bytes()
        });
    }

    let mut bytes = Vec::new();
    if alt {
        bytes.push(b'\x1b');
    }
    let byte = match key {
        "enter" => b'\r',
        "backspace" if ctrl => b'\x08',
        "backspace" => b'\x7f',
        "tab" if shift => {
            bytes.extend(b"\x1b[Z");
            return Some(bytes);
        }
        "tab" => b'\t',
        "escape" => b'\x1b',
        "space" | "@" | "2" if ctrl => 0,
        "[" | "3" if ctrl => 27,
        "\\" | "4" if ctrl => 28,
        "]" | "5" if ctrl => 29,
        "^" | "6" if ctrl => 30,
        "_" | "-" | "7" if ctrl => 31,
        "?" | "8" if ctrl => 127,
        "space" if alt => b' ',
        _ => match key.as_bytes() {
            [letter @ b'a'..=b'z'] if ctrl => letter - b'a' + 1,
            [letter @ b'a'..=b'z'] if alt && shift => letter.to_ascii_uppercase(),
            [byte] if alt && byte.is_ascii_graphic() => *byte,
            _ => return None,
        },
    };
    bytes.push(byte);
    Some(bytes)
}

pub(super) fn terminal_tab_title(repo: Option<&str>, index: usize, label: &str) -> String {
    let Some(repo) = repo else { return label.into(); };
    let title = if index == 0 { repo.to_owned() } else { format!("{repo} {}", index + 1) };
    if label.is_empty() { title } else { format!("{title} · {label}") }
}

pub(super) fn max_height(window: &Window) -> f32 {
    (f32::from(window.viewport_size().height) * 0.65).max(MIN_HEIGHT)
}
