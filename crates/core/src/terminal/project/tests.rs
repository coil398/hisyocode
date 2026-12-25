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
