use super::*;

const SITE: &str = "http://localhost:5173";
const OTHER: &str = "http://localhost:5174";
const PASSWORD: &str = "test-password-for-mask";

struct Mock {
    url: String,
    browser: Browser,
    capture: bool,
    redirect: bool,
}

impl Driver for Mock {
    fn execute(&mut self, request: Request) {
        if let Err(error) = request.authorize(&self.url) {
            request.finish(Err(error));
            return;
        }
        if let Action::Navigate { url } = &request.action {
            request.begin_main_navigation().unwrap();
            assert_eq!(self.browser.allows_navigation(url, false), Some(true));
            let target = if self.redirect { OTHER } else { url };
            if self.browser.allows_navigation(target, false) == Some(false) {
                assert!(!request.current());
                return;
            }
            self.url = target.to_owned();
            self.browser.main_navigation_committed();
        }
        let message = if let Action::Fill { selector, text } = &request.action {
            if selector == "input[type=password]" {
                request.remember_sensitive_fill();
            }
            text
        } else {
            "test error"
        };
        let page = Observation {
            url: self.url.clone(),
            console: vec![ConsoleEntry {
                level: "error".into(),
                message: message.into(),
            }],
            dom: vec![Element {
                tag: "input".into(),
                label: message.into(),
                selector: Some(format!("#{message} > input:nth-of-type(1)")),
            }],
            value: Some(serde_json::json!(message)),
            ..Observation::default()
        };
        request.finish(Ok((page, self.capture.then(|| b"test image".to_vec()))));
    }
}

fn setup() -> (Browser, Mock) {
    let browser = Browser::default();
    browser.set_sites(Sites::from([(SITE.into(), true)]));
    browser.set_page(Some(SITE));
    let mock = Mock {
        url: SITE.into(),
        browser: browser.clone(),
        capture: false,
        redirect: false,
    };
    (browser, mock)
}

fn wait_pending(browser: &Browser) {
    let deadline = Instant::now() + Duration::from_secs(2);
    while !browser.state().busy {
        assert!(Instant::now() < deadline, "request was not queued");
        std::thread::yield_now();
    }
}

fn run(
    browser: &Browser,
    driver: &mut impl Driver,
    action: Action,
) -> Result<Report, &'static str> {
    std::thread::scope(|thread| {
        let result = thread.spawn(|| browser.submit(action, || true));
        wait_pending(browser);
        browser.dispatch(driver);
        result.join().unwrap()
    })
}

#[test]
fn permissions_are_persisted_and_use_canonical_origins() {
    let home = tempfile::tempdir().unwrap();
    assert!(load_sites(home.path()).is_empty());
    let sites = Sites::from([
        (
            origin("HTTPS://Staging.Example.COM:443/path").unwrap(),
            true,
        ),
        (SITE.into(), false),
    ]);
    save_sites(home.path(), &sites).unwrap();
    assert_eq!(load_sites(home.path()), sites);
    assert_eq!(
        allowed(&sites, "https://staging.example.com/next?value=1"),
        Ok(())
    );
    for url in [
        SITE,
        "https://staging.example.com:81",
        "http://staging.example.com",
        OTHER,
    ] {
        assert_eq!(allowed(&sites, url), Err(NOT_ALLOWED));
    }
    for url in [
        "about:blank",
        "chrome://settings",
        "file:///tmp/test",
        "data:text/html,body",
        "javascript:alert(1)",
        "https://x:y@staging.example.com",
        "https:///staging.example.com",
    ] {
        assert_eq!(origin(url), Err(BAD_URL));
    }
}

#[test]
fn rejects_unapproved_operations_and_blocks_redirects() {
    let (browser, mut driver) = setup();
    assert_eq!(
        browser
            .submit(Action::Navigate { url: OTHER.into() }, || true)
            .err(),
        Some(NOT_ALLOWED)
    );
    assert_eq!(
        browser
            .submit(
                Action::Navigate {
                    url: "file:///tmp/local".into()
                },
                || true
            )
            .err(),
        Some(BAD_URL)
    );
    browser.set_page(Some(OTHER));
    assert_eq!(
        browser.submit(Action::Observe, || true).err(),
        Some(NOT_ALLOWED)
    );
    browser.set_page(Some(SITE));
    driver.redirect = true;
    assert_eq!(
        run(
            &browser,
            &mut driver,
            Action::Navigate {
                url: format!("{SITE}/redirect")
            }
        )
        .err(),
        Some(BLOCKED)
    );
    assert_eq!(driver.url, SITE);
    assert_eq!(browser.history()[0].error, Some(BLOCKED));
    assert_eq!(browser.allows_navigation(OTHER, false), None);
}

