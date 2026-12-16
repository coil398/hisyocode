//! セッション内で再利用するコマンド承認の分類。

fn is_shell_meta(ch: char) -> bool {
    matches!(ch, ';' | '|' | '&' | '<' | '>' | '(' | ')' | '{' | '}' | '`' | '$' | '#')
}

/// 単一の単純コマンドのみをトークン化する。シェル制御構文・置換・展開の可能性がある場合は `None`。
pub(super) fn tokenize_simple_command(command: &str) -> Option<Vec<String>> {
    if command.chars().any(|ch| matches!(ch, '\n' | '\r' | '\0')) {
        return None;
    }
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Quote {
        None,
        Single,
        Double,
    }
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut has_token = false;
    let mut quote = Quote::None;
    let mut chars = command.chars();
    while let Some(ch) = chars.next() {
        match quote {
            Quote::None => {
                if ch.is_whitespace() {
                    if has_token {
                        tokens.push(std::mem::take(&mut current));
                        has_token = false;
                    }
                } else if ch == '\'' {
                    quote = Quote::Single;
                    has_token = true;
                } else if ch == '"' {
                    quote = Quote::Double;
                    has_token = true;
                } else if ch == '\\' {
                    let next = chars.next()?;
                    if is_shell_meta(next) {
                        return None;
                    }
                    current.push(next);
                    has_token = true;
                } else if is_shell_meta(ch) {
                    return None;
                } else {
                    current.push(ch);
                    has_token = true;
                }
            }
            Quote::Single => {
                if ch == '\'' {
                    quote = Quote::None;
                } else {
                    current.push(ch);
                }
            }
            Quote::Double => {
                if ch == '"' {
                    quote = Quote::None;
                } else if ch == '$' || ch == '`' {
                    return None;
                } else if ch == '\\' {
                    let next = chars.next()?;
                    match next {
                        '"' | '\\' => current.push(next),
                        '$' | '`' => return None,
                        _ => {
                            current.push('\\');
                            current.push(next);
                        }
                    }
                } else {
                    current.push(ch);
                }
            }
        }
    }
    if quote != Quote::None {
        return None;
    }
    if has_token {
        tokens.push(current);
    }
    if tokens.is_empty() || tokens[0].contains('=') {
        return None;
    }
    Some(tokens)
}

fn command_basename(program: &str) -> Option<String> {
    let base = program.rsplit(['/', '\\']).next()?.to_ascii_lowercase();
    let base = base.strip_suffix(".exe").unwrap_or(&base);
    (!base.is_empty()).then(|| base.to_owned())
}

fn is_script_interpreter(prog: &str) -> bool {
    matches!(
        prog,
        "python" | "python3" | "node" | "deno" | "bun" | "ruby" | "perl" | "php" | "sh" | "bash" | "zsh"
    ) || prog
        .strip_prefix("python3.")
        .is_some_and(|rest| !rest.is_empty() && rest.chars().all(|c| c.is_ascii_digit() || c == '.'))
}

fn is_safe_script_path(path: &str) -> bool {
    if path.is_empty() || path.starts_with('-') {
        return false;
    }
    if path.split(['/', '\\']).any(|seg| seg == "..") {
        return false;
    }
    if path.contains('/') || path.contains('\\') {
        return true;
    }
    let lower = path.to_ascii_lowercase();
    [
        ".py", ".pyw", ".js", ".mjs", ".cjs", ".ts", ".mts", ".cts", ".rb", ".pl", ".php", ".sh",
        ".bash", ".zsh",
    ]
    .iter()
    .any(|ext| lower.ends_with(ext))
}

fn is_safe_subcommand(arg: &str) -> bool {
    !arg.is_empty()
        && !arg.starts_with('-')
        && arg.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | ':'))
}

