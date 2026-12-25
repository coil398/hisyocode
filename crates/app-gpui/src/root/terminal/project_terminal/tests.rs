#[cfg(target_os = "linux")]
use super::grid::GridPaintStats;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};

use hisyocode_core::terminal::{MemoryShell, ShellIo};

use super::*;
use super::super::terminal_worker::Workers;

#[test]
fn project_scrollback_restores_only_for_first_tab() {
    assert!(should_restore_project_scrollback(None));
    let panel = Panel::default();
    assert!(should_restore_project_scrollback(Some(&panel)));
    let mut workers = Workers::default();
    let mut panel = Panel::default();
    push_test_tab(&mut workers, &mut panel, "k", "first", MemoryShell::default());
    assert!(!should_restore_project_scrollback(Some(&panel)));
    for tab in panel.tabs.drain(..) { tab.worker.close(); }
}

fn push_test_tab(workers: &mut Workers, panel: &mut Panel, key: &str, title: &str, shell: impl ShellIo + Send + 'static) {
    let id = workers.id();
    let worker = workers.start(Target::Panel(Some(key.into()), id), move || {
        Ok((ProjectTerminal::new(Box::new(shell)), None))
    }).unwrap();
    panel.push(id, worker, title.into(), None);
}

#[test]
fn split_keeps_two_tabs_visible_and_collapses_when_one_closes() {
    let mut workers = Workers::default();
    let mut panel = Panel::default();
    for title in ["a", "b", "c"] {
        push_test_tab(&mut workers, &mut panel, "k", title, MemoryShell::default());
    }
    let ids: Vec<usize> = panel.tabs.iter().map(|tab| tab.id).collect();
    panel.active = 0;
    panel.split = Some(Split { id: ids[1], vertical: false, second: true });
    assert_eq!(panel.visible_ids(), [ids[0], ids[1]]);
    assert_eq!(panel.focused(), 1);
    panel.select(ids[2]);
    assert_eq!(panel.visible_ids(), [ids[0], ids[2]]);
    panel.select(ids[0]);
    assert_eq!(panel.focused(), 0);
    panel.remove(0);
    assert!(panel.split.is_none());
    assert_eq!(panel.tabs[panel.active].id, ids[2]);
}

#[cfg(unix)]
#[test]
fn dropped_paths_are_quoted_for_the_shell() {
    assert_eq!(terminal_path_text(Path::new("/tmp/shot.png"), false), "/tmp/shot.png");
    assert_eq!(terminal_path_text(Path::new("/tmp/a b's.png"), false), "'/tmp/a b'\\''s.png'");
}

#[test]
fn terminal_keys_encode_xterm_sequences() {
    let cases: &[(&str, bool, &[u8])] = &[
        ("up", false, b"\x1b[A"),
        ("down", true, b"\x1bOB"),
        ("left", true, b"\x1bOD"),
        ("right", false, b"\x1b[C"),
        ("ctrl-left", true, b"\x1b[1;5D"),
        ("alt-shift-right", false, b"\x1b[1;4C"),
        ("home", false, b"\x1b[H"),
        ("end", true, b"\x1bOF"),
        ("pageup", false, b"\x1b[5~"),
        ("pagedown", false, b"\x1b[6~"),
        ("f1", false, b"\x1bOP"),
        ("f4", false, b"\x1bOS"),
        ("f5", false, b"\x1b[15~"),
        ("shift-f12", true, b"\x1b[24;2~"),
        ("ctrl-c", false, b"\x03"),
        ("ctrl-k", false, b"\x0b"),
        ("ctrl-v", false, b"\x16"),
        ("alt-x", false, b"\x1bx"),
        ("alt-shift-x", false, b"\x1bX"),
        ("enter", false, b"\r"),
        ("tab", false, b"\t"),
        ("shift-tab", false, b"\x1b[Z"),
        ("backspace", false, b"\x7f"),
        ("escape", false, b"\x1b"),
    ];
    for &(key, application, expected) in cases {
        assert_eq!(terminal_key(key, application).as_deref(), Some(expected), "{key}");
    }
    assert!(terminal_key("a", false).is_none());
    assert!(terminal_key("日本語", false).is_none());
    assert!(terminal_key("cmd-c", false).is_none());
}

struct InputSpy(Arc<std::sync::Mutex<Vec<u8>>>, Vec<u8>);
impl ShellIo for InputSpy {
    fn write(&mut self, bytes: &[u8]) -> Result<(), String> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(())
    }
    fn read(&mut self) -> Result<Vec<u8>, String> {
        Ok(std::mem::take(&mut self.1))
    }
    fn close(&mut self) -> Result<(), String> {
        Ok(())
    }
}

/// 最初の出力を返し、続きは合図があるまで返さない。最初のフレームを描いたあとに届く出力を作る。
struct LateOutput(Option<Vec<u8>>, Arc<std::sync::atomic::AtomicBool>, Vec<u8>);
impl ShellIo for LateOutput {
    fn write(&mut self, _: &[u8]) -> Result<(), String> {
        Ok(())
    }
    fn read(&mut self) -> Result<Vec<u8>, String> {
        if let Some(first) = self.0.take() {
            return Ok(first);
        }
        if self.1.load(std::sync::atomic::Ordering::Acquire) {
            return Ok(std::mem::take(&mut self.2));
        }
        Ok(Vec::new())
    }
    fn close(&mut self) -> Result<(), String> {
        Ok(())
    }
}

#[gpui::test]
fn project_terminal_receives_control_keys_and_committed_ime_text(cx: &mut gpui::TestAppContext) {
    use gpui::{ElementInputHandler, InputHandler};
    use hisyocode_core::ui_prefs::TextSize;
    use std::sync::Mutex;

    let written = Arc::new(Mutex::new(Vec::new()));
    let (view, cx) = cx.add_window_view(|_, _| {
        let mut root = RootView::with_sessions(Vec::new());
        root.new_thread.open = true;
        root.new_thread.cwd = std::env::current_dir().unwrap().to_string_lossy().into_owned();
        root.focus = Focus::Terminal;
        let key = root.terminal_project().unwrap().key();
        let panel = root.project_terminals.projects.entry(key.clone()).or_default();
        push_test_tab(&mut root.terminal_workers, panel, &key, "sh", InputSpy(written.clone(), Vec::new()));
        root
    });
    cx.update(|window, cx| window.draw(cx).clear());
    cx.simulate_keystrokes("a ctrl-k left");
    let cell_count = |root: &RootView| {
        root.visible_project_terminal().unwrap().1.grid.rows.iter().map(|row| row.len()).sum::<usize>()
    };
    let standard = view.update(cx, |root, _| {
        root.wait_for_terminal_test(|root| cell_count(root) > 0 && written.lock().unwrap().as_slice() == b"a\x0b\x1b[D");
        cell_count(root)
    });
    for text_size in TextSize::ALL {
        view.update(cx, |root, cx| {
            root.set_text_size(text_size).unwrap();
            cx.notify();
        });
        cx.update(|window, cx| window.draw(cx).clear());
        view.update(cx, |root, _| root.wait_for_terminal_test(|root| match text_size {
            TextSize::Small => cell_count(root) > standard,
            TextSize::Standard => cell_count(root) == standard,
            TextSize::Large => cell_count(root) < standard,
        }));
    }

    let mut input = ElementInputHandler::new(Bounds::default(), view.clone());
    cx.update(|window, cx| {
        input.replace_and_mark_text_in_range(None, "日本", None, window, cx);
        assert_eq!(written.lock().unwrap().as_slice(), b"a\x0b\x1b[D");
        input.replace_text_in_range(None, "日本語", window, cx);
    });
    view.update(cx, |root, _| {
        root.wait_for_terminal_test(|_| written.lock().unwrap().as_slice() == "a\x0b\x1b[D日本語".as_bytes());
    });
}

