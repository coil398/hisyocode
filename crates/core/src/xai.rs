use serde_json::{json, Value};
use std::fs;

pub fn chat(
    system: &str,
    history: &[(String, String)],
    user: &str,
    model: &str,
) -> Result<String, String> {
    chat_ex(system, history, user, model, &[])
}

pub fn chat_ex(
    system: &str,
    history: &[(String, String)],
    user: &str,
    model: &str,
    images: &[ImagePart],
) -> Result<String, String> {
    let tok = token_key().ok_or("XAI_API_KEY がありません")?;
    post_ex(
        "https://api.x.ai/v1/chat/completions",
        &tok,
        if model.trim().is_empty() { "grok-4.5" } else { model.trim() },
        system,
        history,
        user,
        images,
    )
}

pub fn has_key() -> bool {
    token_key().is_some()
}

fn token_key() -> Option<String> {
    std::env::var("XAI_API_KEY")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

pub fn post(
    url: &str,
    tok: &str,
    model: &str,
    system: &str,
    history: &[(String, String)],
    user: &str,
) -> Result<String, String> {
    post_ex(url, tok, model, system, history, user, &[])
}

pub type ImagePart = (String, String);

pub fn parts_from_files(paths: &[String]) -> Vec<ImagePart> {
    let mut out = Vec::new();
    for p in paths {
        let Ok(bytes) = fs::read(p) else {
            continue;
        };
        if bytes.len() > 4_000_000 {
            continue;
        }
        let mime = if p.ends_with(".jpg") || p.ends_with(".jpeg") {
            "image/jpeg"
        } else if p.ends_with(".webp") {
            "image/webp"
        } else if p.ends_with(".gif") {
            "image/gif"
        } else {
            "image/png"
        };
        let b64 = crate::oauth::b64_bytes(&bytes);
        if b64.is_empty() {
            continue;
        }
        out.push((mime.into(), format!("data:{mime};base64,{b64}")));
    }
    out
}

pub fn post_ex(
    url: &str,
    tok: &str,
    model: &str,
    system: &str,
    history: &[(String, String)],
    user: &str,
    images: &[ImagePart],
) -> Result<String, String> {
    let mut messages = vec![json!({"role": "system", "content": system})];
    for (role, text) in history {
        let role = if role == "secretary" || role == "assistant" {
            "assistant"
        } else {
            "user"
        };
        messages.push(json!({"role": role, "content": text}));
    }
    if images.is_empty() {
        messages.push(json!({"role": "user", "content": user}));
    } else {
        let mut content = vec![json!({"type": "text", "text": user})];
        for (_, url) in images {
            content.push(json!({"type": "image_url", "image_url": {"url": url}}));
        }
        messages.push(json!({"role": "user", "content": content}));
    }
    let body = json!({
        "model": model,
        "messages": messages,
        "temperature": 0.6,
    });
    let dir = std::env::temp_dir();
    let path = dir.join(format!("hisyocode-llm-{}.json", std::process::id()));
    fs::write(&path, body.to_string()).map_err(|e| e.to_string())?;
    let out = crate::sys::cmd("curl")
        .args([
            "-sS",
            "--max-time",
            "90",
            "-X",
            "POST",
            url,
            "-H",
            &format!("Authorization: Bearer {tok}"),
            "-H",
            "Content-Type: application/json",
            "--data-binary",
            &format!("@{}", path.display()),
        ])
        .output()
        .map_err(|e| e.to_string());
    let _ = fs::remove_file(&path);
    let out = out?;
    let raw = String::from_utf8_lossy(&out.stdout).to_string();
    let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
    if !out.status.success() {
        return Err(if err.is_empty() { raw } else { err });
    }
    let v: Value = serde_json::from_str(&raw).map_err(|_| clip(&raw, 240))?;
    if let Some(msg) = v.pointer("/error/message").and_then(|x| x.as_str()) {
        return Err(msg.into());
    }
    v.pointer("/choices/0/message/content")
        .and_then(|x| x.as_str())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| clip(&raw, 240))
}

fn clip(s: &str, n: usize) -> String {
    let t = s.trim();
    if t.chars().count() <= n {
        return t.into();
    }
    t.chars().take(n).collect::<String>() + "…"
}