fn is_dangerous_git_arg(arg: &str) -> bool {
    if matches!(
        arg,
        "-f" | "--force"
            | "--force-with-lease"
            | "--force-if-includes"
            | "--hard"
            | "-D"
            | "--delete"
            | "--mirror"
            | "--prune"
            | "--exec"
            | "-x"
            | "-c"
            | "--config"
            | "--upload-pack"
            | "--receive-pack"
    ) {
        return true;
    }
    if [
        "--exec=",
        "--upload-pack=",
        "--receive-pack=",
        "--config=",
        "--force-with-lease=",
        "--force-if-includes=",
    ]
    .iter()
    .any(|prefix| arg.starts_with(prefix))
    {
        return true;
    }
    if arg.starts_with('+') {
        return true;
    }
    arg.starts_with('-')
        && !arg.starts_with("--")
        && arg.len() > 1
        && arg[1..].chars().any(|c| matches!(c, 'f' | 'D' | 'x' | 'c'))
}

/// セッション許可を引数変化に耐えるプレフィックス単位へ安全に一般化する。
pub(super) fn command_session_prefix(command: &str) -> Option<String> {
    command_prefix(&tokenize_simple_command(command)?)
}

pub(super) fn command_prefix(argv: &[String]) -> Option<String> {
    let prog = command_basename(&argv[0])?;

    if is_script_interpreter(&prog) && argv.len() >= 2 && is_safe_script_path(&argv[1]) {
        return Some(format!("{}\0{}", argv[0], argv[1]));
    }

    match prog.as_str() {
        "git" => {
            let mut sub_idx = 1;
            while sub_idx < argv.len() && argv[sub_idx] == "-C" {
                let dir = argv.get(sub_idx + 1)?;
                if dir.is_empty() || dir.starts_with('-') {
                    return None;
                }
                sub_idx += 2;
            }
            let sub = argv.get(sub_idx)?.as_str();
            if sub.starts_with('-') {
                return None;
            }
            if !matches!(
                sub,
                "status"
                    | "diff"
                    | "log"
                    | "show"
                    | "branch"
                    | "fetch"
                    | "pull"
                    | "push"
                    | "add"
                    | "commit"
                    | "switch"
                    | "checkout"
                    | "merge"
                    | "rebase"
                    | "stash"
                    | "worktree"
                    | "ls-remote"
                    | "rev-parse"
                    | "ls-files"
                    | "tag"
                    | "cherry-pick"
                    | "remote"
                    | "submodule"
            ) {
                return None;
            }
            if argv[sub_idx + 1..].iter().any(|arg| is_dangerous_git_arg(arg)) {
                return None;
            }
            Some(format!("git\0{sub}"))
        }
        "cargo" => {
            let sub = argv.get(1)?.as_str();
            matches!(
                sub,
                "check"
                    | "test"
                    | "build"
                    | "clippy"
                    | "fmt"
                    | "doc"
                    | "bench"
                    | "tree"
                    | "metadata"
                    | "fetch"
                    | "nextest"
            )
            .then(|| format!("cargo\0{sub}"))
        }
        "go" => {
            let sub = argv.get(1)?.as_str();
            matches!(sub, "test" | "build" | "vet" | "fmt" | "list" | "doc" | "env" | "version")
                .then(|| format!("go\0{sub}"))
        }
        "npm" | "pnpm" | "yarn" | "bun" => {
            let sub = argv.get(1)?.as_str();
            if matches!(
                sub,
                "test"
                    | "build"
                    | "lint"
                    | "check"
                    | "typecheck"
                    | "format"
                    | "install"
                    | "ci"
                    | "audit"
                    | "list"
                    | "ls"
            ) {
                return Some(format!("{prog}\0{sub}"));
            }
            if sub == "run" {
                let script = argv.get(2)?;
                if is_safe_subcommand(script) {
                    return Some(format!("{prog}\0run\0{script}"));
                }
            }
            None
        }
        "gh" => {
            let group = argv.get(1)?.as_str();
            let action = argv.get(2)?.as_str();
            (matches!(group, "pr" | "issue" | "run" | "workflow")
                && matches!(action, "view" | "list" | "status" | "diff" | "checks" | "watch"))
            .then(|| format!("gh\0{group}\0{action}"))
        }
        _ => None,
    }
}
