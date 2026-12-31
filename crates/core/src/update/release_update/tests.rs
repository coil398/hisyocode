use super::*;

#[test]
fn checksums_are_found_with_or_without_the_txt_extension() {
    let release = |name: &str| Release {
        tag_name: "v1.0.0".into(),
        html_url: String::new(),
        assets: vec![Asset { name: name.into(), browser_download_url: format!("https://example.com/{name}") }],
        draft: false,
        prerelease: false,
    };
    for name in SUMS {
        assert_eq!(release(name).sums_url().unwrap(), format!("https://example.com/{name}"));
    }
    assert!(release("other").sums_url().is_err());
}

#[test]
fn picks_the_newest_release_with_this_platforms_files() {
    let release = |tag: &str, names: &[&str], prerelease| Release {
        tag_name: tag.into(),
        html_url: String::new(),
        assets: names.iter().map(|name| Asset { name: (*name).into(), browser_download_url: String::new() }).collect(),
        draft: false,
        prerelease,
    };
    let all = [Platform::Windows.asset(), Platform::Linux.asset(), "SHA256SUMS"];
    let releases = vec![
        release("v0.9.12", &[Platform::MacOs.asset(), "SHA256SUMS"], true),
        release("v0.9.11", &[Platform::MacOs.asset(), "SHA256SUMS"], false),
        release("v0.9.10", &[Platform::MacOs.asset()], false),
        release("v0.9.9", &all, false),
    ];
    let stable = |asset| pick(releases.clone(), asset, Channel::Stable);
    assert_eq!(stable(Platform::MacOs.asset()).unwrap().version(), "0.9.11");
    assert_eq!(stable(Platform::Linux.asset()).unwrap().version(), "0.9.9");
    assert!(pick(releases[..3].to_vec(), Platform::Windows.asset(), Channel::Stable).is_none());
    assert_eq!(pick(releases.clone(), Platform::MacOs.asset(), Channel::Beta).unwrap().version(), "0.9.12");
    assert_eq!(pick(releases.clone(), Platform::Linux.asset(), Channel::Beta).unwrap().version(), "0.9.9");
}

#[test]
fn older_versions_are_detected() {
    assert!(is_older("0.9.58", "0.9.59"));
    assert!(!is_older("0.9.59", "0.9.59"));
    assert!(!is_older("0.10.0", "0.9.59"));
    assert!(!is_older("unknown", "0.9.59"));
}

#[test]
fn update_prefs_round_trip_and_default() {
    let home = tempfile::tempdir().unwrap();
    assert_eq!(load_prefs(home.path()), Prefs::default());
    let prefs = Prefs { channel: Channel::Beta, apply: Apply::Auto };
    save_prefs(home.path(), prefs).unwrap();
    assert_eq!(load_prefs(home.path()), prefs);
}

#[test]
fn package_manager_installs_are_recognized_by_path() {
    for (path, name) in [
        ("/opt/homebrew/Cellar/hisyocode/0.9.1/bin/hisyocode", "Homebrew"),
        ("/home/linuxbrew/.linuxbrew/Cellar/hisyocode/0.9.1/bin/hisyocode", "Homebrew"),
        ("/nix/store/abc-hisyocode/bin/hisyocode", "Nix"),
        ("C:\\Users\\a\\scoop\\apps\\hisyocode\\current\\hisyocode.exe", "Scoop"),
        ("/usr/bin/hisyocode", "パッケージマネージャー"),
    ] {
        assert_eq!(managed_by(Path::new(path)), Some(name), "{path}");
    }
    assert_eq!(managed_by(Path::new("/home/a/.local/bin/hisyocode")), None);
    assert_eq!(managed_by(Path::new("/opt/hisyocode/hisyocode")), None);
    assert_eq!(managed_by(Path::new("/usr/local/bin/hisyocode")), None);
    assert_eq!(managed_by(Path::new("/Applications/hisyocode.app/Contents/MacOS/hisyocode")), None);
}

