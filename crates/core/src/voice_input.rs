//! 音声入力。ローカルの実行ファイルがあるときだけ起動する。外部モデルは直呼びしない。

use std::path::Path;

pub struct SttCmd {
    pub program: String,
}

pub fn command() -> Option<SttCmd> {
    let program = std::env::var("HISYOCODE_STT")
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
        .unwrap_or_default();
    if program.is_empty() {
        return None;
    }
    Some(SttCmd { program })
}

pub fn available(cmd: &SttCmd) -> bool {
    Path::new(&cmd.program).is_file() || which(&cmd.program)
}

pub fn missing_message() -> &'static str {
    "音声入力の実行ファイルがありません"
}

fn which(program: &str) -> bool {
    if program.contains('/') || program.contains('\\') {
        return Path::new(program).is_file();
    }
    let Ok(path) = std::env::var("PATH") else {
        return false;
    };
    path.split(':')
        .any(|dir| Path::new(dir).join(program).is_file())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_without_env_and_message_is_fixed() {
        // Ensure the official helper does not invent a remote endpoint.
        let _prev = std::env::var_os("HISYOCODE_STT");
        unsafe {
            std::env::remove_var("HISYOCODE_STT");
        }
        assert!(command().is_none());
        assert_eq!(missing_message(), "音声入力の実行ファイルがありません");
        if let Some(prev) = _prev {
            unsafe {
                std::env::set_var("HISYOCODE_STT", prev);
            }
        }
    }
}
