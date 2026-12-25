use super::*;
use std::sync::{
    atomic::AtomicUsize,
    mpsc::{self, Sender},
};

struct Fake {
    windows: Vec<Target>,
    calls: Arc<AtomicUsize>,
    started: Option<Sender<()>>,
}

impl Driver for Fake {
    fn windows(
        &self,
        check: &dyn Fn() -> Result<(), &'static str>,
    ) -> Result<Vec<Target>, &'static str> {
        check()?;
        Ok(self.windows.clone())
    }

    fn observe(
        &self,
        target: &Target,
        check: &dyn Fn() -> Result<(), &'static str>,
    ) -> Result<Observation, &'static str> {
        check()?;
        Ok(Observation {
            bounds: target.bounds,
            png: vec![137, 80, 78, 71],
            text: Some("Open notes".into()),
        })
    }

    fn act(
        &self,
        _: &Target,
        _: &Action,
        check: &dyn Fn() -> Result<(), &'static str>,
    ) -> Result<(), &'static str> {
        check()?;
        self.calls.fetch_add(1, Ordering::SeqCst);
        if let Some(started) = &self.started {
            started.send(()).unwrap();
            let deadline = Instant::now() + std::time::Duration::from_secs(3);
            while Instant::now() < deadline {
                check()?;
                std::thread::yield_now();
            }
            panic!("running operation was not canceled");
        }
        Ok(())
    }
}

fn target(id: u64, pid: u32, app: &str, app_id: &str) -> Target {
    let window = serde_json::from_value(serde_json::json!({
        "id": id, "pid": pid, "app": app, "title": "Notes", "front": true,
    }))
    .unwrap();
    Target::new(
        window,
        app_id,
        Bounds {
            x: -20,
            y: 5,
            width: 100,
            height: 80,
        },
    )
}

const CLICK: Action = Action::Click {
    x: 99,
    y: 79,
    button: Button::Left,
};

fn fixture(home: &Path, started: Option<Sender<()>>) -> (Controller, Arc<AtomicUsize>) {
    let calls = Arc::new(AtomicUsize::new(0));
    let windows = vec![
        target(1, 11, "Editor", " Editor.EXE "),
        target(2, 12, "Editor", "editor"),
        target(3, 13, "Browser", "browser"),
        target(4, 14, "1Password", "com.example.1password"),
        target(5, std::process::id(), "Hidden", "other"),
        target(6, 16, "hisyocode", "other"),
    ];
    (
        Controller::new(
            home,
            Fake {
                windows,
                calls: calls.clone(),
                started,
            },
        ),
        calls,
    )
}

#[test]
fn permissions_follow_app_identity_and_protect_sensitive_and_own_windows() {
    let home = tempfile::tempdir().unwrap();
    let (control, calls) = fixture(home.path(), None);
    assert!(control.windows(&|| true).unwrap().1.is_empty());
    assert_eq!(
        control.run(1, 11, Some(&CLICK), false, &|| true).err(),
        Some(DENIED)
    );
    let windows = control.available().unwrap();
    assert_eq!(windows.len(), 3);
    control.allow(&windows[0]).unwrap();
    let (apps, windows) = control.windows(&|| true).unwrap();
    assert_eq!(apps.keys().cloned().collect::<Vec<_>>(), ["editor"]);
    assert_eq!(
        windows
            .iter()
            .map(|target| target.window().id())
            .collect::<Vec<_>>(),
        [1, 2]
    );
    assert_eq!(
        control.run(3, 13, Some(&CLICK), false, &|| true).err(),
        Some(DENIED)
    );
    for (id, pid, app) in [
        (4, 14, "1Password"),
        (5, std::process::id(), "Hidden"),
        (6, 16, "hisyocode"),
    ] {
        assert_eq!(control.allow(&target(id, pid, app, "test")), Err(PROTECTED));
        assert_eq!(
            control.run(id, pid, Some(&CLICK), false, &|| true).err(),
            Some(PROTECTED)
        );
    }
    let (reopened, _) = fixture(home.path(), None);
    assert!(reopened.preferences().allowed.contains_key("editor"));
    control.run(2, 12, Some(&CLICK), false, &|| true).unwrap();
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    control.revoke("editor").unwrap();
    assert!(fixture(home.path(), None)
        .0
        .preferences()
        .allowed
        .is_empty());
}