#[test]
fn finds_the_app_bundle_from_its_executable() {
    assert_eq!(
        mac_bundle(Path::new("/Applications/hisyocode.app/Contents/MacOS/hisyocode")),
        Some(PathBuf::from("/Applications/hisyocode.app"))
    );
    assert_eq!(mac_bundle(Path::new("/repo/target/release/hisyocode")), None);
}

#[cfg(unix)]
#[test]
fn resolves_a_symlinked_executable_to_its_app_bundle() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    let macos = dir.join("x.app/Contents/MacOS");
    fs::create_dir_all(&macos).unwrap();
    fs::write(macos.join("hisyocode"), "").unwrap();
    fs::create_dir_all(dir.join("bin")).unwrap();
    let link = dir.join("bin/hisyocode");
    std::os::unix::fs::symlink(macos.join("hisyocode"), &link).unwrap();
    assert_eq!(mac_bundle(&link), None);
    let bundle = mac_bundle(&resolve(link)).unwrap();
    assert_eq!(bundle, fs::canonicalize(dir.join("x.app")).unwrap());
}

/// テスト用の署名要件。鍵がなくても仮署名に要件を明示して付けられる。
#[cfg(target_os = "macos")]
const SAME_SIGNER: &str = r#"identifier "com.hisyocode.app""#;
#[cfg(target_os = "macos")]
const OTHER_SIGNER: &str =
    r#"identifier "com.hisyocode.app" and certificate leaf = H"ce959d319471aa87a461162a0359709a734b5e9d""#;

#[cfg(target_os = "macos")]
fn write_bundle(bundle: &Path, body: &str, requirement: Option<&str>, helper: Option<&Path>) {
    use std::os::unix::fs::PermissionsExt;
    let macos = bundle.join("Contents/MacOS");
    fs::create_dir_all(&macos).unwrap();
    fs::write(
        bundle.join("Contents/Info.plist"),
        r#"<?xml version="1.0" encoding="UTF-8"?><plist version="1.0"><dict><key>CFBundleIdentifier</key><string>com.hisyocode.app</string><key>CFBundleExecutable</key><string>hisyocode</string></dict></plist>"#,
    ).unwrap();
    for name in Platform::MacOs.binaries() {
        let path = macos.join(name);
        fs::write(&path, if body.is_empty() { String::new() } else { format!("#!/bin/sh\n# {body}\n") }).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    }
    if body.is_empty() {
        return;
    }
    // 同梱の実行ファイルを先に署名し、要件は .app 本体にだけ付ける（--deep だと同梱物にも付いて検証に落ちる）。
    let server = macos.join(Platform::MacOs.binaries()[0]);
    if let Some(helper) = helper {
        fs::copy(helper, &server).unwrap();
    }
    assert!(crate::sys::cmd("/usr/bin/codesign").args(["--force", "--sign", "-"]).arg(&server).status().unwrap().success());
    let mut cmd = crate::sys::cmd("/usr/bin/codesign");
    cmd.args(["--force", "--sign", "-"]);
    if let Some(requirement) = requirement {
        cmd.arg(format!("-r=designated => {requirement}"));
    }
    let output = cmd.arg(bundle).output().unwrap();
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
}

#[cfg(target_os = "macos")]
fn executable(body: &str) -> Vec<u8> {
    format!("#!/bin/sh\n# {body}\n").into_bytes()
}

#[cfg(target_os = "macos")]
fn mac_fixture_signed(
    contents: &str,
    installed: Option<&str>,
    built: Option<&str>,
) -> (tempfile::TempDir, PathBuf, Vec<u8>, String) {
    mac_fixture_with_helper(contents, installed, built, None)
}

