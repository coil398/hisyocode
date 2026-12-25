//! Links that select a conversation or populate the new-thread composer.
use crate::{
    agent::location::{validate_distro, Location},
    threads::ThreadKey,
};

const MAX_URL_BYTES: usize = 16 * 1024;
const SCHEME: &str = "hisyocode";

#[derive(Debug, PartialEq, Eq)]
pub enum DeepLink {
    Thread(ThreadKey),
    NewDraft(Draft),
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Draft {
    pub cwd: Option<String>,
    pub provider: Option<String>,
    pub model: Option<String>,
    pub pr: Option<String>,
    pub prompt: Option<String>,
    pub location: Option<Location>,
    pub remote: Option<String>,
}

pub fn has_scheme(raw: &str) -> bool {
    raw.split_once("://")
        .is_some_and(|(scheme, _)| scheme.eq_ignore_ascii_case(SCHEME))
}

pub fn parse(raw: &str) -> Result<DeepLink, &'static str> {
    if raw.len() > MAX_URL_BYTES {
        return Err("リンクが長すぎて開けませんでした");
    }
    if raw.contains('#') {
        return Err("リンクの形式を読み取れませんでした");
    }
    let rest = raw
        .split_once("://")
        .filter(|_| has_scheme(raw))
        .ok_or("hisyocode:// のリンクを指定してください")?
        .1;
    let (path, query) = rest.split_once('?').unwrap_or((rest, ""));
    if let Some(key) = path.strip_prefix("thread/") {
        if key.contains('/') || !query.is_empty() {
            return Err("会話リンクの形式を読み取れませんでした");
        }
        return thread(decode(key, false, false)?);
    }
    let path = path.strip_suffix('/').unwrap_or(path);
    if !matches!(path, "open" | "draft" | "new") {
        return Err("この種類のリンクは開けませんでした");
    }

    let mut draft = Draft::default();
    let mut key = String::new();
    for pair in query.split('&').filter(|pair| !pair.is_empty()) {
        let (name, value) = pair.split_once('=').unwrap_or((pair, ""));
        let name = decode(name, true, false)?;
        let value = decode(
            value,
            true,
            matches!(path, "draft" | "new") && matches!(name.as_str(), "prompt" | "text"),
        )?;
        if path == "open" {
            if name == "thread" {
                key = value;
            }
            continue;
        }
        match name.as_str() {
            "cwd" | "repo" | "folder" => {
                if !absolute_cwd(&value) {
                    return Err(
                        "作業フォルダには、上の階層への移動を含まない絶対パスを指定してください",
                    );
                }
                draft.cwd = Some(value);
            }
            "provider" | "ai" => draft.provider = Some(value),
            "model" => draft.model = Some(value),
            "pr" => draft.pr = Some(pr_reference(value)?),
            "prompt" | "text" => draft.prompt = Some(value),
            "location" => {
                draft.location = Some(match value.as_str() {
                    "native" => Location::Native,
                    _ => {
                        let distro = value.strip_prefix("wsl:").filter(|name| validate_distro(name).is_ok())
                            .ok_or("実行場所は native か wsl:ディストリビューション名を指定してください")?;
                        Location::Wsl {
                            distro: distro.to_owned(),
                        }
                    }
                });
            }
            "remote" => draft.remote = Some(value),
            _ => {}
        }
    }
    if path == "open" {
        thread(key)
    } else {
        Ok(DeepLink::NewDraft(draft))
    }
}

fn thread(key: String) -> Result<DeepLink, &'static str> {
    if key.trim().is_empty() {
        return Err("会話が指定されていません");
    }
    Ok(DeepLink::Thread(ThreadKey(key)))
}

