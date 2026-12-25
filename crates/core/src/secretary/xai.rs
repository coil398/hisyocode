use serde_json::{json, Value};
use std::fs;

pub fn chat(
    system: &str,
    user: &str,
    model: &str,
) -> Result<String, String> {
    let tok = token_key().ok_or("XAI_API_KEY がありません")?;
    post(
        "https://api.x.ai/v1/chat/completions",
        &tok,
        if model.trim().is_empty() { "grok-4.5" } else { model.trim() },
        system,
        user,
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
    user: &str,
) -> Result<String, String> {
    let body = json!({
        "model": model,
        "messages": [
            {"role": "system", "content": system},
            {"role": "user", "content": user},
        ],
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
