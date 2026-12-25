use super::*;
use image::ImageEncoder as _;
use std::ffi::c_void;
use std::ptr::{null, null_mut};
use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, HWND, LPARAM, RECT};
use windows_sys::Win32::System::Threading::{
    OpenProcess, QueryFullProcessImageNameW, PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    EnumChildWindows, EnumWindows, GetClassNameW, GetForegroundWindow, GetShellWindow, GetWindow, GetWindowDisplayAffinity,
    GetWindowRect, GetWindowTextW, GetWindowThreadProcessId, IsIconic, IsWindowVisible, GW_OWNER,
};

mod accessibility;

type GdiHandle = *mut c_void;

#[repr(C)]
struct BitmapInfo {
    size: u32,
    width: i32,
    height: i32,
    planes: u16,
    bits: u16,
    compression: u32,
    image_bytes: u32,
    horizontal_density: i32,
    vertical_density: i32,
    colors_used: u32,
    important_colors: u32,
    colors: [u32; 1],
}

// Bind just the GDI and DWM functions used here.
#[link(name = "gdi32")]
extern "system" {
    fn CreateCompatibleDC(device: GdiHandle) -> GdiHandle;
    fn CreateDIBSection(
        device: GdiHandle,
        info: *const BitmapInfo,
        usage: u32,
        pixels: *mut *mut c_void,
        section: HANDLE,
        offset: u32,
    ) -> GdiHandle;
    fn SelectObject(device: GdiHandle, object: GdiHandle) -> GdiHandle;
    fn DeleteObject(object: GdiHandle) -> i32;
    fn DeleteDC(device: GdiHandle) -> i32;
    fn GdiFlush() -> i32;
}

#[link(name = "dwmapi")]
extern "system" {
    fn DwmGetWindowAttribute(hwnd: HWND, property: u32, value: *mut u32, size: u32) -> i32;
}

#[link(name = "user32")]
extern "system" {
    fn PrintWindow(hwnd: HWND, device: GdiHandle, flags: u32) -> i32;
    fn SetThreadDpiAwarenessContext(context: HANDLE) -> HANDLE;
}

pub(in crate::desktop::window_capture) fn list() -> Result<Vec<Window>, &'static str> {
    let mut windows = Vec::<Window>::new();
    // EnumWindows calls the callback synchronously and does not retain the pointer.
    (unsafe { EnumWindows(Some(visit), (&mut windows as *mut Vec<Window>) as LPARAM) } != 0)
        .then_some(windows)
        .ok_or(LIST_FAILED)
}

unsafe extern "system" fn visit(hwnd: HWND, state: LPARAM) -> i32 {
    const DWMWA_CLOAKED: u32 = 14;
    let front = hwnd == unsafe { GetForegroundWindow() };
    let mut cloaked = 0;
    // These APIs read metadata for the enumerated window without activating it.
    if unsafe {
        hwnd == GetShellWindow()
            || IsWindowVisible(hwnd) == 0
            || IsIconic(hwnd) != 0
            || (!front && !GetWindow(hwnd, GW_OWNER).is_null())
            || (DwmGetWindowAttribute(hwnd, DWMWA_CLOAKED, &mut cloaked, 4) >= 0 && cloaked != 0)
    } {
        return 1;
    }
    let mut title = [0u16; 2048];
    let len = unsafe { GetWindowTextW(hwnd, title.as_mut_ptr(), title.len() as i32) };
    if len > 0 {
        let mut pid = 0;
        unsafe { GetWindowThreadProcessId(hwnd, &mut pid) };
        // state points to the caller's exclusively borrowed Vec for this enumeration.
        let windows = unsafe { &mut *(state as *mut Vec<Window>) };
        windows.push(Window {
            id: hwnd as usize as u64,
            pid,
            app: process_name(pid).unwrap_or_default(),
            title: String::from_utf16_lossy(&title[..len as usize]),
            front,
        });
    }
    1
}