#[test]
fn webkit_frame_navigations_keep_the_main_request_running_after_commit() {
    struct FrameLoads(Browser);
    impl Driver for FrameLoads {
        fn execute(&mut self, request: Request) {
            request.authorize(SITE).unwrap();
            request.begin_main_navigation().unwrap();
            assert_eq!(self.0.allows_navigation(SITE, false), Some(true));
            self.0.main_navigation_committed();
            for url in ["about:blank".into(), "about:srcdoc".into(), format!("blob:{SITE}/id")] {
                assert_eq!(self.0.allows_navigation(&url, false), Some(true));
            }
            for url in [OTHER.into(), format!("blob:{OTHER}/id"), "blob:null/id".into()] {
                assert_eq!(self.0.allows_navigation(&url, false), Some(false));
                assert!(request.current());
            }
            request.finish(Ok((Observation { url: SITE.into(), ..Observation::default() }, None)));
        }
    }
    let (browser, _) = setup();
    let mut driver = FrameLoads(browser.clone());
    let action = Action::Navigate { url: SITE.into() };
    assert!(run(&browser, &mut driver, action).is_ok());
    assert!(browser.history()[0].ok);
    assert_eq!(browser.allows_navigation(SITE, true), None);
    assert_eq!(browser.allows_navigation(OTHER, true), None);
}

#[test]
fn revoking_site_permission_releases_the_navigation_guard() {
    struct Revoke(Browser);
    impl Driver for Revoke {
        fn execute(&mut self, request: Request) {
            request.authorize(SITE).unwrap();
            assert_eq!(self.0.allows_navigation(OTHER, false), Some(false));
            assert!(request.current());
            self.0.set_sites(Sites::from([(SITE.into(), false)]));
            assert!(!request.current());
            for target in [SITE, OTHER] {
                assert_eq!(self.0.allows_navigation(target, true), None);
            }
        }
    }
    let (browser, _) = setup();
    let mut driver = Revoke(browser.clone());
    assert_eq!(run(&browser, &mut driver, Action::Observe).err(), Some(INTERRUPTED));
}

#[test]
fn takeover_cancels_queued_work_and_releases_manual_navigation() {
    let (browser, mut driver) = setup();
    std::thread::scope(|thread| {
        let result = thread.spawn(|| browser.submit(Action::Observe, || true));
        wait_pending(&browser);
        browser.set_takeover(true);
        assert_eq!(result.join().unwrap().err(), Some(TAKEN_OVER));
    });
    assert_eq!(
        browser
            .submit(Action::Press { key: Key::Enter }, || true)
            .err(),
        Some(TAKEN_OVER)
    );
    assert_eq!(browser.allows_navigation(OTHER, false), None);
    assert!(browser.state().url.is_none());
    browser.set_takeover(false);
    assert!(run(&browser, &mut driver, Action::Observe).is_ok());
}

#[test]
fn takeover_discards_a_result_from_a_driver_that_was_already_running() {
    #[derive(Default)]
    struct InFlight(Option<Request>);
    impl Driver for InFlight {
        fn execute(&mut self, request: Request) {
            request.authorize(SITE).unwrap();
            self.0 = Some(request);
        }
    }

    let (browser, _) = setup();
    std::thread::scope(|thread| {
        let result = thread.spawn(|| browser.submit(Action::Observe, || true));
        wait_pending(&browser);
        let mut driver = InFlight::default();
        browser.dispatch(&mut driver);
        let request = driver.0.unwrap();
        assert!(request.current());

        browser.set_takeover(true);
        assert!(!request.current());
        request.finish(Ok((
            Observation {
                url: SITE.into(),
                ..Observation::default()
            },
            None,
        )));
        assert_eq!(result.join().unwrap().err(), Some(TAKEN_OVER));
        assert_eq!(browser.history()[0].error, Some(TAKEN_OVER));
    });
}

