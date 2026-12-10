//! scripts/sign-mac.sh と scripts/install-mac.sh が、macOS の許可を外す署名の入れ替えをしないことを確かめる。
//! 許可（アクセシビリティなど）は許可したときの署名の指定要件に結び付くので、
//! 仮署名へ黙って落ちたり、別の要件の .app で /Applications を置き換えたりすると許可が外れる。
#![cfg(target_os = "macos")]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output};

const SAME: &str = r#"identifier "com.hisyocode.app""#;
const OTHER: &str =
    r#"identifier "com.hisyocode.app" and certificate leaf = H"ce959d319471aa87a461162a0359709a734b5e9d""#;

fn script(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../scripts").join(name)
}

fn bundle(path: &Path, body: &str) {
    let macos = path.join("Contents/MacOS");
    fs::create_dir_all(&macos).unwrap();
    fs::write(
        path.join("Contents/Info.plist"),
        r#"<?xml version="1.0" encoding="UTF-8"?><plist version="1.0"><dict><key>CFBundleIdentifier</key><string>com.hisyocode.app</string><key>CFBundleExecutable</key><string>hisyocode</string></dict></plist>"#,
    )
    .unwrap();
    for name in ["hisyocode", "hisyocode-server"] {
        let file = macos.join(name);
        fs::write(&file, format!("#!/bin/sh\n# {body}\n")).unwrap();
        fs::set_permissions(&file, fs::Permissions::from_mode(0o755)).unwrap();
    }
}

/// 鍵なしで、指定要件だけ明示した仮署名を付ける。None なら cdhash だけの普通の仮署名。
fn sign(path: &Path, requirement: Option<&str>) {
    let server = path.join("Contents/MacOS/hisyocode-server");
    assert!(Command::new("/usr/bin/codesign").args(["--force", "--sign", "-"]).arg(server).status().unwrap().success());
    let mut cmd = Command::new("/usr/bin/codesign");
    cmd.args(["--force", "--sign", "-"]);
    if let Some(requirement) = requirement {
        cmd.arg(format!("-r=designated => {requirement}"));
    }
    let output = cmd.arg(path).output().unwrap();
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
}

fn designated(path: &Path) -> Option<String> {
    let output = Command::new("/usr/bin/codesign").args(["-d", "-r-"]).arg(path).output().unwrap();
    let text = String::from_utf8_lossy(&[output.stdout, output.stderr].concat()).into_owned();
    text.lines().find_map(|line| line.strip_prefix("designated => ")).map(str::to_owned)
}

fn body(path: &Path) -> String {
    fs::read_to_string(path.join("Contents/MacOS/hisyocode")).unwrap()
}

fn install(source: &Path, dest: &Path) -> Output {
    Command::new("bash")
        .arg(script("install-mac.sh"))
        .arg(source)
        .env("HISYOCODE_INSTALL_DEST", dest)
        .env("HISYOCODE_BIN_DIR", dest.parent().unwrap().parent().unwrap().join("bin"))
        .env_remove("HISYOCODE_ALLOW_ADHOC")
        .output()
        .unwrap()
}

struct KillOnDrop(Child);