fn process_name(pid: u32) -> Option<String> {
    let path = process_path(pid)?;
    Path::new(&path)
        .file_stem()
        .map(|stem| stem.to_string_lossy().into_owned())
}

fn process_path(pid: u32) -> Option<String> {
    let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if handle.is_null() {
        return None;
    }
    let mut path = [0u16; 2048];
    let mut len = path.len() as u32;
    let found = unsafe { QueryFullProcessImageNameW(handle, 0, path.as_mut_ptr(), &mut len) };
    unsafe { CloseHandle(handle) };
    if found == 0 {
        return None;
    }
    Some(String::from_utf16_lossy(&path[..len as usize]))
}

struct CaptureSurface {
    device: GdiHandle,
    bitmap: GdiHandle,
    previous: GdiHandle,
}

impl Drop for CaptureSurface {
    fn drop(&mut self) {
        unsafe {
            if !self.previous.is_null() {
                SelectObject(self.device, self.previous);
            }
            if !self.bitmap.is_null() {
                DeleteObject(self.bitmap);
            }
            DeleteDC(self.device);
        }
    }
}

pub(in crate::desktop::window_capture) fn image(window: &Window, path: &Path) -> Result<(), &'static str> {
    const DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2: isize = -4;
    const PW_RENDERFULLCONTENT: u32 = 2;
    let hwnd = window.id as usize as HWND;
    let mut rect = RECT::default();
    let mut affinity = 0;
    let found = unsafe {
        if GetWindowDisplayAffinity(hwnd, &mut affinity) != 0 && affinity != 0 {
            return Err(CAPTURE_FAILED);
        }
        let previous =
            SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2 as HANDLE);
        let found = GetWindowRect(hwnd, &mut rect);
        if !previous.is_null() {
            SetThreadDpiAwarenessContext(previous);
        }
        found
    };
    let width = rect.right - rect.left;
    let height = rect.bottom - rect.top;
    if found == 0 || width <= 0 || height <= 0 {
        return Err(CAPTURE_FAILED);
    }
    let count = i64::from(width) * i64::from(height);
    if count as u64 > MAX_PIXELS {
        return Err(TOO_LARGE);
    }

    let info = BitmapInfo {
        size: 40,
        width,
        height: -height,
        planes: 1,
        bits: 32,
        compression: 0,
        image_bytes: 0,
        horizontal_density: 0,
        vertical_density: 0,
        colors_used: 0,
        important_colors: 0,
        colors: [0],
    };
    let device = unsafe { CreateCompatibleDC(null_mut()) };
    if device.is_null() {
        return Err(CAPTURE_FAILED);
    }
    let mut surface = CaptureSurface {
        device,
        bitmap: null_mut(),
        previous: null_mut(),
    };
    let mut bits = null_mut();
    surface.bitmap = unsafe { CreateDIBSection(device, &info, 0, &mut bits, null_mut(), 0) };
    if surface.bitmap.is_null() || bits.is_null() {
        return Err(CAPTURE_FAILED);
    }
    let previous = unsafe { SelectObject(device, surface.bitmap) };
    if previous.is_null() {
        return Err(CAPTURE_FAILED);
    }
    surface.previous = previous;

    // The top-down 32-bit DIB is live until surface is dropped. Clear it before
    // capture because some apps only paint part of their window.
    let pixels = unsafe {
        bits.cast::<u8>().write_bytes(0, count as usize * 4);
        if PrintWindow(hwnd, device, PW_RENDERFULLCONTENT) == 0 || GdiFlush() == 0 {
            return Err(CAPTURE_FAILED);
        }
        std::slice::from_raw_parts(bits.cast::<u8>(), count as usize * 4)
    };
    let mut rgb = Vec::with_capacity(count as usize * 3);
    for pixel in pixels.chunks_exact(4) {
        rgb.extend_from_slice(&[pixel[2], pixel[1], pixel[0]]);
    }
    drop(surface);
    let file = std::fs::OpenOptions::new()
        .write(true)
        .truncate(true)
        .open(path)
        .map_err(|_| CAPTURE_FAILED)?;
    image::codecs::png::PngEncoder::new(std::io::BufWriter::new(file))
        .write_image(
            &rgb,
            width as u32,
            height as u32,
            image::ExtendedColorType::Rgb8,
        )
        .map_err(|_| CAPTURE_FAILED)
}

