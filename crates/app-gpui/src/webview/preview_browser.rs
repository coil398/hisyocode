//! Foreground WebView driver for the browser request queue.

use hisyocode_core::desktop::browser_automation as browser;

#[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows"))]
mod native {
    use super::browser::{self, Action, Observation};
    use std::sync::{mpsc, Arc, Mutex};
    use std::time::{Duration, Instant};

    const QUIET: Duration = Duration::from_millis(250);
    const MAX_RESULT_BYTES: usize = 512 * 1024;

    #[derive(Clone, Copy)]
    struct Load {
        generation: u64,
        loading: bool,
        changed: Instant,
    }

    #[derive(Clone)]
    pub(crate) struct Surface(Arc<Mutex<Load>>);

    impl Default for Surface {
        fn default() -> Self {
            Self(Arc::new(Mutex::new(Load {
                generation: 0,
                loading: true,
                changed: Instant::now(),
            })))
        }
    }

    impl Surface {
        pub(crate) fn page_load(
            &self,
            browser: &browser::Browser,
            event: &wry::PageLoadEvent,
            url: &str,
        ) {
            // WebKit can finish the initial blank page after load_url has started a navigation.
            if url.trim().eq_ignore_ascii_case("about:blank") {
                return;
            }
            let started = matches!(event, wry::PageLoadEvent::Started);
            let mut load = self.0.lock().unwrap();
            load.loading = started;
            if started {
                load.generation += 1;
            }
            load.changed = Instant::now();
            drop(load);
            if started {
                // Wry emits Started at main-document commit on WebKit.
                browser.main_navigation_committed();
            }
        }

        #[cfg(not(test))]
        pub(crate) fn navigation(&self) {
            self.0.lock().unwrap().changed = Instant::now();
        }
    }

    pub(crate) trait Preview {
        fn url(&self) -> wry::Result<String>;
        fn load_url(&self, url: &str) -> wry::Result<()>;
        fn evaluate(&self, script: &str) -> wry::Result<mpsc::Receiver<String>>;
        #[cfg(target_os = "linux")]
        fn capture(&self) -> mpsc::Receiver<Option<Vec<u8>>>;
    }

    #[cfg(not(test))]
    impl Preview for wry::WebView {
        fn url(&self) -> wry::Result<String> {
            super::super::browser_url(self)
        }

        fn load_url(&self, url: &str) -> wry::Result<()> {
            wry::WebView::load_url(self, url)
        }

        fn evaluate(&self, script: &str) -> wry::Result<mpsc::Receiver<String>> {
            let (sender, receiver) = mpsc::channel();
            self.evaluate_script_with_callback(script, move |result| {
                let _ = sender.send(result);
            })?;
            Ok(receiver)
        }

        #[cfg(target_os = "linux")]
        fn capture(&self) -> mpsc::Receiver<Option<Vec<u8>>> {
            screenshot::start(self)
        }
    }

    pub(crate) struct Work {
        request: browser::Request,
        step: Step,
    }

    enum Step {
        Start,
        Act(mpsc::Receiver<String>, Instant),
        Settle {
            after: Instant,
            generation: u64,
        },
        Read {
            reply: mpsc::Receiver<String>,
            generation: u64,
            url: String,
        },
        #[cfg(target_os = "linux")]
        Capture {
            page: Observation,
            reply: mpsc::Receiver<Option<Vec<u8>>>,
            generation: u64,
        },
    }

    enum Progress {
        Pending,
        Done(Observation, Option<Vec<u8>>),
    }

    impl Work {
        pub(crate) fn new(request: browser::Request) -> Self {
            Self {
                request,
                step: Step::Start,
            }
        }

        pub(crate) fn current(&self) -> bool {
            self.request.current()
        }

        pub(crate) fn advance(
            mut self,
            native: &impl Preview,
            browser: &browser::Browser,
            surface: &Surface,
        ) -> Option<Self> {
            if !self.current() {
                return None;
            }
            let load = *surface.0.lock().unwrap();
            match self.run(native, browser, load) {
                Ok(Progress::Pending) => Some(self),
                Ok(Progress::Done(page, screenshot)) => {
                    self.request.finish(Ok((page, screenshot)));
                    None
                }
                Err(error) => {
                    self.request.finish(Err(error));
                    None
                }
            }
        }

