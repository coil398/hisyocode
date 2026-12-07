use super::*;
use image::ImageEncoder as _;
use std::ffi::c_void;
use std::ptr::{null, null_mut};
use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, HWND, LPARAM, RECT};
use windows_sys::Win32::System::Threading::{
    OpenProcess, QueryFullProcessImageNameW, PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GetForegroundWindow, GetShellWindow, GetWindow, GetWindowDisplayAffinity,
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

pub(in crate::window_capture) fn list() -> Result<Vec<Window>, &'static str> {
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
    let path = String::from_utf16_lossy(&path[..len as usize]);
    Path::new(&path)
        .file_stem()
        .map(|stem| stem.to_string_lossy().into_owned())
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

pub(in crate::window_capture) fn image(window: &Window, path: &Path) -> Result<(), &'static str> {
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

pub(in crate::window_capture) fn text(window: &Window) -> Option<Vec<TextRow>> {
    Some(accessibility::text(window.id as usize as HWND).unwrap_or_default())
}