#[gpui::test]
fn project_terminal_frames_and_input_keep_background_regions_cached(cx: &mut gpui::TestAppContext) {
    use crate::root::test_session;
    use crate::ui_diagnostics::{draw_for_bounds, measure_frame};
    use hisyocode_core::session::{TurnItem, TurnStatus};
    use std::time::Duration;

    let folder = tempfile::tempdir().unwrap();
    let mut session = test_session("terminal-cache", "端末の計測", TurnStatus::Running);
    session.cwd = Some(folder.path().to_owned());
    session.turns[0].items.extend((0..300).map(|i| TurnItem::AssistantMessage {
        text: format!("## 作業 {i}\n\n会話の本文です。"),
    }));
    let written = Arc::new(std::sync::Mutex::new(Vec::new()));
    let (layer, cx) = cx.add_window_view(|_, cx| {
        let mut root = RootView::with_sessions(vec![session]);
        root.list.select(0);
        root.show_panel_tab(super::super::right_panel::PanelTab::Diff);
        let key = root.project_target().unwrap().key();
        let panel = root.project_terminals.projects.entry(key.clone()).or_default();
        push_test_tab(&mut root.terminal_workers, panel, &key, "sh",
            InputSpy(written.clone(), b"READY".to_vec()));
        root.focus = Focus::Terminal;
        let root = cx.new(|cx| {
            super::super::start_terminal_wakeup(&mut root, cx);
            root
        });
        super::super::TurnSpinnerWindow::new(root, cx)
    });
    let view = layer.read_with(cx, |layer, _| layer.root.clone());
    cx.simulate_resize(size(px(1600.), px(1000.)));
    cx.update(draw_for_bounds);
    assert!(cx.debug_bounds("right-panel").is_some());
    assert!(cx.debug_bounds("sidebar-resize").is_some());
    let rows = view.read_with(cx, |root, _| root.detail_list.item_count());
    assert!(rows >= 250, "transcript rows: {rows}");

    let draw = |cx: &mut gpui::VisualTestContext| cx.update(|window, app| window.draw(app).clear());
    let wait_for_patch = |cx: &mut gpui::VisualTestContext, ready: &dyn Fn(&Tab) -> bool| {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            cx.run_until_parked();
            if view.read_with(cx, |root, _| ready(root.visible_project_terminal().unwrap().1)) {
                break;
            }
            assert!(Instant::now() < deadline, "terminal wakeup timed out");
            std::thread::sleep(Duration::from_millis(1));
        }
    };
    wait_for_patch(cx, &|tab| tab.grid.rows.first().is_some_and(|row| row[0].text == 'R'));
    draw(cx);
    // GPUI refreshes the window once when changing from pointer to keyboard navigation.
    cx.simulate_keystrokes("a");
    draw(cx);

    for (fullscreen, background) in [(false, 0x223344), (true, 0x334455)] {
        if fullscreen {
            view.update(cx, |root, cx| {
                root.toggle_fullscreen_terminal(true).unwrap();
                cx.notify();
            });
            draw(cx);
        }
        let spans = measure_frame(|| {
            view.update(cx, |root, _| {
                root.visible_project_terminal().unwrap().1.worker.send(Command::Layout {
                    colors: (0xeeeeee, background),
                    size: None,
                });
            });
            wait_for_patch(cx, &|tab| tab.grid.style.is_some_and(|style| style.background == background));
            draw(cx);
        });
        assert!(spans.iter().any(|&(name, _)| name == "render.terminal"));
        let input = measure_frame(|| {
            cx.simulate_keystrokes("a ctrl-k tab");
            draw(cx);
        });
        for (phase, sample) in [("patch", spans), ("input", input)] {
            for (name, _) in &sample {
                assert!(!name.starts_with("render.transcript") && !name.starts_with("render.sidebar")
                    && *name != "render.right_panel", "fullscreen={fullscreen} {phase}: {sample:?}");
            }
        }
    }
    let deadline = Instant::now() + Duration::from_secs(5);
    while written.lock().unwrap().as_slice() != b"aa\x0b\ta\x0b\t" {
        assert!(Instant::now() < deadline, "terminal keys did not reach the worker");
        std::thread::sleep(Duration::from_millis(1));
    }
    eprintln!("terminal region cache rows={rows} drawer_background_renders=0 fullscreen_sidebar_renders=0");
}

#[cfg(target_os = "linux")]
const BENCH_COLUMNS: usize = 120;
#[cfg(target_os = "linux")]
const BENCH_ROWS: usize = 40;

#[cfg(target_os = "linux")]
fn benchmark_row(phase: usize) -> Arc<[terminal_worker::Cell]> {
    (0..BENCH_COLUMNS).map(|col| {
        let group = col / 12;
        let text = match col % 12 {
            0 => ['日', '本', '語'][phase % 3],
            1 => ' ',
            2..=7 => ['─', '│', '╭', '╮', '╰', '╯'][col % 12 - 2],
            8 => 'e',
            9 => '→',
            _ => 'A',
        };
        let flags = match col % 12 {
            0 => TerminalFlags::WIDE_CHAR,
            1 => TerminalFlags::WIDE_CHAR_SPACER,
            _ => TerminalFlags::empty(),
        } | if group % 2 == 0 { TerminalFlags::BOLD | TerminalFlags::UNDERCURL } else {
            TerminalFlags::ITALIC | TerminalFlags::DIM | TerminalFlags::STRIKEOUT
        };
        terminal_worker::Cell {
            text,
            marks: (col % 12 == 8).then(|| vec!['\u{301}'].into_boxed_slice()),
            fg: if group % 2 == 0 { 0xffd700 } else { 0x7cdfff },
            bg: if group % 2 == 0 { 0x172946 } else { 0x50353a },
            flags,
            selected: group == 2,
            mark: match group { 3 => Mark::Found, 4 => Mark::Current, 5 => Mark::Link, _ => Mark::None },
        }
    }).collect()
}

#[cfg(target_os = "linux")]
struct GridBenchmark {
    grid: Grid,
    cache: PaintCache,
    stats: GridPaintStats,
}

#[cfg(target_os = "linux")]
impl Render for GridBenchmark {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let entity = cx.entity();
        canvas(|_, _, _| (), move |bounds, (), window, cx| {
            entity.update(cx, |bench, _| {
                bench.stats = paint_grid(&bench.grid, &mut bench.cache, Theme::current(), true,
                    bounds, size(px(8.), px(18.)), window);
            });
        }).size_full()
    }
}

