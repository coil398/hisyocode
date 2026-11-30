use std::cell::RefCell;
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::{Arc, Mutex};

use gpui::{px, App, Bounds, Pixels, Task, WeakEntity, Window};
use hisyocode_core::{dlog, sidebar_plugins};

use crate::root::RootView;

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct WebBounds {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

impl WebBounds {
    fn from_gpui(bounds: Bounds<Pixels>) -> Self {
        Self {
            x: f32::from(bounds.origin.x) as f64,
            y: f32::from(bounds.origin.y) as f64,
            width: f32::from(bounds.size.width).max(0.0) as f64,
            height: f32::from(bounds.size.height).max(0.0) as f64,
        }
    }
}

#[allow(dead_code)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum WebInsertOutcome {
    Inserted,
    NoInput,
    TimedOut,
    Failed,
}

#[allow(dead_code)]
pub(crate) enum WebInsertDispatch {
    Immediate(WebInsertOutcome),
    Pending(std::sync::mpsc::Receiver<WebInsertOutcome>),
}

#[derive(Clone, PartialEq)]
struct Placement {
    id: String,
    url: String,
    bounds: WebBounds,
    bg_color: u32,
}

enum Command {
    Navigate(String),
    Reload,
    Back,
    Forward,
    Remove,
}

struct InsertText {
    id: String,
    text: String,
    drop_pos: Option<(f64, f64)>,
}

#[derive(Default)]
struct Pending {
    placement: Option<Placement>,
    commands: Vec<(String, Command)>,
    inserts: Vec<InsertText>,
    dirty: bool,
    scheduled: bool,
}

impl Pending {
    fn place(&mut self, placement: Option<Placement>) {
        if self.placement != placement {
            self.placement = placement;
            self.dirty = true;
        }
    }

    fn schedule(&mut self) -> bool {
        if !self.dirty || self.scheduled {
            return false;
        }
        self.scheduled = true;
        true
    }

    fn command(&mut self, id: &str, command: Command) {
        self.commands.push((id.to_owned(), command));
        self.dirty = true;
    }
}

struct PluginWebView {
    visible: bool,
    bounds: WebBounds,
    #[cfg(all(any(target_os = "macos", target_os = "windows"), not(test)))]
    native: wry::WebView,
    #[cfg(not(all(any(target_os = "macos", target_os = "windows"), not(test))))]
    history: Vec<String>,
    #[cfg(not(all(any(target_os = "macos", target_os = "windows"), not(test))))]
    history_index: usize,
    #[cfg(test)]
    last_inserted: Option<String>,
    #[cfg(test)]
    last_drop_pos: Option<(f64, f64)>,
    #[cfg(test)]
    stub_no_input: bool,
}

#[derive(Default)]
struct WebViews {
    active_id: Option<String>,
    views: BTreeMap<String, PluginWebView>,
    #[cfg(all(any(target_os = "macos", target_os = "windows"), not(test)))]
    context: Option<wry::WebContext>,
    #[cfg(all(windows, not(test)))]
    clipped_hwnd: Option<isize>,
}

#[derive(Default)]
pub(crate) struct WebViewHost {
    data_dir: PathBuf,
    pending: Pending,
    // The foreground task owns the views while calling native code, which may pump messages.
    views: Option<WebViews>,
    urls: BTreeMap<String, String>,
    nav_updates: Arc<Mutex<BTreeMap<String, String>>>,
    errors: BTreeMap<String, &'static str>,
    stopped: bool,
}

impl WebViewHost {
    pub(crate) fn supports_embedded() -> bool {
        cfg!(any(target_os = "macos", target_os = "windows"))
    }

    pub(crate) fn set_data_dir(&mut self, dir: PathBuf) {
        self.data_dir = dir;
    }

    #[cfg(test)]
    pub(crate) fn data_dir(&self) -> &PathBuf {
        &self.data_dir
    }

    #[cfg(test)]
    pub(crate) fn active_id(&self) -> Option<&str> {
        self.views.as_ref()?.active_id.as_deref()
    }

    #[cfg(test)]
    pub(crate) fn is_visible(&self) -> bool {
        self.active_id()
            .and_then(|id| self.views.as_ref()?.views.get(id))
            .is_some_and(|view| view.visible)
    }

    pub(crate) fn current_url(&self, id: &str) -> Option<&str> {
        self.urls.get(id).map(String::as_str)
    }

    pub(crate) fn last_bounds(&self, id: &str) -> Option<WebBounds> {
        self.views.as_ref()?.views.get(id).map(|view| view.bounds)
    }

    #[cfg(test)]
    pub(crate) fn last_inserted(&self, id: &str) -> Option<&str> {
        self.views.as_ref()?.views.get(id)?.last_inserted.as_deref()
    }

    #[cfg(test)]
    pub(crate) fn last_drop_pos(&self, id: &str) -> Option<(f64, f64)> {
        self.views.as_ref()?.views.get(id)?.last_drop_pos
    }