#[test]
fn scroll_defaults_the_omitted_axis_to_zero() {
    let (browser, mut driver) = setup();
    for (args, expected) in [
        (serde_json::json!({"action":"scroll","y":600}), (0, 600)),
        (serde_json::json!({"action":"scroll","x":120}), (120, 0)),
    ] {
        let action = serde_json::from_value(args).unwrap();
        match &action {
            Action::Scroll { x, y } => assert_eq!((*x, *y), expected),
            _ => panic!("expected a scroll action"),
        }
        let report = run(&browser, &mut driver, action).unwrap();
        assert_eq!(report.operation.action, "scroll");
        assert!(report.operation.ok);
    }
}

#[test]
fn all_operations_record_and_mask_input() {
    let (browser, mut driver) = setup();
    for action in [
        Action::Navigate {
            url: format!("{SITE}/?hidden=1#state"),
        },
        Action::Click {
            selector: "button".into(),
        },
        Action::Fill {
            selector: "input[type=password]".into(),
            text: PASSWORD.into(),
        },
        Action::Press { key: Key::Escape },
        Action::Scroll { x: 2, y: 100 },
        Action::Observe,
        Action::Evaluate {
            selector: "button".into(),
            property: Property::Visible,
        },
    ] {
        let report = run(&browser, &mut driver, action).unwrap();
        assert_eq!(report.page.url, format!("{SITE}/"));
        assert_eq!(report.operation.console_errors, 1);
        assert!(!serde_json::to_string(&report.operation).unwrap().contains(PASSWORD));
        if report.operation.action == "fill" {
            assert_eq!(report.page.console[0].message, "[masked]");
            assert_eq!(report.page.value, Some(serde_json::json!("[masked]")));
            assert_eq!(report.page.dom[0].label, "[masked]");
            assert_eq!(
                report.page.dom[0].selector.as_deref(),
                Some("#test-password-for-mask > input:nth-of-type(1)")
            );
        }
    }
    let history = browser.history();
    assert_eq!(history.len(), 7);
    assert_eq!(history[4].action, "fill");
    assert_eq!(history[4].console[0].message, "[masked]");
    assert!(history.iter().all(|record| record.ok && record.time_ms > 0));
    browser.clear_history();
    assert!(browser.0.lock().unwrap().sensitive.is_empty());
}

#[test]
fn ordinary_fills_remain_visible_in_responses_and_history() {
    let (browser, mut driver) = setup();
    for text in ["1", "牛乳"] {
        let report = run(&browser, &mut driver, Action::Fill {
            selector: "#query".into(),
            text: text.into(),
        }).unwrap();
        assert_eq!(report.page.value, Some(serde_json::json!(text)));
        assert_eq!(report.operation.console[0].message, text);
        assert_eq!(browser.history()[0].console[0].message, text);
        assert!(report.page.dom[0].selector.as_deref().unwrap().ends_with(":nth-of-type(1)"));
    }
    assert!(browser.0.lock().unwrap().sensitive.is_empty());
}

#[test]
fn screenshots_are_private_and_removed_on_eviction_and_clear() {
    let (browser, mut driver) = setup();
    driver.capture = true;
    let first = run(&browser, &mut driver, Action::Observe)
        .unwrap()
        .operation
        .screenshot
        .unwrap();
    let last = run(&browser, &mut driver, Action::Observe)
        .unwrap()
        .operation
        .screenshot
        .unwrap();
    assert!(first.is_file());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            first.metadata().unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(
            first
                .parent()
                .unwrap()
                .metadata()
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o700
        );
    }
    driver.capture = false;
    for _ in 1..HISTORY_LIMIT {
        run(&browser, &mut driver, Action::Observe).unwrap();
    }
    assert_eq!(browser.history().len(), HISTORY_LIMIT);
    assert!(!first.exists());
    assert!(last.exists());
    browser.clear_history();
    assert!(browser.history().is_empty());
    assert!(!last.parent().unwrap().exists());
}