#[test]
#[cfg(target_os = "linux")]
#[ignore = "requires an X11 display and the native GPUI text system"]
fn project_terminal_grid_native_benchmark() {
    use super::terminal_worker::{Cursor, GridStyle};

    gpui::Application::new().run(|cx| {
        let handle = cx.open_window(gpui::WindowOptions {
            window_bounds: Some(gpui::WindowBounds::Windowed(Bounds::new(point(px(0.), px(0.)), size(px(1024.), px(768.))))),
            ..Default::default()
        }, |_, cx| cx.new(|_| GridBenchmark {
            grid: Grid {
                rows: (0..BENCH_ROWS).map(benchmark_row).collect(),
                style: Some(GridStyle {
                    mouse: TerminalMode::empty(),
                    cursor: Cursor { row: 0, col: 2, shape: TerminalCursorShape::Block },
                    cursor_color: 0xffffff,
                    background: 0x151515,
                }),
            },
            cache: PaintCache::default(),
            stats: GridPaintStats::default(),
        })).unwrap();
        let draw = |cx: &mut gpui::App| gpui::AnyWindowHandle::from(handle)
            .update(cx, |_, window, app| window.draw(app).clear()).unwrap();
        draw(cx);
        for (kind, expected_rows) in [("one-row", 1), ("cursor-only", 0), ("scroll", BENCH_ROWS)] {
            let mut samples = Vec::new();
            for step in 0..31 {
                let (before, expected_chars) = handle.update(cx, |bench, _, cx| {
                    match kind {
                        "one-row" => bench.grid.rows[1] = benchmark_row(step),
                        "cursor-only" => bench.grid.style.as_mut().unwrap().cursor.col = 2 + step % 5,
                        "scroll" => {
                            bench.grid.rows = (step + 1..=step + BENCH_ROWS).map(benchmark_row).collect();
                        }
                        _ => unreachable!(),
                    }
                    cx.notify();
                    (bench.cache.row_builds, bench.cache.characters.len())
                }).unwrap();
                let start = Instant::now();
                draw(cx);
                samples.push(start.elapsed());
                handle.update(cx, |bench, _, _| {
                    assert_eq!(bench.cache.row_builds - before, expected_rows);
                    assert_eq!(bench.cache.characters.len(), expected_chars);
                    assert_eq!(bench.stats.layers, 2);
                    assert!(bench.stats.quads <= BENCH_ROWS * (BENCH_COLUMNS / 12) + 2);
                }).unwrap();
            }
            samples.sort();
            handle.update(cx, |bench, _, _| {
                assert!(bench.cache.characters.values().any(|text| {
                    text.layout.runs.iter().any(|run| !run.glyphs.is_empty())
                }));
                let old_layers: usize = bench.cache.rows.iter().map(|(_, row)| row.text.len()).sum();
                eprintln!("terminal grid {kind} n={} p50={:.3}ms p95={:.3}ms row_hits={}/{} characters={} layers={} previous_layers={} quads={} previous_background_quads>={}",
                    samples.len(), samples[15].as_secs_f64() * 1_000., samples[29].as_secs_f64() * 1_000.,
                    BENCH_ROWS - expected_rows, BENCH_ROWS, bench.cache.characters.len(), bench.stats.layers,
                    old_layers, bench.stats.quads, BENCH_COLUMNS * BENCH_ROWS);
                assert!(old_layers > 3_000);
            }).unwrap();
        }
        cx.spawn(async |cx| {
            cx.update(|cx| cx.quit()).unwrap();
        }).detach();
    });
}

#[gpui::test]
fn project_terminal_drawer_sits_below_composer_and_spans_right_panel(
    cx: &mut gpui::TestAppContext,
) {
    let (view, cx) = cx.add_window_view(|_, _| {
        let mut root = RootView::with_sessions(Vec::new());
        root.new_thread.open = true;
        root.new_thread.cwd = std::env::temp_dir().display().to_string();
        let key = root.terminal_project().unwrap().key();
        let panel = root.project_terminals.projects.entry(key.clone()).or_default();
        push_test_tab(
            &mut root.terminal_workers,
            panel,
            &key,
            "sh",
            MemoryShell::default(),
        );
        root.show_panel_tab(crate::root::right_panel::PanelTab::Diff);
        root
    });
    cx.simulate_resize(size(px(1280.), px(720.)));
    cx.update(crate::ui_diagnostics::draw_for_bounds);

    let terminal = cx.debug_bounds("project-terminal").expect("terminal drawer");
    let composer = cx.debug_bounds("composer").expect("composer");
    let sidebar_resize = cx.debug_bounds("sidebar-resize").expect("sidebar edge");
    let right_panel = cx.debug_bounds("right-panel").expect("right panel");
    assert!(terminal.top() > composer.bottom());
    assert!(right_panel.bottom() <= terminal.top());
    assert!((terminal.left() - sidebar_resize.right()).abs() <= px(1.));
    assert_eq!(terminal.right(), px(1280.));
    assert_eq!(
        terminal.size.width,
        right_panel.size.width + (right_panel.left() - terminal.left())
    );

    let tab_id = view.update(cx, |root, cx| {
        let id = root.visible_project_terminal().unwrap().1.id;
        root.toggle_fullscreen_terminal(true).unwrap();
        cx.notify();
        id
    });
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    let maximized = cx.debug_bounds("project-terminal").unwrap();
    assert_eq!((maximized.top(), maximized.bottom()), (px(0.), px(720.)));
    assert_eq!(maximized.left(), terminal.left());
    assert_eq!(maximized.right(), terminal.right());

    let grid_height = view.read_with(cx, |root, _| root.visible_project_terminal().unwrap().1.size.unwrap().0.height);
    let app_control_home = tempfile::tempdir().unwrap();
    let (controller, target) = crate::root::app_control_ui::tests::app_control_fixture(app_control_home.path());
    controller.allow(&target).unwrap();
    view.update(cx, |root, cx| {
        root.app_control.controller = Some(controller);
        cx.notify();
    });
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    let bar = cx.debug_bounds("app-control-bar").unwrap();
    let maximized = cx.debug_bounds("project-terminal").unwrap();
    assert!(bar.size.height > px(0.));
    assert_eq!(maximized.top(), bar.bottom());
    assert_eq!(maximized.bottom(), px(720.));
    view.read_with(cx, |root, _| {
        let height = root.visible_project_terminal().unwrap().1.size.unwrap().0.height;
        assert_eq!(grid_height - height, bar.size.height);
    });

    let home = tempfile::tempdir().unwrap();
    let project = cx.update(|window, cx| {
        view.update(cx, |root, cx| {
            root.term_base = Some(home.path().to_owned());
            root.allow_project_actions().unwrap();
            root.ensure_focus(cx).focus(window);
            cx.notify();
            root.action_project().unwrap()
        })
    });
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    assert!(cx.debug_bounds("confirm-no").is_some());
    cx.simulate_keystrokes("escape");
    view.read_with(cx, |root, _| assert!(root.pending_confirm.is_none()));
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    assert_eq!(cx.debug_bounds("project-terminal"), Some(maximized));
    assert_eq!(hisyocode_core::project::project_actions::permission(home.path(), &project).unwrap(), Some(false));

    view.update(cx, |root, cx| {
        assert_eq!(root.visible_project_terminal().unwrap().1.id, tab_id);
        assert!(root.project_terminals.independent.tabs.is_empty());
        root.dispatch("terminal.fullscreen").unwrap();
        assert_eq!(root.visible_project_terminal().unwrap().1.id, tab_id);
        root.term_base = None;
        cx.notify();
    });
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    assert_eq!(cx.debug_bounds("project-terminal").unwrap(), terminal);

    view.update(cx, |root, cx| {
        root.fill.prefs.right_panel.open = false;
        cx.notify();
    });
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    let terminal = cx.debug_bounds("project-terminal").expect("terminal drawer without right panel");
    let composer = cx.debug_bounds("composer").expect("composer without right panel");
    assert!(terminal.top() > composer.bottom());
    assert!((terminal.left() - sidebar_resize.right()).abs() <= px(1.));
    assert_eq!(terminal.right(), px(1280.));
}

