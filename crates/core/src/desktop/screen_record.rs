//! 画面の一部を動画に録る。macOS は `screencapture`、Windows は `ffmpeg`（gdigrab）を使う。

use std::path::{Path, PathBuf};
use std::process::Child;
use std::time::Instant;

/// 添付の上限（10MB）に収めるための録画の長さ。
pub const MAX_SECONDS: u32 = 60;
#[cfg(any(target_os = "macos", windows, test))]
const MAX_BYTES: u64 = 9_000_000;

#[cfg(target_os = "macos")]
const TOOL: &str = "screencapture";
#[cfg(windows)]
const TOOL: &str = "ffmpeg";

/// 録る範囲。macOS はポイント、Windows は物理ピクセル。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Region {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

pub struct Recording {
    child: Child,
    path: PathBuf,
    started: Instant,
}

#[cfg(any(target_os = "macos", test))]
fn mac_args(region: Region, path: &Path) -> Vec<String> {
    vec![
        "-v".into(),
        "-V".into(),
        MAX_SECONDS.to_string(),
        "-R".into(),
        format!("{},{},{},{}", region.x.round(), region.y.round(), region.width.round(), region.height.round()),
        path.to_string_lossy().into_owned(),
    ]
}

/// yuv420p は幅と高さが偶数でないと書き出せない。
#[cfg(any(windows, test))]
fn ffmpeg_args(region: Region, path: &Path) -> Vec<String> {
    let even = |value: f64| ((value.max(2.) as i64) & !1).to_string();
    vec![
        "-y".into(),
        "-f".into(),
        "gdigrab".into(),
        "-framerate".into(),
        "15".into(),
        "-offset_x".into(),
        (region.x.round() as i64).to_string(),
        "-offset_y".into(),
        (region.y.round() as i64).to_string(),
        "-video_size".into(),
        format!("{}x{}", even(region.width), even(region.height)),
        "-i".into(),
        "desktop".into(),
        "-t".into(),
        MAX_SECONDS.to_string(),
        "-fs".into(),
        MAX_BYTES.to_string(),
        "-an".into(),
        "-c:v".into(),
        "libx264".into(),
        "-preset".into(),
        "ultrafast".into(),
        "-crf".into(),
        "30".into(),
        "-pix_fmt".into(),
        "yuv420p".into(),
        path.to_string_lossy().into_owned(),
    ]
}

#[cfg(any(target_os = "macos", windows))]
pub fn start(region: Region, dir: &Path, stamp: u128) -> Result<Recording, String> {
    use std::process::Stdio;

    if region.width < 2. || region.height < 2. {
        return Err("録画する範囲がありません".into());
    }
    std::fs::create_dir_all(dir).map_err(|error| error.to_string())?;
    #[cfg(target_os = "macos")]
    let (path, mut command) = {
        let path = dir.join(format!("recording-{stamp}.mov"));
        let mut command = crate::sys::cmd("screencapture");
        command.args(mac_args(region, &path));
        (path, command)
    };
    #[cfg(windows)]
    let (path, mut command) = {
        let path = dir.join(format!("recording-{stamp}.mp4"));
        let mut command = crate::sys::cmd("ffmpeg");
        command.args(ffmpeg_args(region, &path)).stderr(Stdio::null());
        (path, command)
    };
    let child = command.stdin(Stdio::piped()).stdout(Stdio::null()).spawn().map_err(|error| {
        if error.kind() == std::io::ErrorKind::NotFound {
            format!("{TOOL} が見つかりませんでした")
        } else {
            error.to_string()
        }
    })?;
    Ok(Recording { child, path, started: Instant::now() })
}

#[cfg(not(any(target_os = "macos", windows)))]
pub fn start(_: Region, _: &Path, _: u128) -> Result<Recording, String> {
    Err("この OS では録画できません".into())
}

impl Drop for Recording {
    /// 止めないまま手放した録画は打ち切り、ファイルを残さない。
    fn drop(&mut self) {
        if matches!(self.child.try_wait(), Ok(None)) {
            let _ = self.child.kill();
            let _ = self.child.wait();
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

impl Recording {
    pub fn elapsed_secs(&self) -> u64 {
        self.started.elapsed().as_secs()
    }

    /// 最長の長さに達するなどして、録画が終わっているか。
    pub fn exited(&mut self) -> bool {
        !matches!(self.child.try_wait(), Ok(None))
    }

    /// 録画を止めて動画のパスを返す。終わるまで待つ。
    pub fn stop(mut self) -> Result<PathBuf, String> {
        if matches!(self.child.try_wait(), Ok(None)) {
            if let Some(mut stdin) = self.child.stdin.take() {
                let _ = std::io::Write::write_all(&mut stdin, b"q\n");
            }
            // 書き出しの最中に割り込まないよう、止まるのを少し待つ。
            for _ in 0..10 {
                if !matches!(self.child.try_wait(), Ok(None)) {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
            #[cfg(unix)]
            if matches!(self.child.try_wait(), Ok(None)) {
                let _ = crate::sys::cmd("kill").args(["-INT", &self.child.id().to_string()]).status();
            }
        }
        let _ = self.child.wait();
        match std::fs::metadata(&self.path) {
            Ok(meta) if meta.len() > 0 => {}
            _ => {
                let _ = std::fs::remove_file(&self.path);
                return Err("録画できませんでした".into());
            }
        }
        #[cfg(target_os = "macos")]
        shrink(&self.path)?;
        Ok(std::mem::take(&mut self.path))
    }
}

/// macOS の録画は大きさの上限がないので、添付の上限に収まるまで解像度を落として書き直す。
#[cfg(target_os = "macos")]
fn shrink(path: &Path) -> Result<(), String> {
    let size = |path: &Path| std::fs::metadata(path).map_or(u64::MAX, |meta| meta.len());
    if size(path) <= MAX_BYTES {
        return Ok(());
    }
    let small = path.with_extension("small.mov");
    for preset in ["Preset1280x720", "Preset640x480", "PresetLowQuality"] {
        let _ = std::fs::remove_file(&small);
        let done = crate::sys::cmd("avconvert")
            .args(["--preset", preset, "--source"])
            .arg(path)
            .arg("--output")
            .arg(&small)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok_and(|status| status.success());
        if done && size(&small) <= MAX_BYTES {
            return std::fs::rename(&small, path).map_err(|error| error.to_string());
        }
    }
    let _ = std::fs::remove_file(&small);
    let _ = std::fs::remove_file(path);
    Err("録画が大きすぎました".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mac_region_is_rounded_points() {
        let args = mac_args(Region { x: 10.4, y: 20.6, width: 300., height: 200.2 }, Path::new("/tmp/a.mov"));
        assert_eq!(args, ["-v", "-V", "60", "-R", "10,21,300,200", "/tmp/a.mov"]);
    }

    #[test]
    fn ffmpeg_size_is_even_and_capped() {
        let args = ffmpeg_args(Region { x: 5., y: 6., width: 301., height: 201. }, Path::new("a.mp4"));
        let size = args.iter().position(|arg| arg == "-video_size").unwrap();
        assert_eq!(args[size + 1], "300x200");
        let limit = args.iter().position(|arg| arg == "-fs").unwrap();
        assert_eq!(args[limit + 1], "9000000");
    }
}