#[cfg(target_os = "macos")]
fn mac_fixture_with_helper(
    contents: &str,
    installed: Option<&str>,
    built: Option<&str>,
    helper: Option<&Path>,
) -> (tempfile::TempDir, PathBuf, Vec<u8>, String) {
    let root = tempfile::tempdir().unwrap();
    let install = root.path().join("Applications/hisyocode.app");
    write_bundle(&install, "old executable", installed, helper);
    let dist = root.path().join("dist/hisyocode.app");
    write_bundle(&dist, contents, built, None);
    let zip = root.path().join("dist").join(Platform::MacOs.asset());
    assert!(crate::sys::cmd("/usr/bin/ditto")
        .args(["-c", "-k", "--keepParent"]).arg(&dist).arg(&zip)
        .status().unwrap().success());
    let bytes = fs::read(zip).unwrap();
    let sums = format!("{:x}  {}\n", Sha256::digest(&bytes), Platform::MacOs.asset());
    (root, install.join("Contents/MacOS/hisyocode"), bytes, sums)
}

#[cfg(target_os = "macos")]
fn mac_fixture(contents: &str) -> (tempfile::TempDir, PathBuf, Vec<u8>, String) {
    mac_fixture_signed(contents, Some(SAME_SIGNER), Some(SAME_SIGNER))
}

#[cfg(target_os = "macos")]
#[test]
fn mac_update_replaces_the_bundle_and_restarts_the_same_path() {
    let (_root, exe, bytes, sums) = mac_fixture("new executable");
    let mut phases = Vec::new();
    let mut restarted = None;
    apply(Platform::MacOs, &exe, bytes, &sums, |phase| phases.push(phase), |path| {
        restarted = Some(path.to_owned());
        Ok(())
    }).unwrap();
    assert_eq!(restarted.as_deref(), Some(exe.as_path()));
    assert_eq!(phases, [Progress::Verifying, Progress::Extracting, Progress::Installing]);
    let bundle = mac_bundle(&exe).unwrap();
    for name in Platform::MacOs.binaries() {
        assert_eq!(fs::read(bundle.join("Contents/MacOS").join(name)).unwrap(), executable("new executable"));
    }
    // 入れ替えたあとも同じ場所に、同じ指定要件の署名が残る。
    assert_eq!(designated_requirement(&bundle).as_deref(), Some(SAME_SIGNER));
    assert!(backup_path(&bundle).is_dir());
    let leftovers = fs::read_dir(bundle.parent().unwrap()).unwrap()
        .filter_map(Result::ok)
        .filter(|entry| entry.file_name().to_string_lossy().starts_with(".hisyocode-update-"))
        .count();
    assert_eq!(leftovers, 0);
}

