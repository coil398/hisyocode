use std::path::PathBuf;
use std::process::Stdio;

pub fn tailscale_bin() -> Option<PathBuf> {
    for p in [
        "tailscale",
        "/Applications/Tailscale.app/Contents/MacOS/Tailscale",
        "/usr/local/bin/tailscale",
        "/opt/homebrew/bin/tailscale",
    ] {
        let path = PathBuf::from(p);
        if p.contains('/') {
            if path.is_file() {
                return Some(path);
            }
        } else {
            let ok = crate::sys::cmd(p)
                .arg("version")
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .map(|s| s.success())
                .unwrap_or(false);
            if ok {
                return Some(path);
            }
        }
    }
    #[cfg(windows)]
    if let Some(path) = std::env::var_os("ProgramFiles")
        .map(|dir| PathBuf::from(dir).join("Tailscale/tailscale.exe"))
        .filter(|path| path.is_file())
    {
        return Some(path);
    }
    None
}