    #[cfg(test)]
    pub(crate) fn set_stub_no_input(&mut self, id: &str, value: bool) {
        if let Some(view) = self.views.as_mut().and_then(|views| views.views.get_mut(id)) {
            view.stub_no_input = value;
        }
    }

    pub(crate) fn error(&self, id: &str) -> Option<&'static str> {
        self.errors.get(id).copied()
    }

    #[cfg(test)]
    pub(crate) fn has_view(&self, id: &str) -> bool {
        self.views
            .as_ref()
            .is_some_and(|views| views.views.contains_key(id))
    }

    pub(crate) fn place(&mut self, id: &str, url: &str, bounds: Bounds<Pixels>, bg_color: u32) {
        self.pending.place(
            (bounds.size.width > px(1.) && bounds.size.height > px(1.)).then(|| Placement {
                id: id.to_owned(),
                url: url.to_owned(),
                bounds: WebBounds::from_gpui(bounds),
                bg_color,
            }),
        );
    }

    pub(crate) fn hide_all(&mut self) {
        self.pending.place(None);
    }

    pub(crate) fn navigate(&mut self, id: &str, url: &str) {
        self.errors.remove(id);
        self.urls.insert(id.to_owned(), url.to_owned());
        self.pending.command(id, Command::Navigate(url.to_owned()));
    }

    pub(crate) fn reload(&mut self, id: &str) {
        self.errors.remove(id);
        self.pending.command(id, Command::Reload);
    }

    pub(crate) fn go_back(&mut self, id: &str) {
        self.pending.command(id, Command::Back);
    }

    pub(crate) fn go_forward(&mut self, id: &str) {
        self.pending.command(id, Command::Forward);
    }

    pub(crate) fn insert_text(&mut self, id: &str, text: &str, drop_pos: Option<(f64, f64)>) {
        self.pending.inserts.push(InsertText {
            id: id.to_owned(),
            text: text.to_owned(),
            drop_pos,
        });
        self.pending.dirty = true;
    }

    pub(crate) fn take_nav_updates(&mut self) -> BTreeMap<String, String> {
        let mut updates = std::mem::take(
            &mut *self
                .nav_updates
                .lock()
                .unwrap_or_else(|err| err.into_inner()),
        );
        updates.retain(|id, url| {
            let Some(current) = self.urls.get_mut(id) else {
                return false;
            };
            // A newer navigation requested by the UI takes precedence over a page-load event.
            if self.pending.commands.iter().any(|(pending_id, command)| {
                pending_id == id && matches!(command, Command::Navigate(_))
            }) {
                return false;
            }
            current.clone_from(url);
            true
        });
        updates
    }

    pub(crate) fn remove(&mut self, id: &str) {
        self.urls.remove(id);
        self.errors.remove(id);
        self.pending.command(id, Command::Remove);
        if self.pending.placement.as_ref().is_some_and(|p| p.id == id) {
            self.hide_all();
        }
    }

    pub(crate) fn shutdown(&mut self, cx: &App) -> Task<()> {
        self.stopped = true;
        self.pending = Pending::default();
        let views = self.views.take();
        cx.foreground_executor().spawn(async move { drop(views); })
    }

    pub(crate) fn schedule(
        host: &Rc<RefCell<Self>>,
        root: WeakEntity<RootView>,
        window: &Window,
        cx: &App,
    ) {
        {
            let mut host = host.borrow_mut();
            if host.stopped || !host.pending.schedule() {
                return;
            }
        }

        let host = Rc::downgrade(host);
        let window = window.window_handle();
        let mut app = cx.to_async();
        // GPUI defer/on_next_frame callbacks still borrow App. A foreground task runs on the
        // UI thread without that borrow, including while WebView2 waits and dispatches messages.
        cx.foreground_executor()
            .spawn(async move {
                let Some(host) = host.upgrade() else {
                    return;
                };
                let (mut views, placement, commands, inserts, data_dir, errors) = {
                    let mut host = host.borrow_mut();
                    if host.stopped {
                        return;
                    }
                    host.pending.dirty = false;
                    (
                        host.views.take().unwrap_or_default(),
                        host.pending.placement.clone(),
                        std::mem::take(&mut host.pending.commands),
                        std::mem::take(&mut host.pending.inserts),
                        host.data_dir.clone(),
                        host.errors.clone(),
                    )
                };

                views.apply(&host, commands, placement.as_ref(), data_dir, |p| {
                    if host.borrow().pending.placement.as_ref() != Some(p) {
                        return None;
                    }
                    let parent = window
                        .update(&mut app, |_, window, cx| {
                            let root = root.upgrade()?;
                            root.read(cx)
                                .can_show_webview(&p.id)
                                .then(|| native_parent(window))
                        })
                        .ok()
                        .flatten();
                    if parent.is_none() {
                        host.borrow_mut().hide_all();
                    }
                    parent
                });

                let insert_results: Vec<_> = inserts
                    .into_iter()
                    .map(|insert| {
                        let result = views
                            .views
                            .get_mut(&insert.id)
                            .map_or(
                                WebInsertDispatch::Immediate(WebInsertOutcome::Failed),
                                |view| view.insert_text(&insert),
                            );
                        (insert, result)
                    })
                    .collect();

                {
                    let mut host = host.borrow_mut();
                    if host.stopped {
                        return;
                    }
                    host.views = Some(views);
                    host.pending.scheduled = false;
                }
                let _ = window.update(&mut app, |_, window, cx| {
                    let _ = root.update(cx, |root, cx| {
                        let nav_changed = root.sync_webview_nav_updates();
                        if nav_changed || host.borrow().errors != errors {
                            cx.notify();
                        }
                        for (insert, result) in insert_results {
                            root.finish_web_insert(&insert.id, &insert.text, result, cx);
                            cx.notify();
                        }
                        Self::schedule(&host, cx.weak_entity(), window, cx);
                    });
                });
            })
            .detach();
    }

    fn report_error(&mut self, id: &str, operation: &str, detail: &str, message: &'static str) {
        dlog::kv(
            "webview.error",
            &[("plugin", id), ("operation", operation), ("error", detail)],
        );
        self.errors.insert(id.to_owned(), message);
    }
}

