// Windows のリリース版はコンソール窓を出さない。
#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

#[cfg(test)]
#[path = "../../test_home.rs"]
mod test_home;

fn main() {
    #[cfg(feature = "bench")]
    if hisyocode::root::bench::prepare() {
        hisyocode_core::dlog::install_panic_hook();
        return run_app();
    }
    #[cfg(target_os = "macos")]
    restore_macos_cli_path();
    let args: Vec<String> = std::env::args().skip(1).collect();
    if let Some(code) = hisyocode_core::cli::dispatch(&args) {
        std::process::exit(code);
    }
    hisyocode_core::dlog::install_panic_hook();
    #[cfg(windows)]
    if std::env::var_os("GPUI_DISABLE_DIRECT_COMPOSITION").is_none() {
        // GPUI 0.2.2 は DirectComposition を topmost=true で作成するため、
        // 埋め込み WebView2 の子 HWND が隠れないよう通常 SwapChain を使う。
        unsafe { std::env::set_var("GPUI_DISABLE_DIRECT_COMPOSITION", "1") };
    }
    std::thread::spawn(hisyocode_core::release_update::cleanup_backups);
    if let Some(path) = open_cwd_from_args(std::env::args().skip(1)) {
        unsafe { std::env::set_var("HISYOCODE_OPEN_CWD", path) };
    }
    run_app();
}

fn run_app() {
    gpui::Application::new()
        .with_assets(hisyocode::ui::IconAssets)
        .run(|cx| {
            #[cfg(target_os = "macos")]
            {
                set_application_icon();
                hisyocode::app_menu::install(cx);
            }
            hisyocode::root::open(cx);
            cx.activate(true);
        });
}

#[cfg(target_os = "macos")]
fn restore_macos_cli_path() {
    use std::path::PathBuf;
    let inherited = std::env::var_os("PATH");
    let mut dirs: Vec<PathBuf> = inherited
        .as_deref()
        .into_iter()
        .flat_map(std::env::split_paths)
        .collect();
    let home_bin = std::env::var_os("HOME")
        .map(PathBuf::from)
        .filter(|home| home.is_absolute())
        .map(|home| home.join(".local/bin"));
    for dir in home_bin.into_iter().chain(
        ["/opt/homebrew/bin", "/usr/local/bin"].into_iter().map(PathBuf::from),
    ) {
        if dir.is_dir() && !dirs.contains(&dir) {
            dirs.push(dir);
        }
    }
    if let Ok(path) = std::env::join_paths(dirs) {
        // Set the app-only PATH before GPUI or provider probes spawn threads.
        unsafe { std::env::set_var("PATH", path) };
    }
}

#[cfg(target_os = "macos")]
fn set_application_icon() {
    use objc2::{AnyThread, MainThreadMarker};
    use objc2_app_kit::{NSApplication, NSImage};
    use objc2_foundation::{NSData, NSString};

    let Some(main) = MainThreadMarker::new() else {
        return;
    };
    let icon = NSImage::imageNamed(&NSString::from_str("hisyocode.icns")).or_else(|| {
        // The embedded PNG is the 512 px render of logo-macos.svg.
        let data = NSData::with_bytes(include_bytes!("../assets/logo-macos.png"));
        NSImage::initWithData(NSImage::alloc(), &data)
    });
    if let Some(icon) = icon {
        // SAFETY: AppKit is called on the main thread with a non-null image.
        unsafe { NSApplication::sharedApplication(main).setApplicationIconImage(Some(&icon)) };
    } else {
        hisyocode_core::dlog::err("app.icon", "failed to load the macOS app icon");
    }
}

fn open_cwd_from_args<I, S>(args: I) -> Option<String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let mut args = args.into_iter();
    while let Some(raw) = args.next() {
        let arg = raw.as_ref();
        if arg == "--open" {
            return args.next().map(|v| v.as_ref().to_string());
        }
        if let Some(path) = arg.strip_prefix("--open=") {
            return Some(path.to_string());
        }
        if arg.starts_with('-') {
            continue;
        }
        return Some(arg.to_string());
    }
    None
}

#[cfg(test)]
mod tests {
    use super::open_cwd_from_args;

    #[test]
    fn open_cwd_from_args_reads_path_and_flag() {
        assert_eq!(
            open_cwd_from_args(["/tmp/example"]),
            Some("/tmp/example".into())
        );
        assert_eq!(
            open_cwd_from_args(["--open", "/tmp/docs"]),
            Some("/tmp/docs".into())
        );
        assert_eq!(
            open_cwd_from_args(["--open=/tmp/docs"]),
            Some("/tmp/docs".into())
        );
        assert_eq!(open_cwd_from_args(["--help"]), None);
    }
}
