//! Shared by the test binaries. Set up the process before libtest starts its workers.

use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::{SystemTime, UNIX_EPOCH};

static ROOT: OnceLock<PathBuf> = OnceLock::new();

#[used]
#[cfg_attr(target_os = "linux", link_section = ".init_array")]
#[cfg_attr(target_os = "macos", link_section = "__DATA,__mod_init_func")]
#[cfg_attr(windows, link_section = ".CRT$XCU")]
static INIT: extern "C" fn() = init;

extern "C" fn init() {
    let stamp = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
    let temp = fs::canonicalize(env::temp_dir()).unwrap();
    #[cfg(windows)]
    let temp = {
        use std::path::{Component, Prefix};

        // External Git rejects the verbatim prefix added by canonicalize.
        match temp.components().next() {
            Some(Component::Prefix(prefix)) => match prefix.kind() {
                Prefix::VerbatimDisk(disk) => {
                    let mut path = PathBuf::from(format!("{}:\\", char::from(disk)));
                    path.extend(temp.components().skip(2));
                    path
                }
                _ => temp,
            },
            _ => temp,
        }
    };
    let root = temp.join(format!("hisyocode-test-{}-{stamp}", std::process::id()));
    fs::create_dir(&root).expect("create test sandbox");
    ROOT.set(root).unwrap();
    extern "C" {
        fn atexit(callback: extern "C" fn()) -> std::ffi::c_int;
    }
    // The callback owns a newly created directory and can run after libtest exits.
    assert_eq!(unsafe { atexit(cleanup) }, 0);

    let home = root_path().join("home");
    let temp = root_path().join("tmp");
    fs::create_dir(&home).expect("create test home");
    fs::create_dir(&temp).expect("create test temp directory");
    env::set_var("HOME", &home);
    env::set_var("USERPROFILE", &home);
    for key in ["TMPDIR", "TMP", "TEMP"] {
        env::set_var(key, &temp);
    }
    for (key, suffix) in [
        ("APPDATA", "AppData/Roaming"),
        ("LOCALAPPDATA", "AppData/Local"),
        ("CLAUDE_CONFIG_DIR", ".claude"),
        ("XDG_CONFIG_HOME", ".config"),
        ("XDG_DATA_HOME", ".local/share"),
        ("XDG_STATE_HOME", ".local/state"),
        ("XDG_CACHE_HOME", ".cache"),
    ] {
        env::set_var(key, home.join(suffix));
    }
    // The CLI uses its default .codex directory under the current test HOME.
    env::remove_var("CODEX_HOME");
    env::remove_var("OPENCODE_DB");
    env::set_var("HISYOCODE_RESIDENT_APPLY", "0");
    env::set_var("HISYOCODE_MODEL_DISCOVERY", "0");
    env::set_var("HISYOCODE_NO_ANNOUNCE", "1");
}

fn root_path() -> &'static Path {
    ROOT.get().expect("test home was not initialized")
}

#[allow(dead_code)]
pub(crate) fn isolated(path: &Path) -> bool {
    path.strip_prefix(root_path()).is_ok_and(|relative| {
        relative.components().all(|part| matches!(part, std::path::Component::Normal(_)))
    })
}

extern "C" fn cleanup() {
    if let Err(err) = fs::remove_dir_all(root_path()) {
        eprintln!("test sandbox cleanup failed: {err}");
    }
}
