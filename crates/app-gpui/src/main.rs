// Windows のリリース版はコンソール窓を出さない。
#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

#[cfg(test)]
#[path = "../../test_home.rs"]
mod test_home;

fn main() {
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
    gpui::Application::new()
        .with_assets(hisyocode::ui::IconAssets)
        .run(|cx| {
            hisyocode::root::open(cx);
            cx.activate(true);
        });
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