#[gpui::test]
fn independent_fullscreen_owns_the_workspace_and_routes_input(cx: &mut gpui::TestAppContext) {
    let written = Arc::new(std::sync::Mutex::new(Vec::new()));
    let (view, cx) = cx.add_window_view(|_, _| {
        let mut root = RootView::with_sessions(Vec::new());
        assert!(root.terminal_project().is_err());
        let id = root.terminal_workers.id();
        let spy = InputSpy(written.clone(), b"\x1b[?1002h\x1b[?1006h\x1b[38;5;196;48;2;1;2;3mX".to_vec());
        let worker = root.terminal_workers.start(Target::Panel(None, id), move || {
            Ok((ProjectTerminal::new(Box::new(spy)), None))
        }).unwrap();
        root.project_terminals.independent.push(id, worker, "sh".into(), None);
        root.show_panel_tab(crate::root::right_panel::PanelTab::Diff);
        root
    });
    cx.simulate_resize(size(px(1280.), px(720.)));
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    let composer = cx.debug_bounds("composer").unwrap();
    let panel = cx.debug_bounds("right-panel").unwrap();
    let shortcut = crate::keys::FULLSCREEN_TERMINAL;
    cx.simulate_keystrokes(shortcut);
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    let body = cx.debug_bounds("project-terminal").unwrap();
    let edge = cx.debug_bounds("sidebar-resize").unwrap().right();
    assert_eq!(body.left(), edge + px(1.)); // サイドバーの右罫線
    assert_eq!((body.top(), body.right(), body.bottom()), (px(0.), px(1280.), px(720.)));
    assert!(body.contains(&composer.center()) && body.contains(&panel.center()));

    cx.simulate_keystrokes("a escape tab ctrl-c ctrl-d ctrl-z ctrl-[ f5 up alt-x ctrl-k");
    let dims = |root: &RootView| {
        let rows = &root.visible_project_terminal().unwrap().1.grid.rows;
        (rows.first().map_or(0, |row| row.len()), rows.len())
    };
    let before = view.update(cx, |root, _| {
        root.wait_for_terminal_test(|root| written.lock().unwrap().as_slice()
            == b"a\x1b\t\x03\x04\x1a\x1b\x1b[15~\x1b[A\x1bx\x0b" && dims(root).1 > 24);
        dims(root)
    });
    view.update(cx, |root, _| {
        root.wait_for_terminal_test(|root| {
            let grid = &root.visible_project_terminal().unwrap().1.grid;
            grid.style.is_some_and(|s| s.mouse.contains(TerminalMode::SGR_MOUSE))
                && grid.rows[0][0].fg == 0xff0000 && grid.rows[0][0].bg == 0x010203
        });
    });
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    let corner = cx.debug_bounds("terminal-grid").unwrap().origin + point(px(1.), px(1.));
    cx.simulate_click(corner, Modifiers::default());
    view.update(cx, |root, _| {
        root.wait_for_terminal_test(|_| written.lock().unwrap().ends_with(b"\x1b[<0;1;1M\x1b[<0;1;1m"));
    });
    cx.simulate_resize(size(px(1500.), px(900.)));
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    view.update(cx, |root, _| root.wait_for_terminal_test(|root| {
        let after = dims(root);
        after.0 > before.0 && after.1 > before.1
    }));
    cx.simulate_keystrokes(shortcut);
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    view.read_with(cx, |root, _| assert!(!root.project_terminal_open()));
    assert!(cx.debug_bounds("composer").is_some());
    cx.simulate_keystrokes(shortcut);
    cx.simulate_keystrokes("b");
    view.update(cx, |root, _| root.wait_for_terminal_test(|_| written.lock().unwrap().ends_with(b"b")));
}

#[gpui::test]
fn fullscreen_search_bar_takes_typing_and_reports_matches(cx: &mut gpui::TestAppContext) {
    let written = Arc::new(std::sync::Mutex::new(Vec::new()));
    let (view, cx) = cx.add_window_view(|_, _| {
        let mut root = RootView::with_sessions(Vec::new());
        let id = root.terminal_workers.id();
        let spy = InputSpy(written.clone(), b"one needle\r\ntwo Needle\r\n".to_vec());
        let worker = root.terminal_workers.start(Target::Panel(None, id), move || {
            Ok((ProjectTerminal::new(Box::new(spy)), None))
        }).unwrap();
        root.project_terminals.independent.push(id, worker, "sh".into(), None);
        root
    });
    cx.simulate_resize(size(px(1280.), px(720.)));
    cx.simulate_keystrokes(crate::keys::FULLSCREEN_TERMINAL);
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    cx.simulate_keystrokes("ctrl-shift-f");
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    assert!(cx.debug_bounds("terminal-search").is_some());
    view.update(cx, |root, _| {
        root.type_text("needle");
        root.wait_for_terminal_test(|root| {
            root.project_terminals.search.as_ref().is_some_and(|search| search.status == Some((2, 2)))
        });
    });
    cx.simulate_keystrokes("shift-enter");
    view.update(cx, |root, _| root.wait_for_terminal_test(|root| {
        root.project_terminals.search.as_ref().is_some_and(|search| search.status == Some((1, 2)))
    }));
    cx.simulate_keystrokes("escape");
    assert!(view.read_with(cx, |root, _| root.project_terminals.search.is_none() && root.focus == Focus::Terminal));
    assert!(written.lock().unwrap().is_empty());
}

#[test]
fn terminal_keys_do_nothing_outside_the_terminal() {
    let mut root = RootView::with_sessions(Vec::new());
    for key in ["ctrl-shift-f", "ctrl-shift-d", "ctrl-shift-o", "ctrl-shift-]", "cmd-d"] {
        let _ = root.handle_key(key);
        assert!(root.project_terminals.search.is_none(), "{key}");
        assert!(!root.project_terminal_open(), "{key}");
        assert_ne!(root.focus, Focus::TerminalSearch, "{key}");
    }
}

#[test]
fn registered_tabs_start_once_the_folder_is_allowed() {
    use hisyocode_core::project::project_actions;

    let base = std::env::temp_dir().join(format!("hisyocode-presets-{}", std::process::id()));
    let (home, project) = (base.join("home"), base.join("project"));
    std::fs::create_dir_all(&project).unwrap();
    let (program, args) = if cfg!(windows) {
        ("cmd.exe", vec!["/D".into(), "/C".into(), "exit".into(), "0".into()])
    } else {
        ("true", vec![])
    };
    let action = project_actions::add(&project, "登録コマンド", program, args).unwrap();
    project_actions::set_when(&project, &action.id, Some("terminal")).unwrap();

    let mut root = RootView::with_sessions(Vec::new());
    root.term_base = Some(home.clone());
    root.new_thread.open = true;
    root.new_thread.cwd = project.to_string_lossy().into_owned();
    root.toggle_project_terminal().unwrap();
    let key = root.terminal_project().unwrap().key();
    assert_eq!(root.project_terminals.projects[&key].tabs.len(), 1);
    assert_eq!(root.pending_confirm.as_ref().map(|pending| pending.command.as_str()), Some("action.trust"));

    root.dispatch("confirm").unwrap();
    let panel = &root.project_terminals.projects[&key];
    assert_eq!(panel.tabs.len(), 2);
    assert_eq!(panel.active, 1);
    root.wait_for_terminal_test(|root| root.visible_project_terminal().is_some_and(|(_, tab)| tab.title == "登録コマンド"));
    assert_eq!(project_actions::permission(&home, &root.terminal_project().unwrap()), Ok(Some(true)));

}

#[gpui::test]
fn split_keys_move_input_between_the_panes(cx: &mut gpui::TestAppContext) {
    let written = [Arc::new(std::sync::Mutex::new(Vec::new())), Arc::new(std::sync::Mutex::new(Vec::new()))];
    let (view, cx) = cx.add_window_view(|_, _| {
        let mut root = RootView::with_sessions(Vec::new());
        for (index, written) in written.iter().enumerate() {
            let id = root.terminal_workers.id();
            let spy = InputSpy(written.clone(), Vec::new());
            let worker = root.terminal_workers.start(Target::Panel(None, id), move || {
                Ok((ProjectTerminal::new(Box::new(spy)), None))
            }).unwrap();
            root.project_terminals.independent.push(id, worker, format!("t{index}"), None);
        }
        let panel = &mut root.project_terminals.independent;
        panel.active = 0;
        panel.split = Some(Split { id: panel.tabs[1].id, vertical: false, second: false });
        root
    });
    cx.simulate_resize(size(px(1280.), px(720.)));
    cx.simulate_keystrokes(crate::keys::FULLSCREEN_TERMINAL);
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    cx.simulate_keystrokes("a ctrl-shift-]");
    cx.simulate_keystrokes("b");
    view.update(cx, |root, _| root.wait_for_terminal_test(|_| written[0].lock().unwrap().ends_with(b"a")
        && written[1].lock().unwrap().ends_with(b"b")));
    assert_eq!(*written[0].lock().unwrap(), b"a");
    assert_eq!(*written[1].lock().unwrap(), b"b");
}