impl WebViews {
    fn apply(
        &mut self,
        host: &RefCell<WebViewHost>,
        commands: Vec<(String, Command)>,
        placement: Option<&Placement>,
        data_dir: PathBuf,
        mut current_parent: impl FnMut(&Placement) -> Option<NativeParent>,
    ) {
        let placement = placement.filter(|p| current_parent(p).is_some());
        self.active_id = placement.map(|p| p.id.clone());
        self.views.retain(|id, view| {
            if Some(id) == self.active_id.as_ref() {
                return true;
            }
            if let Err(error) = view.set_visible(false) {
                host.borrow_mut()
                    .report_error(id, "hide", &error, "ブラウザを閉じられない");
                return false;
            }
            true
        });

        for (id, command) in commands {
            match command {
                Command::Remove => {
                    self.views.remove(&id);
                    host.borrow_mut().errors.remove(&id);
                    continue;
                }
                Command::Navigate(_) | Command::Reload => {
                    host.borrow_mut().errors.remove(&id);
                }
                Command::Back | Command::Forward => {}
            }
            let Some(view) = self.views.get_mut(&id) else {
                continue;
            };
            let nav_updates = Arc::clone(&host.borrow().nav_updates);
            if let Err(error) = view.command(&id, command, &nav_updates) {
                self.views.remove(&id);
                host.borrow_mut()
                    .report_error(&id, "navigation", &error, "ページを開けない");
            }
        }

        let Some(placement) = placement else {
            return;
        };
        let id = &placement.id;
        if host.borrow().errors.contains_key(id) {
            return;
        }
        if !self.views.contains_key(id) {
            let Some(parent) = current_parent(placement) else {
                return;
            };
            let (url, nav_updates) = {
                let host = host.borrow();
                (
                    host.current_url(id).unwrap_or(&placement.url).to_owned(),
                    Arc::clone(&host.nav_updates),
                )
            };
            match self.create(&parent, data_dir, placement, &url, nav_updates) {
                Ok(view) => {
                    self.views.insert(id.clone(), view);
                    host.borrow_mut().urls.entry(id.clone()).or_insert(url);
                }
                Err((operation, detail, message)) => {
                    host.borrow_mut()
                        .report_error(id, operation, &detail, message);
                    return;
                }
            }
        }

        if let Some(view) = self.views.get_mut(id) {
            let result = view
                .set_bounds(placement.bounds)
                .map_err(|error| ("bounds", error))
                .and_then(|()| {
                    view.set_visible(current_parent(placement).is_some())
                        .map_err(|error| ("visibility", error))
                });
            if let Err((operation, error)) = result {
                self.views.remove(id);
                host.borrow_mut()
                    .report_error(id, operation, &error, "ブラウザを表示できない");
            }
        }
    }

