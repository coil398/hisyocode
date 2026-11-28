use serde::Serialize;

#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct Provider {
    pub id: String,
    pub label: String,
    pub ready: bool,
    pub hint: String,
}

pub fn list() -> Vec<Provider> {
    vec![
        p("auto", "自動", true, "入っている契約を使う"),
        p("grok", "Grok", has("grok"), "grok"),
        p("xai", "xAI", crate::xai::has_key(), "XAI_API_KEY"),
        p("codex", "Codex", crate::openai::has_key() || has("codex"), "OPENAI_API_KEY か Codex CLI"),
        p("claude", "Claude Code", has("claude"), "claude"),
        p("cursor", "Cursor", has("cursor-agent"), "cursor-agent"),
        p("opencode", "OpenCode Go", has("opencode"), "opencode"),
        p("opencode-oauth", "OpenCode Go (OAuth)", has("opencode"), "opencode"),
    ]
}

pub fn normalize_runtime_id(id: &str) -> &str {
    match id.trim() {
        "codex-oauth" => "codex",
        "xai-oauth" => "grok",
        other => other,
    }
}

pub fn resolve(pref: &str) -> String {
    let pref = normalize_runtime_id(pref);
    if !pref.is_empty() && pref != "auto" && pref != "pi" {
        return pref.into();
    }
    let all = list();
    for id in [
        "opencode-oauth",
        "xai",
        "codex",
        "claude",
        "cursor",
        "opencode",
        "grok",
    ] {
        if all.iter().any(|p| p.id == id && p.ready) {
            return id.into();
        }
    }
    String::new()
}

pub fn chat(
    pref: &str,
    system: &str,
    history: &[(String, String)],
    user: &str,
    model: &str,
    images: &[crate::xai::ImagePart],
) -> Result<String, String> {
    let id = resolve(pref);
    if id.is_empty() {
        return Err("契約がない。設定で選ぶ".into());
    }
    match id.as_str() {
        "xai" => crate::xai::chat_ex(system, history, user, model, images),
        "codex" => crate::openai::chat_ex(system, history, user, model, images)
            .or_else(|_| cli("codex", model, &format!("{system}\n\n{user}"))),
        "claude" => cli("claude", model, &format!("{system}\n\n{user}")),
        "cursor" => cli("cursor", model, &format!("{system}\n\n{user}")),
        "opencode" | "opencode-oauth" => cli("opencode", model, &format!("{system}\n\n{user}")),
        "grok" => cli("grok", model, &format!("{system}\n\n{user}")),
        other => Err(format!("{other} は未対応")),
    }
}

fn p(id: &str, label: &str, ready: bool, hint: &str) -> Provider {
    Provider {
        id: id.into(),
        label: label.into(),
        ready,
        hint: hint.into(),
    }
}

fn has(bin: &str) -> bool {
    crate::sys::has_bin(bin)
}

fn cli(bin: &str, model: &str, prompt: &str) -> Result<String, String> {
    let exe = match bin {
        "cursor" => "cursor-agent",
        other => other,
    };
    if !has(exe) {
        return Err(format!("{exe} がない"));
    }
    let mut s = match bin {
        "claude" => String::from("claude -p --output-format text"),
        "codex" => String::from("codex exec --skip-git-repo-check"),
        "grok" => String::from("grok -p"),
        "cursor" => String::from("cursor-agent -p"),
        "opencode" => String::from("opencode run"),
        _ => return Err("不明".into()),
    };
    if !model.trim().is_empty() {
        s.push_str(" --model ");
        s.push_str(&sh(model));
    }
    s.push(' ');
    s.push_str(&sh(prompt));
    let stdout = crate::sys::shell(&s, Some(&crate::secretary::home_dir()))?;
    if stdout.is_empty() {
        return Err(format!("{bin} が空"));
    }
    Ok(stdout)
}

fn sh(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn oauth_ids_resolve_to_cli_routes() {
        assert_eq!(resolve("codex-oauth"), "codex");
        assert_eq!(resolve("  xai-oauth"), "grok");
        assert_eq!(resolve("codex"), "codex");
        assert_eq!(resolve("grok"), "grok");
    }
}
