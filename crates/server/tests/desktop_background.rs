#![cfg(any(target_os = "linux", windows))]

use std::fs;
use std::net::{SocketAddr, TcpStream};
use std::path::PathBuf;
use std::time::{Duration, Instant};

use hisyocode_core::{text::links, remote::resident};
use hisyocode_server::link_identity::{Challenge, Proof, PATH};

#[test]
fn desktop_launcher() {
    let Some(home) = std::env::var_os("HISYOCODE_BACKGROUND_TEST_HOME").map(PathBuf::from) else {
        return;
    };
    let server = home.join(format!("hisyocode-server{}", std::env::consts::EXE_SUFFIX));
    resident::install_desktop(&home, &server).unwrap();
}

#[test]
fn desktop_background_survives_the_launcher_and_server_binary_replacement() {
    struct Home(tempfile::TempDir);
    impl Drop for Home {
        fn drop(&mut self) {
            let _ = resident::remove_desktop(self.0.path());
        }
    }

    let home = Home(tempfile::tempdir().unwrap());
    let root = home.0.path();
    let server = root.join(format!("hisyocode-server{}", std::env::consts::EXE_SUFFIX));
    let built = env!("CARGO_BIN_EXE_hisyocode-server");
    fs::copy(built, &server).unwrap();
    let launch = || {
        let status = hisyocode_core::sys::cmd(std::env::current_exe().unwrap())
            .args(["--exact", "desktop_launcher"])
            .env("HISYOCODE_BACKGROUND_TEST_HOME", root)
            .env("HISYOCODE_RESIDENT_APPLY", "1")
            .env("USERPROFILE", root)
            .env("APPDATA", root.join("AppData/Roaming"))
            .env("LOCALAPPDATA", root.join("AppData/Local"))
            .status().unwrap();
        assert!(status.success());
    };
    launch();
    let remote = links::background_remote_at(root).unwrap().unwrap();
    let client = reqwest::blocking::Client::builder()
        .no_proxy().timeout(Duration::from_secs(2)).build().unwrap();
    let verify = || {
        let challenge = Challenge::new(&remote.token).unwrap();
        let proof: Proof = serde_json::from_slice(&client.post(format!("{}{PATH}", remote.origin))
            .header("Content-Type", "application/json")
            .body(serde_json::to_vec(&challenge).unwrap())
            .send().unwrap().error_for_status().unwrap().bytes().unwrap()).unwrap();
        assert!(challenge.verifies(&remote.token, &proof));
    };
    verify();

    let backup = server.with_extension("old");
    fs::rename(&server, &backup).unwrap();
    fs::copy(built, &server).unwrap();
    fs::remove_file(backup).unwrap();
    launch();
    let reopened = links::background_remote_at(root).unwrap().unwrap();
    assert_eq!(reopened.origin, remote.origin);
    verify();

    resident::remove_desktop(root).unwrap();
    let addr: SocketAddr = remote.origin.strip_prefix("http://").unwrap().parse().unwrap();
    let deadline = Instant::now() + Duration::from_secs(6);
    while TcpStream::connect_timeout(&addr, Duration::from_millis(100)).is_ok() {
        assert!(Instant::now() < deadline, "background server still accepts connections");
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(links::background_remote_at(root).unwrap().is_none());
}