    fn create(
        &mut self,
        parent: &NativeParent,
        data_dir: PathBuf,
        placement: &Placement,
        url: &str,
        nav_updates: Arc<Mutex<BTreeMap<String, String>>>,
    ) -> Result<PluginWebView, (&'static str, String, &'static str)> {
        let url = sidebar_plugins::validate_web_url(url)
            .map_err(|message| ("url", message, "URL が正しくない"))?;
        #[cfg(all(any(target_os = "macos", target_os = "windows"), not(test)))]
        {
            let handle = parent
                .as_ref()
                .map_err(|error| ("parent", error.to_string(), "ブラウザを表示できない"))?;
            #[cfg(windows)]
            ensure_clip_children(handle, &mut self.clipped_hwnd)
                .map_err(|error| ("parent.style", error, "ブラウザを表示できない"))?;

            if self.context.is_none() && !data_dir.as_os_str().is_empty() {
                std::fs::create_dir_all(&data_dir).map_err(|error| {
                    ("profile", error.to_string(), "ブラウザの保存先を開けない")
                })?;
            }
            let context = self.context.get_or_insert_with(|| {
                let data_dir = (!data_dir.as_os_str().is_empty()).then_some(data_dir);
                wry::WebContext::new(data_dir)
            });
            let plugin_id = placement.id.clone();
            let bg = (
                ((placement.bg_color >> 16) & 0xff) as u8,
                ((placement.bg_color >> 8) & 0xff) as u8,
                (placement.bg_color & 0xff) as u8,
                255,
            );
            dlog::kv("webview.create", &[("plugin", &placement.id)]);
            let native = wry::WebViewBuilder::new_with_web_context(context)
                .with_url(&url)
                .with_bounds(wry_rect(placement.bounds))
                .with_visible(false)
                .with_focused(false)
                .with_clipboard(true)
                .with_background_color(bg)
                .with_new_window_req_handler(|_, _| wry::NewWindowResponse::Allow)
                .with_on_page_load_handler(move |_event, next_url| {
                    if next_url.starts_with("http://") || next_url.starts_with("https://") {
                        if let Ok(mut guard) = nav_updates.lock() {
                            guard.insert(plugin_id.clone(), next_url);
                        }
                    }
                })
                .build_as_child(handle)
                .map_err(|error| ("build", error.to_string(), "ブラウザを起動できない"))?;
            Ok(PluginWebView {
                visible: false,
                bounds: placement.bounds,
                native,
            })
        }
        #[cfg(not(all(any(target_os = "macos", target_os = "windows"), not(test))))]
        {
            let _ = (parent, data_dir, nav_updates);
            Ok(PluginWebView {
                visible: false,
                bounds: placement.bounds,
                history: vec![url],
                history_index: 0,
                #[cfg(test)]
                last_inserted: None,
                #[cfg(test)]
                last_drop_pos: None,
                #[cfg(test)]
                stub_no_input: false,
            })
        }
    }
}

impl PluginWebView {
    fn insert_text(&mut self, insert: &InsertText) -> WebInsertDispatch {
        #[cfg(all(any(target_os = "macos", target_os = "windows"), not(test)))]
        {
            let dispatch = || -> Result<_, String> {
                let script = build_insert_text_script(&insert.text, insert.drop_pos)?;
                if self.visible {
                    let _ = self.native.focus();
                }
                let (tx, rx) = std::sync::mpsc::channel();
                self.native
                    .evaluate_script_with_callback(&script, move |raw| {
                        let _ = tx.send(parse_insert_outcome(&raw));
                    })
                    .map_err(|error| error.to_string())?;
                Ok(WebInsertDispatch::Pending(rx))
            };
            dispatch().unwrap_or_else(|error| {
                dlog::kv("webview.insert_text", &[("plugin", &insert.id), ("error", &error)]);
                WebInsertDispatch::Immediate(WebInsertOutcome::Failed)
            })
        }
        #[cfg(test)]
        {
            if self.stub_no_input {
                return WebInsertDispatch::Immediate(WebInsertOutcome::NoInput);
            }
            self.last_inserted = Some(insert.text.clone());
            self.last_drop_pos = insert.drop_pos;
            WebInsertDispatch::Immediate(WebInsertOutcome::Inserted)
        }
        #[cfg(all(not(any(target_os = "macos", target_os = "windows")), not(test)))]
        {
            let _ = insert.drop_pos;
            WebInsertDispatch::Immediate(WebInsertOutcome::Failed)
        }
    }

    fn set_visible(&mut self, visible: bool) -> Result<(), String> {
        if self.visible != visible {
            #[cfg(all(any(target_os = "macos", target_os = "windows"), not(test)))]
            self.native
                .set_visible(visible)
                .map_err(|error| error.to_string())?;
            self.visible = visible;
        }
        Ok(())
    }

    fn set_bounds(&mut self, bounds: WebBounds) -> Result<(), String> {
        if self.bounds != bounds {
            #[cfg(all(any(target_os = "macos", target_os = "windows"), not(test)))]
            self.native
                .set_bounds(wry_rect(bounds))
                .map_err(|error| error.to_string())?;
            self.bounds = bounds;
        }
        Ok(())
    }

    fn command(
        &mut self,
        id: &str,
        command: Command,
        nav_updates: &Mutex<BTreeMap<String, String>>,
    ) -> Result<(), String> {
        #[cfg(all(any(target_os = "macos", target_os = "windows"), not(test)))]
        {
            let _ = (id, nav_updates);
            match command {
                Command::Navigate(url) => self.native.load_url(&url),
                Command::Reload => self.native.reload(),
                Command::Back => self.native.evaluate_script("window.history.back()"),
                Command::Forward => self.native.evaluate_script("window.history.forward()"),
                Command::Remove => Ok(()),
            }
            .map_err(|error| error.to_string())
        }
        #[cfg(not(all(any(target_os = "macos", target_os = "windows"), not(test))))]
        {
            match command {
                Command::Navigate(url) => {
                    if self.history[self.history_index] != url {
                        self.history.truncate(self.history_index + 1);
                        self.history.push(url);
                        self.history_index = self.history.len() - 1;
                    }
                    return Ok(());
                }
                Command::Back if self.history_index > 0 => self.history_index -= 1,
                Command::Forward if self.history_index + 1 < self.history.len() => {
                    self.history_index += 1;
                }
                _ => return Ok(()),
            }
            if let Ok(mut guard) = nav_updates.lock() {
                guard.insert(id.to_owned(), self.history[self.history_index].clone());
            }
            Ok(())
        }
    }
}

