use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use gpui::{px, Bounds, Pixels, Window};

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

struct PluginWebView {
    url: String,
    visible: bool,
    last_bounds: Option<WebBounds>,
    #[cfg(all(any(target_os = "macos", target_os = "windows"), not(test)))]
    native: wry::WebView,
    #[cfg(not(all(any(target_os = "macos", target_os = "windows"), not(test))))]
    history: Vec<String>,
    #[cfg(not(all(any(target_os = "macos", target_os = "windows"), not(test))))]
    history_index: usize,
}

#[derive(Default)]
pub(crate) struct WebViewHost {
    data_dir: PathBuf,
    active_id: Option<String>,
    visible: bool,
    views: BTreeMap<String, PluginWebView>,
    pending_urls: BTreeMap<String, String>,
    nav_updates: Arc<Mutex<BTreeMap<String, String>>>,
    errors: BTreeMap<String, String>,
    #[cfg(all(any(target_os = "macos", target_os = "windows"), not(test)))]
    context: Option<wry::WebContext>,
    #[cfg(all(windows, not(test)))]
    clipped_hwnd: Option<isize>,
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
        self.active_id.as_deref()
    }

    #[cfg(test)]
    pub(crate) fn is_visible(&self) -> bool {
        self.visible
    }

    pub(crate) fn current_url(&self, id: &str) -> Option<&str> {
        self.pending_urls
            .get(id)
            .map(String::as_str)
            .or_else(|| self.views.get(id).map(|v| v.url.as_str()))
    }

    #[cfg(test)]
    pub(crate) fn last_bounds(&self, id: &str) -> Option<WebBounds> {
        self.views.get(id).and_then(|v| v.last_bounds)
    }

    pub(crate) fn error(&self, id: &str) -> Option<&str> {
        self.errors.get(id).map(String::as_str)
    }

    #[cfg(test)]
    pub(crate) fn has_view(&self, id: &str) -> bool {
        self.views.contains_key(id)
    }

    pub(crate) fn sync_active(
        &mut self,
        id: &str,
        url: &str,
        bounds: Bounds<Pixels>,
        window: &Window,
        bg_color: u32,
    ) {
        if bounds.size.width <= px(1.) || bounds.size.height <= px(1.) {
            self.hide_all();
            return;
        }
        let rect = WebBounds::from_gpui(bounds);
        let initial_url = self
            .pending_urls
            .remove(id)
            .unwrap_or_else(|| url.to_owned());

        for (other_id, entry) in &mut self.views {
            if other_id != id && entry.visible {
                entry.visible = false;
                #[cfg(all(any(target_os = "macos", target_os = "windows"), not(test)))]
                let _ = entry.native.set_visible(false);
            }
        }

        self.active_id = Some(id.to_owned());

        if let Some(entry) = self.views.get_mut(id) {
            #[cfg(all(any(target_os = "macos", target_os = "windows"), not(test)))]
            {
                if entry.last_bounds != Some(rect) {
                    if let Err(error) = entry.native.set_bounds(wry_rect(rect)) {
                        hisyocode_core::dlog::err("webview.bounds", &error.to_string());
                    }
                    entry.last_bounds = Some(rect);
                }
                if !entry.visible {
                    let _ = entry.native.set_visible(true);
                    entry.visible = true;
                }
            }
            #[cfg(not(all(any(target_os = "macos", target_os = "windows"), not(test))))]
            {
                entry.last_bounds = Some(rect);
                entry.visible = true;
                let _ = (window, bg_color, initial_url);
            }
            self.visible = true;
            return;
        }

        if self.errors.contains_key(id) {
            self.visible = false;
            return;
        }

        #[cfg(all(any(target_os = "macos", target_os = "windows"), not(test)))]
        {
            #[cfg(windows)]
            ensure_clip_children(window, &mut self.clipped_hwnd);

            if self.context.is_none() {
                if !self.data_dir.as_os_str().is_empty() {
                    let _ = std::fs::create_dir_all(&self.data_dir);
                    self.context = Some(wry::WebContext::new(Some(self.data_dir.clone())));
                } else {
                    self.context = Some(wry::WebContext::default());
                }
            }
            let nav_updates = Arc::clone(&self.nav_updates);
            let plugin_id = id.to_owned();
            let bg = (
                ((bg_color >> 16) & 0xff) as u8,
                ((bg_color >> 8) & 0xff) as u8,
                (bg_color & 0xff) as u8,
                255,
            );
            let builder = wry::WebViewBuilder::new_with_web_context(
                self.context.as_mut().expect("webview context"),
            )
            .with_url(&initial_url)
            .with_bounds(wry_rect(rect))
            .with_visible(true)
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
            });
            match builder.build_as_child(window) {
                Ok(native) => {
                    self.errors.remove(id);
                    self.views.insert(
                        id.to_owned(),
                        PluginWebView {
                            url: initial_url,
                            visible: true,
                            last_bounds: Some(rect),
                            native,
                        },
                    );
                    self.visible = true;
                }
                Err(error) => {
                    hisyocode_core::dlog::err("webview.build", &error.to_string());
                    self.errors.insert(
                        id.to_owned(),
                        "アプリ内ブラウザを起動できない（WebView2 等を確認）".into(),
                    );
                    self.visible = false;
                }
            }
        }

        #[cfg(not(all(any(target_os = "macos", target_os = "windows"), not(test))))]
        {
            let _ = (window, bg_color);
            self.errors.remove(id);
            self.views.insert(
                id.to_owned(),
                PluginWebView {
                    url: initial_url.clone(),
                    visible: true,
                    last_bounds: Some(rect),
                    history: vec![initial_url],
                    history_index: 0,
                },
            );
            self.visible = true;
        }
    }

    pub(crate) fn hide_all(&mut self) {
        self.visible = false;
        for entry in self.views.values_mut() {
            if entry.visible {
                entry.visible = false;
                #[cfg(all(any(target_os = "macos", target_os = "windows"), not(test)))]
                let _ = entry.native.set_visible(false);
            }
        }
    }

    pub(crate) fn navigate(&mut self, id: &str, url: &str) -> Result<(), String> {
        self.errors.remove(id);
        self.pending_urls.remove(id);
        let Some(entry) = self.views.get_mut(id) else {
            self.pending_urls.insert(id.to_owned(), url.to_owned());
            return Ok(());
        };
        #[cfg(all(any(target_os = "macos", target_os = "windows"), not(test)))]
        {
            entry.native.load_url(url).map_err(|e| {
                hisyocode_core::dlog::err("webview.load_url", &e.to_string());
                "ページを開けない".to_string()
            })?;
            entry.url = url.to_owned();
        }
        #[cfg(not(all(any(target_os = "macos", target_os = "windows"), not(test))))]
        {
            entry.url = url.to_owned();
            if entry.history.get(entry.history_index).map(String::as_str) != Some(url) {
                entry.history.truncate(entry.history_index + 1);
                entry.history.push(url.to_owned());
                entry.history_index = entry.history.len() - 1;
            }
        }
        Ok(())
    }

    pub(crate) fn reload(&mut self, id: &str) -> Result<(), String> {
        let had_error = self.errors.remove(id).is_some();
        let Some(entry) = self.views.get_mut(id) else {
            let _ = had_error;
            return Ok(());
        };
        #[cfg(all(any(target_os = "macos", target_os = "windows"), not(test)))]
        {
            entry.native.reload().map_err(|e| {
                hisyocode_core::dlog::err("webview.reload", &e.to_string());
                "再読み込みできない".to_string()
            })?;
        }
        #[cfg(not(all(any(target_os = "macos", target_os = "windows"), not(test))))]
        {
            let _ = entry;
        }
        Ok(())
    }

    pub(crate) fn go_back(&mut self, id: &str) -> Result<(), String> {
        let Some(entry) = self.views.get_mut(id) else {
            return Ok(());
        };
        #[cfg(all(any(target_os = "macos", target_os = "windows"), not(test)))]
        {
            entry
                .native
                .evaluate_script("window.history.back()")
                .map_err(|e| e.to_string())?;
        }
        #[cfg(not(all(any(target_os = "macos", target_os = "windows"), not(test))))]
        {
            if entry.history_index > 0 {
                entry.history_index -= 1;
                entry.url = entry.history[entry.history_index].clone();
                if let Ok(mut guard) = self.nav_updates.lock() {
                    guard.insert(id.to_owned(), entry.url.clone());
                }
            }
        }
        Ok(())
    }

    pub(crate) fn go_forward(&mut self, id: &str) -> Result<(), String> {
        let Some(entry) = self.views.get_mut(id) else {
            return Ok(());
        };
        #[cfg(all(any(target_os = "macos", target_os = "windows"), not(test)))]
        {
            entry
                .native
                .evaluate_script("window.history.forward()")
                .map_err(|e| e.to_string())?;
        }
        #[cfg(not(all(any(target_os = "macos", target_os = "windows"), not(test))))]
        {
            if entry.history_index + 1 < entry.history.len() {
                entry.history_index += 1;
                entry.url = entry.history[entry.history_index].clone();
                if let Ok(mut guard) = self.nav_updates.lock() {
                    guard.insert(id.to_owned(), entry.url.clone());
                }
            }
        }
        Ok(())
    }

    pub(crate) fn take_nav_updates(&mut self) -> Vec<(String, String)> {
        let mut map = match self.nav_updates.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        if map.is_empty() {
            return Vec::new();
        }
        let updates: Vec<(String, String)> = std::mem::take(&mut *map).into_iter().collect();
        drop(map);
        for (id, url) in &updates {
            if let Some(entry) = self.views.get_mut(id) {
                entry.url = url.clone();
            }
        }
        updates
    }

    pub(crate) fn remove(&mut self, id: &str) {
        self.pending_urls.remove(id);
        self.errors.remove(id);
        if self.active_id.as_deref() == Some(id) {
            self.active_id = None;
            self.visible = false;
        }
        self.views.remove(id);
    }

    pub(crate) fn clear(&mut self) {
        self.active_id = None;
        self.visible = false;
        self.pending_urls.clear();
        self.errors.clear();
        self.views.clear();
    }
}

