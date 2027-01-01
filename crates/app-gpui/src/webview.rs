#[cfg(all(target_os = "linux", not(test)))]
use std::cell::Cell;
use std::cell::RefCell;
use std::collections::BTreeMap;
#[cfg(all(any(target_os = "linux", target_os = "macos", target_os = "windows"), not(test)))]
use std::path::Path;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::{Arc, Mutex};

use gpui::{px, AnyWindowHandle, App, Bounds, Pixels, Point, Size, Task, WeakEntity, Window};
#[cfg(all(target_os = "linux", not(test)))]
use gtk::prelude::*;
use hisyocode_core::{desktop::browser_automation as browser, dlog, settings::sidebar_plugins};

mod preview_browser;
use preview_browser::Work as BrowserWork;
#[cfg(all(any(target_os = "linux", target_os = "macos", target_os = "windows"), not(test)))]
use preview_browser::Surface;
#[cfg(all(target_os = "linux", not(test)))]
use wry::WebViewBuilderExtUnix;

use crate::webview::preview_protocol as preview;
use crate::root::{unread::WebActivity, RootView};

pub(crate) mod preview_protocol;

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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum WebInsertOutcome {
    #[cfg_attr(not(any(target_os = "linux", target_os = "macos", target_os = "windows", test)), allow(dead_code))]
    Inserted,
    #[cfg_attr(not(any(target_os = "linux", target_os = "macos", target_os = "windows", test)), allow(dead_code))]
    NoInput,
    TimedOut,
    Failed,
}

pub(crate) enum WebInsertDispatch {
    Immediate(WebInsertOutcome),
    #[cfg_attr(not(any(target_os = "linux", target_os = "macos", target_os = "windows", test)), allow(dead_code))]
    Pending(std::sync::mpsc::Receiver<WebInsertOutcome>),
}

#[derive(Clone, PartialEq)]
struct Placement {
    id: String,
    url: String,
    bounds: WebBounds,
    bg_color: u32,
    window: Option<AnyWindowHandle>,
}

enum Command {
    #[cfg(all(target_os = "linux", not(test)))]
    OpenWindow { title: String, url: String, activate: bool },
    Navigate(String),
    Reload,
    Back,
    Forward,
    Remove,
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    PreviewScript { script: String, pick: bool },
}

struct InsertText {
    id: String,
    text: String,
    drop_pos: Option<(f64, f64)>,
    selection_revision: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum FocusReason {
    Hidden,
    MouseDown,
    TextInput,
}

impl FocusReason {
    #[cfg(all(any(target_os = "macos", target_os = "windows"), not(test)))]
    fn as_str(self) -> &'static str {
        match self {
            Self::Hidden => "webview_hidden",
            Self::MouseDown => "gpui_mouse_down",
            Self::TextInput => "gpui_text_input",
        }
    }
}

#[derive(Default)]
struct Pending {
    placement: Option<Placement>,
    commands: Vec<(String, Command)>,
    inserts: Vec<InsertText>,
    focus_parent: Option<FocusReason>,
    dirty: bool,
    scheduled: bool,
}