#[cfg(all(any(target_os = "macos", target_os = "windows"), not(test)))]
type NativeParent = Result<ParentHandle, raw_window_handle::HandleError>;

#[cfg(all(any(target_os = "macos", target_os = "windows"), not(test)))]
struct ParentHandle {
    raw: raw_window_handle::RawWindowHandle,
    #[cfg(target_os = "macos")]
    _view: objc2::rc::Retained<objc2_app_kit::NSView>,
    #[cfg(target_os = "macos")]
    _window: objc2::rc::Retained<objc2_app_kit::NSWindow>,
}

#[cfg(all(any(target_os = "macos", target_os = "windows"), not(test)))]
fn native_parent(window: &Window) -> NativeParent {
    let raw = raw_window_handle::HasWindowHandle::window_handle(window)?.as_raw();
    #[cfg(windows)]
    return Ok(ParentHandle { raw });
    #[cfg(target_os = "macos")]
    {
        use raw_window_handle::{HandleError, RawWindowHandle};
        let RawWindowHandle::AppKit(handle) = raw else {
            return Err(HandleError::NotSupported);
        };
        // GPUI's handle points to a live NSView while the Window is borrowed.
        let view: objc2::rc::Retained<objc2_app_kit::NSView> =
            unsafe { objc2::rc::Retained::retain(handle.ns_view.as_ptr().cast()) }
                .ok_or(HandleError::Unavailable)?;
        let window = view.window().ok_or(HandleError::Unavailable)?;
        Ok(ParentHandle {
            raw,
            _view: view,
            _window: window,
        })
    }
}

#[cfg(all(any(target_os = "macos", target_os = "windows"), not(test)))]
impl raw_window_handle::HasWindowHandle for ParentHandle {
    fn window_handle(
        &self,
    ) -> Result<raw_window_handle::WindowHandle<'_>, raw_window_handle::HandleError> {
        // The AppKit objects are retained by self. Win32 handles may be invalidated by the OS.
        Ok(unsafe { raw_window_handle::WindowHandle::borrow_raw(self.raw) })
    }
}

#[cfg(not(all(any(target_os = "macos", target_os = "windows"), not(test))))]
struct NativeParent;

#[cfg(not(all(any(target_os = "macos", target_os = "windows"), not(test))))]
fn native_parent(_: &Window) -> NativeParent {
    NativeParent
}

#[cfg(all(any(target_os = "macos", target_os = "windows"), not(test)))]
fn wry_rect(bounds: WebBounds) -> wry::Rect {
    wry::Rect {
        position: wry::dpi::LogicalPosition::new(bounds.x, bounds.y).into(),
        size: wry::dpi::LogicalSize::new(bounds.width, bounds.height).into(),
    }
}

#[cfg(all(windows, not(test)))]
fn ensure_clip_children(parent: &ParentHandle, clipped: &mut Option<isize>) -> Result<(), String> {
    use raw_window_handle::RawWindowHandle;
    use windows_sys::Win32::Foundation::{GetLastError, SetLastError, HWND};
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        GetWindowLongPtrW, SetWindowLongPtrW, GWL_STYLE, WS_CLIPCHILDREN,
    };

    let RawWindowHandle::Win32(win32) = parent.raw else {
        return Err("expected a Win32 window".into());
    };
    let raw = win32.hwnd.get();
    if *clipped == Some(raw) {
        return Ok(());
    }
    let hwnd = raw as HWND;
    unsafe {
        SetLastError(0);
        let style = GetWindowLongPtrW(hwnd, GWL_STYLE);
        if style == 0 && GetLastError() != 0 {
            return Err(std::io::Error::last_os_error().to_string());
        }
        let flag = WS_CLIPCHILDREN as isize;
        if (style & flag) == 0 {
            SetLastError(0);
            if SetWindowLongPtrW(hwnd, GWL_STYLE, style | flag) == 0 && GetLastError() != 0 {
                return Err(std::io::Error::last_os_error().to_string());
            }
        }
    }
    *clipped = Some(raw);
    Ok(())
}

