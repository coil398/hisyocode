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
