use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use regex::Regex;

use super::{Launch, Runner};
use crate::session::Timestamp;

const LITERAL_DOLLAR: char = '\u{e000}';

pub(super) fn launches(
    command: &str,
    cwd: Option<PathBuf>,
    home: &Path,
    at: Option<Timestamp>,
) -> Vec<Launch> {
    let mut launches = Vec::new();
    visit(
        command,
        Shell {
            cwd,
            vars: HashMap::new(),
            home,
        },
        at,
        &mut launches,
        0,
    );
    launches
}

#[derive(Clone)]
struct Shell<'a> {
    cwd: Option<PathBuf>,
    vars: HashMap<String, String>,
    home: &'a Path,
}

impl Shell<'_> {
    fn expand(&self, word: &str) -> Option<String> {
        if word.contains("$(") || word.contains('`') {
            return None;
        }
        static VAR: LazyLock<Regex> = LazyLock::new(|| {
            Regex::new(r"\$\{([a-zA-Z_][a-zA-Z_0-9]*)\}|\$([a-zA-Z_][a-zA-Z_0-9]*)").unwrap()
        });
        let mut expanded = String::new();
        let mut pos = 0;
        for capture in VAR.captures_iter(word) {
            let whole = capture.get(0)?;
            let name = capture.get(1).or_else(|| capture.get(2))?.as_str();
            let value = match name {
                "PWD" => self.cwd.as_ref()?.to_str()?,
                "HOME" => self.home.to_str()?,
                name => self.vars.get(name)?.as_str(),
            };
            expanded.push_str(&word[pos..whole.start()]);
            expanded.push_str(value);
            pos = whole.end();
        }
        expanded.push_str(&word[pos..]);
        let expanded = expanded.replace(LITERAL_DOLLAR, "$");
        if expanded == "~" {
            return self.home.to_str().map(str::to_owned);
        }
        if let Some(relative) = expanded.strip_prefix("~/") {
            return self.home.join(relative).into_os_string().into_string().ok();
        }
        Some(expanded)
    }

    fn path(&self, value: &str) -> Option<PathBuf> {
        let value = self.expand(value)?;
        let path = Path::new(&value);
        if path.is_absolute() || cfg!(windows) && value.starts_with('/') {
            Some(path.to_owned())
        } else {
            Some(self.cwd.as_ref()?.join(path))
        }
    }
}

fn visit(
    command: &str,
    mut shell: Shell<'_>,
    at: Option<Timestamp>,
    launches: &mut Vec<Launch>,
    depth: usize,
) {
    if depth > 8 {
        return;
    }
    let mut groups = Vec::new();
    for (part, separator) in segments(command) {
        if let Some(words) = shlex::split(&part) {
            if let Some((program, args)) = invocation(&words, &mut shell) {
                match program {
                    "cd" => shell.cwd = shell.path(args.first().map_or("~", String::as_str)),
                    "bash" | "sh" | "zsh" => {
                        if let Some(script) = args
                            .windows(2)
                            .find(|pair| matches!(pair[0].as_str(), "-c" | "-lc" | "-cl"))
                        {
                            visit(
                                &script[1].replace(LITERAL_DOLLAR, "$"),
                                shell.clone(),
                                at,
                                launches,
                                depth + 1,
                            );
                        }
                    }
                    _ => {
                        if let Some(launch) = launch(program, args, &shell, at) {
                            launches.push(launch);
                        }
                    }
                }
            }
        }
        match separator {
            '(' => groups.push(shell.clone()),
            ')' => {
                if let Some(previous) = groups.pop() {
                    shell = previous;
                }
            }
            _ => {}
        }
    }
}

/// Split shell lists without treating quoted prompts, substitutions or heredocs as commands.
fn segments(command: &str) -> Vec<(String, char)> {
    static HEREDOC: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r#"^<<(-?)[ \t]*['"]?([a-zA-Z0-9_]+)['"]?"#).unwrap());
    let mut parts = Vec::new();
    let mut word = String::new();
    let mut quote = None;
    let mut substitutions = Vec::new();
    let mut heredocs = Vec::new();
    let mut input = command.char_indices().peekable();
    while let Some((pos, ch)) = input.next() {
        if ch == '\\' && quote != Some('\'') {
            if let Some((_, next)) = input.next() {
                if next == '$' {
                    word.push(LITERAL_DOLLAR);
                } else if next != '\n' {
                    word.push(ch);
                    word.push(next);
                }
            }
        } else if Some(ch) == quote {
            quote = None;
            word.push(ch);
        } else if ch == '$'
            && quote != Some('\'')
            && input.next_if(|(_, next)| *next == '(').is_some()
        {
            substitutions.push(quote.take());
            word.push_str("$(");
        } else if quote.is_some() {
            word.push(if ch == '$' && quote == Some('\'') {
                LITERAL_DOLLAR
            } else {
                ch
            });
        } else if matches!(ch, '\'' | '"' | '`') {
            quote = Some(ch);
            word.push(ch);
        } else if !substitutions.is_empty() {
            if ch == '(' {
                substitutions.push(None);
            } else if ch == ')' {
                quote = substitutions.pop().flatten();
            }
            // Keep a substitution as one opaque word, even when it contains spaces.
            if ch.is_whitespace() {
                word.push('_');
            } else {
                word.push(ch);
            }
        } else if ch == '#' && word.chars().last().is_none_or(char::is_whitespace) {
            while input.peek().is_some_and(|(_, next)| *next != '\n') {
                input.next();
            }
        } else if ch == '<' && input.peek().is_some_and(|(_, next)| *next == '<') {
            if let Some(capture) = HEREDOC.captures(&command[pos..]) {
                let end = pos + capture.get(0).unwrap().end();
                heredocs.push((
                    &capture[1] == "-",
                    &command[pos + capture.get(2).unwrap().start()
                        ..pos + capture.get(2).unwrap().end()],
                ));
                while input.peek().is_some_and(|(offset, _)| *offset < end) {
                    input.next();
                }
            }
            word.push(' ');
        } else if matches!(ch, '\n' | ';' | '|' | '&' | '(' | ')') {
            parts.push((std::mem::take(&mut word), ch));
            if ch == '\n' {
                for (strip_tabs, delimiter) in heredocs.drain(..) {
                    while let Some((start, _)) = input.peek().copied() {
                        let line = command[start..].split('\n').next().unwrap();
                        let end = start + line.len();
                        while input.peek().is_some_and(|(offset, _)| *offset <= end) {
                            input.next();
                        }
                        let line = if strip_tabs {
                            line.trim_start_matches('\t')
                        } else {
                            line
                        };
                        if line == delimiter {
                            break;
                        }
                    }
                }
            }
        } else {
            word.push(ch);
        }
    }
    parts.push((word, '\n'));
    parts
}