#[cfg_attr(not(any(target_os = "macos", target_os = "windows")), allow(dead_code))]
pub(crate) fn build_insert_text_script(
    text: &str,
    drop_pos: Option<(f64, f64)>,
) -> Result<String, String> {
    let text_json = serde_json::to_string(text)
        .map_err(|_| "挿入する文字列を作れない".to_string())?
        .replace('\u{2028}', "\\u2028")
        .replace('\u{2029}', "\\u2029");
    let (drop_x, drop_y) = match drop_pos {
        Some((x, y)) if x.is_finite() && y.is_finite() => {
            (format!("{x:.2}"), format!("{y:.2}"))
        }
        _ => ("null".to_string(), "null".to_string()),
    };
    Ok(INSERT_SCRIPT_TEMPLATE
        .replacen("__DROP_X__", &drop_x, 1)
        .replacen("__DROP_Y__", &drop_y, 1)
        .replacen("__TEXT__", &text_json, 1))
}

#[cfg_attr(not(any(target_os = "macos", target_os = "windows")), allow(dead_code))]
fn parse_insert_outcome(raw: &str) -> WebInsertOutcome {
    let trimmed = raw.trim();
    let unquoted = serde_json::from_str::<String>(trimmed)
        .unwrap_or_else(|_| trimmed.to_string());
    match unquoted.as_str() {
        "ok" => WebInsertOutcome::Inserted,
        "none" => WebInsertOutcome::NoInput,
        _ => WebInsertOutcome::Failed,
    }
}

