//! 文字起こしモデルの置き場と取得。

use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Size {
    Tiny,
    Base,
    Small,
}

impl Size {
    pub const ALL: [Size; 3] = [Size::Tiny, Size::Base, Size::Small];

    pub fn id(self) -> &'static str {
        match self {
            Self::Tiny => "tiny",
            Self::Base => "base",
            Self::Small => "small",
        }
    }

    pub fn from_id(id: &str) -> Self {
        Self::ALL.into_iter().find(|size| size.id() == id).unwrap_or(Self::Base)
    }

    pub fn dir(self, home: &Path) -> PathBuf {
        home.join(".hisyocode").join("voice").join(self.id())
    }

    pub fn installed(self, home: &Path) -> bool {
        FILES.iter().all(|file| self.dir(home).join(file).is_file())
    }
}

const FILES: [&str; 3] = ["config.json", "tokenizer.json", "model.safetensors"];

/// 取得の進み具合。`total` が 0 の間は大きさが未定。
#[derive(Default)]
pub struct Progress {
    pub done: AtomicU64,
    pub total: AtomicU64,
}

impl Progress {
    pub fn percent(&self) -> u32 {
        let total = self.total.load(Ordering::Relaxed);
        if total == 0 {
            return 0;
        }
        (self.done.load(Ordering::Relaxed) * 100 / total).min(100) as u32
    }
}

/// モデルを公式の配布元から取得する。途中のファイルは完了まで別名で持つ。
pub fn download(home: &Path, size: Size, progress: &Arc<Progress>) -> Result<(), String> {
    let dir = size.dir(home);
    fs::create_dir_all(&dir).map_err(|error| error.to_string())?;
    let client = reqwest::blocking::Client::builder()
        .connect_timeout(std::time::Duration::from_secs(15))
        .build()
        .map_err(|error| error.to_string())?;
    let urls: Vec<_> = FILES.iter()
        .map(|file| format!("https://huggingface.co/openai/whisper-{}/resolve/main/{file}", size.id()))
        .collect();
    let mut total = 0;
    for url in &urls {
        let response = client.head(url).send().and_then(|response| response.error_for_status())
            .map_err(|error| format!("取得先に接続できませんでした（{error}）"))?;
        total += response.content_length().unwrap_or(0);
    }
    progress.total.store(total, Ordering::Relaxed);
    progress.done.store(0, Ordering::Relaxed);
    for (file, url) in FILES.iter().zip(&urls) {
        let dest = dir.join(file);
        if dest.is_file() {
            progress.done.fetch_add(fs::metadata(&dest).map_or(0, |meta| meta.len()), Ordering::Relaxed);
            continue;
        }
        let mut response = client.get(url).send().and_then(|response| response.error_for_status())
            .map_err(|error| format!("取得できませんでした（{error}）"))?;
        let part = dir.join(format!("{file}.part"));
        let mut out = fs::File::create(&part).map_err(|error| error.to_string())?;
        let mut buffer = vec![0u8; 256 * 1024];
        loop {
            let read = response.read(&mut buffer).map_err(|error| format!("取得できませんでした（{error}）"))?;
            if read == 0 {
                break;
            }
            out.write_all(&buffer[..read]).map_err(|error| error.to_string())?;
            progress.done.fetch_add(read as u64, Ordering::Relaxed);
        }
        out.sync_all().map_err(|error| error.to_string())?;
        fs::rename(&part, &dest).map_err(|error| error.to_string())?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn size_ids_round_trip_and_default_to_base() {
        for size in Size::ALL {
            assert_eq!(Size::from_id(size.id()), size);
        }
        assert_eq!(Size::from_id("huge"), Size::Base);
        let home = std::env::temp_dir().join(format!("hisyocode-voice-model-{}", std::process::id()));
        assert!(!Size::Tiny.installed(&home));
    }
}
