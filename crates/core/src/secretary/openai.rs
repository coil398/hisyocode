pub fn chat(
    system: &str,
    user: &str,
    model: &str,
) -> Result<String, String> {
    let tok = token_key().ok_or("OPENAI_API_KEY がありません")?;
    crate::secretary::xai::post(
        "https://api.openai.com/v1/chat/completions",
        &tok,
        if model.trim().is_empty() { "gpt-5.4" } else { model.trim() },
        system,
        user,
    )
}

pub fn has_key() -> bool {
    token_key().is_some()
}

fn token_key() -> Option<String> {
    std::env::var("OPENAI_API_KEY")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}