#[test]
fn takeover_interrupts_running_input_and_rejects_calls_until_resume() {
    let home = tempfile::tempdir().unwrap();
    let (control, _) = fixture(home.path(), None);
    control.allow(&control.available().unwrap()[0]).unwrap();
    let (started, received) = mpsc::channel();
    let (control, _) = fixture(home.path(), Some(started));
    std::thread::scope(|scope| {
        let worker = scope.spawn(|| control.run(1, 11, Some(&CLICK), true, &|| true));
        received
            .recv_timeout(std::time::Duration::from_secs(2))
            .unwrap();
        assert!(control.busy());
        control.set_paused(true).unwrap();
        assert_eq!(
            control.run(1, 11, Some(&CLICK), false, &|| true).err(),
            Some(PAUSED)
        );
        assert_eq!(
            control.run(1, 11, None, false, &|| true).err(),
            Some(PAUSED)
        );
        assert_eq!(control.windows(&|| true).err(), Some(PAUSED));
        assert_eq!(worker.join().unwrap().err(), Some(INTERRUPTED));
    });
    assert_eq!(
        control
            .history()
            .iter()
            .filter(|entry| entry.error == Some(INTERRUPTED))
            .count(),
        1
    );
    assert!(fixture(home.path(), None).0.preferences().paused);
    control.set_paused(false).unwrap();
    assert!(!control.preferences().paused);
    assert!(control.run(1, 11, None, false, &|| true).is_ok());
    assert!(!control.busy());
}

#[test]
fn invalid_action_and_changed_windows_never_call_input_driver() {
    let home = tempfile::tempdir().unwrap();
    let (control, calls) = fixture(home.path(), None);
    control.allow(&control.available().unwrap()[0]).unwrap();
    for (id, pid) in [(1, 12), (99, 11)] {
        assert_eq!(
            control.run(id, pid, Some(&CLICK), false, &|| true).err(),
            Some(window_capture::WINDOW_CHANGED)
        );
    }
    let outside = Action::Scroll {
        x: 100,
        y: 0,
        dx: -1,
        dy: 1,
    };
    assert_eq!(
        control.run(1, 11, Some(&outside), false, &|| true).err(),
        Some(OUTSIDE)
    );
    let invalid = [
        Action::Key {
            key: "--window".into(),
        },
        Action::Key {
            key: "Ctrl+C; Enter".into(),
        },
        Action::Key {
            key: "Ctrl+Alt+Delete".into(),
        },
        Action::Text {
            text: "hi\nthere".into(),
        },
        Action::Text {
            text: "x\u{0}".into(),
        },
        Action::Text {
            text: "あ".repeat(1366),
        },
        Action::Text {
            text: String::new(),
        },
        Action::Scroll {
            x: 0,
            y: 0,
            dx: i32::MIN,
            dy: 0,
        },
    ];
    for action in invalid {
        assert_eq!(
            control.run(1, 11, Some(&action), false, &|| true).err(),
            Some(BAD_INPUT)
        );
    }
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    assert_eq!(control.history().len(), 11);
    assert!(control
        .run(
            1,
            11,
            Some(&Action::Key {
                key: "Ctrl+C".into()
            }),
            false,
            &|| true
        )
        .is_ok());
}

#[test]
fn history_masks_text_bounds_images_and_removes_files() {
    let home = tempfile::tempdir().unwrap();
    let (control, _) = fixture(home.path(), None);
    control.allow(&control.available().unwrap()[0]).unwrap();
    let first = control
        .run(
            1,
            11,
            Some(&Action::Text {
                text: "private body".into(),
            }),
            true,
            &|| true,
        )
        .unwrap();
    assert_eq!(first.entry.detail, "12");
    assert!(!serde_json::to_string(&first.entry)
        .unwrap()
        .contains("private body"));
    assert_eq!(first.text.as_deref(), Some("Open notes"));
    let image = first.entry.image.unwrap();
    let dir = image.parent().unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            image.metadata().unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(dir.metadata().unwrap().permissions().mode() & 0o777, 0o700);
    }
    for _ in 0..IMAGE_LIMIT {
        control.run(1, 11, None, false, &|| true).unwrap();
    }
    assert!(!image.exists());
    assert_eq!(std::fs::read_dir(dir).unwrap().count(), IMAGE_LIMIT);
    assert!(control.history().last().unwrap().image.is_none());
    for _ in 0..HISTORY_LIMIT {
        control.run(1, 11, Some(&CLICK), false, &|| true).unwrap();
    }
    assert_eq!(control.history().len(), HISTORY_LIMIT);
    assert_eq!(std::fs::read_dir(dir).unwrap().count(), 0);
    let saved = control
        .run(1, 11, None, false, &|| true)
        .unwrap()
        .entry
        .image
        .unwrap();
    control.clear_history();
    assert!(control.history().is_empty());
    assert!(!saved.exists());
    assert!(!dir.exists());
}