pub(in crate::desktop::window_capture) fn text(window: &Window) -> Option<Vec<TextRow>> {
    Some(accessibility::text(window.id as usize as HWND).unwrap_or_default())
}

fn is_frame_host(path: &str) -> bool {
    path.rsplit(['/', '\\'])
        .next()
        .is_some_and(|name| name.eq_ignore_ascii_case("ApplicationFrameHost.exe"))
}

fn frame_app_pid(frame: HWND, host_pid: u32) -> Option<u32> {
    unsafe extern "system" fn visit_core_window(hwnd: HWND, state: LPARAM) -> i32 {
        let (host_pid, app_pid) = unsafe { &mut *(state as *mut (u32, Option<u32>)) };
        let mut class = [0u16; 64];
        let len = unsafe { GetClassNameW(hwnd, class.as_mut_ptr(), class.len() as i32) };
        if len == 0 || unsafe { IsWindowVisible(hwnd) } == 0 {
            return 1;
        }
        let mut pid = 0;
        unsafe { GetWindowThreadProcessId(hwnd, &mut pid) };
        if let Some(found) = core_window_pid(
            &String::from_utf16_lossy(&class[..len as usize]),
            pid,
            *host_pid,
        ) {
            if app_pid.is_some_and(|previous| previous != found) {
                *app_pid = None;
                return 0;
            }
            *app_pid = Some(found);
        }
        1
    }
    let mut state = (host_pid, None);
    unsafe {
        EnumChildWindows(
            frame,
            Some(visit_core_window),
            (&mut state as *mut (u32, Option<u32>)) as LPARAM,
        )
    };
    state.1
}

fn core_window_pid(class: &str, pid: u32, host_pid: u32) -> Option<u32> {
    (matches!(class, "CoreWindow" | "Windows.UI.Core.CoreWindow") && pid != 0 && pid != host_pid)
        .then_some(pid)
}

fn app_user_model_id(pid: u32) -> Option<String> {
    #[link(name = "kernel32")]
    extern "system" {
        fn GetApplicationUserModelId(process: HANDLE, length: *mut u32, id: *mut u16) -> u32;
    }
    let process = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if process.is_null() {
        return None;
    }
    let mut id = [0u16; 256];
    let mut length = id.len() as u32;
    let status = unsafe { GetApplicationUserModelId(process, &mut length, id.as_mut_ptr()) };
    unsafe { CloseHandle(process) };
    (status == 0 && length > 1).then(|| String::from_utf16_lossy(&id[..length as usize - 1]))
}

fn resolve_app(
    host_pid: u32,
    path: String,
    child_pid: impl FnOnce() -> Option<u32>,
    lookup_path: impl FnOnce(u32) -> Option<String>,
) -> Option<(u32, String)> {
    if !is_frame_host(&path) {
        return Some((host_pid, path));
    }
    let pid = child_pid()?;
    let path = lookup_path(pid)?;
    (!is_frame_host(&path)).then_some((pid, path))
}

fn control_window(mut window: Window) -> Option<Target> {
    let mut rect = RECT::default();
    let hwnd = window.id as usize as HWND;
    let mut host_pid = 0;
    if unsafe { GetWindowThreadProcessId(hwnd, &mut host_pid) } == 0 || host_pid != window.pid {
        return None;
    }
    let (pid, path) = resolve_app(
        host_pid,
        process_path(host_pid)?,
        || frame_app_pid(hwnd, host_pid),
        process_path,
    )?;
    let app_id = if pid != host_pid {
        window.pid = pid;
        window.app = Path::new(&path).file_stem()?.to_string_lossy().into_owned();
        if let Some(aumid) = app_user_model_id(pid) {
            window.app = aumid.clone();
            format!("{path}\0{aumid}")
        } else {
            path
        }
    } else {
        path
    };
    let _dpi = InputDpi::new();
    if unsafe { GetWindowRect(hwnd, &mut rect) } == 0 {
        return None;
    }
    let bounds = Bounds {
        x: rect.left,
        y: rect.top,
        width: u32::try_from(rect.right.checked_sub(rect.left)?).ok()?,
        height: u32::try_from(rect.bottom.checked_sub(rect.top)?).ok()?,
    };
    Some(Target::new(window, &app_id, bounds))
}

