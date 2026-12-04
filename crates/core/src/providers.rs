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
        return Err("契約がありません。設定で選んでください".into());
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
        return Err(format!("{exe} がありません"));
    }
    let mut args: Vec<String> = match bin {
        "claude" => vec!["-p".into(), "--output-format".into(), "text".into()],
        "codex" => vec!["exec".into(), "--skip-git-repo-check".into()],
        "grok" | "cursor" => vec!["-p".into()],
        "opencode" => vec!["run".into()],
        _ => return Err("未対応のプロバイダーです".into()),
    };
    if !model.trim().is_empty() {
        args.push("--model".into());
        args.push(model.into());
    }
    args.push("--".into());
    args.push(prompt.into());
    #[cfg(windows)]
    let (program, full_args) =
        if let Some((path, mut prefix)) = crate::provider_login::native_cli(exe) {
            prefix.extend(args);
            (path.to_string_lossy().into_owned(), prefix)
        } else {
            (exe.into(), args)
        };
    #[cfg(not(windows))]
    let (program, full_args) = (exe.to_string(), args);
    let out = crate::sys::cmd(program)
        .args(full_args)
        .current_dir(crate::secretary::home_dir())
        .output()
        .map_err(|e| e.to_string())?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
        return Err(if err.is_empty() {
            format!("{bin} 失敗 ({})", out.status)
        } else {
            err
        });
    }
    let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if stdout.is_empty() {
        return Err(format!("{bin} から出力がありませんでした"));
    }
    Ok(stdout)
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