#[cfg(target_os = "macos")]
#[test]
#[ignore = "run after building the real hisyocode-server executable"]
fn mac_bundle_update_leaves_background_helper_running() {
    use std::io::Write as _;
    use std::os::unix::process::CommandExt as _;
    use std::process::{Child, Stdio};

    struct Helper(Child);
    impl Drop for Helper {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    // The test process cannot depend on hisyocode-server (it depends on this crate).
    // Prove the live link using the public identity protocol with a fresh nonce.
    fn verify_helper(route: &crate::text::links::Remote, home: &Path) {
        let script = r#"
import base64, hashlib, hmac, json, secrets, sys, urllib.request
route = json.load(sys.stdin)
key = hashlib.sha256(route['token'].encode()).hexdigest().encode()
nonce = secrets.token_urlsafe(32)
def tag(purpose):
    message = f'hisyocode/link-identity/v1/{purpose}/{nonce}'.encode()
    value = hmac.digest(key, message, 'sha256')
    return base64.urlsafe_b64encode(value).decode().rstrip('=')
data = json.dumps({'nonce': nonce, 'selector': tag('selector')}).encode()
request = urllib.request.Request(route['origin'] + '/link/identity', data=data,
                                 headers={'Content-Type': 'application/json'})
client = urllib.request.build_opener(urllib.request.ProxyHandler({}))
with client.open(request, timeout=2) as response:
    assert hmac.compare_digest(json.load(response)['tag'], tag('proof'))
"#;
        let mut check = crate::sys::cmd("/usr/bin/python3")
            .args(["-I", "-c", script]).env_clear().env("HOME", home)
            .stdin(Stdio::piped()).spawn().expect("start loopback identity check");
        let mut stdin = check.stdin.take().unwrap();
        let result = serde_json::to_writer(&mut stdin, &serde_json::json!({
            "origin": route.origin,
            "token": route.token,
        })).map_err(io::Error::other).and_then(|()| stdin.flush());
        drop(stdin);
        let status = check.wait().expect("wait for identity check");
        result.expect("write identity input over stdin");
        assert!(status.success(), "background helper did not prove its link identity");
    }

    let helper = std::env::var_os("HISYOCODE_TEST_SERVER").expect("set the built server path");
    let (root, exe, bytes, sums) = mac_fixture_with_helper(
        "new executable", Some(SAME_SIGNER), Some(SAME_SIGNER), Some(Path::new(&helper)),
    );
    let home = root.path().join("home");
    fs::create_dir(&home).unwrap();
    let server = exe.with_file_name("hisyocode-server");
    let mut child = Helper(crate::sys::cmd(&server)
        .arg("--desktop-background").env_clear().env("HOME", &home)
        .env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin").current_dir(&home)
        .process_group(0).stdin(Stdio::null()).stdout(Stdio::null())
        .spawn().expect("start the old bundle's real server"));
    let pid = child.0.id();
    let deadline = Instant::now() + Duration::from_secs(10);
    let route = loop {
        if let Some(route) = crate::text::links::background_remote_at(&home).unwrap() {
            break route;
        }
        assert!(child.0.try_wait().unwrap().is_none(), "old helper exited at startup");
        assert!(Instant::now() < deadline, "old helper did not publish its route");
        std::thread::sleep(Duration::from_millis(20));
    };
    let birth = crate::agent::process_start(pid).unwrap().expect("live helper");
    verify_helper(&route, &home);

    // Exercise the same verified bundle swap; inject only the GUI's final exec.
    apply(Platform::MacOs, &exe, bytes, &sums, |_| {}, |path| {
        assert_eq!(path, exe);
        Ok(())
    }).unwrap();
    assert_eq!(fs::read(&exe).unwrap(), executable("new executable"));
    assert_eq!(fs::read(&server).unwrap(), executable("new executable"));
    assert!(child.0.try_wait().unwrap().is_none(), "the old helper exited during the swap");
    assert_eq!(crate::agent::process_start(pid).unwrap().as_deref(), Some(birth.as_str()));
    let resumed = crate::text::links::background_remote_at(&home).unwrap().expect("same helper is discoverable");
    assert_eq!(resumed.origin, route.origin);
    verify_helper(&route, &home);
}

#[cfg(target_os = "macos")]
#[test]
fn mac_restart_spawns_a_new_process_before_exiting_the_worker() {
    const WORKER: &str = "HISYOCODE_TEST_MAC_RESTART_WORKER";
    const HELPER: &str = "HISYOCODE_TEST_MAC_RESTART_HELPER";

    if std::env::var_os(WORKER).is_some() {
        restart(Path::new(&std::env::var_os(HELPER).expect("helper path"))).unwrap();
        panic!("restart returned after spawning the replacement");
    }

    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let helper = dir.path().join("replacement");
    fs::write(&helper, "#!/bin/sh\nprintf '\\nreplacement-pid=%s\\n' \"$$\"\n").unwrap();
    fs::set_permissions(&helper, fs::Permissions::from_mode(0o755)).unwrap();

    let worker = crate::sys::cmd(std::env::current_exe().unwrap())
        .args(["--exact", "update::release_update::tests::mac_restart_spawns_a_new_process_before_exiting_the_worker"])
        .env(WORKER, "1")
        .env(HELPER, &helper)
        .stdout(std::process::Stdio::piped())
        .spawn()
        .expect("start isolated restart worker");
    let worker_pid = worker.id();
    let output = worker.wait_with_output().expect("wait for restart worker");
    assert!(output.status.success(), "restart worker failed: {}", output.status);
    let output = String::from_utf8_lossy(&output.stdout);
    let replacement_pid: u32 = output.lines()
        .find_map(|line| line.strip_prefix("replacement-pid="))
        .expect("replacement process reported its PID")
        .parse()
        .unwrap();
    assert_ne!(replacement_pid, worker_pid);
}

#[cfg(target_os = "macos")]
#[test]
fn mac_update_restores_the_old_bundle_when_restart_fails() {
    let (_root, exe, bytes, sums) = mac_fixture("new executable");
    let error = apply(Platform::MacOs, &exe, bytes, &sums, |_| {}, |_| Err(io::Error::other("no exec"))).unwrap_err();
    assert!(error.contains("no exec"), "{error}");
    assert_eq!(fs::read(&exe).unwrap(), executable("old executable"));
    assert!(!backup_path(&mac_bundle(&exe).unwrap()).exists());

    let (_root, exe, bytes, sums) = mac_fixture("");
    assert!(apply(Platform::MacOs, &exe, bytes, &sums, |_| {}, |_| Ok(())).is_err());
    assert_eq!(fs::read(&exe).unwrap(), executable("old executable"));
}

/// 専用鍵で署名した版から、仮署名や別の鍵の版へは黙って入れ替えない。
#[cfg(target_os = "macos")]
#[test]
fn mac_update_keeps_the_installed_bundle_when_the_signer_differs() {
    for built in [None, Some(SAME_SIGNER)] {
        let (_root, exe, bytes, sums) = mac_fixture_signed("new executable", Some(OTHER_SIGNER), built);
        let mut restarted = false;
        let error = apply(Platform::MacOs, &exe, bytes, &sums, |_| {}, |_| {
            restarted = true;
            Ok(())
        }).unwrap_err();
        assert!(error.contains("署名が今の版と違う"), "{error}");
        assert!(!restarted);
        let bundle = mac_bundle(&exe).unwrap();
        assert_eq!(fs::read(&exe).unwrap(), executable("old executable"));
        assert_eq!(designated_requirement(&bundle).as_deref(), Some(OTHER_SIGNER));
        assert!(!backup_path(&bundle).exists());
    }
}

/// 仮署名で入っている版は守る要件がないので、署名付きの版へ上げられる。
#[cfg(target_os = "macos")]
#[test]
fn mac_update_moves_an_adhoc_install_to_a_signed_release() {
    let (_root, exe, bytes, sums) = mac_fixture_signed("new executable", None, Some(SAME_SIGNER));
    let bundle = mac_bundle(&exe).unwrap();
    assert_eq!(designated_requirement(&bundle), None);
    apply(Platform::MacOs, &exe, bytes, &sums, |_| {}, |_| Ok(())).unwrap();
    assert_eq!(designated_requirement(&bundle).as_deref(), Some(SAME_SIGNER));
}

#[cfg(target_os = "macos")]
#[test]
fn mac_update_follows_a_symlinked_bundle_to_its_real_location() {
    let (root, exe, bytes, sums) = mac_fixture("new executable");
    let link = root.path().join("Link.app");
    std::os::unix::fs::symlink(mac_bundle(&exe).unwrap(), &link).unwrap();
    let link_exe = link.join("Contents/MacOS/hisyocode");
    apply(Platform::MacOs, &link_exe, bytes, &sums, |_| {}, |_| Ok(())).unwrap();
    assert!(fs::symlink_metadata(&link).unwrap().file_type().is_symlink());
    assert_eq!(fs::read(&exe).unwrap(), executable("new executable"));
}

#[test]
fn compares_release_versions() {
    assert!(newer("0.8.45", "v0.10.0").unwrap());
    assert!(!newer("0.8.45", "v0.8.45").unwrap());
    assert!(!newer("0.8.45", "v0.8.44").unwrap());
    assert!(!newer("1.0.0", "v1.0.0-rc.1").unwrap());
    assert!(newer("0.8.45", "latest").is_err());
}

#[test]
fn selects_the_platform_asset() {
    assert_eq!(Platform::Linux.asset(), "hisyocode-linux-x86_64.tar.gz");
    assert_eq!(Platform::Windows.asset(), "hisyocode-windows-x86_64.zip");
    assert_eq!(Platform::MacOs.asset(), "hisyocode-macos-arm64.zip");
    assert_eq!(Platform::MacOsIntel.asset(), "hisyocode-macos-x86_64.zip");
    assert_eq!(Platform::LinuxArm.asset(), "hisyocode-linux-arm64.tar.gz");
    assert_eq!(Platform::WindowsArm.asset(), "hisyocode-windows-arm64.zip");
}

#[test]
fn verifies_sha256_for_the_selected_asset() {
    let sums = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad  pkg.zip\n";
    assert!(verify(b"abc", sums, "pkg.zip").is_ok());
    assert!(verify(b"bad", sums, "pkg.zip").is_err());
    assert!(verify(b"abc", sums, "other.zip").is_err());
}

fn replacement(platform: Platform) {
    let install = tempfile::tempdir().unwrap();
    let staged = tempfile::tempdir_in(install.path()).unwrap();
    let [server, app] = platform.binaries();
    let exe = install.path().join(app);
    for name in [server, app] {
        fs::write(install.path().join(name), b"old executable").unwrap();
        fs::write(staged.path().join(name), b"new executable").unwrap();
    }
    let replace_then_fail = || {
        for name in [server, app] {
            let dest = install.path().join(name);
            assert_eq!(fs::read(&dest).unwrap(), b"new executable");
            assert_eq!(fs::read(backup_path(&dest)).unwrap(), b"old executable");
        }
        Err(io::Error::other("restart failed"))
    };
    assert!(replace(platform, &exe, staged.path(), replace_then_fail).is_err());
    for name in [server, app] {
        let dest = install.path().join(name);
        assert_eq!(fs::read(&dest).unwrap(), b"old executable");
        assert!(!backup_path(&dest).exists());
        fs::write(staged.path().join(name), b"new executable").unwrap();
    }
    replace(platform, &exe, staged.path(), || Ok(())).unwrap();
    for name in [server, app] {
        assert_eq!(
            fs::read(install.path().join(name)).unwrap(),
            b"new executable"
        );
    }
}

#[test]
fn windows_rename_and_rollback() {
    replacement(Platform::Windows);
}

#[test]
fn linux_replace_and_rollback() {
    replacement(Platform::Linux);
}

#[cfg(target_os = "linux")]
#[test]
fn linux_installs_a_local_fake_release() {
    use std::io::Write;
    let fixture = tempfile::tempdir().unwrap();
    let install = tempfile::tempdir().unwrap();
    let platform = Platform::Linux;
    let names = platform.binaries();
    let archive = async_std::task::block_on(async {
        let mut tar = zed_async_tar::Builder::new(Vec::new());
        for name in names {
            let contents = b"new executable";
            let mut header = zed_async_tar::Header::new_gnu();
            header.set_mode(0o755);
            header.set_size(contents.len() as u64);
            header.set_cksum();
            tar.append_data(&mut header, name, &contents[..])
                .await
                .unwrap();
        }
        let mut gzip =
            flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        gzip.write_all(&tar.into_inner().await.unwrap()).unwrap();
        gzip.finish().unwrap()
    });
    let sums_path = fixture.path().join("SHA256SUMS.txt");
    let asset_path = fixture.path().join(platform.asset());
    fs::write(
        &sums_path,
        format!("{:x}  {}", Sha256::digest(&archive), platform.asset()),
    )
    .unwrap();
    fs::write(&asset_path, archive).unwrap();
    for name in names {
        fs::write(install.path().join(name), b"old executable").unwrap();
    }
    let mut stages = Vec::new();
    apply(
        platform,
        &install.path().join(names[1]),
        fs::read(asset_path).unwrap(),
        &fs::read_to_string(sums_path).unwrap(),
        |stage| stages.push(stage),
        |_| Ok(()),
    )
    .unwrap();
    assert_eq!(
        stages,
        [
            Progress::Verifying,
            Progress::Extracting,
            Progress::Installing
        ]
    );
    for name in names {
        assert_eq!(
            fs::read(install.path().join(name)).unwrap(),
            b"new executable"
        );
    }
}