#[gpui::test]
fn fullscreen_output_is_drawn_while_the_window_is_not_reported_active(cx: &mut gpui::TestAppContext) {
    let release = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let gate = release.clone();
    let (view, cx) = cx.add_window_view(move |_, _| {
        let mut root = RootView::with_sessions(Vec::new());
        root.desktop_services = true;
        let id = root.terminal_workers.id();
        let spy = LateOutput(Some(b"x".to_vec()), gate, b"\rprompt$ ".to_vec());
        let worker = root.terminal_workers.start(Target::Panel(None, id), move || {
            Ok((ProjectTerminal::new(Box::new(spy)), Some(Started::Project("sh".into(), false))))
        }).unwrap();
        root.project_terminals.independent.push(id, worker, String::new(), None);
        root
    });
    cx.simulate_resize(size(px(1280.), px(720.)));
    cx.simulate_keystrokes(crate::keys::FULLSCREEN_TERMINAL);
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    let deadline = Instant::now() + std::time::Duration::from_secs(5);
    loop {
        let drawn = view.update(cx, |root, cx| {
            root.unread.focused = false;
            root.apply_terminal_updates(cx);
            root.visible_project_terminal().is_some_and(|(_, tab)| {
                let first = tab.grid.rows.first().map(|row| row.iter().take(8).map(|cell| cell.text).collect::<String>());
                if first.as_deref().is_some_and(|text| text.starts_with('x')) {
                    release.store(true, std::sync::atomic::Ordering::Release);
                }
                first.as_deref() == Some("prompt$ ")
            })
        });
        if drawn {
            break;
        }
        assert!(Instant::now() < deadline, "shell output never reached the grid");
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
}

#[test]
fn legacy_open_terminal_loads_closed_and_saves_only_height() {
    let home = super::super::tests::temp_home("terminal-panel-prefs");
    let path = home.join(".hisyocode/project-terminals.json");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, r#"{"project":{"open":true,"height":312.0}}"#).unwrap();

    let mut terminals = ProjectTerminals::load(&home);
    let panel = terminals.projects.get_mut("project").unwrap();
    assert!(!panel.open);
    assert!(panel.tabs.is_empty());
    assert_eq!(panel.prefs.height, 312.);
    push_test_tab(&mut Workers::default(), panel, "project", "shell", MemoryShell::default());
    assert!(panel.open);
    terminals.save(&home).unwrap();

    let saved: serde_json::Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    assert_eq!(saved, serde_json::json!({"project": {"height": 312.0}}));
    assert!(!ProjectTerminals::load(&home).projects["project"].open);
    std::fs::remove_dir_all(home).unwrap();
}

#[cfg(unix)]
#[gpui::test]
fn project_git_workspace_repo_switch_sets_terminal_cwd_and_tab_titles(cx: &mut gpui::TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    hisyocode_core::terminal::set_default_shell(dir.path(), "sh").unwrap();
    let main = dir.path().join("repo-a");
    let extra = dir.path().join("repo-b");
    std::fs::create_dir(&main).unwrap();
    std::fs::create_dir(&extra).unwrap();
    let mut session = super::super::tests::session("multi-terminal", "端末", hisyocode_core::session::TurnStatus::Completed);
    session.cwd = Some(main.clone());
    let key = super::super::ThreadKey::of(&session);
    let (view, cx) = cx.add_window_view(|_, _| {
        let mut root = RootView::with_sessions(vec![session]);
        root.term_base = Some(dir.path().to_owned());
        root.workspaces.put(hisyocode_core::project::workspaces::Workspace {
            name: "workspace".into(), folder: main.display().to_string(),
            additional_folders: vec![extra.display().to_string()], ..Default::default()
        });
        root.workspaces.threads.insert(key.clone(), 1);
        root.select_key(&key);
        root.toggle_project_terminal().unwrap();
        root
    });
    cx.simulate_resize(gpui::size(px(1440.), px(900.)));
    let title = |root: &RootView| {
        let project = root.terminal_tab_project().unwrap().unwrap();
        let (panel, tab) = root.visible_project_terminal().unwrap();
        terminal_tab_title(root.terminal_repo_label(&project).as_deref(), panel.active, &tab.title)
    };
    view.update(cx, |root, _| {
        root.wait_for_terminal_test(|root| root.visible_project_terminal().is_some_and(|(_, tab)| tab.starting.is_none()));
        assert_eq!(title(root), "repo-a · sh");
    });
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    let switch = cx.debug_bounds("terminal-repo-switch").unwrap().center();
    cx.simulate_click(switch, gpui::Modifiers::default());
    view.update(cx, |root, _| {
        assert_eq!(root.terminal_project().unwrap().cwd, extra);
        assert!(title(root).starts_with("repo-b"));
        root.add_project_terminal().unwrap();
        root.wait_for_terminal_test(|root| root.visible_project_terminal().is_some_and(|(_, tab)|
            tab.starting.is_none() && tab.grid.rows.iter().any(|row| row.iter().any(|cell| cell.text != ' '))));
        let (_, tab) = root.visible_project_terminal().unwrap();
        tab.worker.send(Command::Write(b"printf 'ready' > .terminal-cwd\r".to_vec()));
        root.wait_for_terminal_test(|_| std::fs::read_to_string(extra.join(".terminal-cwd")).is_ok_and(|text| text == "ready"));
        assert_eq!(title(root), "repo-b 2 · sh");
        assert!(!main.join(".terminal-cwd").exists());
        root.cycle_project_repo().unwrap();
        assert_eq!(root.terminal_project().unwrap().cwd, main);
        assert_eq!(title(root), "repo-a · sh");
    });
}

#[test]
fn project_terminal_repo_selection_preserves_a_wsl_unc_location() {
    let mut root = RootView::with_sessions(Vec::new());
    root.new_thread.open = true;
    root.new_thread.workspace = Some(1);
    root.workspaces.put(hisyocode_core::project::workspaces::Workspace {
        name: "mixed".into(), folder: r"C:\work\main".into(), location: Location::Native,
        additional_folders: vec![r"\\wsl.localhost\Ubuntu\home\dev\extra".into()], ..Default::default()
    });

    assert_eq!(root.terminal_project().unwrap().location, Location::Native);
    root.cycle_project_repo().unwrap();
    let target = root.terminal_project().unwrap();
    assert_eq!(target.cwd, Path::new("/home/dev/extra"));
    assert_eq!(target.location, Location::Wsl { distro: "Ubuntu".into() });
    assert_eq!(root.terminal_project().unwrap(), target);
    root.cycle_project_repo().unwrap();
    assert_eq!(root.terminal_project().unwrap().location, Location::Native);
}

#[test]
fn project_terminal_keeps_an_additional_repo_in_another_wsl_distro() {
    let mut root = RootView::with_sessions(Vec::new());
    let ubuntu = Location::Wsl { distro: "Ubuntu".into() };
    let debian = Location::Wsl { distro: "Debian".into() };
    let extra = r"\\wsl.localhost\Debian\home\user\repo";
    root.new_thread.open = true;
    root.new_thread.workspace = Some(1);
    root.new_thread.location = ubuntu.clone();
    root.workspaces.put(hisyocode_core::project::workspaces::Workspace {
        name: "workspace".into(), folder: "/home/user/main".into(), location: ubuntu.clone(),
        additional_folders: vec![extra.into()], ..Default::default()
    });

    assert_eq!(root.terminal_project().unwrap().location, ubuntu);
    root.cycle_project_repo().unwrap();
    let project = root.terminal_project().unwrap();
    assert_eq!(project.cwd, Path::new("/home/user/repo"));
    assert_eq!(project.location, debian);
    let folders = CheckpointFolders { configured_at: None, additional: vec![extra.into()] };
    assert_eq!(folders.load(Path::new("/home/user/main"), &ubuntu),
        [PathBuf::from("/home/user/main"), PathBuf::from(extra)]);
}

#[cfg(unix)]
#[test]
fn project_git_pr_commands_use_the_linked_worktree_when_an_extra_repo_is_selected() {
    use std::os::unix::fs::PermissionsExt;
    const TRACE: &str = "HISYOCODE_TEST_PR_WORKTREE_TRACE";
    let Some(trace) = std::env::var_os(TRACE) else {
        let dir = tempfile::tempdir().unwrap();
        let gh = dir.path().join("gh");
        std::fs::write(&gh, r#"#!/bin/sh
printf '%s %s\n' "$2" "$(pwd -P)" >> "$HISYOCODE_TEST_PR_WORKTREE_TRACE"
case "$2" in
    view) printf '%s\n' '{"number":54,"title":"test","headRefOid":"abcdefg","baseRefName":"main"}' ;;
    list) printf '[]\n' ;;
esac
"#).unwrap();
        std::fs::set_permissions(&gh, std::fs::Permissions::from_mode(0o700)).unwrap();
        let name = module_path!().split_once("::").unwrap().1;
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", &format!("{name}::project_git_pr_commands_use_the_linked_worktree_when_an_extra_repo_is_selected"), "--nocapture"])
            .env(TRACE, dir.path().join("calls")).env("HISYOCODE_GH", gh).output().unwrap();
        assert!(output.status.success() && dir.path().join("calls").is_file(),
            "{}{}", String::from_utf8_lossy(&output.stdout), String::from_utf8_lossy(&output.stderr));
        return;
    };

    let dir = tempfile::tempdir().unwrap();
    let main = dir.path().join("main");
    let worktree = dir.path().join("worktree");
    let extra = dir.path().join("extra");
    std::fs::create_dir(&main).unwrap();
    std::fs::create_dir(&extra).unwrap();
    let git = |args: &[&str]| {
        let output = std::process::Command::new("git").current_dir(&main).args(args).output().unwrap();
        assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    };
    git(&["init", "-q"]);
    git(&["-c", "user.name=Test", "-c", "user.email=test@example.com", "commit", "-qm", "init", "--allow-empty"]);
    git(&["worktree", "add", "-b", "thread", worktree.to_str().unwrap()]);
    let mut session = super::super::tests::session("pr-worktree", "PR", hisyocode_core::session::TurnStatus::Completed);
    session.cwd = Some(worktree.clone());
    let key = super::super::ThreadKey::of(&session);
    let mut root = RootView::with_sessions(vec![session]);
    root.term_base = Some(dir.path().to_owned());
    root.workspaces.put(hisyocode_core::project::workspaces::Workspace {
        folder: main.display().to_string(), additional_folders: vec![extra.display().to_string()],
        ..Default::default()
    });
    root.workspaces.threads.insert(key.clone(), 1);
    root.select_key(&key);
    let primary = root.primary_project_target().unwrap();
    assert_eq!(primary.cwd(), main);
    root.select_project_repo(&primary, &primary.with_cwd(&extra).unwrap());
    assert_eq!(root.project_target().unwrap().cwd(), extra);

    root.palette.query = "A test PR".into();
    root.dispatch("pr.create").unwrap();
    root.dispatch("pr.status").unwrap();
    root.palette.query = "merge".into();
    for action in ["pr.merge", "pr.merge.confirm", "pr.stack"] {
        root.dispatch(action).unwrap();
    }
    let worktree = std::fs::canonicalize(worktree).unwrap();
    let expected = ["create", "view", "view", "merge", "list"].map(|action| format!("{action} {}", worktree.display()));
    assert_eq!(std::fs::read_to_string(trace).unwrap().lines().collect::<Vec<_>>(), expected);
}

