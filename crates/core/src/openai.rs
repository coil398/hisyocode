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
    images: &[crate::xai::ImagePart],
) -> Result<String, String> {
    let tok = token_key().ok_or("OPENAI_API_KEY がありません")?;
    crate::xai::post_ex(
        "https://api.openai.com/v1/chat/completions",
        &tok,
        if model.trim().is_empty() { "gpt-5.4" } else { model.trim() },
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
    std::env::var("OPENAI_API_KEY")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}