#[cfg_attr(not(any(target_os = "macos", target_os = "windows")), allow(dead_code))]
const INSERT_SCRIPT_TEMPLATE: &str = r#"(function(text, dropX, dropY) {
  try {
    var EDITABLE = 'textarea, input:not([type="hidden"]):not([type="checkbox"]):not([type="radio"]):not([type="button"]):not([type="submit"]):not([type="reset"]):not([type="file"]):not([type="range"]):not([type="color"]):not([type="image"]), [contenteditable="true"], [contenteditable=""], [contenteditable="plaintext-only"], [role="textbox"]';
    var INPUT_TYPES = { text: 1, search: 1, url: 1, email: 1, tel: 1, '': 1 };

    function parentOf(el) {
      if (!el) return null;
      if (el.parentElement) return el.parentElement;
      if (el.parentNode && el.parentNode.host) return el.parentNode.host;
      if (el.getRootNode) {
        var root = el.getRootNode();
        if (root && root.host) return root.host;
      }
      return null;
    }

    function isEditable(el) {
      if (!el || el.nodeType !== 1) return false;
      var tag = (el.tagName || '').toLowerCase();
      if (el.disabled || el.readOnly) return false;
      if (el.getAttribute && el.getAttribute('aria-disabled') === 'true') return false;
      if (el.closest && el.closest('[inert]')) return false;
      if (tag === 'textarea') return true;
      if (tag === 'input') {
        var t = (el.type || 'text').toLowerCase();
        return !!INPUT_TYPES[t];
      }
      var ce = el.getAttribute ? el.getAttribute('contenteditable') : null;
      if (el.isContentEditable || ce === '' || ce === 'true' || ce === 'plaintext-only') return true;
      if (el.getAttribute && el.getAttribute('role') === 'textbox') return true;
      return false;
    }

    function isVisible(el) {
      if (!el || !el.getBoundingClientRect) return false;
      var r = el.getBoundingClientRect();
      if (r.width < 12 || r.height < 12) return false;
      var doc = el.ownerDocument || document;
      var win = doc.defaultView || window;
      var st = win.getComputedStyle ? win.getComputedStyle(el) : null;
      if (st && (st.display === 'none' || st.visibility === 'hidden' || st.opacity === '0')) return false;
      return true;
    }

    function deepActiveElement(doc) {
      var cur = doc.activeElement;
      var depth = 0;
      while (cur && depth++ < 12) {
        if (cur.shadowRoot && cur.shadowRoot.activeElement) {
          cur = cur.shadowRoot.activeElement;
          continue;
        }
        if (cur.tagName === 'IFRAME') {
          try {
            if (cur.contentDocument && cur.contentDocument.activeElement) {
              cur = cur.contentDocument.activeElement;
              continue;
            }
          } catch (_) {}
        }
        break;
      }
      return cur;
    }

    function deepElementFromPoint(doc, x, y) {
      var root = doc;
      var cx = x;
      var cy = y;
      var cur = null;
      for (var i = 0; i < 12; i++) {
        if (!root || !root.elementFromPoint) break;
        var hit = root.elementFromPoint(cx, cy);
        if (!hit || hit === cur) break;
        cur = hit;
        if (hit.tagName === 'IFRAME') {
          try {
            var idoc = hit.contentDocument;
            if (idoc) {
              var ir = hit.getBoundingClientRect();
              cx -= ir.left;
              cy -= ir.top;
              root = idoc;
              continue;
            }
          } catch (_) {}
        }
        if (hit.shadowRoot && hit.shadowRoot.elementFromPoint) {
          var inner = hit.shadowRoot.elementFromPoint(cx, cy);
          if (inner && inner !== hit) {
            root = hit.shadowRoot;
            cur = inner;
            continue;
          }
        }
        break;
      }
      return cur;
    }

    function collectEditables(root, out, seen, state, depth) {
      if (!root || depth > 8 || state.left <= 0) return;
      try {
        var found = root.querySelectorAll(EDITABLE);
        for (var i = 0; i < found.length && state.left > 0; i++) {
          state.left--;
          var el = found[i];
          if (seen.indexOf(el) === -1 && isEditable(el) && isVisible(el)) {
            seen.push(el);
            out.push(el);
          }
        }
        var all = root.querySelectorAll('*');
        for (var j = 0; j < all.length && state.left > 0; j++) {
          state.left--;
          var node = all[j];
          if (node.shadowRoot) {
            collectEditables(node.shadowRoot, out, seen, state, depth + 1);
          }
          if (node.tagName === 'IFRAME') {
            try {
              if (node.contentDocument) {
                collectEditables(node.contentDocument, out, seen, state, depth + 1);
              }
            } catch (_) {}
          }
        }
      } catch (_) {}
    }

    function scoreEditable(el) {
      var tag = (el.tagName || '').toLowerCase();
      var r = el.getBoundingClientRect();
      var doc = el.ownerDocument || document;
      var win = doc.defaultView || window;
      var vh = win.innerHeight || 800;
      var score = 0;
      var ce = el.getAttribute ? el.getAttribute('contenteditable') : null;
      if (tag === 'textarea') score += 45;
      else if (el.isContentEditable || ce === '' || ce === 'true' || ce === 'plaintext-only') score += 42;
      else if (el.getAttribute && el.getAttribute('role') === 'textbox') score += 38;
      else score += 15;

      if (el.hasAttribute && el.hasAttribute('data-lexical-editor')) score += 25;
      if (el.className && String(el.className).indexOf('ProseMirror') !== -1) score += 25;
      if (el.autofocus) score += 15;
      score += Math.min(30, (r.width * r.height) / 1500);
      score += ((r.top + r.height / 2) / Math.max(1, vh)) * 25;

      var hint = (
        (el.getAttribute && el.getAttribute('placeholder') || '') + ' ' +
        (el.getAttribute && el.getAttribute('aria-label') || '') + ' ' +
        (el.name || '')
      ).toLowerCase();
      var type = tag === 'input' ? (el.type || 'text').toLowerCase() : '';
      var role = el.getAttribute ? (el.getAttribute('role') || '').toLowerCase() : '';
      if (type === 'search' || role === 'searchbox' || /search|検索|filter/.test(hint)) {
        score -= 120;
      }
      if (r.width < 60) score -= 30;
      return score;
    }

    function pickBest(list) {
      var best = null;
      var bestScore = -1e9;
      for (var i = 0; i < list.length; i++) {
        var s = scoreEditable(list[i]);
        if (s > bestScore) {
          bestScore = s;
          best = list[i];
        }
      }
      return best;
    }

    function findFromDropPoint(x, y) {
      if (typeof x !== 'number' || typeof y !== 'number') return null;
      var hit = deepElementFromPoint(document, x, y);
      var cur = hit;
      for (var step = 0; step < 5 && cur; step++) {
        if (isEditable(cur) && isVisible(cur)) return cur;
        var tag = (cur.tagName || '').toUpperCase();
        if (tag !== 'BODY' && tag !== 'HTML' && cur.getBoundingClientRect) {
          var rect = cur.getBoundingClientRect();
          if (rect.height > 0 && rect.height <= 280) {
            var nested = [];
            collectEditables(cur, nested, [], { left: 1000 }, 0);
            if (nested.length > 0) return pickBest(nested);
          }
        }
        cur = parentOf(cur);
      }
      return null;
    }

    var active = deepActiveElement(document);
    var target = findFromDropPoint(dropX, dropY);
    if (!target && active && isEditable(active) && isVisible(active)) {
      target = active;
    }
    if (!target) {
      var all = [];
      collectEditables(document, all, [], { left: 5000 }, 0);
      target = pickBest(all);
    }
    if (!target) return 'none';

    var hadFocus = (active === target);
    var doc = target.ownerDocument || document;
    var win = doc.defaultView || window;
    try { target.focus({ preventScroll: false }); } catch (_) { try { target.focus(); } catch (_) {} }

    var tag = (target.tagName || '').toLowerCase();
    if (tag === 'textarea' || tag === 'input') {
      var val = target.value || '';
      var start = val.length;
      var end = val.length;
      if (hadFocus && typeof target.selectionStart === 'number') {
        start = target.selectionStart;
        end = typeof target.selectionEnd === 'number' ? target.selectionEnd : start;
      }
      var before = val.slice(0, start);
      var after = val.slice(end);
      var prefix = (before.length > 0 && !/\s$/.test(before)) ? ' ' : '';
      var suffix = (after.length > 0 && !/^\s/.test(after)) ? ' ' : '';
      var chunk = prefix + text + suffix;
      var next = before + chunk + after;

      var proto = tag === 'textarea'
        ? (win.HTMLTextAreaElement && win.HTMLTextAreaElement.prototype)
        : (win.HTMLInputElement && win.HTMLInputElement.prototype);
      var desc = proto ? Object.getOwnPropertyDescriptor(proto, 'value') : null;
      if (desc && desc.set) desc.set.call(target, next);
      else target.value = next;

      var caret = start + chunk.length;
      try { target.setSelectionRange(caret, caret); } catch (_) {}
      try {
        target.dispatchEvent(new (win.InputEvent || InputEvent)('input', {
          bubbles: true,
          cancelable: true,
          inputType: 'insertText',
          data: chunk
        }));
      } catch (_) {
        target.dispatchEvent(new Event('input', { bubbles: true }));
      }
      target.dispatchEvent(new Event('change', { bubbles: true }));
      return 'ok';
    }

    var sel = win.getSelection ? win.getSelection() : null;
    if (!hadFocus || !sel || sel.rangeCount === 0 || !target.contains(sel.anchorNode)) {
      var tail = doc.createRange();
      tail.selectNodeContents(target);
      tail.collapse(false);
      if (sel) {
        sel.removeAllRanges();
        sel.addRange(tail);
      }
    }
    var range = (sel && sel.rangeCount > 0) ? sel.getRangeAt(0) : null;
    var pre = doc.createRange();
    pre.selectNodeContents(target);
    if (range) {
      try { pre.setEnd(range.startContainer, range.startOffset); } catch (_) {}
    }
    var post = doc.createRange();
    post.selectNodeContents(target);
    if (range) {
      try { post.setStart(range.endContainer, range.endOffset); } catch (_) {}
    } else {
      post.collapse(false);
    }
    var prevStr = pre.toString();
    var nextStr = range ? post.toString() : '';
    var prefixCe = (prevStr.length > 0 && !/\s$/.test(prevStr)) ? ' ' : '';
    var suffixCe = (nextStr.length > 0 && !/^\s/.test(nextStr)) ? ' ' : '';
    var chunkCe = prefixCe + text + suffixCe;
    var beforeText = target.textContent || '';

    var executed = false;
    try { executed = !!doc.execCommand('insertText', false, chunkCe); } catch (_) {}
    if (!executed || (target.textContent || '') === beforeText) {
      try {
        var dt = new DataTransfer();
        dt.setData('text/plain', chunkCe);
        target.dispatchEvent(new ClipboardEvent('paste', {
          bubbles: true,
          cancelable: true,
          clipboardData: dt
        }));
      } catch (_) {}
    }
    if ((target.textContent || '') === beforeText) {
      var canceled = false;
      try {
        var bi = new (win.InputEvent || InputEvent)('beforeinput', {
          bubbles: true,
          cancelable: true,
          inputType: 'insertText',
          data: chunkCe
        });
        canceled = !target.dispatchEvent(bi);
      } catch (_) {}
      if (!canceled && (target.textContent || '') === beforeText) {
        var rIns = range || doc.createRange();
        if (!range) {
          rIns.selectNodeContents(target);
          rIns.collapse(false);
        }
        rIns.deleteContents();
        var node = doc.createTextNode(chunkCe);
        rIns.insertNode(node);
        rIns.setStartAfter(node);
        rIns.collapse(true);
        if (sel) {
          sel.removeAllRanges();
          sel.addRange(rIns);
        }
        try {
          target.dispatchEvent(new (win.InputEvent || InputEvent)('input', {
            bubbles: true,
            inputType: 'insertText',
            data: chunkCe
          }));
        } catch (_) {
          target.dispatchEvent(new Event('input', { bubbles: true }));
        }
      }
    }
    return 'ok';
  } catch (_) {
    return 'error';
  }
})(__TEXT__, __DROP_X__, __DROP_Y__);"#;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_insert_outcome_accepts_json_or_plain_tokens() {
        assert_eq!(parse_insert_outcome("\"ok\""), WebInsertOutcome::Inserted);
        assert_eq!(parse_insert_outcome("ok"), WebInsertOutcome::Inserted);
        assert_eq!(parse_insert_outcome("\"none\""), WebInsertOutcome::NoInput);
        assert_eq!(parse_insert_outcome("\"error\""), WebInsertOutcome::Failed);
        assert_eq!(parse_insert_outcome("null"), WebInsertOutcome::Failed);
        assert_eq!(parse_insert_outcome(""), WebInsertOutcome::Failed);
    }

    #[test]
    fn build_insert_text_script_escapes_quotes_newlines_and_coords() {
        let script = build_insert_text_script(
            "https://example.com/a\"b\nc\u{2028}日本語",
            Some((120.5, 480.25)),
        )
        .expect("script");
        assert!(script.ends_with("120.50, 480.25);"));
        assert!(script.contains("\\\"b\\nc\\u2028日本語"));

        let fallback = build_insert_text_script(
            "https://example.com/__TEXT__",
            Some((f64::NAN, 10.0)),
        )
        .expect("nan fallback");
        assert!(fallback.ends_with("\"https://example.com/__TEXT__\", null, null);"));
    }
}
