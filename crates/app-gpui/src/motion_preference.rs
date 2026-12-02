pub(crate) fn system_reduced_motion() -> bool {
    if std::env::var("HISYOCODE_REDUCE_MOTION").is_ok_and(|value| value == "1" || value == "true") {
        return true;
    }
    platform_reduced_motion()
}

#[cfg(target_os = "linux")]
fn platform_reduced_motion() -> bool {
    hisyocode_core::sys::cmd("gsettings")
        .args(["get", "org.gnome.desktop.interface", "enable-animations"])
        .output()
        .is_ok_and(|output| output.status.success() && output.stdout.trim_ascii() == b"false")
}

#[cfg(target_os = "macos")]
fn platform_reduced_motion() -> bool {
    objc2_app_kit::NSWorkspace::sharedWorkspace().accessibilityDisplayShouldReduceMotion()
}

#[cfg(target_os = "windows")]
fn platform_reduced_motion() -> bool {
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        SPI_GETCLIENTAREAANIMATION, SystemParametersInfoW,
    };

    let mut enabled = 1i32;
    // SPI_GETCLIENTAREAANIMATION writes a Win32 BOOL to the supplied pointer.
    let ok = unsafe {
        SystemParametersInfoW(
            SPI_GETCLIENTAREAANIMATION,
            0,
            (&mut enabled as *mut i32).cast(),
            0,
        )
    };
    ok != 0 && enabled == 0
}

#[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
fn platform_reduced_motion() -> bool {
    false
}