#[cfg(unix)]
#[test]
fn project_terminal_repo_switch_starts_registered_tabs_in_the_new_repo() {
    use hisyocode_core::project::project_actions;
    let base = tempfile::tempdir().unwrap();
    let main = base.path().join("main");
    let extra = base.path().join("extra");
    std::fs::create_dir(&main).unwrap();
    std::fs::create_dir(&extra).unwrap();
    let mut root = RootView::with_sessions(Vec::new());
    root.term_base = Some(base.path().to_owned());
    root.new_thread.open = true;
    root.new_thread.workspace = Some(1);
    root.workspaces.put(hisyocode_core::project::workspaces::Workspace {
        name: "workspace".into(), folder: main.display().to_string(),
        additional_folders: vec![extra.display().to_string()], ..Default::default()
    });
    let action = project_actions::add(&extra, "登録コマンド", "sh",
        vec!["-c".into(), "printf ready > .terminal-action".into()]).unwrap();
    project_actions::set_when(&extra, &action.id, Some("terminal")).unwrap();
    let project = RootView::local_project(&extra, Location::Native).unwrap();
    project_actions::set_permission(base.path(), &project, true).unwrap();

    root.toggle_project_terminal().unwrap();
    root.cycle_project_repo().unwrap();
    assert_eq!(root.terminal_project().unwrap(), project);
    root.wait_for_terminal_test(|_| std::fs::read_to_string(extra.join(".terminal-action")).is_ok_and(|text| text == "ready"));
    assert!(root.project_terminal_open());
    assert!(!main.join(".terminal-action").exists());
}

#[test]
fn remote_project_targets_keep_host_paths_and_separate_terminal_tabs() {
    let mut root = RootView::with_sessions(Vec::new());
    for id in ["first", "second"] {
        root.remotes.push(crate::remote::RemotePanel::new(hisyocode_core::text::links::Remote {
            id: id.into(), name: id.into(), origin: "http://127.0.0.1:1".into(), token: String::new(),
            routes: Vec::new(),
        }));
    }
    root.new_thread.open = true;
    root.new_thread.cwd = r"C:\work\project".into();
    root.new_thread.remote = Some("first".into());
    let first = root.project_target().unwrap();
    let ProjectTarget::Remote { directory, .. } = &first else { panic!("remote project expected") };
    assert_eq!(directory.cwd, Path::new(r"C:\work\project"));
    let key = first.key();
    let panel = root.project_terminals.projects.entry(key.clone()).or_default();
    push_test_tab(&mut root.terminal_workers, panel, &key, "first shell", MemoryShell::default());

    root.new_thread.remote = Some("second".into());
    assert_ne!(root.project_target().unwrap().key(), key);
    assert!(!root.project_terminal_open());
    root.new_thread.remote = Some("first".into());
    assert_eq!(root.visible_project_terminal().unwrap().1.title, "first shell");
}

#[test]
fn threads_and_fresh_view_share_the_same_project_terminal() {
    let mut first = super::super::tests::session("first", "端末", hisyocode_core::session::TurnStatus::Completed);
    first.cwd = Some("/project/one".into());
    let mut second = first.clone();
    second.id.0 = "second".into();
    let mut other = second.clone();
    other.id.0 = "other".into();
    other.cwd = Some("/project/two".into());

    let mut root = RootView::with_sessions(vec![first, second, other]);
    root.list.select(0);
    let key = root.terminal_project().unwrap().key();
    let panel = root.project_terminals.projects.entry(key.clone()).or_default();
    push_test_tab(&mut root.terminal_workers, panel, &key, "shared", MemoryShell::default());

    root.list.select(1);
    assert_eq!(root.visible_project_terminal().unwrap().1.title, "shared");
    root.dispatch("thread.settle").unwrap();
    assert_eq!(root.visible_project_terminal().unwrap().1.title, "shared");
    root.list.select(2);
    assert!(!root.project_terminal_open());
    root.new_thread.open = true;
    root.new_thread.cwd = "/project/one".into();
    assert_eq!(root.visible_project_terminal().unwrap().1.title, "shared");
    root.handle_key("ctrl-`").unwrap();
    assert!(!root.project_terminal_open());
    root.handle_key("ctrl-`").unwrap();
    assert_eq!(root.visible_project_terminal().unwrap().1.title, "shared");
}