        fn run(
            &mut self,
            native: &impl Preview,
            browser: &browser::Browser,
            load: Load,
        ) -> Result<Progress, &'static str> {
            let url = native.url().map_err(|_| browser::FAILED)?;
            let idle = !load.loading && load.changed.elapsed() >= QUIET;
            let navigating = matches!(self.request.action, Action::Navigate { .. });
            match &self.step {
                Step::Start if !navigating && url.is_empty() => {
                    return Err(browser::NO_PAGE);
                }
                Step::Start if idle || navigating => {
                    self.request.authorize(&url)?;
                    match &self.request.action {
                        Action::Navigate { url: target } => {
                            let mut target_url = browser::web_url(target)?;
                            let current = browser::web_url(&url).ok();
                            let different = current.as_ref() != Some(&target_url);
                            target_url.set_fragment(None);
                            let same_document = different
                                && current.is_some_and(|mut current| {
                                    current.set_fragment(None);
                                    current == target_url
                                });
                            let after = Instant::now() + QUIET;
                            if !same_document {
                                self.request.begin_main_navigation()?;
                            }
                            native.load_url(target).map_err(|_| browser::UNAVAILABLE)?;
                            self.step = Step::Settle {
                                after,
                                generation: load.generation + u64::from(!same_document),
                            };
                        }
                        action @ (Action::Evaluate { .. } | Action::Observe) => {
                            self.step = read(native, browser, load.generation, url, action)?;
                        }
                        action => {
                            let after = Instant::now() + QUIET;
                            self.step = Step::Act(script(native, browser, &url, action)?, after);
                        }
                    }
                }
                Step::Act(reply, after) => {
                    if let Some(raw) = received(reply)? {
                        let result = result_json(&raw)?;
                        if result["ok"] != true {
                            return Err(browser::FAILED);
                        }
                        if result["sensitive"] == true {
                            self.request.remember_sensitive_fill();
                        }
                        self.step = Step::Settle {
                            after: *after,
                            generation: 0,
                        };
                    }
                }
                Step::Settle { after, generation }
                    if idle && Instant::now() >= *after && load.generation >= *generation =>
                {
                    self.step = read(native, browser, load.generation, url, &Action::Observe)?;
                }
                Step::Read {
                    reply,
                    generation,
                    url: observed,
                } => {
                    if let Some(raw) = received(reply)? {
                        if load.generation != *generation || load.loading || observed != &url {
                            return Err(browser::INTERRUPTED);
                        }
                        let value = result_json(&raw)?;
                        let page: Observation =
                            serde_json::from_value(value).map_err(|_| browser::FAILED)?;
                        if browser::web_url(&page.url)? != browser::web_url(&url)? {
                            return Err(browser::INTERRUPTED);
                        }
                        #[cfg(target_os = "linux")]
                        if matches!(self.request.action, Action::Observe) {
                            self.step = Step::Capture {
                                page,
                                reply: native.capture(),
                                generation: *generation,
                            };
                            return Ok(Progress::Pending);
                        }
                        return Ok(Progress::Done(page, None));
                    }
                }
                #[cfg(target_os = "linux")]
                Step::Capture {
                    page,
                    reply,
                    generation,
                } => {
                    if let Some(png) = received(reply)? {
                        if load.generation != *generation || load.loading || page.url != url {
                            return Err(browser::INTERRUPTED);
                        }
                        return Ok(Progress::Done(page.clone(), png));
                    }
                }
                _ => {}
            }
            Ok(Progress::Pending)
        }
    }

    fn received<T>(reply: &mpsc::Receiver<T>) -> Result<Option<T>, &'static str> {
        match reply.try_recv() {
            Ok(value) => Ok(Some(value)),
            Err(mpsc::TryRecvError::Empty) => Ok(None),
            Err(mpsc::TryRecvError::Disconnected) => Err(browser::FAILED),
        }
    }

    fn result_json(raw: &str) -> Result<serde_json::Value, &'static str> {
        if raw.len() > MAX_RESULT_BYTES {
            return Err(browser::FAILED);
        }
        let result: serde_json::Value = serde_json::from_str(raw).map_err(|_| browser::FAILED)?;
        match result["error"].as_str() {
            Some("blocked") => Err(browser::BLOCKED),
            Some("missing") => Err(browser::MISSING_ELEMENT),
            Some("input") => Err(browser::INVALID_INPUT),
            Some(_) => Err(browser::FAILED),
            None => Ok(result),
        }
    }

    fn read(
        native: &impl Preview,
        browser: &browser::Browser,
        generation: u64,
        url: String,
        action: &Action,
    ) -> Result<Step, &'static str> {
        Ok(Step::Read {
            reply: script(native, browser, &url, action)?,
            generation,
            url,
        })
    }

    fn script(
        native: &impl Preview,
        browser: &browser::Browser,
        url: &str,
        action: &Action,
    ) -> Result<mpsc::Receiver<String>, &'static str> {
        let expected = browser::origin(url)?;
        let origins: Vec<_> = browser
            .state()
            .sites
            .into_iter()
            .filter_map(|(origin, enabled)| enabled.then_some(origin))
            .collect();
        if !origins.contains(&expected) {
            return Err(browser::BLOCKED);
        }
        let script = format!(
            "window.__hisyocodeBrowser?.(...{})",
            serde_json::json!([expected, action, origins]),
        );
        native.evaluate(&script).map_err(|_| browser::FAILED)
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use std::cell::RefCell;

        const SITE: &str = "http://localhost:5173";

        #[derive(Default)]
        struct UnloadedPreview {
            url: RefCell<String>,
            requested_url: RefCell<String>,
        }

        impl Preview for UnloadedPreview {
            fn url(&self) -> wry::Result<String> {
                Ok(self.url.borrow().clone())
            }

            fn load_url(&self, url: &str) -> wry::Result<()> {
                *self.requested_url.borrow_mut() = url.to_owned();
                Ok(())
            }

            fn evaluate(&self, script: &str) -> wry::Result<mpsc::Receiver<String>> {
                let url = self.url.borrow();
                assert!(!url.is_empty(), "script ran without a loaded page");
                assert!(script.contains(r#""action":"observe""#));
                let (tx, rx) = mpsc::channel();
                let page = Observation {
                    url: url.clone(),
                    ..Observation::default()
                };
                tx.send(serde_json::to_string(&page).unwrap()).unwrap();
                Ok(rx)
            }

            #[cfg(target_os = "linux")]
            fn capture(&self) -> mpsc::Receiver<Option<Vec<u8>>> {
                panic!("unexpected screenshot");
            }
        }

        fn submit(
            action: Action,
            execute: impl FnOnce(Work, &browser::Browser),
        ) -> Result<browser::Report, &'static str> {
            struct Driver(Option<browser::Request>);
            impl browser::Driver for Driver {
                fn execute(&mut self, request: browser::Request) {
                    self.0 = Some(request);
                }
            }

            let browser = browser::Browser::default();
            browser.set_sites(browser::Sites::from([(SITE.into(), true)]));
            if !matches!(action, Action::Navigate { .. }) {
                browser.set_page(Some(SITE));
            }
            std::thread::scope(|thread| {
                let result = thread.spawn(|| browser.submit(action, || true));
                let deadline = Instant::now() + Duration::from_secs(2);
                while !browser.state().busy {
                    assert!(Instant::now() < deadline, "request was not queued");
                    std::thread::yield_now();
                }
                let mut driver = Driver(None);
                browser.dispatch(&mut driver);
                execute(Work::new(driver.0.unwrap()), &browser);
                result.join().unwrap()
            })
        }

        #[test]
        fn navigate_recovers_from_empty_url_while_loading() {
            let native = UnloadedPreview::default();
            let surface = Surface::default();
            let target = format!("{SITE}/");
            let report = submit(Action::Navigate { url: target.clone() }, |work, browser| {
                let work = work.advance(&native, browser, &surface).unwrap();
                assert_eq!(
                    *native.requested_url.borrow(),
                    target,
                    "navigation must start on the first poll"
                );
                *native.url.borrow_mut() = target.clone();
                surface.page_load(browser, &wry::PageLoadEvent::Started, &target);
                surface.page_load(browser, &wry::PageLoadEvent::Finished, &target);
                std::thread::sleep(QUIET);
                let work = work.advance(&native, browser, &surface).unwrap();
                assert!(work.advance(&native, browser, &surface).is_none());
            })
            .unwrap();
            assert_eq!(report.page.url, target);
        }

        #[test]
        fn navigate_waits_for_slow_first_page_after_blank_events() {
            let blank = "about:blank";
            let native = UnloadedPreview {
                url: RefCell::new(blank.into()),
                ..UnloadedPreview::default()
            };
            let surface = Surface::default();
            let target = format!("{SITE}/slow");
            let report = submit(Action::Navigate { url: target.clone() }, |work, browser| {
                let work = work.advance(&native, browser, &surface).unwrap();
                assert_eq!(*native.requested_url.borrow(), target);

                surface.page_load(browser, &wry::PageLoadEvent::Started, blank);
                surface.page_load(browser, &wry::PageLoadEvent::Finished, " ABOUT:BLANK ");
                std::thread::sleep(Duration::from_millis(300));
                let work = work
                    .advance(&native, browser, &surface)
                    .expect("the blank page must not finish the navigation");
                {
                    let load = surface.0.lock().unwrap();
                    assert_eq!(load.generation, 0);
                    assert!(load.loading);
                }
                assert_eq!(browser.allows_navigation(&target, true), Some(true));

                *native.url.borrow_mut() = target.clone();
                surface.page_load(browser, &wry::PageLoadEvent::Started, &target);
                let work = work.advance(&native, browser, &surface).unwrap();
                surface.page_load(browser, &wry::PageLoadEvent::Finished, &target);
                std::thread::sleep(QUIET);
                let work = work.advance(&native, browser, &surface).unwrap();
                assert!(work.advance(&native, browser, &surface).is_none());
            })
            .unwrap();
            assert_eq!(report.page.url, target);
        }

        #[test]
        fn observe_and_act_reject_an_empty_url_while_loading() {
            let native = UnloadedPreview::default();
            let surface = Surface::default();
            for action in [Action::Observe, Action::Scroll { x: 0, y: 600 }] {
                let result = submit(action, |work, browser| {
                    assert!(work.advance(&native, browser, &surface).is_none());
                });
                assert_eq!(result.err(), Some(browser::NO_PAGE));
                assert!(native.url().unwrap().is_empty());
            }
        }
    }

    #[cfg(all(target_os = "linux", not(test)))]
    mod screenshot {
        use super::mpsc;
        use gtk::glib::{gobject_ffi::GObject, object::ObjectType};
        use std::ffi::{c_int, c_uint, c_void};
        use wry::WebViewExtUnix;

        // Wry exposes the WebKit view but has no cross-platform screenshot API.
        #[link(name = "webkit2gtk-4.1")]
        unsafe extern "C" {
            fn webkit_web_view_get_snapshot(
                view: *mut c_void,
                region: c_int,
                options: c_uint,
                cancellable: *mut c_void,
                callback: unsafe extern "C" fn(*mut GObject, *mut c_void, *mut c_void),
                data: *mut c_void,
            );
            fn webkit_web_view_get_snapshot_finish(
                view: *mut GObject,
                result: *mut c_void,
                error: *mut *mut gtk::glib::ffi::GError,
            ) -> *mut gtk::cairo::ffi::cairo_surface_t;
        }

        pub(crate) fn start(native: &wry::WebView) -> mpsc::Receiver<Option<Vec<u8>>> {
            let (tx, rx) = mpsc::channel();
            // WebKit reports completion on this GTK context and owns the async operation.
            unsafe {
                webkit_web_view_get_snapshot(
                    native.webview().as_ptr().cast(),
                    0,
                    0,
                    std::ptr::null_mut(),
                    ready,
                    Box::into_raw(Box::new(tx)).cast(),
                );
            }
            rx
        }

        unsafe extern "C" fn ready(view: *mut GObject, result: *mut c_void, data: *mut c_void) {
            let sender = unsafe { Box::from_raw(data.cast::<mpsc::Sender<Option<Vec<u8>>>>()) };
            let raw =
                unsafe { webkit_web_view_get_snapshot_finish(view, result, std::ptr::null_mut()) };
            let png = if raw.is_null() {
                None
            } else {
                let surface = unsafe { gtk::cairo::Surface::from_raw_full(raw) };
                surface.ok().and_then(|surface| {
                    let image = gtk::cairo::ImageSurface::try_from(surface).ok()?;
                    gtk::gdk::pixbuf_get_from_surface(&image, 0, 0, image.width(), image.height())?
                        .save_to_bufferv("png", &[])
                        .ok()
                })
            };
            let _ = sender.send(png);
        }
    }
}

#[cfg(all(
    any(target_os = "linux", target_os = "macos", target_os = "windows"),
    not(test)
))]
pub(super) use native::{Surface, Work};

#[cfg(not(all(
    any(target_os = "linux", target_os = "macos", target_os = "windows"),
    not(test)
)))]
pub(crate) struct Work(browser::Request);

#[cfg(not(all(
    any(target_os = "linux", target_os = "macos", target_os = "windows"),
    not(test)
)))]
impl Work {
    pub(crate) fn new(request: browser::Request) -> Self {
        Self(request)
    }

    pub(crate) fn current(&self) -> bool {
        self.0.current()
    }

    pub(crate) fn unavailable(self) {
        self.0.finish(Err(browser::UNAVAILABLE));
    }
}
