use std::ops::Range;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TerminalStyle {
    pub foreground: Option<u32>,
    pub background: Option<u32>,
    pub bold: bool,
}

pub type DisplayLine = (String, Vec<(Range<usize>, TerminalStyle)>);

/// Render text, horizontal cursor edits and ANSI colors from the PTY's scrollback.
pub fn display_lines(lines: &[String]) -> impl Iterator<Item = DisplayLine> + '_ {
    let mut style = TerminalStyle::default();
    lines.iter().map(move |line| render_line(line, &mut style))
}

fn render_line(line: &str, style: &mut TerminalStyle) -> DisplayLine {
    let mut chars = line.chars();
    let mut cells = Vec::<(char, TerminalStyle)>::new();
    let mut column = 0usize;
    while let Some(ch) = chars.next() {
        match ch {
            '\x1b' => match chars.next() {
                Some('[') => {
                    let mut params = String::new();
                    for ch in chars.by_ref() {
                        if ('@'..='~').contains(&ch) {
                            let n = params.parse::<usize>().unwrap_or(1).clamp(1, 32767);
                            match ch {
                                'm' => sgr(&params, style),
                                'C' => column = (column + n).min(32767),
                                'D' => column = column.saturating_sub(n),
                                'G' => column = n - 1,
                                'K' => match params.as_str() {
                                    "2" => cells.clear(),
                                    "1" => {
                                        for cell in cells.iter_mut().take(column + 1) {
                                            *cell = (' ', *style);
                                        }
                                    }
                                    _ => cells.truncate(column),
                                },
                                _ => {}
                            }
                            break;
                        }
                        params.push(ch);
                    }
                }
                Some(']' | 'P' | '_' | '^') => {
                    let mut esc = false;
                    for ch in chars.by_ref() {
                        if ch == '\x07' || (esc && ch == '\\') {
                            break;
                        }
                        esc = ch == '\x1b';
                    }
                }
                Some('(' | ')') => {
                    chars.next();
                }
                _ => {}
            },
            '\r' => column = 0,
            '\x08' => column = column.saturating_sub(1),
            '\t' => column = (column / 8 + 1) * 8,
            ch if !ch.is_control() => {
                if column >= cells.len() {
                    cells.resize(column, (' ', TerminalStyle::default()));
                    cells.push((ch, *style));
                } else {
                    cells[column] = (ch, *style);
                }
                column += 1;
            }
            _ => {}
        }
    }

    let mut text = String::new();
    let mut runs: Vec<(Range<usize>, TerminalStyle)> = Vec::new();
    for (ch, style) in cells {
        let start = text.len();
        text.push(ch);
        if style == TerminalStyle::default() {
            continue;
        }
        if let Some((range, prior)) = runs.last_mut() {
            if *prior == style && range.end == start {
                range.end = text.len();
                continue;
            }
        }
        runs.push((start..text.len(), style));
    }
    (text, runs)
}

fn sgr(params: &str, style: &mut TerminalStyle) {
    // Colons are also used as subparameter delimiters for 256-color and RGB.
    let mut codes = params
        .split([';', ':'])
        .map(|code| code.parse::<u16>().unwrap_or(0));
    while let Some(code) = codes.next() {
        match code {
            0 => *style = TerminalStyle::default(),
            1 => style.bold = true,
            22 => style.bold = false,
            30..=37 => style.foreground = Some(palette(code - 30)),
            40..=47 => style.background = Some(palette(code - 40)),
            90..=97 => style.foreground = Some(palette(code - 82)),
            100..=107 => style.background = Some(palette(code - 92)),
            39 => style.foreground = None,
            49 => style.background = None,
            38 | 48 => {
                let color = match codes.next() {
                    Some(5) => codes.next().filter(|i| *i < 256).map(palette),
                    Some(2) => match (codes.next(), codes.next(), codes.next()) {
                        (Some(r), Some(g), Some(b)) => {
                            Some(rgb(r.min(255), g.min(255), b.min(255)))
                        }
                        _ => None,
                    },
                    _ => None,
                };
                if let Some(color) = color {
                    if code == 38 {
                        style.foreground = Some(color);
                    } else {
                        style.background = Some(color);
                    }
                }
            }
            _ => {}
        }
    }
}

fn rgb(r: u16, g: u16, b: u16) -> u32 {
    u32::from(r) << 16 | u32::from(g) << 8 | u32::from(b)
}

pub(super) fn palette(index: u16) -> u32 {
    const COLORS: [u32; 16] = [
        0x151515, 0xe45555, 0x65bd62, 0xd2b450, 0x689bea, 0xbd78e3, 0x59bec9, 0xd4d4d4, 0x777777,
        0xff7070, 0x8bdf7a, 0xffdf80, 0x83b4ff, 0xdf9cff, 0x7ce3e8, 0xffffff,
    ];
    match index {
        0..=15 => COLORS[usize::from(index)],
        16..=231 => {
            let n = index - 16;
            let level = |v| if v == 0 { 0 } else { 55 + 40 * v };
            rgb(level(n / 36), level(n / 6 % 6), level(n % 6))
        }
        _ => {
            let v = 8 + (index - 232) * 10;
            rgb(v, v, v)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn terminal_colors_and_cursor_edits_preserve_utf8_and_scrollback() {
        let mut buffer = super::super::TerminalBuffer::new();
        buffer.push_bytes(b"abc\rZ\x1b[K\x1b[31m\xe7\x95");
        buffer.push_bytes(b"\x8c\r\nred\x1b[0m!\r\n");
        let snap = buffer.snapshot("test", None);
        let lines: Vec<_> = display_lines(&snap.lines).collect();
        assert_eq!(lines[0].0, "Z界");
        assert_eq!(
            lines[0].1,
            vec![(
                1..4,
                TerminalStyle {
                    foreground: Some(palette(1)),
                    ..TerminalStyle::default()
                }
            )]
        );
        assert_eq!(lines[1].0, "red!");
        assert_eq!(lines[1].1[0].0, 0..3);
    }
}