fn absolute_cwd(path: &str) -> bool {
    let windows = path.as_bytes().get(..3).is_some_and(|prefix| {
        prefix[0].is_ascii_alphabetic() && prefix[1] == b':' && matches!(prefix[2], b'/' | b'\\')
    });
    let parts = |c| c == '/' || c == '\\';
    let double_separator = path.as_bytes().get(..2).is_some_and(|prefix| {
        matches!(prefix[0], b'/' | b'\\') && matches!(prefix[1], b'/' | b'\\')
    });
    let wsl_unc = path.strip_prefix("\\\\").and_then(|tail| {
        let mut components = tail.split(parts);
        let server = components.next()?;
        let distro = components.next()?;
        let remainder: Vec<_> = components.collect();
        (server.eq_ignore_ascii_case("wsl.localhost") || server.eq_ignore_ascii_case("wsl$"))
            .then_some((distro, remainder))
    });
    let valid_wsl_unc = wsl_unc.is_some_and(|(distro, remainder)| {
        !distro.is_empty() && remainder.iter().any(|part| !part.is_empty())
    });
    (windows || (!double_separator && path.starts_with('/')) || valid_wsl_unc)
        && !path.split(parts).any(|part| {
            part == ".." || ((windows || valid_wsl_unc) && part.trim_end_matches(' ') == "..")
        })
}

fn pr_reference(value: String) -> Result<String, &'static str> {
    let number = value.strip_prefix('#').unwrap_or(&value);
    if !number.is_empty() && number.bytes().all(|b| b.is_ascii_digit()) {
        return Ok(format!("#{number}"));
    }
    if reqwest::Url::parse(&value)
        .is_ok_and(|url| matches!(url.scheme(), "http" | "https") && url.has_host())
    {
        return Ok(value);
    }
    Err("PR 番号か PR の URL を指定してください")
}

fn decode(raw: &str, query: bool, multiline: bool) -> Result<String, &'static str> {
    const INVALID: &str = "リンク内の文字を読み取れませんでした";
    let mut bytes = raw.bytes();
    let mut decoded = Vec::with_capacity(raw.len());
    while let Some(byte) = bytes.next() {
        decoded.push(match byte {
            b'%' => {
                let mut digit = || {
                    bytes
                        .next()
                        .and_then(|b| char::from(b).to_digit(16))
                        .ok_or(INVALID)
                };
                (digit()? * 16 + digit()?) as u8
            }
            b'+' if query => b' ',
            byte => byte,
        });
    }
    let text = String::from_utf8(decoded).map_err(|_| INVALID)?;
    let text = if multiline { text.replace("\r\n", "\n") } else { text };
    if text
        .chars()
        .any(|c| {
            (c.is_control() && !(multiline && matches!(c, '\n' | '\t')))
                || matches!(c as u32, 0x202A..=0x202E | 0x2066..=0x2069 | 0x200E | 0x200F | 0x061C | 0x200B..=0x200D | 0xFEFF | 0xE0000..=0xE007F)
        })
    {
        return Err(INVALID);
    }
    Ok(text)
}