fn basename(program: &str) -> &str {
    let name = program.rsplit(['/', '\\']).next().unwrap_or(program);
    name.strip_suffix(".exe").unwrap_or(name)
}

fn invocation<'a>(
    mut words: &'a [String],
    shell: &mut Shell<'_>,
) -> Option<(&'a str, &'a [String])> {
    // Leading assignments can be referenced by subsequent commands in the tool call.
    while let Some((word, rest)) = words.split_first() {
        words = rest;
        if let Some((name, value)) = word.split_once('=').filter(|(name, _)| {
            !name.is_empty()
                && name.chars().enumerate().all(|(i, c)| {
                    c == '_' || c.is_ascii_alphabetic() || i > 0 && c.is_ascii_digit()
                })
        }) {
            if let Some(value) = shell.expand(value) {
                shell.vars.insert(name.to_owned(), value);
            } else {
                shell.vars.remove(name);
            }
            continue;
        }
        match basename(word) {
            "exec" | "command" | "env" | "nohup" | "setsid" | "export" | "time" => {
                words = words
                    .iter()
                    .position(|word| !word.starts_with('-'))
                    .map_or(&[], |index| &words[index..]);
            }
            python if python == "python" || python.starts_with("python3") => {
                let (script, args) = words.split_first()?;
                let name = basename(script);
                return is_runner(name).then_some((name, args));
            }
            program => return Some((program, words)),
        }
    }
    None
}

fn is_runner(program: &str) -> bool {
    matches!(program, "codex-run.py" | "codex-app-run.py" | "agy-run.py")
}

pub(super) fn mentions_cli(command: &str) -> bool {
    [
        "codex", "claude", "cursor", "opencode", "agy", "grok", "devin",
    ]
    .iter()
    .any(|name| command.contains(name))
}

fn launch(
    program: &str,
    args: &[String],
    shell: &Shell<'_>,
    at: Option<Timestamp>,
) -> Option<Launch> {
    let flags: Vec<_> = args
        .iter()
        .map(String::as_str)
        .take_while(|argument| !matches!(*argument, "--" | "<" | ">" | ">>" | "2>" | "2>>"))
        .collect();
    if flags
        .iter()
        .any(|arg| matches!(*arg, "--help" | "-h" | "--version" | "-V"))
    {
        return None;
    }
    let runner = is_runner(program);
    let provider = match program {
        "codex-run.py" | "codex-app-run.py" => "codex",
        "codex"
            if flags
                .iter()
                .any(|arg| matches!(*arg, "exec" | "e" | "resume")) =>
        {
            "codex"
        }
        "claude"
            if flags
                .iter()
                .any(|arg| matches!(*arg, "-p" | "--print" | "-r" | "--resume")) =>
        {
            "claude"
        }
        "cursor-agent" => "cursor",
        "cursor" if flags.first() == Some(&"agent") => "cursor",
        "opencode" if flags.contains(&"run") => "opencode",
        "agy-run.py" => "agy",
        "agy" | "grok" | "devin" => program,
        _ => return None,
    };
    let cwd = match option(&flags, &["--cwd", "--cd", "-C", "--dir", "--workspace"]) {
        Some(value) => shell.path(value),
        None => shell.cwd.clone(),
    };
    let id = option(
        &flags,
        &[
            "--session",
            "--session-id",
            "--resume-session-id",
            "--resume",
            "-r",
            "-s",
        ],
    )
    .or_else(|| {
        flags
            .windows(2)
            .find(|pair| pair[0] == "resume")
            .map(|pair| pair[1])
    })
    .and_then(|id| shell.expand(id))
    .filter(|id| super::session_id(id));
    let runner = runner
        .then(|| {
            let run_id = shell.expand(option(&flags, &["--run-id"])?)?;
            if !super::session_id(&run_id) {
                return None;
            }
            let directory = shell.path(option(&flags, &["--work-dir"])?)?;
            Some(Runner {
                directory,
                run_id,
                provider: provider.to_owned(),
            })
        })
        .flatten();
    let model = option(&flags, &["--model", "-m"]).and_then(|model| shell.expand(model));
    Some(Launch {
        provider: provider.to_owned(),
        cwd,
        at,
        id,
        runner,
        model,
        output_ids: Vec::new(),
    })
}

fn option<'a>(args: &[&'a str], names: &[&str]) -> Option<&'a str> {
    args.iter().enumerate().find_map(|(index, arg)| {
        if let Some((name, value)) = arg.split_once('=') {
            return names.contains(&name).then_some(value);
        }
        names
            .contains(arg)
            .then(|| args.get(index + 1).copied())
            .flatten()
            .filter(|value| !value.starts_with('-'))
    })
}