#[test]
fn closing_a_tab_closes_its_shell_and_selects_a_neighbor() {
    struct CloseSpy(Arc<AtomicBool>);
    impl ShellIo for CloseSpy {
        fn write(&mut self, _: &[u8]) -> Result<(), String> {
            Ok(())
        }
        fn read(&mut self) -> Result<Vec<u8>, String> {
            Ok(Vec::new())
        }
        fn close(&mut self) -> Result<(), String> {
            self.0.store(true, Ordering::Relaxed);
            Ok(())
        }
    }

    let mut workers = Workers::default();
    let mut panel = Panel::default();
    let closed = Arc::new(AtomicBool::new(false));
    push_test_tab(&mut workers, &mut panel, "test", "sh", CloseSpy(closed.clone()));
    push_test_tab(&mut workers, &mut panel, "test", "zsh", MemoryShell::default());
    // Ensure the first shell exists before asking to close it.
    panel.tabs[0].worker.draw();
    assert!(matches!(workers.events.recv_timeout(std::time::Duration::from_secs(5)).unwrap().event, Event::Frame(_)));
    assert_eq!(panel.tabs[panel.active].title, "zsh");
    let first = panel.remove(0);
    first.worker.close();
    assert!(matches!(workers.events.recv_timeout(std::time::Duration::from_secs(5)).unwrap().event, Event::Closed(Ok(()))));
    assert!(closed.load(Ordering::Relaxed));
    assert_eq!(panel.tabs[panel.active].title, "zsh");
    panel.remove(0).worker.close();
    assert!(!panel.open);
    assert!(panel.tabs.is_empty());
}

#[test]
fn replaced_login_drops_delayed_start_failure() {
    use std::sync::mpsc;
    use std::time::Duration;

    let mut root = RootView::new();
    let (entered, started) = mpsc::channel();
    let (release, unblock) = mpsc::channel();
    root.start_login_worker(move || {
        entered.send(()).unwrap();
        unblock.recv_timeout(Duration::from_secs(5)).unwrap();
        Err("old startup failed".into())
    }).unwrap();
    started.recv_timeout(Duration::from_secs(5)).unwrap();
    let old = root.active_login_terminal_ref().unwrap().id;

    root.open_settings();
    root.settings.select_page(crate::settings::Page::Providers);
    root.start_login_worker(|| {
        Ok((ProjectTerminal::from_output(b"new output"), Some(Started::Login {
            key: "login:replacement".into(),
            title: "Replacement".into(),
            note: None,
        })))
    }).unwrap();
    root.wait_for_terminal_test(|root| {
        root.login_terminals.get("login:replacement").is_some_and(|terminal| {
            terminal.grid.rows.first().is_some_and(|row| row.iter().take(10).map(|cell| cell.text).collect::<String>() == "new output")
        })
    });
    release.send(()).unwrap();
    loop {
        let message = root.terminal_workers.events.recv_timeout(Duration::from_secs(5)).unwrap();
        let old_failure = message.target == Target::Login(old) && matches!(message.event, Event::StartFailed(_));
        assert_eq!(root.apply_terminal_update(message, |_| panic!("stale clipboard")), TerminalUpdate::None);
        if old_failure {
            break;
        }
    }
    assert!(root.last_error.is_none());
    assert_eq!(root.active_login_terminal.as_deref(), Some("login:replacement"));
}

#[test]
fn provider_logout_start_failed_records_row_error_without_overwriting_shared_error() {
    use std::sync::mpsc;
    use std::time::Duration;

    let mut root = RootView::new();
    root.last_error = Some("existing error".into());
    let (entered, started) = mpsc::channel();
    let (release, unblock) = mpsc::channel();
    root.start_login_worker(move || {
        entered.send(()).unwrap();
        unblock.recv_timeout(Duration::from_secs(5)).unwrap();
        Err("logout start failed".into())
    }).unwrap();
    let id = root.pending_login.as_ref().unwrap().terminal.id;
    root.settings.provider_logout_terminals.insert(id, (
        hisyocode_core::providers::provider_login::ProviderLogin::OpenCode,
        hisyocode_core::agent::location::Location::Native,
    ));
    started.recv_timeout(Duration::from_secs(5)).unwrap();
    release.send(()).unwrap();
    let message = root.terminal_workers.events.recv_timeout(Duration::from_secs(5)).unwrap();
    assert!(matches!(message.event, Event::StartFailed(_)));
    assert_eq!(root.apply_terminal_update(message, |_| {}), TerminalUpdate::Root);
    assert_eq!(root.last_error.as_deref(), Some("existing error"));
    assert_eq!(root.settings.provider_logout_errors.get("update:opencode:native").map(String::as_str), Some("logout start failed"));
}

#[test]
fn palette_login_opens_providers_and_detects_the_url() {
    let mut root = RootView::new();
    root.focus = Focus::Palette;
    root.palette.open = true;
    root.palette.argument = crate::palette::argument_prompt("provider.login");
    root.palette.query = "claude".into();
    let url = "https://example.test/oauth?state=abc";
    root.start_login_worker(move || {
        let shell = MemoryShell { incoming: format!("Open {url}\r\n").into_bytes(), ..Default::default() };
        Ok((ProjectTerminal::new(Box::new(shell)), Some(Started::Login {
            key: "login:claude:native".into(),
            title: "Claude".into(),
            note: None,
        })))
    }).unwrap();
    root.pending_login.as_mut().unwrap().palette_query = Some("claude".into());

    root.wait_for_terminal_test(|root| {
        root.active_login_terminal_ref().is_some_and(|terminal| terminal.detected_url.as_deref() == Some(url))
    });
    assert!(!root.palette.open);
    assert!(root.settings.open);
    assert_eq!(root.settings.page(), crate::settings::Page::Providers);
    assert_eq!(root.focus, Focus::LoginTerminal);

    root.settings.select_page(crate::settings::Page::General);
    root.remember_settings_page();
    assert_eq!(root.focus, Focus::Settings);

    root.settings.select_page(crate::settings::Page::Providers);
    root.focus = Focus::LoginTerminal;
    root.settings.return_focus = Focus::LoginTerminal;
    root.close_settings();
    assert_eq!(root.focus, Focus::Composer);
    assert!(!root.settings.open);
}

#[gpui::test]
fn login_pane_copies_the_url_and_disappears_when_settings_close(cx: &mut gpui::TestAppContext) {
    let url = "https://example.test/oauth?state=abc";
    let (view, cx) = cx.add_window_view(|_, _| RootView::new());
    view.update(cx, |root, cx| {
        root.open_settings();
        root.settings.select_page(crate::settings::Page::Providers);
        root.attach_update_terminal("update:test".into(), ProjectTerminal::from_output(url.as_bytes()), "Test".into()).unwrap();
        root.show_update_terminal("update:test");
        root.wait_for_terminal_test(|root| {
            root.active_login_terminal_ref().is_some_and(|terminal| terminal.detected_url.as_deref() == Some(url))
        });
        cx.notify();
    });
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    let copy = cx.debug_bounds("login-terminal-copy-url").unwrap().center();
    cx.simulate_click(copy, Modifiers::default());
    cx.update(|_, cx| assert_eq!(cx.read_from_clipboard().and_then(|item| item.text()).as_deref(), Some(url)));
    view.update(cx, |root, cx| {
        assert!(root.active_login_terminal_ref().unwrap().copied_url_at.is_some());
        root.close_settings();
        cx.write_to_clipboard(gpui::ClipboardItem::new_string("unchanged".into()));
        cx.notify();
    });
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    cx.simulate_click(copy, Modifiers::default());
    cx.update(|_, cx| assert_eq!(cx.read_from_clipboard().and_then(|item| item.text()).as_deref(), Some("unchanged")));
}