pub(in crate::desktop::window_capture) fn control_windows(
    check: Check<'_>,
) -> Result<Vec<Target>, &'static str> {
    check()?;
    let mut result = Vec::new();
    for window in list()? {
        check()?;
        if let Some(target) = control_window(window) {
            result.push(target);
        }
    }
    Ok(result)
}

pub(in crate::desktop::window_capture) fn control_target(
    window: &Window,
    check: Check<'_>,
) -> Option<Target> {
    check().ok()?;
    let mut windows: Vec<Window> = Vec::new();
    unsafe {
        visit(
            window.id as usize as HWND,
            (&mut windows as *mut Vec<Window>) as LPARAM,
        )
    };
    control_window(windows.pop()?).filter(|current| current.window().pid == window.pid)
}

struct InputDpi(HANDLE);

impl InputDpi {
    fn new() -> Self {
        Self(unsafe { SetThreadDpiAwarenessContext(-4isize as HANDLE) })
    }
}

impl Drop for InputDpi {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { SetThreadDpiAwarenessContext(self.0) };
        }
    }
}

pub(in crate::desktop::window_capture) fn control_act(
    target: &Target,
    action: &Action,
    check: Check<'_>,
) -> Result<(), &'static str> {
    use app_control::{Button, ACTION_FAILED, NOT_FRONT};
    use windows_sys::Win32::{
        Foundation::POINT,
        UI::{
            Input::KeyboardAndMouse::*,
            WindowsAndMessaging::{
                GetAncestor, GetCursorPos, SetCursorPos, WindowFromPoint, GA_ROOT,
            },
        },
    };
    let _dpi = InputDpi::new();
    let hwnd = target.window().id as usize as HWND;
    let send = |inputs: &[INPUT], point: Option<(u32, u32)>| {
        let current = verify_target(target, check)?;
        if unsafe { GetForegroundWindow() } != hwnd {
            return Err(NOT_FRONT);
        }
        if let Some((x, y)) = point {
            let (x, y) = current.bounds.point(x, y)?;
            let point = POINT { x, y };
            let mut cursor = POINT::default();
            if unsafe { GetAncestor(WindowFromPoint(point), GA_ROOT) } != hwnd
                || unsafe { SetCursorPos(x, y) } == 0
                || unsafe { GetCursorPos(&mut cursor) } == 0
                || cursor.x != x
                || cursor.y != y
                || unsafe { GetAncestor(WindowFromPoint(cursor), GA_ROOT) } != hwnd
            {
                return Err(NOT_FRONT);
            }
        }
        check()?;
        if unsafe { GetForegroundWindow() } != hwnd {
            return Err(NOT_FRONT);
        }
        let sent = unsafe {
            SendInput(
                inputs.len() as u32,
                inputs.as_ptr(),
                std::mem::size_of::<INPUT>() as i32,
            )
        };
        if sent != inputs.len() as u32 {
            return Err(ACTION_FAILED);
        }
        Ok(())
    };
    let mouse = |flags, data| INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dwFlags: flags,
                mouseData: data,
                ..Default::default()
            },
        },
    };
    let key_input = |virtual_key, scan, flags| INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: virtual_key,
                wScan: scan,
                dwFlags: flags,
                ..Default::default()
            },
        },
    };
    match action {
        Action::Click { button, .. } => {
            let (down, up) = match button {
                Button::Left | Button::Double => (MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP),
                Button::Right => (MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP),
            };
            let events = [mouse(down, 0), mouse(up, 0), mouse(down, 0), mouse(up, 0)];
            let len = if matches!(button, Button::Double) {
                4
            } else {
                2
            };
            send(&events[..len], action.point())
        }
        Action::Scroll { dx, dy, .. } => {
            let mut events = Vec::new();
            if *dy != 0 {
                events.push(mouse(MOUSEEVENTF_WHEEL, (-dy * 120) as u32));
            }
            if *dx != 0 {
                events.push(mouse(MOUSEEVENTF_HWHEEL, (dx * 120) as u32));
            }
            send(&events, action.point())
        }
        Action::Text { text } => {
            for ch in text.chars() {
                let mut utf16 = [0; 2];
                let mut inputs = Vec::with_capacity(4);
                for unit in ch.encode_utf16(&mut utf16).iter().copied() {
                    inputs.push(key_input(0, unit, KEYEVENTF_UNICODE));
                    inputs.push(key_input(0, unit, KEYEVENTF_UNICODE | KEYEVENTF_KEYUP));
                }
                send(&inputs, None)?;
            }
            Ok(())
        }
        Action::Key { key } => {
            let (modifier, key) = match key.split_once('+') {
                Some(("Ctrl", key)) => (Some(VK_CONTROL), key),
                Some(_) => return Err(app_control::BAD_INPUT),
                None => (None, key.as_str()),
            };
            let (code, flags) = match key {
                "Enter" => (VK_RETURN, 0),
                "Tab" => (VK_TAB, 0),
                "Escape" => (VK_ESCAPE, 0),
                "Backspace" => (VK_BACK, 0),
                "Delete" => (VK_DELETE, KEYEVENTF_EXTENDEDKEY),
                "Space" => (VK_SPACE, 0),
                "Left" => (VK_LEFT, KEYEVENTF_EXTENDEDKEY),
                "Right" => (VK_RIGHT, KEYEVENTF_EXTENDEDKEY),
                "Up" => (VK_UP, KEYEVENTF_EXTENDEDKEY),
                "Down" => (VK_DOWN, KEYEVENTF_EXTENDEDKEY),
                "Home" => (VK_HOME, KEYEVENTF_EXTENDEDKEY),
                "End" => (VK_END, KEYEVENTF_EXTENDEDKEY),
                "PageUp" => (VK_PRIOR, KEYEVENTF_EXTENDEDKEY),
                "PageDown" => (VK_NEXT, KEYEVENTF_EXTENDEDKEY),
                letter => (u16::from(letter.as_bytes()[0]), 0),
            };
            let mut inputs = Vec::with_capacity(4);
            if let Some(modifier) = modifier {
                inputs.push(key_input(modifier, 0, 0));
            }
            inputs.push(key_input(code, 0, flags));
            inputs.push(key_input(code, 0, flags | KEYEVENTF_KEYUP));
            if let Some(modifier) = modifier {
                inputs.push(key_input(modifier, 0, KEYEVENTF_KEYUP));
            }
            send(&inputs, None)
        }
    }
}


#[cfg(test)]
#[test]
fn frame_host_requires_a_resolved_core_window_process() {
    let host = r"C:\Windows\System32\APPLICATIONFRAMEHOST.EXE";
    let calculator = r"C:\Program Files\WindowsApps\CalculatorApp.exe";
    for class in ["CoreWindow", "Windows.UI.Core.CoreWindow"] {
        assert_eq!(
            resolve_app(
                10,
                host.into(),
                || core_window_pid(class, 20, 10),
                |_| Some(calculator.into())
            ),
            Some((20, calculator.into())),
        );
    }
    for (class, pid) in [
        ("ApplicationFrameWindow", 20),
        ("CoreWindow", 10),
        ("CoreWindow", 0),
    ] {
        assert_eq!(
            resolve_app(
                10,
                host.into(),
                || core_window_pid(class, pid, 10),
                |_| Some(calculator.into())
            ),
            None,
        );
    }
    assert_eq!(resolve_app(10, host.into(), || Some(20), |_| None), None);
}