pub fn thread_url(key: &ThreadKey) -> String {
    use std::fmt::Write as _;
    let mut url = String::from("hisyocode://thread/");
    for byte in key.0.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            url.push(char::from(byte));
        } else {
            let _ = write!(url, "%{byte:02X}");
        }
    }
    url
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deep_link_thread_round_trips() {
        for id in [
            "codex/abc",
            "@peer:h-1",
            "hermes:日本語/+?#%",
            "claude/id with space",
        ] {
            let key = ThreadKey(id.into());
            assert_eq!(parse(&thread_url(&key)), Ok(DeepLink::Thread(key)));
        }
        assert_eq!(
            thread_url(&ThreadKey("codex/abc".into())),
            "hisyocode://thread/codex%2Fabc"
        );
        assert_eq!(
            parse("HiSyOcOdE://open?thread=%40peer%3Ah-1"),
            Ok(DeepLink::Thread(ThreadKey("@peer:h-1".into())))
        );
    }

    #[test]
    fn deep_link_parses_draft_and_aliases() {
        assert_eq!(parse("hisyocode://draft?repo=C%3A%5Csrc&ai=codex&model=m&pr=%2342&text=a+b%0A%09c%2B&location=wsl%3AUbuntu&remote=PC"),
            Ok(DeepLink::NewDraft(Draft {
                cwd: Some("C:\\src".into()), provider: Some("codex".into()), model: Some("m".into()),
                pr: Some("#42".into()), prompt: Some("a b\n\tc+".into()),
                location: Some(Location::Wsl { distro: "Ubuntu".into() }), remote: Some("PC".into()),
            })));
        assert_eq!(
            parse("hisyocode://new"),
            Ok(DeepLink::NewDraft(Draft::default()))
        );
        assert_eq!(
            parse("hisyocode://new?prompt=one\n\ttwo"),
            Ok(DeepLink::NewDraft(Draft {
                prompt: Some("one\n\ttwo".into()),
                ..Draft::default()
            }))
        );
        assert!(parse("hisyocode://new?folder=%5C%5Cwsl.localhost%5CUbuntu%5Chome%5Cuser%5Crepo&pr=https%3A%2F%2Fexample.org%2Fpull%2F42&location=native").is_ok());
    }

    #[test]
    fn deep_link_accepts_wsl_unc_only_and_normalizes_prompt() {
        for path in [r"\\wsl.localhost\Ubuntu\home\user\repo", r"\\wsl$\Ubuntu\home\user\repo"] {
            let url = format!("hisyocode://new?cwd={}", path.replace('\\', "%5C"));
            assert!(parse(&url).is_ok(), "{url}");
        }
        for path in [r"\\attacker\share", "//attacker/share", "/\\attacker\\share", r"\/attacker/share"] {
            let encoded = path.replace('\\', "%5C").replace('/', "%2F");
            assert!(parse(&format!("hisyocode://new?cwd={encoded}")).is_err(), "{path}");
        }
        assert_eq!(parse("hisyocode://new/?prompt=a%0D%0Ab"), Ok(DeepLink::NewDraft(Draft {
            prompt: Some("a\nb".into()), ..Draft::default()
        })));
        assert!(parse("hisyocode://new/?prompt=ok").is_ok());
        assert!(parse("hisyocode://draft/?prompt=ok").is_ok());
        assert_eq!(parse("hisyocode://open/?thread=codex%2Fabc"), Ok(DeepLink::Thread(ThreadKey("codex/abc".into()))));
        for ch in ['\u{202e}', '\u{2066}', '\u{200e}', '\u{061c}', '\u{200b}', '\u{200d}', '\u{feff}', '\u{e0001}'] {
            let encoded = ch.to_string().as_bytes().iter().map(|byte| format!("%{byte:02X}")).collect::<String>();
            let url = format!("hisyocode://new?prompt={encoded}");
            assert!(parse(&url).is_err(), "{url}");
        }
    }

    #[test]
    fn deep_link_rejects_invalid_inputs() {
        for url in [
            "https://thread/codex%2Fx",
            "hisyocode://Thread/a",
            "hisyocode://unknown",
            "hisyocode://thread/",
            "hisyocode://open?thread=",
            "hisyocode://thread/a/b",
            "hisyocode://thread/%00",
            "hisyocode://thread/%F",
            "hisyocode://thread/%XZ",
            "hisyocode://thread/%FF",
            "hisyocode://open?thread=%0A",
            "hisyocode://new?cwd=",
            "hisyocode://new?cwd=relative",
            "hisyocode://new?cwd=C:relative",
            "hisyocode://new?cwd=/tmp/%2E%2E/x",
            "hisyocode://new?cwd=C:%5C..%20%5Cx",
            "hisyocode://new?cwd=%5C%5Cserver",
            "hisyocode://new?model=%7F",
            "hisyocode://new?prompt=%00",
            "hisyocode://new?prompt=%0D",
            "hisyocode://new?extra=%GG",
            "hisyocode://new?location=wsl:",
            "hisyocode://new?location=wsl:-Ubuntu",
            "hisyocode://new?cwd=%2F%2F%3F%2FC%3A%2Fx",
            "hisyocode://new?pr=foo",
        ] {
            assert!(parse(url).is_err(), "{url}");
        }
        let prefix = "hisyocode://new?prompt=";
        assert!(parse(&format!(
            "{prefix}{}",
            "a".repeat(MAX_URL_BYTES - prefix.len())
        ))
        .is_ok());
        assert!(parse(&format!("{prefix}{}", "a".repeat(MAX_URL_BYTES))).is_err());
    }
}