impl Drop for KillOnDrop {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

#[test]
fn sign_script_does_not_fall_back_to_adhoc_without_a_key() {
    let home = tempfile::tempdir().unwrap();
    let app = home.path().join("hisyocode.app");
    bundle(&app, "new");
    let output = Command::new("bash")
        .arg(script("sign-mac.sh"))
        .arg(&app)
        .env("HOME", home.path())
        .env_remove("HISYOCODE_CODESIGN_IDENTITY")
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(stderr(&output).contains("署名鍵がありません"), "{}", stderr(&output));
    let signed = Command::new("/usr/bin/codesign").arg("-d").arg(&app).output().unwrap();
    assert!(!signed.status.success(), "鍵がないのに署名された");

    // 仮署名は明示したときだけ。
    let output = Command::new("bash")
        .arg(script("sign-mac.sh"))
        .arg(&app)
        .env("HOME", home.path())
        .env("HISYOCODE_CODESIGN_IDENTITY", "-")
        .output()
        .unwrap();
    assert!(output.status.success(), "{}", stderr(&output));
    assert!(stderr(&output).contains("仮署名しました"));
    assert_eq!(designated(&app), None);
}

#[test]
fn install_script_replaces_only_with_the_same_signer_at_the_same_path() {
    let root = tempfile::tempdir().unwrap();
    let dest = root.path().join("Applications/hisyocode.app");
    bundle(&dest, "old");
    sign(&dest, Some(SAME));

    let source = root.path().join("dist/hisyocode.app");
    bundle(&source, "new");
    sign(&source, Some(SAME));
    let output = install(&source, &dest);
    assert!(output.status.success(), "{}", stderr(&output));
    assert!(body(&dest).contains("new"));
    assert_eq!(designated(&dest).as_deref(), Some(SAME));
    assert!(stderr(&output).contains(&format!("dest={}", dest.display())));
    // 隣に置いた作業フォルダーも古い版も残さない。
    assert!(!root.path().join("Applications/hisyocode.app.old").exists());
    assert!(!root.path().join("Applications/.hisyocode-old").exists());
    let leftovers: Vec<_> = fs::read_dir(dest.parent().unwrap())
        .unwrap()
        .filter_map(Result::ok)
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .filter(|name| name.starts_with(".hisyocode-install-"))
        .collect();
    assert!(leftovers.is_empty(), "{leftovers:?}");
}

#[test]
fn install_script_keeps_running_old_app_until_a_later_install() {
    let root = tempfile::tempdir().unwrap();
    let dest = root.path().join("Applications/hisyocode.app");
    bundle(&dest, "old");
    fs::copy("/bin/sleep", dest.join("Contents/MacOS/hisyocode")).unwrap();
    sign(&dest, Some(SAME));

    let mut running = KillOnDrop(
        Command::new(dest.join("Contents/MacOS/hisyocode"))
            .arg("30")
            .spawn()
            .unwrap(),
    );

    let source = root.path().join("dist/hisyocode.app");
    bundle(&source, "new");
    sign(&source, Some(SAME));
    let output = install(&source, &dest);
    assert!(output.status.success(), "{}", stderr(&output));
    assert!(body(&dest).contains("new"));
    let parked = root.path().join("Applications/.hisyocode-old");
    let parked_apps: Vec<_> = fs::read_dir(&parked)
        .unwrap()
        .filter_map(Result::ok)
        .map(|entry| entry.path().join("hisyocode.app"))
        .filter(|path| path.is_dir())
        .collect();
    assert_eq!(parked_apps.len(), 1, "{parked_apps:?}");

    running.0.kill().unwrap();
    running.0.wait().unwrap();
    let next = root.path().join("dist-next/hisyocode.app");
    bundle(&next, "newer");
    sign(&next, Some(SAME));
    let output = install(&next, &dest);
    assert!(output.status.success(), "{}", stderr(&output));
    assert!(body(&dest).contains("newer"));
    assert!(!parked.exists());
}

#[test]
fn install_script_refuses_adhoc_or_other_signers() {
    let root = tempfile::tempdir().unwrap();
    let dest = root.path().join("Applications/hisyocode.app");
    bundle(&dest, "old");
    sign(&dest, Some(OTHER));

    for (name, requirement, message) in [
        ("adhoc", None, "仮署名の .app"),
        ("other", Some(SAME), "署名が違う"),
    ] {
        let source = root.path().join(name).join("hisyocode.app");
        bundle(&source, "new");
        sign(&source, requirement);
        let output = install(&source, &dest);
        assert!(!output.status.success(), "{name}");
        assert!(stderr(&output).contains(message), "{name}: {}", stderr(&output));
        assert!(body(&dest).contains("old"), "{name}");
        assert_eq!(designated(&dest).as_deref(), Some(OTHER), "{name}");
    }

    let unsigned = root.path().join("unsigned/hisyocode.app");
    bundle(&unsigned, "new");
    let output = install(&unsigned, &dest);
    assert!(!output.status.success());
    assert!(body(&dest).contains("old"));
}