#[cfg(all(any(target_os = "macos", target_os = "windows"), not(test)))]
fn wry_rect(bounds: WebBounds) -> wry::Rect {
    wry::Rect {
        position: wry::dpi::LogicalPosition::new(bounds.x, bounds.y).into(),
        size: wry::dpi::LogicalSize::new(bounds.width, bounds.height).into(),
    }
}

#[cfg(all(windows, not(test)))]
fn ensure_clip_children(window: &Window, clipped: &mut Option<isize>) {
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    use windows_sys::Win32::Foundation::HWND;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        GetWindowLongPtrW, SetWindowLongPtrW, GWL_STYLE, WS_CLIPCHILDREN,
    };

    let Ok(handle) = HasWindowHandle::window_handle(window) else {
        return;
    };
    let RawWindowHandle::Win32(win32) = handle.as_raw() else {
        return;
    };
    let raw = win32.hwnd.get();
    if *clipped == Some(raw) {
        return;
    }
    let hwnd = raw as HWND;
    unsafe {
        let style = GetWindowLongPtrW(hwnd, GWL_STYLE);
        let flag = WS_CLIPCHILDREN as isize;
        if (style & flag) == 0 {
            SetWindowLongPtrW(hwnd, GWL_STYLE, style | flag);
        }
    }
    *clipped = Some(raw);
}