impl Pending {
    fn place(&mut self, placement: Option<Placement>) {
        if self.placement != placement {
            if self.placement.as_ref().is_some_and(|old| {
                placement.as_ref().is_none_or(|new| old.id != new.id)
            }) {
                self.focus_parent = Some(FocusReason::Hidden);
            }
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

#[cfg(any(target_os = "macos", target_os = "windows", test))]
fn receive_unread(reports: &Mutex<Vec<WebActivity>>, payload: &str) {
    if let Ok(event) = serde_json::from_str(payload) {
        reports.lock().unwrap_or_else(|err| err.into_inner()).push(event);
    }
}

struct PluginWebView {
    visible: bool,
    bounds: WebBounds,
    unread: Arc<Mutex<Vec<WebActivity>>>,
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
    #[cfg(all(windows, not(test)))]
    container: windows_sys::Win32::Foundation::HWND,
}

#[cfg(all(target_os = "linux", not(test)))]
struct LinuxWebView {
    native: wry::WebView,
    window: gtk::Window,
    closed: Rc<Cell<bool>>,
    ready: Rc<Cell<bool>>,
}

#[cfg(all(target_os = "linux", not(test)))]
impl Drop for LinuxWebView {
    fn drop(&mut self) {
        if !self.closed.get() {
            // This host owns the toplevel and never uses it after destruction.
            unsafe { self.window.destroy() };
        }
    }
}

#[derive(Default)]
struct WebViews {
    active_id: Option<String>,
    views: BTreeMap<String, PluginWebView>,
    #[cfg(all(target_os = "linux", not(test)))]
    linux_views: BTreeMap<String, LinuxWebView>,
    #[cfg(all(any(target_os = "linux", target_os = "macos", target_os = "windows"), not(test)))]
    context: Option<wry::WebContext>,
    #[cfg(all(any(target_os = "linux", target_os = "macos", target_os = "windows"), not(test)))]
    preview_context: Option<wry::WebContext>,
    #[cfg(all(windows, not(test)))]
    clipped_hwnd: Option<isize>,
    last_window: Option<AnyWindowHandle>,
    #[cfg(test)]
    last_focus_reason: Option<FocusReason>,
}

#[derive(Default)]
pub(crate) struct PreviewInbox {
    pub(crate) page_changed: bool,
    pub(crate) closed: bool,
    pub(crate) messages: std::collections::VecDeque<preview::Message>,
}

#[derive(Default)]
pub(crate) struct WebViewHost {
    data_dir: PathBuf,
    pending: Pending,
    // The foreground task owns the views while calling native code, which may pump messages.
    views: Option<WebViews>,
    urls: BTreeMap<String, String>,
    nav_updates: Arc<Mutex<BTreeMap<String, String>>>,
    preview_inbox: Arc<Mutex<PreviewInbox>>,
    browser: browser::Browser,
    browser_work: Option<BrowserWork>,
    #[cfg(all(any(target_os = "linux", target_os = "macos", target_os = "windows"), not(test)))]
    browser_surface: Surface,
    errors: BTreeMap<String, &'static str>,
    stopped: bool,
    #[cfg(all(target_os = "linux", not(test)))]
    gtk_running: bool,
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

    pub(crate) fn place(
        &mut self, id: &str, url: &str, bounds: Bounds<Pixels>, viewport: Size<Pixels>, bg_color: u32,
    ) {
        self.place_inner(id, url, bounds, viewport, bg_color, None);
    }

    pub(crate) fn place_in_window(
        &mut self,
        id: &str,
        url: &str,
        bounds: Bounds<Pixels>,
        viewport: Size<Pixels>,
        bg_color: u32,
        window: AnyWindowHandle,
    ) {
        self.place_inner(id, url, bounds, viewport, bg_color, Some(window));
    }

    fn place_inner(
        &mut self,
        id: &str,
        url: &str,
        bounds: Bounds<Pixels>,
        viewport: Size<Pixels>,
        bg_color: u32,
        window: Option<AnyWindowHandle>,
    ) {
        let viewport = Bounds::new(Point::default(), viewport);
        self.pending.place(
            (bounds.size.width > px(1.) && bounds.size.height > px(1.) && bounds.intersects(&viewport)).then(|| Placement {
                id: id.to_owned(),
                url: url.to_owned(),
                bounds: WebBounds::from_gpui(bounds),
                bg_color,
                window,
            }),
        );
    }

    pub(crate) fn hide_all(&mut self) {
        self.pending.place(None);
    }

    pub(crate) fn request_parent_focus(&mut self, reason: FocusReason) {
        if (Self::supports_embedded() || cfg!(test))
            && (self.pending.placement.is_some() || self.pending.scheduled
                || self.views.as_ref().is_some_and(|views| !views.views.is_empty()))
        {
            self.pending.focus_parent.get_or_insert(reason);
            self.pending.dirty = true;
        }
    }

    #[cfg(test)]
    pub(crate) fn pending_focus_reason(&self) -> Option<FocusReason> {
        self.pending.focus_parent
    }

    #[cfg(test)]
    pub(crate) fn last_focus_reason(&self) -> Option<FocusReason> {
        self.views.as_ref()?.last_focus_reason
    }

    pub(crate) fn navigate(&mut self, id: &str, url: &str) {
        self.errors.remove(id);
        self.urls.insert(id.to_owned(), url.to_owned());
        self.pending.command(id, Command::Navigate(url.to_owned()));
    }

    #[cfg(all(target_os = "linux", not(test)))]
    pub(crate) fn open_linux_window(&mut self, id: &str, title: &str, url: String, activate: bool) {
        self.pending.command(
            id,
            Command::OpenWindow {
                title: title.to_owned(),
                url,
                activate,
            },
        );
    }

    pub(crate) fn browser_session(&self) -> browser::Browser {
        self.browser.clone()
    }

    pub(crate) fn browser_work(&mut self, request: browser::Request) {
        self.browser_work = Some(BrowserWork::new(request));
        self.pending.dirty = true;
    }

    pub(crate) fn poll_browser_work(&mut self) {
        if self.browser_work.is_some() {
            self.pending.dirty = true;
        }
    }

    pub(crate) fn open_preview(&mut self, url: &str, _title: &str, _activate: bool) {
        self.remove(preview::ID);
        self.take_preview_inbox();
        #[cfg(all(any(target_os = "linux", target_os = "macos", target_os = "windows"), not(test)))]
        { self.browser_surface = Surface::default(); }
        self.navigate(preview::ID, url);
        #[cfg(all(target_os = "linux", not(test)))]
        self.open_linux_window(preview::ID, _title, url.to_owned(), _activate);
    }

    pub(crate) fn preview_script(&mut self, command: preview::Script<'_>) {
        let pick = matches!(command, preview::Script::Pick { .. });
        self.pending.command(preview::ID, Command::PreviewScript { script: preview::script(command), pick });
    }

    pub(crate) fn take_preview_inbox(&self) -> PreviewInbox {
        std::mem::take(&mut *self.preview_inbox.lock().unwrap_or_else(|err| err.into_inner()))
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

    pub(crate) fn insert_text(
        &mut self, id: &str, text: &str, drop_pos: Option<(f64, f64)>, selection_revision: u64,
    ) {
        self.pending.inserts.push(InsertText {
            id: id.to_owned(),
            text: text.to_owned(),
            drop_pos,
            selection_revision,
        });
        self.pending.dirty = true;
    }

    pub(crate) fn take_unread_updates(&self) -> Vec<(String, WebActivity)> {
        let Some(views) = &self.views else { return Vec::new() };
        views.views.iter().flat_map(|(id, view)| {
            let updates = std::mem::take(&mut *view.unread.lock().unwrap_or_else(|err| err.into_inner()));
            updates.into_iter().map(|event| (id.clone(), event))
        }).collect()
    }

    #[cfg(test)]
    pub(crate) fn report_unread(&self, id: &str, payload: &str) {
        let view = &self.views.as_ref().unwrap().views[id];
        receive_unread(&view.unread, payload);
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
                let (mut views, placement, commands, inserts, focus_parent, data_dir, errors) = {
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
                        host.pending.focus_parent.take(),
                        host.data_dir.clone(),
                        host.errors.clone(),
                    )
                };

                views.apply(&host, commands, placement.as_ref(), data_dir, |p| {
                    if host.borrow().pending.placement.as_ref() != Some(p) {
                        return None;
                    }
                    let target_window = p.window.unwrap_or(window);
                    let parent = target_window
                        .update(&mut app, |_, window, cx| {
                            let root = root.upgrade()?;
                            (!cx.has_active_drag() && root.read(cx).can_place_webview(&p.id, window, cx))
                                .then(|| native_parent(window))
                        })
                        .ok()
                        .flatten();
                    if parent.is_none() {
                        host.borrow_mut().hide_all();
                    }
                    parent
                });
                if let Some(p) = placement.as_ref() {
                    views.last_window = Some(p.window.unwrap_or(window));
                }

                let browser_work = host.borrow_mut().browser_work.take();
                if let Some(work) = browser_work.filter(BrowserWork::current) {
                    let target_window = placement.as_ref().and_then(|p| p.window).or(views.last_window).unwrap_or(window);
                    let still_owned = target_window.update(&mut app, |_, _, cx| {
                        root.upgrade().is_some_and(|root| root.read(cx).can_show_development_preview())
                    }).unwrap_or(false);
                    let work = if still_owned {
                        views.advance_browser(&host, work)
                    } else {
                        Some(work)
                    };
                    host.borrow_mut().browser_work = work;
                }

                if let Some(reason) = focus_parent {
                    let target_window = placement.as_ref().and_then(|p| p.window).or(views.last_window).unwrap_or(window);
                    // SetFocus and makeFirstResponder can dispatch native callbacks synchronously.
                    if let Ok(parent) = target_window.update(&mut app, |_, window, _| native_parent(window)) {
                        #[cfg(all(any(target_os = "macos", target_os = "windows"), not(test)))]
                        match parent.as_ref().map_err(ToString::to_string).and_then(|p| p.focus()) {
                            Ok(true) => dlog::kv("webview.focus_parent", &[("reason", reason.as_str())]),
                            Ok(false) => {}
                            Err(error) => dlog::kv("webview.focus_parent", &[
                                ("reason", reason.as_str()), ("error", &error),
                            ]),
                        }
                        #[cfg(test)]
                        { views.last_focus_reason = Some(reason); }
                        #[cfg(not(all(any(target_os = "macos", target_os = "windows"), not(test))))]
                        let _ = (parent, reason);
                    }
                }

                let insert_results: Vec<_> = inserts
                    .into_iter()
                    .map(|insert| {
                        let current = window.update(&mut app, |_, _, cx| {
                            root.upgrade().is_some_and(|root| {
                                root.read(cx).can_insert_webview(&insert.id, insert.selection_revision)
                            })
                        }).unwrap_or(false);
                        let result = if current {
                            views.insert_text(&insert)
                        } else {
                            WebInsertDispatch::Immediate(WebInsertOutcome::Failed)
                        };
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
                    #[cfg(all(target_os = "linux", not(test)))]
                    Self::start_gtk_events(&host, cx);
                    let _ = root.update(cx, |root, cx| {
                        let nav_changed = root.sync_webview_nav_updates() | root.sync_web_unread(cx) | root.sync_development_preview();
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

    #[cfg(all(target_os = "linux", not(test)))]
    fn start_gtk_events(host: &Rc<RefCell<Self>>, cx: &App) {
        {
            let mut host = host.borrow_mut();
            if host.gtk_running
                || !host.views.as_ref().is_some_and(|views| !views.linux_views.is_empty())
            {
                return;
            }
            host.gtk_running = true;
        }
        let host = Rc::downgrade(host);
        let timer = cx.background_executor().clone();
        cx.foreground_executor()
            .spawn(async move {
                // GPUI owns the main loop. Pump GTK on the same thread while its windows are open.
                loop {
                    while gtk::events_pending() {
                        gtk::main_iteration_do(false);
                    }
                    let Some(host) = host.upgrade() else {
                        break;
                    };
                    {
                        let mut host = host.borrow_mut();
                        let open = host.views.as_mut().is_some_and(|views| {
                            views.linux_views.retain(|_, view| !view.closed.get());
                            !views.linux_views.is_empty()
                        });
                        if !open {
                            host.gtk_running = false;
                            break;
                        }
                    }
                    timer.timer(std::time::Duration::from_millis(16)).await;
                }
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
    fn advance_browser(&self, host: &RefCell<WebViewHost>, work: BrowserWork) -> Option<BrowserWork> {
        if host.borrow().error(preview::ID).is_some() {
            // Dropping the work completes the request without exposing native diagnostics.
            return None;
        }
        #[cfg(all(target_os = "linux", not(test)))]
        let native = self.linux_views.get(preview::ID).filter(|view| !view.closed.get())
            .map(|view| &view.native);
        #[cfg(all(any(target_os = "macos", target_os = "windows"), not(test)))]
        let native = self.views.get(preview::ID).filter(|view| view.visible)
            .map(|view| &view.native);
        #[cfg(all(any(target_os = "linux", target_os = "macos", target_os = "windows"), not(test)))]
        {
            let (browser, surface) = {
                let host = host.borrow();
                (host.browser.clone(), host.browser_surface.clone())
            };
            match native {
                Some(native) => work.advance(native, &browser, &surface),
                None => Some(work),
            }
        }
        #[cfg(not(all(any(target_os = "linux", target_os = "macos", target_os = "windows"), not(test))))]
        {
            work.unavailable();
            None
        }
    }

    fn insert_text(&mut self, insert: &InsertText) -> WebInsertDispatch {
        #[cfg(all(target_os = "linux", not(test)))]
        {
            if let Some(view) = self.linux_views.get(&insert.id)
                .filter(|view| !view.closed.get() && view.ready.get())
            {
                return dispatch_insert(&view.native, insert);
            }
            WebInsertDispatch::Immediate(WebInsertOutcome::Failed)
        }
        #[cfg(not(all(target_os = "linux", not(test))))]
        {
            self.views.get_mut(&insert.id).map_or(
                WebInsertDispatch::Immediate(WebInsertOutcome::Failed),
                |view| view.insert_text(insert),
            )
        }
    }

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
                    .report_error(id, "hide", &error, "ブラウザを閉じられません");
                return false;
            }
            true
        });

        for (id, command) in commands {
            match command {
                #[cfg(all(target_os = "linux", not(test)))]
                Command::OpenWindow { title, url, activate } => {
                    host.borrow_mut().errors.remove(&id);
                    if let Err(error) = self.open_linux_window(host, &id, &title, &url, &data_dir, activate) {
                        host.borrow_mut().report_error(
                            &id, "open_window", &error, "ブラウザを起動できません",
                        );
                    }
                    continue;
                }
                Command::Remove => {
                    self.views.remove(&id);
                    #[cfg(all(target_os = "linux", not(test)))]
                    self.linux_views.remove(&id);
                    if id == preview::ID {
                        host.borrow().take_preview_inbox();
                    }
                    host.borrow_mut().errors.remove(&id);
                    continue;
                }
                Command::Navigate(_) | Command::Reload => {
                    host.borrow_mut().errors.remove(&id);
                }
                Command::Back | Command::Forward | Command::PreviewScript { .. } => {}
            }
            #[cfg(all(target_os = "linux", not(test)))]
            if let Some(view) = self.linux_views.get(&id).filter(|view| !view.closed.get()) {
                if matches!(command, Command::PreviewScript { pick: true, .. }) {
                    view.window.present();
                }
                if let Err(error) = native_command(&view.native, command) {
                    host.borrow_mut().report_error(&id, "navigation", &error, "ページを開けません");
                }
                continue;
            }
            let Some(view) = self.views.get_mut(&id) else {
                continue;
            };
            let nav_updates = Arc::clone(&host.borrow().nav_updates);
            if let Err(error) = view.command(&id, command, &nav_updates) {
                self.views.remove(&id);
                host.borrow_mut()
                    .report_error(&id, "navigation", &error, "ページを開けません");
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
            // wry activates the app when building a WKWebView. Wait for a key window.
            #[cfg(all(target_os = "macos", not(test)))]
            if parent.as_ref().is_ok_and(|parent| !parent.window.isKeyWindow()) {
                host.borrow_mut().hide_all();
                return;
            }
            let (url, nav_updates) = {
                let host = host.borrow();
                (
                    host.current_url(id).unwrap_or(&placement.url).to_owned(),
                    Arc::clone(&host.nav_updates),
                )
            };
            match self.create(&parent, data_dir, placement, &url, nav_updates, host) {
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
                    .report_error(id, operation, &error, "ブラウザを表示できません");
            }
        }
    }

    #[cfg(all(target_os = "linux", not(test)))]
    fn open_linux_window(
        &mut self,
        host: &RefCell<WebViewHost>,
        id: &str,
        title: &str,
        url: &str,
        data_dir: &Path,
        activate: bool,
    ) -> Result<(), String> {
        if let Some(view) = self.linux_views.get(id).filter(|view| !view.closed.get()) {
            if activate {
                view.window.present();
            }
            return Ok(());
        }
        gtk::init().map_err(|error| error.to_string())?;
        let url = initial_url(id, url)?;
        let (context, directory) = self.profile(id, data_dir);
        let context = web_context(context, &directory)?;
        let window = gtk::Window::builder()
            .title(title)
            .default_width(1000)
            .default_height(760)
            .focus_on_map(activate)
            .build();
        let ready = Rc::new(Cell::new(false));
        let page_ready = Rc::clone(&ready);
        let closed = Rc::new(Cell::new(false));
        let window_closed = Rc::clone(&closed);
        let is_preview = id == preview::ID;
        let closed_inbox = Arc::clone(&host.borrow().preview_inbox);
        window.connect_destroy(move |_| {
            window_closed.set(true);
            if is_preview {
                closed_inbox.lock().unwrap_or_else(|err| err.into_inner()).closed = true;
            }
        });
        let nav_updates = Arc::clone(&host.borrow().nav_updates);
        dlog::kv("webview.create", &[("plugin", id)]);
        let builder = wry::WebViewBuilder::new_with_web_context(context).with_url(&url);
        let builder = if is_preview {
            preview_builder(builder, nav_updates, host, &url)
        } else {
            builder.with_clipboard(true)
                .with_on_page_load_handler(page_load_handler(id, nav_updates, move |event, _| {
                    // Wry queues scripts without callbacks until the first commit.
                    if matches!(event, wry::PageLoadEvent::Started) {
                        page_ready.set(true);
                    }
                }))
        };
        let native = builder.build_gtk(&window);
        let native = match native {
            Ok(native) => native,
            Err(error) => {
                // The toplevel is unused after WebView creation fails.
                unsafe { window.destroy() };
                return Err(error.to_string());
            }
        };
        window.show_all();
        if activate {
            window.present();
        }
        self.linux_views.insert(
            id.to_owned(),
            LinuxWebView { native, window, closed, ready },
        );
        host.borrow_mut().urls.insert(id.to_owned(), url);
        Ok(())
    }

    #[cfg(all(any(target_os = "linux", target_os = "macos", target_os = "windows"), not(test)))]
    fn profile(&mut self, id: &str, data_dir: &Path) -> (&mut Option<wry::WebContext>, PathBuf) {
        if id == preview::ID {
            (&mut self.preview_context, data_dir.join("development-preview"))
        } else {
            (&mut self.context, data_dir.to_owned())
        }
    }

    fn create(
        &mut self,
        parent: &NativeParent,
        data_dir: PathBuf,
        placement: &Placement,
        url: &str,
        nav_updates: Arc<Mutex<BTreeMap<String, String>>>,
        host: &RefCell<WebViewHost>,
    ) -> Result<PluginWebView, (&'static str, String, &'static str)> {
        let url = initial_url(&placement.id, url)
            .map_err(|message| ("url", message, "URL が正しくありません"))?;
        let unread = Arc::new(Mutex::new(Vec::new()));
        #[cfg(all(any(target_os = "macos", target_os = "windows"), not(test)))]
        {
            let handle = parent
                .as_ref()
                .map_err(|error| ("parent", error.to_string(), "ブラウザを表示できません"))?;
            #[cfg(windows)]
            ensure_clip_children(handle, &mut self.clipped_hwnd)
                .map_err(|error| ("parent.style", error, "ブラウザを表示できません"))?;

            let (context, directory) = self.profile(&placement.id, &data_dir);
            let context = web_context(context, &directory)
                .map_err(|error| ("profile", error, "ブラウザの保存先を開けません"))?;
            let reports = Arc::clone(&unread);
            let bg = (
                ((placement.bg_color >> 16) & 0xff) as u8,
                ((placement.bg_color >> 8) & 0xff) as u8,
                (placement.bg_color & 0xff) as u8,
                255,
            );
            dlog::kv("webview.create", &[("plugin", &placement.id)]);
            let builder = wry::WebViewBuilder::new_with_web_context(context)
                .with_url(&url)
                .with_bounds(wry_rect(placement.bounds))
                .with_visible(false)
                .with_focused(false)
                .with_background_color(bg);
            let builder = if placement.id == preview::ID {
                preview_builder(builder, nav_updates, host, &url)
            } else {
                builder.with_clipboard(true)
                    .with_initialization_script_for_main_only(include_str!("web_unread.js"), true)
                    .with_ipc_handler(move |request| receive_unread(&reports, request.body()))
                    .with_new_window_req_handler(|_, _| wry::NewWindowResponse::Allow)
                    .with_on_page_load_handler(page_load_handler(&placement.id, nav_updates, |_, _| {}))
            };
            let native = builder                .build_as_child(handle)
                .map_err(|error| ("build", error.to_string(), "ブラウザを起動できません"))?;
            #[cfg(windows)]
            let container = {
                let mut hwnd = Default::default();
                // wry builds WebView2 inside its own child HWND. Keep it input-disabled while hidden.
                unsafe {
                    wry::WebViewExtWindows::controller(&native).ParentWindow(&mut hwnd)
                        .map_err(|error| ("parent", error.to_string(), "ブラウザを起動できません"))?;
                    windows_sys::Win32::UI::Input::KeyboardAndMouse::EnableWindow(hwnd.0, 0);
                }
                hwnd.0
            };
            Ok(PluginWebView {
                visible: false,
                bounds: placement.bounds,
                unread,
                native,
                #[cfg(windows)]
                container,
            })
        }
        #[cfg(not(all(any(target_os = "macos", target_os = "windows"), not(test))))]
        {
            let _ = (parent, data_dir, nav_updates, host);
            Ok(PluginWebView {
                visible: false,
                bounds: placement.bounds,
                unread,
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

#[cfg(all(target_os = "macos", not(test)))]
fn browser_url(native: &wry::WebView) -> wry::Result<String> {
    use wry::WebViewExtMacOS;

    // WKWebView can have no URL after a failed initial navigation.
    let url = unsafe { native.webview().URL() };
    Ok(url
        .and_then(|url| url.absoluteString())
        .map(|url| url.to_string())
        .unwrap_or_default())
}

#[cfg(all(any(target_os = "linux", target_os = "windows"), not(test)))]
fn browser_url(native: &wry::WebView) -> wry::Result<String> {
    native.url()
}

impl PluginWebView {
    #[cfg(not(all(target_os = "linux", not(test))))]
    fn insert_text(&mut self, insert: &InsertText) -> WebInsertDispatch {
        #[cfg(all(any(target_os = "macos", target_os = "windows"), not(test)))]
        {
            if self.visible {
                let _ = self.native.focus();
            }
            dispatch_insert(&self.native, insert)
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
        #[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows", test)))]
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
            #[cfg(all(windows, not(test)))]
            unsafe {
                windows_sys::Win32::UI::Input::KeyboardAndMouse::EnableWindow(self.container, visible.into());
            }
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
            native_command(&self.native, command)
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
                Command::PreviewScript { script, pick } => {
                    let _ = (script, pick);
                    return Ok(());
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

#[cfg(all(any(target_os = "linux", target_os = "macos", target_os = "windows"), not(test)))]
fn web_context<'a>(
    context: &'a mut Option<wry::WebContext>,
    data_dir: &Path,
) -> Result<&'a mut wry::WebContext, String> {
    let data_dir = (!data_dir.as_os_str().is_empty()).then_some(data_dir);
    if context.is_none() {
        if let Some(dir) = data_dir {
            std::fs::create_dir_all(dir).map_err(|error| error.to_string())?;
        }
    }
    Ok(context.get_or_insert_with(|| wry::WebContext::new(data_dir.map(PathBuf::from))))
}

#[cfg(all(any(target_os = "linux", target_os = "macos", target_os = "windows"), not(test)))]
fn page_load_handler(
    id: &str,
    nav_updates: Arc<Mutex<BTreeMap<String, String>>>,
    on_load: impl Fn(wry::PageLoadEvent, &str) + 'static,
) -> impl Fn(wry::PageLoadEvent, String) + 'static {
    let id = id.to_owned();
    move |event, url| {
        on_load(event, &url);
        if url.starts_with("http://") || url.starts_with("https://") {
            if let Ok(mut guard) = nav_updates.lock() {
                guard.insert(id.clone(), url);
            }
        }
    }
}

#[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows", test))]
fn preview_navigation_allowed(url: &str, local_file: Option<&str>) -> bool {
    matches!(url, "about:blank" | "about:srcdoc")
        || local_file.is_some_and(|file| url.split('#').next() == Some(file))
        || url.split_once(':').is_some_and(|(scheme, _)| scheme.eq_ignore_ascii_case("blob"))
        || preview::url(url).is_ok()
}

fn initial_url(id: &str, url: &str) -> Result<String, String> {
    if id == preview::ID && (url == "about:blank" || url.starts_with("file://")) {
        // File URLs come from the resolved HTML file selected in the desktop UI.
        return Ok(url.to_owned());
    }
    sidebar_plugins::validate_web_url(url)
}

#[cfg(all(any(target_os = "linux", target_os = "macos", target_os = "windows"), not(test)))]
fn preview_builder<'a>(
    builder: wry::WebViewBuilder<'a>,
    nav_updates: Arc<Mutex<BTreeMap<String, String>>>,
    host: &RefCell<WebViewHost>,
    initial_url: &str,
) -> wry::WebViewBuilder<'a> {
    let (inbox, browser, surface) = {
        let host = host.borrow();
        (Arc::clone(&host.preview_inbox), host.browser.clone(), host.browser_surface.clone())
    };
    let navigation_inbox = Arc::clone(&inbox);
    let load_surface = surface.clone();
    let load_browser = browser.clone();
    let local_file = initial_url.starts_with("file://").then(|| initial_url.to_owned());
    builder
        .with_initialization_script_for_main_only(include_str!("preview_automation.js"), true)
        .with_navigation_handler(move |url| {
            // WebView2 uses NavigationStarting. WebKit also calls this for subframes.
            let allowed = browser.allows_navigation(&url, cfg!(target_os = "windows"))
                .unwrap_or_else(|| preview_navigation_allowed(&url, local_file.as_deref()));
            if allowed {
                surface.navigation();
            }
            allowed
        })
        .with_new_window_req_handler(|_, _| wry::NewWindowResponse::Deny)
        .with_download_started_handler(|_, _| false)
        .with_on_page_load_handler(page_load_handler(preview::ID, nav_updates, move |event, url| {
            load_surface.page_load(&load_browser, &event, url);
            if matches!(event, wry::PageLoadEvent::Started) {
                let mut inbox = navigation_inbox.lock().unwrap_or_else(|err| err.into_inner());
                inbox.page_changed = true;
                inbox.messages.clear();
            }
        }))
        .with_ipc_handler(move |request| {
            if let Some(message) = preview::parse(request.body()) {
                let mut inbox = inbox.lock().unwrap_or_else(|err| err.into_inner());
                if inbox.messages.len() == 16 {
                    inbox.messages.pop_front();
                }
                inbox.messages.push_back(message);
            }
        })
}

#[cfg(all(any(target_os = "linux", target_os = "macos", target_os = "windows"), not(test)))]
fn native_command(native: &wry::WebView, command: Command) -> Result<(), String> {
    match command {
        Command::Navigate(url) => native.load_url(&url),
        Command::Reload => native.reload(),
        Command::Back => native.evaluate_script("window.history.back()"),
        Command::Forward => native.evaluate_script("window.history.forward()"),
        Command::Remove => Ok(()),
        Command::PreviewScript { script, .. } => native.evaluate_script(&script),
        #[cfg(target_os = "linux")]
        Command::OpenWindow { .. } => unreachable!("open commands are handled by the host"),
    }
    .map_err(|error| error.to_string())
}

#[cfg(all(any(target_os = "linux", target_os = "macos", target_os = "windows"), not(test)))]
fn dispatch_insert(native: &wry::WebView, insert: &InsertText) -> WebInsertDispatch {
    let script = build_insert_text_script(&insert.text, insert.drop_pos);
    let (tx, rx) = std::sync::mpsc::channel();
    match native.evaluate_script_with_callback(&script, move |raw| {
        let _ = tx.send(parse_insert_outcome(&raw));
    }) {
        Ok(()) => WebInsertDispatch::Pending(rx),
        Err(error) => {
            dlog::kv(
                "webview.insert_text",
                &[("plugin", &insert.id), ("error", &error.to_string())],
            );
            WebInsertDispatch::Immediate(WebInsertOutcome::Failed)
        }
    }
}

#[cfg(all(any(target_os = "macos", target_os = "windows"), not(test)))]
type NativeParent = Result<ParentHandle, raw_window_handle::HandleError>;

#[cfg(all(any(target_os = "macos", target_os = "windows"), not(test)))]
struct ParentHandle {
    raw: raw_window_handle::RawWindowHandle,
    #[cfg(target_os = "macos")]
    view: objc2::rc::Retained<objc2_app_kit::NSView>,
    #[cfg(target_os = "macos")]
    window: objc2::rc::Retained<objc2_app_kit::NSWindow>,
}

#[cfg(all(any(target_os = "macos", target_os = "windows"), not(test)))]
impl ParentHandle {
    #[cfg(windows)]
    fn focus(&self) -> Result<bool, String> {
        use raw_window_handle::RawWindowHandle;
        use windows_sys::Win32::Foundation::HWND;
        use windows_sys::Win32::UI::Input::KeyboardAndMouse::{GetFocus, SetFocus};
        use windows_sys::Win32::UI::WindowsAndMessaging::GetForegroundWindow;

        let RawWindowHandle::Win32(handle) = self.raw else {
            return Err("expected a Win32 window".into());
        };
        let hwnd = handle.hwnd.get() as HWND;
        unsafe {
            if GetForegroundWindow() != hwnd || GetFocus() == hwnd {
                return Ok(false);
            }
            // Verify the new focus directly. SetFocus returns the previous HWND.
            SetFocus(hwnd);
            if GetFocus() == hwnd {
                Ok(true)
            } else {
                Err("SetFocus did not focus the GPUI window".into())
            }
        }
    }

    #[cfg(target_os = "macos")]
    fn focus(&self) -> Result<bool, String> {
        let view: &objc2_app_kit::NSResponder = &self.view;
        let is_focused = || self.window.firstResponder().as_deref().is_some_and(|responder| {
            std::ptr::eq(responder, view)
        });
        if is_focused() {
            return Ok(false);
        }
        if self.window.makeFirstResponder(Some(view)) && is_focused() {
            Ok(true)
        } else {
            Err("makeFirstResponder did not focus the GPUI view".into())
        }
    }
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
            view,
            window,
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

#[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows", test))]
pub(crate) fn build_insert_text_script(
    text: &str,
    drop_pos: Option<(f64, f64)>,
) -> String {
    let text_json = serde_json::to_string(text)
        .expect("serializing a string cannot fail")
        .replace('\u{2028}', "\\u2028")
        .replace('\u{2029}', "\\u2029");
    let (drop_x, drop_y) = match drop_pos {
        Some((x, y)) if x.is_finite() && y.is_finite() => {
            (format!("{x:.2}"), format!("{y:.2}"))
        }
        _ => ("null".to_string(), "null".to_string()),
    };
    format!("({INSERT_SCRIPT})({text_json}, {drop_x}, {drop_y});")
}

#[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows", test))]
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

#[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows", test))]
const INSERT_SCRIPT: &str = include_str!("web_insert.js");

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preview_navigation_allows_embedded_document_urls() {
        for url in [
            "http://localhost:5173",
            "https://example.com/",
            "about:blank",
            "about:srcdoc",
            "blob:http://localhost:5173/preview",
        ] {
            assert!(preview_navigation_allowed(url, None), "{url}");
        }
        for url in [
            "about:config",
            "javascript:alert(1)",
            "file:///tmp/index.html",
            "data:text/html,preview",
        ] {
            assert!(!preview_navigation_allowed(url, None), "{url}");
        }
        let selected = "file:///tmp/report%20%23.html";
        assert!(preview_navigation_allowed(selected, Some(selected)));
        assert!(preview_navigation_allowed("file:///tmp/report%20%23.html#chart", Some(selected)));
        assert!(!preview_navigation_allowed("file:///tmp/other.html", Some(selected)));
        assert!(initial_url(preview::ID, selected).is_ok());
        assert!(initial_url("chatgpt", selected).is_err());
        assert!(preview::url("about:blank").is_err());
        assert!(preview::url("blob:http://localhost:5173/preview").is_err());
    }

    #[test]
    fn webview_placement_queues_focus_return_only_when_leaving_a_page() {
        let mut host = WebViewHost::default();
        let bounds = Bounds::new(Point::default(), gpui::size(px(200.), px(100.)));
        let viewport = gpui::size(px(400.), px(300.));
        host.place("muse", "https://muse.ai", bounds, viewport, 0);
        assert_eq!(host.pending_focus_reason(), None);

        let moved = Bounds::new(gpui::point(px(30.), px(20.)), bounds.size);
        host.place("muse", "https://muse.ai", moved, viewport, 0);
        host.navigate("muse", "https://muse.ai/inbox");
        assert_eq!(host.pending_focus_reason(), None);

        host.place("grok", "https://grok.com", moved, viewport, 0);
        assert_eq!(host.pending.focus_parent.take(), Some(FocusReason::Hidden));

        let offscreen = Bounds::new(gpui::point(viewport.width, px(0.)), bounds.size);
        host.place("grok", "https://grok.com", offscreen, viewport, 0);
        assert!(host.pending.placement.is_none());
        assert_eq!(host.pending.focus_parent.take(), Some(FocusReason::Hidden));

        host.hide_all();
        assert_eq!(host.pending_focus_reason(), None);
    }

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
        );
        assert!(script.ends_with("120.50, 480.25);"));
        assert!(script.contains("\\\"b\\nc\\u2028日本語"));

        let fallback = build_insert_text_script(
            "https://example.com/__TEXT__",
            Some((f64::NAN, 10.0)),
        );
        assert!(fallback.ends_with("\"https://example.com/__TEXT__\", null, null);"));
    }
}
