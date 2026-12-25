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
        p("xai", "xAI", crate::secretary::xai::has_key(), "XAI_API_KEY"),
        p(
            "codex",
            "Codex",
            crate::secretary::openai::has_key() || has("codex"),
            "OPENAI_API_KEY か Codex CLI",
        ),
        p("claude", "Claude Code", has("claude"), "claude"),
        p("cursor", "Cursor", has("cursor-agent"), "cursor-agent"),
        p("opencode", "OpenCode Go", has("opencode"), "opencode"),
        p(
            "opencode-oauth",
            "OpenCode Go (OAuth)",
            has("opencode"),
            "opencode",
        ),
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

pub(crate) fn propose_work_split(
    id: &str,
    system: &str,
    input: &str,
    model: &str,
) -> Result<String, String> {
    let prompt = format!("{system}\n\n{input}");
    match id {
        "xai" => crate::secretary::xai::chat(system, input, model),
        "codex" => crate::secretary::openai::chat(system, input, model)
            .or_else(|_| cli("codex", model, &prompt)),
        _ => cli(cli_runtime(id)?, model, &prompt),
    }
}

fn cli_runtime(id: &str) -> Result<&str, String> {
    match id {
        "claude" | "codex" | "cursor" | "opencode" | "grok" => Ok(id),
        "opencode-oauth" => Ok("opencode"),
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

fn cli_args(bin: &str) -> Result<Vec<String>, String> {
    let base = match bin {
        "claude" => &["-p", "--output-format", "text"][..],
        "codex" => &["exec", "--skip-git-repo-check"][..],
        "grok" => &[][..],
        "cursor" => &["-p"][..],
        "opencode" => &["run"][..],
        _ => return Err("未対応のプロバイダーです".into()),
    };
    let planning = match bin {
        "claude" => &[
            "--tools",
            "",
            "--strict-mcp-config",
            "--mcp-config",
            r#"{"mcpServers":{}}"#,
            "--no-session-persistence",
            "--setting-sources",
            "",
            "--settings",
            r#"{"disableAllHooks":true}"#,
        ][..],
        "codex" => &[
            "--ignore-user-config",
            "--ephemeral",
            "--sandbox",
            "read-only",
            "-c",
            r#"approval_policy="never""#,
            "--disable",
            "shell_tool",
            "--disable",
            "unified_exec",
            "--disable",
            "hooks",
        ][..],
        "cursor" => &["--mode", "ask", "--sandbox", "enabled"][..],
        "opencode" => &["--agent", "hisyocode-proposal"][..],
        "grok" => &[
            "--tools",
            "read_file",
            "--disallowed-tools",
            "Agent",
            "--deny",
            "Read",
            "--deny",
            "MCPTool",
            "--max-turns",
            "1",
        ][..],
        _ => &[],
    };
    Ok(base
        .iter()
        .chain(planning)
        .map(|arg| (*arg).to_owned())
        .collect())
}

fn cli(bin: &str, model: &str, prompt: &str) -> Result<String, String> {
    let exe = if bin == "cursor" { "cursor-agent" } else { bin };
    if !has(exe) {
        return Err(format!("{exe} がありません"));
    }
    let mut args = cli_args(bin)?;
    let workspace = tempfile::tempdir().map_err(|error| error.to_string())?;
    match bin {
        "cursor" => {
            std::fs::create_dir(workspace.path().join(".cursor"))
                .map_err(|error| error.to_string())?;
            std::fs::write(workspace.path().join(".cursor/cli.json"),
                r#"{"permissions":{"allow":[],"deny":["Shell(**)","Write(**)","Mcp(*:*)","WebFetch(**)"]}}"#)
                .map_err(|error| error.to_string())?;
        }
        "opencode" => {
            let current = command(exe, vec!["--version".into()])
                .output()
                .map_err(|error| error.to_string())?;
            let version = String::from_utf8_lossy(&current.stdout);
            let major = version
                .trim()
                .split_whitespace()
                .last()
                .and_then(|value| value.trim_start_matches('v').split('.').next())
                .and_then(|value| value.parse::<u32>().ok())
                .ok_or("OpenCode のバージョンを確認できませんでした")?;
            let config = if major >= 2 {
                args.extend(["--standalone".into(), "--archived".into()]);
                r#"{"agents":{"hisyocode-proposal":{"mode":"primary","steps":1,"permissions":[{"action":"*","resource":"*","effect":"deny"}]}}}"#
            } else {
                r#"{"agent":{"hisyocode-proposal":{"mode":"primary","steps":1,"permission":{"*":"deny"}}}}"#
            };
            std::fs::write(workspace.path().join("opencode.json"), config)
                .map_err(|error| error.to_string())?;
        }
        _ => {}
    }
    if !model.trim().is_empty() {
        args.push("--model".into());
        args.push(model.into());
    }
    args.push(if bin == "grok" { "-p" } else { "--" }.into());
    args.push(prompt.into());
    let out = command(exe, args)
        .current_dir(workspace.path())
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

fn command(exe: &str, args: Vec<String>) -> std::process::Command {
    #[cfg(windows)]
    if let Some((path, mut prefix)) = crate::providers::provider_login::native_cli(exe) {
        prefix.extend(args);
        let mut command = crate::sys::cmd(path);
        command.args(prefix);
        return command;
    }
    let mut command = crate::sys::cmd(exe);
    command.args(args);
    command
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn secretary_work_split_uses_proposal_arguments_for_each_cli_runtime() {
        for (id, flag) in [
            ("cursor", "--mode"),
            ("opencode", "--agent"),
            ("opencode-oauth", "--agent"),
            ("claude", "--tools"),
            ("codex", "--sandbox"),
            ("grok", "--disallowed-tools"),
        ] {
            let runtime = cli_runtime(&resolve(id)).unwrap().to_owned();
            assert!(cli_args(&runtime).unwrap().iter().any(|arg| arg == flag), "{id}");
        }
    }

    #[test]
    fn claude_proposal_disables_user_settings_and_hooks() {
        let args = cli_args("claude").unwrap();
        assert!(args.windows(2).any(|pair| pair == ["--setting-sources", ""]));
        assert!(args
            .windows(2)
            .any(|pair| pair == ["--settings", r#"{"disableAllHooks":true}"#]));
    }

    #[test]
    fn oauth_ids_resolve_to_cli_routes() {
        assert_eq!(resolve("codex-oauth"), "codex");
        assert_eq!(resolve("  xai-oauth"), "grok");
        assert_eq!(resolve("codex"), "codex");
        assert_eq!(resolve("grok"), "grok");
    }
}