#[test]
fn successful_login_exit_closes_only_its_terminal() {
    let mut root = RootView::new();
    for key in ["login:first", "login:second", "login:hidden"] {
        let key = key.to_string();
        let started_key = key.clone();
        root.start_login_worker(move || {
            Ok((ProjectTerminal::from_output(b""), Some(Started::Login {
                key: started_key,
                title: String::new(),
                note: None,
            })))
        }).unwrap();
        root.wait_for_terminal_test(|root| root.login_terminals.contains_key(&key));
    }

    let first_id = root.login_terminals["login:first"].id;
    let hidden_id = root.login_terminals["login:hidden"].id;
    root.active_login_terminal = Some("login:first".into());
    root.focus = Focus::LoginTerminal;
    assert_eq!(root.apply_terminal_update(Message { target: Target::Login(first_id), event: Event::Exited(1) }, drop), TerminalUpdate::None);
    assert!(root.login_terminals.contains_key("login:first"));
    assert_eq!(root.active_login_terminal.as_deref(), Some("login:first"));

    assert_eq!(root.apply_terminal_update(Message { target: Target::Login(first_id), event: Event::Exited(0) }, drop), TerminalUpdate::Root);
    assert!(!root.login_terminals.contains_key("login:first"));
    assert_eq!(root.active_login_terminal, None);
    assert_eq!(root.focus, Focus::Composer);

    root.active_login_terminal = Some("login:second".into());
    root.focus = Focus::LoginTerminal;
    assert_eq!(root.apply_terminal_update(Message { target: Target::Login(hidden_id), event: Event::Exited(0) }, drop), TerminalUpdate::Root);
    assert!(!root.login_terminals.contains_key("login:first"));
    assert!(root.login_terminals.contains_key("login:second"));
    assert!(!root.login_terminals.contains_key("login:hidden"));
    assert_eq!(root.active_login_terminal.as_deref(), Some("login:second"));
    assert_eq!(root.focus, Focus::LoginTerminal);
}

#[test]
fn git_login_start_closes_usage_page_and_focuses_terminal() {
    let mut root = RootView::with_sessions(Vec::new());
    let id = root.terminal_workers.id();
    let target = Target::Panel(None, id);
    let worker = root.terminal_workers.start(target.clone(), || {
        Ok((ProjectTerminal::new(Box::new(MemoryShell::default())), None))
    }).unwrap();
    root.project_terminals.independent.push(id, worker, "starting".into(), None);
    root.usage_page.open = true;
    root.focus = Focus::Palette;

    assert_eq!(root.apply_terminal_update(Message {
        target,
        event: Event::Started(Started::GitLogin("gh auth login".into())),
    }, drop), TerminalUpdate::Root);
    assert!(!root.usage_page.open);
    assert_eq!(root.focus, Focus::Terminal);
}

#[test]
fn fullscreen_shows_the_independent_terminal_from_hidden_and_open_drawers() {
    let mut root = RootView::with_sessions(Vec::new());
    assert!(root.project_target().is_err());
    let id = root.terminal_workers.id();
    let worker = root.terminal_workers.start(Target::Panel(None, id), || {
        Ok((ProjectTerminal::new(Box::new(MemoryShell::default())), None))
    }).unwrap();
    root.project_terminals.independent.push(id, worker, "shell".into(), None);
    root.project_terminals.independent_drawer = true;

    assert_eq!(root.visible_project_terminal().unwrap().1.id, id);
    root.toggle_project_terminal().unwrap();
    assert!(root.visible_project_terminal().is_none());
    assert!(root.project_terminals.independent.closed_at.is_some());

    root.toggle_fullscreen_terminal(false).unwrap();
    let (panel, tab) = root.visible_project_terminal().unwrap();
    assert_eq!(tab.id, id);
    assert!(panel.closed_at.is_none());

    root.leave_fullscreen_terminal();
    assert_eq!(root.visible_project_terminal().unwrap().1.id, id);
    root.toggle_fullscreen_terminal(true).unwrap();
    assert!(root.fullscreen_terminal());
    assert_eq!(root.visible_project_terminal().unwrap().1.id, id);
}

#[test]
fn closed_project_tab_drops_queued_view_and_clipboard_results() {
    use std::time::Duration;

    let mut root = RootView::new();
    root.new_thread.open = true;
    root.new_thread.cwd = std::env::current_dir().unwrap().to_string_lossy().into_owned();
    let key = root.terminal_project().unwrap().key();
    let panel = root.project_terminals.projects.entry(key.clone()).or_default();
    push_test_tab(&mut root.terminal_workers, panel, &key, "old", MemoryShell::default());
    panel.tabs[0].worker.draw();
    let frame = root.terminal_workers.events.recv_timeout(Duration::from_secs(5)).unwrap();
    assert!(matches!(frame.event, Event::Frame(_)));

    panel.remove(0).worker.close();
    push_test_tab(&mut root.terminal_workers, panel, &key, "new", MemoryShell::default());
    assert_eq!(root.apply_terminal_update(Message {
        target: frame.target.clone(),
        event: Event::Selection(Some("stale".into())),
    }, |_| panic!("stale clipboard")), TerminalUpdate::None);
    assert_eq!(root.apply_terminal_update(frame, drop), TerminalUpdate::None);
    let (_, tab) = root.visible_project_terminal().unwrap();
    assert_eq!(tab.title, "new");
    assert!(tab.grid.rows.is_empty());
}

#[test]
fn failed_project_start_restores_the_previously_selected_tab() {
    use std::time::Duration;

    let mut root = RootView::new();
    root.new_thread.open = true;
    root.new_thread.cwd = std::env::current_dir().unwrap().to_string_lossy().into_owned();
    let key = root.terminal_project().unwrap().key();
    let panel = root.project_terminals.projects.entry(key.clone()).or_default();
    push_test_tab(&mut root.terminal_workers, panel, &key, "first", MemoryShell::default());
    push_test_tab(&mut root.terminal_workers, panel, &key, "second", MemoryShell::default());
    panel.active = 0;

    let failed = root.terminal_workers.id();
    let worker = root.terminal_workers.start(Target::Panel(Some(key), failed), || Err("cannot start shell".into())).unwrap();
    let starting = TabStart { active: Some(panel.tabs[0].id), open: true, focus: root.focus };
    panel.push(failed, worker, String::new(), Some(starting));
    root.focus = Focus::Terminal;
    let message = root.terminal_workers.events.recv_timeout(Duration::from_secs(5)).unwrap();
    assert_ne!(root.apply_terminal_update(message, drop), TerminalUpdate::None);
    assert_eq!(root.last_error.as_deref(), Some("cannot start shell"));
    assert_eq!(root.visible_project_terminal().unwrap().1.title, "first");
    assert_ne!(root.focus, Focus::Terminal);
}

#[test]
fn project_visibility_and_height_round_trip_separately() {
    let home =
        std::env::temp_dir().join(format!("hisyocode-terminal-prefs-{}", std::process::id()));
    let mut state = ProjectTerminals::default();
    let first = state.projects.entry("native:/one".into()).or_default();
    first.open = true;
    first.prefs.height = 333.;
    state
        .projects
        .entry("native:/two".into())
        .or_default()
        .prefs
        .height = 456.;
    state.save(&home).unwrap();
    let restored = ProjectTerminals::load(&home);
    std::fs::remove_dir_all(home).unwrap();
    assert!(!restored.projects["native:/one"].open);
    assert_eq!(restored.projects["native:/one"].prefs.height, 333.);
    assert!(!restored.projects["native:/two"].open);
    assert_eq!(restored.projects["native:/two"].prefs.height, 456.);
}
