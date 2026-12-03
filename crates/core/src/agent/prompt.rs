//! 所有プロセスへ送る本文と画像、スラッシュ操作の分解。
//! 各アダプタは公式の送り方にだけ変換する。

use std::path::{Path, PathBuf};

use super::AgentError;

pub const IMAGE_UNSUPPORTED: &str = "このプロバイダーは画像を受け取れません";

pub(crate) fn encode_image(path: &Path) -> Result<(&'static str, String), AgentError> {
    let mime = mime_of(path).ok_or_else(|| AgentError::Rejected {
        message: "画像の形式を確認".into(),
    })?;
    let data = std::fs::read(path).map_err(|err| AgentError::Io {
        message: err.to_string(),
    })?;
    if data.is_empty() {
        return Err(AgentError::Rejected { message: "画像を読み込めませんでした".into() });
    }
    Ok((mime, base64(&data)))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PromptPart {
    Text(String),
    LocalImage { path: PathBuf },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SlashOp {
    Goal { objective: String },
    Compact,
    /// 所有スレッドで新しいプロバイダセッションを始める。プロバイダへ `/clear` は送らない。
    Clear,
}

/// `/goal` と `/compact` は公式手順があるときだけ実行する。`/clear` は hisyocode が新しいセッションを始める。他の `/` は本文のまま。
pub fn parse_slash(text: &str) -> Option<SlashOp> {
    let text = text.trim();
    if text == "/compact" || text.starts_with("/compact ") {
        return Some(SlashOp::Compact);
    }
    if text == "/clear" || text.starts_with("/clear ") {
        return Some(SlashOp::Clear);
    }
    if let Some(rest) = text.strip_prefix("/goal") {
        if rest.is_empty() || rest.starts_with(char::is_whitespace) {
            return Some(SlashOp::Goal {
                objective: rest.trim().to_string(),
            });
        }
    }
    None
}

pub fn mime_of(path: &std::path::Path) -> Option<&'static str> {
    match path
        .extension()
        .and_then(|ext| ext.to_str())
        .map(|ext| ext.to_ascii_lowercase())
        .as_deref()
    {
        Some("png") => Some("image/png"),
        Some("jpg") | Some("jpeg") => Some("image/jpeg"),
        Some("gif") => Some("image/gif"),
        Some("webp") => Some("image/webp"),
        Some("bmp") => Some("image/bmp"),
        Some("tif" | "tiff") => Some("image/tiff"),
        Some("svg") => Some("image/svg+xml"),
        _ => None,
    }
}

pub fn base64(data: &[u8]) -> String {
    const TABLE: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    let mut i = 0;
    while i < data.len() {
        let b0 = data[i];
        let b1 = if i + 1 < data.len() { data[i + 1] } else { 0 };
        let b2 = if i + 2 < data.len() { data[i + 2] } else { 0 };
        out.push(TABLE[(b0 >> 2) as usize] as char);
        out.push(TABLE[(((b0 & 0x03) << 4) | (b1 >> 4)) as usize] as char);
        if i + 1 < data.len() {
            out.push(TABLE[(((b1 & 0x0f) << 2) | (b2 >> 6)) as usize] as char);
        } else {
            out.push('=');
        }
        if i + 2 < data.len() {
            out.push(TABLE[(b2 & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
        i += 3;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_slash_reads_goal_and_compact() {
        assert_eq!(parse_slash("/compact"), Some(SlashOp::Compact));
        assert_eq!(parse_slash("  /compact now"), Some(SlashOp::Compact));
        assert_eq!(parse_slash("/clear"), Some(SlashOp::Clear));
        assert!(parse_slash("/cleared").is_none());
        assert_eq!(
            parse_slash("/goal fix typo"),
            Some(SlashOp::Goal {
                objective: "fix typo".into()
            })
        );
        assert_eq!(
            parse_slash("/goal"),
            Some(SlashOp::Goal {
                objective: String::new()
            })
        );
        assert!(parse_slash("/goals").is_none());
        assert!(parse_slash("please /compact").is_none());
        assert!(parse_slash("hello").is_none());
    }

    #[test]
    fn base64_encodes_known_vector() {
        assert_eq!(base64(b"Man"), "TWFu");
        assert_eq!(base64(b"Ma"), "TWE=");
        assert_eq!(base64(b"M"), "TQ==");
    }
}
