//! ツールの引数検証、承認の分類、実行。

use std::fs;
use std::io::{BufRead, BufReader, Read};
use std::path::{Component, Path, PathBuf};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    mpsc::RecvTimeoutError,
};
use std::time::{Duration, Instant};

use regex::{Regex, RegexBuilder};
use serde::Deserialize;
use serde_json::{Value, json};
use walkdir::WalkDir;

use super::super::{
    ApprovalKind, FileToolAction, ITEM_TEXT_MAX_BYTES, ItemKind, approval_diff, bound,
    command_approval::{command_prefix, tokenize_simple_command},
    location::{self, CommandSpec, HostOs, Location},
    proc::{ChildProc, ProcLine},
};
use crate::session::PermissionMode;

const MAX_RESULTS: usize = 200;
const SEARCH_FILE_MAX_BYTES: u64 = 2 * 1024 * 1024;
const CHECK_INTERVAL: Duration = Duration::from_millis(25);

pub(super) fn definitions() -> Vec<Value> {
    let string = json!({"type": "string"});
    let count = json!({"type": "integer", "minimum": 1});
    let boolean = json!({"type": "boolean"});
    let tool = |name, description, properties, required: &[&str]| {
        json!({
            "type": "function",
            "function": { "name": name, "description": description, "parameters": {
                "type": "object", "properties": properties, "required": required
            }}
        })
    };
    vec![
        tool(
            "read_file",
            "Read numbered lines of a UTF-8 file",
            json!({"path": string, "offset": count, "limit": count}),
            &["path"],
        ),
        tool(
            "write_file",
            "Create or replace a UTF-8 file",
            json!({"path": string, "content": string}),
            &["path", "content"],
        ),
        tool(
            "edit_file",
            "Replace exact text in a UTF-8 file",
            json!({"path": string, "old_text": string, "new_text": string, "replace_all": boolean}),
            &["path", "old_text", "new_text"],
        ),
        tool(
            "run_shell",
            "Run a shell command in the session's environment",
            json!({"command": string, "cwd": string, "timeout_secs": count}),
            &["command"],
        ),
        tool(
            "search_text",
            "Search UTF-8 files with a regular expression",
            json!({"pattern": string, "path": string, "glob": string, "case_insensitive": boolean, "max_results": count}),
            &["pattern"],
        ),
    ]
}

#[derive(Deserialize)]
#[serde(tag = "tool", rename_all = "snake_case")]
enum Arguments {
    ReadFile {
        path: String,
        offset: Option<usize>,
        limit: Option<usize>,
    },
    WriteFile {
        path: String,
        content: String,
    },
    EditFile {
        path: String,
        old_text: String,
        new_text: String,
        #[serde(default)]
        replace_all: bool,
    },
    RunShell {
        command: String,
        cwd: Option<String>,
        timeout_secs: Option<u64>,
    },
    SearchText {
        pattern: String,
        path: Option<String>,
        glob: Option<String>,
        #[serde(default)]
        case_insensitive: bool,
        max_results: Option<usize>,
    },
}

pub(super) struct Workspace {
    cwd: PathBuf,
    roots: Vec<PathBuf>,
    location: Location,
}

pub(super) struct Tool {
    args: Arguments,
    host_path: PathBuf,
    display_path: PathBuf,
    inside: bool,
    automatic_command: Option<String>,
    shell_session_key: Option<String>,
}

pub(super) struct Output {
    pub text: String,
    pub exit_code: Option<i32>,
    pub failed: bool,
}

impl Workspace {
    pub fn new(cwd: PathBuf, additional: &[String], location: Location) -> Self {
        let mut workspace = Self {
            cwd,
            roots: Vec::new(),
            location,
        };
        workspace.roots = std::iter::once("")
            .chain(additional.iter().map(String::as_str))
            .filter_map(|path| workspace.resolve_path(path, HostOs::current()).ok()?.0.canonicalize().ok())
            .collect();
        workspace
    }

    fn resolve_path(&self, input: &str, host: HostOs) -> Result<(PathBuf, PathBuf), String> {
        match &self.location {
            Location::Native => {
                let path = self.cwd.join(input);
                Ok((path.clone(), path))
            }
            Location::Wsl { distro } => {
                let cwd = self.cwd.to_string_lossy();
                let display = if input.starts_with('/') || host == HostOs::Unix {
                    wsl_path(&cwd, input)
                } else {
                    let cwd = location::location_cwd(&cwd, &self.location, host)
                        .map_err(|error| error.to_string())?;
                    wsl_path(&cwd, input)
                };
                let path = if host == HostOs::Windows {
                    if display.contains('\\') {
                        return Err("WSL のパスは / で区切ってください".into());
                    }
                    let linux = location::location_cwd(&display, &self.location, host)
                        .map_err(|error| error.to_string())?;
                    location::windows_view(&linux, distro).map_err(|error| error.to_string())?
                } else {
                    display.clone()
                };
                Ok((PathBuf::from(path), PathBuf::from(display)))
            }
        }
    }

    fn inside(&self, path: &Path) -> bool {
        self.roots.iter().any(|root| path.starts_with(root))
    }

    pub fn prepare(&self, name: &str, arguments: &str) -> Result<Tool, String> {
        let mut json: Value =
            serde_json::from_str(arguments).map_err(|_| "ツールの引数の形式が正しくありません")?;
        json.as_object_mut()
            .ok_or("ツールの引数は JSON オブジェクトで指定してください")?
            .insert("tool".into(), json!(name));
        let args: Arguments =
            serde_json::from_value(json).map_err(|_| "ツール名または引数が正しくありません")?;
        let path = match &args {
            Arguments::ReadFile { path, .. }
            | Arguments::WriteFile { path, .. }
            | Arguments::EditFile { path, .. } => path.as_str(),
            Arguments::SearchText { path, .. } => path.as_deref().unwrap_or_default(),
            Arguments::RunShell { cwd, .. } => cwd.as_deref().unwrap_or_default(),
        };
        let (path, display_path) = self.resolve_path(path, HostOs::current())?;
        let host_path = canonical_path(&path)
            .map_err(|error| format!("パスを確認できませんでした（{error}）"))?;
        let display_path = if self.location == Location::Native {
            host_path.clone()
        } else {
            display_path
        };
        let inside = self.inside(&host_path);
        let automatic_command = match &args {
            Arguments::RunShell { command, .. } if inside => self.read_only_command(command, &host_path),
            _ => None,
        };
        let shell_session_key = match &args {
            Arguments::RunShell { command, .. } => self.shell_session_key(command, &host_path),
            _ => None,
        };
        Ok(Tool {
            args,
            host_path,
            display_path,
            inside,
            automatic_command,
            shell_session_key,
        })
    }

    fn shell_session_key(&self, command: &str, cwd: &Path) -> Option<String> {
        // 文字列の展開や cmd.exe 固有の引用規則がある入力は都度確認する。
        if command.contains(['*', '?', '[', ']', '~', '^', '%', '!', '\\'])
            || command.chars().any(|ch| ch.is_whitespace() && !matches!(ch, ' ' | '\t'))
            || (cfg!(windows) && self.location == Location::Native && command.contains(['\'', '"']))
        {
            return None;
        }
        let args = tokenize_simple_command(command)?;
        let prefix = command_prefix(&args)?;
        if prefix.starts_with("git\0") && args.get(1).is_some_and(|arg| arg == "-C") {
            return None;
        }
        Some(format!("shell:{}\0{}\0{prefix}", cwd.to_str()?, args[0]))
    }

    fn read_only_command(&self, command: &str, cwd: &Path) -> Option<String> {
        // シェルに再解釈される展開、リダイレクト、コマンド連結を許可しない。
        if command.contains([
            ';', '&', '|', '<', '>', '`', '$', '\n', '\r', '*', '?', '[', ']', '~', '^', '%', '!',
            '\\', '#',
        ]) {
            return None;
        }
        let tokens = shlex::split(command)?;
        let (program, args) = tokens.split_first()?;
        if !command.trim_start().starts_with(program) {
            return None;
        }
        let args: Vec<_> = args.iter().map(String::as_str).collect();
        let path_is_inside = |arg: &str| {
            cwd.join(arg)
                .canonicalize()
                .is_ok_and(|path| self.inside(&path))
        };
        // cmd.exe は外部コマンドを作業フォルダからも探す。自動実行は組み込みに限る。
        if cfg!(windows) && self.location == Location::Native {
            if command.contains(['\'', '"', '(', ')']) {
                return None;
            }
            return match (program.as_str(), args.as_slice()) {
                ("pwd" | "cd", []) => Some("cd".into()),
                ("dir", []) => Some("dir".into()),
                ("dir" | "type", [path]) if path_is_inside(path) => Some(command.into()),
                _ => None,
            };
        }
        let mut safe_command = command.to_owned();
        match (program.as_str(), args.as_slice()) {
            ("pwd", []) => {}
            ("ls", args)
                if args.iter().all(|arg| {
                    matches!(*arg, "-a" | "-l" | "-la" | "-al" | "-h" | "-lh")
                        || (!arg.starts_with('-') && path_is_inside(arg))
                }) => {}
            ("cat" | "head" | "tail" | "wc" | "find", args)
                if !args.is_empty()
                    && args
                        .iter()
                        .all(|arg| !arg.starts_with('-') && path_is_inside(arg)) => {}
            ("find", []) => {}
            ("rg" | "grep", [pattern, paths @ ..])
                if !pattern.starts_with('-')
                    && paths
                        .iter()
                        .all(|path| !path.starts_with('-') && path_is_inside(path)) =>
            {
                if program == "rg" {
                    safe_command =
                        format!("rg --no-config{}", command.trim_start().strip_prefix("rg")?);
                } else if paths.is_empty() {
                    return None;
                }
            }
            ("git", [subcommand]) => {
                let options = match *subcommand {
                    "log" | "show" => {
                        "--no-show-signature --no-ext-diff --no-textconv --ignore-submodules=all"
                    }
                    "branch" => "--list",
                    _ => return None,
                };
                safe_command =
                    format!("git --no-pager -c core.fsmonitor=false {subcommand} {options}");
            }
            _ => return None,
        }
        Some(safe_command)
    }

    pub fn execute(
        &self,
        tool: &Tool,
        mode: &PermissionMode,
        interrupted: &AtomicBool,
        delta: impl FnMut(&str),
    ) -> Result<Output, String> {
        if interrupted.load(Ordering::Acquire) {
            return Err("ツールを中断しました".into());
        }
        let path = &tool.host_path;
        let text = match &tool.args {
            Arguments::ReadFile { offset, limit, .. } => {
                read_file(path, *offset, *limit, interrupted)?
            }
            Arguments::WriteFile { content, .. } => {
                write_file(path, content)?;
                format!("{} に書き込みました", tool.display_path.display())
            }
            Arguments::EditFile {
                old_text,
                new_text,
                replace_all,
                ..
            } => {
                let before = fs::read_to_string(regular_file(path)?).map_err(file_error)?;
                let matches = before.matches(old_text).count();
                if old_text.is_empty() || matches == 0 {
                    return Err("置換する文字列が見つかりませんでした".into());
                }
                if matches > 1 && !replace_all {
                    return Err(
                        "置換する文字列が複数あります。範囲を絞るか replace_all を指定してください"
                            .into(),
                    );
                }
                write_file(path, &before.replace(old_text, new_text))?;
                format!("{} の {matches} 箇所を更新しました", tool.display_path.display())
            }
            Arguments::RunShell {
                command,
                timeout_secs,
                ..
            } => {
                let command = if *mode == PermissionMode::Auto {
                    tool.automatic_command.as_deref().unwrap_or(command)
                } else {
                    command
                };
                return self.run_shell(
                    path,
                    command,
                    timeout_secs.unwrap_or(120).clamp(1, 600),
                    interrupted,
                    delta,
                );
            }
            Arguments::SearchText {
                pattern,
                glob,
                case_insensitive,
                max_results,
                ..
            } => {
                let regex = RegexBuilder::new(pattern)
                    .case_insensitive(*case_insensitive)
                    .build()
                    .map_err(|_| "検索する正規表現の形式が正しくありません")?;
                search_text(
                    path,
                    matches!(self.location, Location::Wsl { .. }),
                    &regex,
                    glob.as_deref(),
                    max_results.unwrap_or(50).clamp(1, MAX_RESULTS),
                    interrupted,
                )?
            }
        };
        Ok(Output {
            text,
            exit_code: None,
            failed: false,
        })
    }

    fn run_shell(
        &self,
        path: &Path,
        command: &str,
        timeout: u64,
        interrupted: &AtomicBool,
        mut delta: impl FnMut(&str),
    ) -> Result<Output, String> {
        let (program, args) = if cfg!(windows) && self.location == Location::Native {
            ("cmd.exe", vec!["/D".into(), "/C".into(), command.into()])
        } else {
            (
                "sh",
                vec!["-c".into(), format!("exec </dev/null 2>&1\n{command}")],
            )
        };
        #[cfg(windows)]
        let native_cwd;
        #[cfg(windows)]
        let path = if self.location == Location::Native {
            native_cwd = cmd_working_directory(path)?;
            native_cwd.as_path()
        } else {
            path
        };
        let path = path.to_string_lossy();
        let unc;
        let path = if matches!(self.location, Location::Wsl { .. }) {
            if let Some(rest) = path.strip_prefix(r"\\?\UNC\") {
                unc = format!(r"\\{rest}");
                &unc
            } else {
                path.strip_prefix(r"\\?\").unwrap_or(&path)
            }
        } else {
            &path
        };
        let cwd = location::location_cwd(path, &self.location, HostOs::current())
            .map_err(|error| error.to_string())?;
        let spec = location::build_launch(
            &self.location,
            &CommandSpec {
                program: program.into(),
                args,
                cwd: Some(cwd),
                env: Vec::new(),
            },
            HostOs::current(),
        )
        .map_err(|error| error.to_string())?;
        let proc = ChildProc::spawn(&spec).map_err(|error| error.to_string())?;
        let lines = proc
            .take_lines()
            .ok_or("コマンドの出力を取得できませんでした")?;
        let deadline = Instant::now() + Duration::from_secs(timeout);
        let mut text = String::new();
        let mut truncated = false;
        let exit_code = loop {
            if interrupted.load(Ordering::Acquire) || Instant::now() >= deadline {
                proc.stop(Duration::ZERO)
                    .map_err(|error| error.to_string())?;
                return Err(if interrupted.load(Ordering::Acquire) {
                    "コマンドを中断しました"
                } else {
                    "コマンドが制限時間を超えました"
                }
                .into());
            }
            match lines.recv_timeout(CHECK_INTERVAL) {
                Ok(ProcLine::Line(mut line)) => {
                    line.push('\n');
                    append_output(&mut text, &line, &mut truncated, &mut delta);
                }
                Ok(ProcLine::Oversize { .. }) => {
                    append_output(&mut text, "…[truncated]\n", &mut truncated, &mut delta)
                }
                Ok(ProcLine::Closed { code }) => break code,
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => {
                    return Err("コマンドの出力が途中で終了しました".into());
                }
            }
        };
        append_output(&mut text, &proc.stderr_tail(), &mut truncated, &mut delta);
        Ok(Output {
            text,
            exit_code,
            failed: exit_code != Some(0),
        })
    }
}

impl Tool {
    pub fn item(&self, raw_args: &str) -> (ItemKind, String) {
        let path = self.display_path.to_string_lossy().into_owned();
        let file = |action| {
            (
                ItemKind::FileTool {
                    action,
                    arguments: bound(raw_args, ITEM_TEXT_MAX_BYTES),
                },
                path.clone(),
            )
        };
        match &self.args {
            Arguments::ReadFile { .. } => file(FileToolAction::Read),
            Arguments::WriteFile { .. } => file(FileToolAction::Write),
            Arguments::EditFile { .. } => file(FileToolAction::Edit),
            Arguments::RunShell { command, .. } => (
                ItemKind::CommandIn {
                    cwd: self.display_path.clone(),
                },
                command.clone(),
            ),
            Arguments::SearchText { pattern, .. } => {
                (ItemKind::ToolCall, format!("search_text {pattern}"))
            }
        }
    }

    pub fn requires_approval(&self, mode: &PermissionMode) -> bool {
        use PermissionMode::*;
        if *mode == FullAccess {
            return false;
        }
        if !self.inside {
            return true;
        }
        match &self.args {
            Arguments::ReadFile { .. } | Arguments::SearchText { .. } => false,
            Arguments::WriteFile { .. } | Arguments::EditFile { .. } => {
                !matches!(mode, AutoEdits | Auto)
            }
            Arguments::RunShell { .. } => *mode != Auto || self.automatic_command.is_none(),
        }
    }

    pub fn approval(&self) -> (ApprovalKind, Option<String>, Option<String>) {
        let path = self.display_path.to_string_lossy().into_owned();
        let (kind, diff, key) = match &self.args {
            Arguments::RunShell { command, .. } => {
                return (
                    ApprovalKind::Command {
                        command: command.clone(),
                        cwd: path.clone(),
                    },
                    None,
                    self.shell_session_key.clone(),
                );
            }
            Arguments::WriteFile { content, .. } => (
                ApprovalKind::FileChange {
                    summary: "ファイルに書き込み".into(),
                    paths: vec![path.clone()],
                },
                approval_diff::from_tool_input("Write", &json!({"path": path, "content": content})),
                "edit".into(),
            ),
            Arguments::EditFile {
                old_text, new_text, ..
            } => (
                ApprovalKind::FileChange {
                    summary: "ファイルを編集".into(),
                    paths: vec![path.clone()],
                },
                approval_diff::from_tool_input(
                    "Edit",
                    &json!({"path": path, "old_string": old_text, "new_string": new_text}),
                ),
                "edit".into(),
            ),
            Arguments::ReadFile { .. } | Arguments::SearchText { .. } => (
                ApprovalKind::Permissions {
                    summary: format!("{path} を読み取り"),
                },
                None,
                "read".into(),
            ),
        };
        let key = if self.inside {
            key
        } else {
            format!("{key}:{}", self.host_path.display())
        };
        (kind, diff, Some(key))
    }
}

fn wsl_path(cwd: &str, input: &str) -> String {
    let mut parts = Vec::new();
    let base = if input.starts_with('/') { "" } else { cwd };
    for part in base.split('/').chain(input.split('/')) {
        match part {
            "" | "." => {}
            ".." => { parts.pop(); }
            part => parts.push(part),
        }
    }
    format!("/{}", parts.join("/"))
}

fn canonical_path(path: &Path) -> std::io::Result<PathBuf> {
    if let Component::ParentDir = path.components().next_back().unwrap_or(Component::CurDir) {
        let mut parent = canonical_path(path.parent().ok_or(std::io::ErrorKind::NotFound)?)?;
        parent.pop();
        return Ok(parent);
    }
    match path.canonicalize() {
        Ok(path) => Ok(path),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            if fs::symlink_metadata(path).is_ok() {
                return Err(error);
            }
            let parent = path.parent().ok_or(std::io::ErrorKind::NotFound)?;
            let name = path.file_name().ok_or(std::io::ErrorKind::NotFound)?;
            Ok(canonical_path(parent)?.join(name))
        }
        Err(error) => Err(error),
    }
}

fn file_error(error: std::io::Error) -> String {
    format!("ファイルを操作できませんでした（{error}）")
}

fn regular_file(path: &Path) -> Result<&Path, String> {
    if fs::metadata(path).map_err(file_error)?.is_file() {
        Ok(path)
    } else {
        Err("通常のファイルを指定してください".into())
    }
}

fn write_file(path: &Path, content: &str) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(file_error)?;
    }
    match fs::metadata(path) {
        Ok(metadata) if !metadata.is_file() => {
            return Err("通常のファイルを指定してください".into());
        }
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
            return Err(file_error(error));
        }
        _ => {}
    }
    fs::write(path, content).map_err(file_error)
}

fn read_file(
    path: &Path,
    offset: Option<usize>,
    limit: Option<usize>,
    interrupted: &AtomicBool,
) -> Result<String, String> {
    let start = offset.unwrap_or(1).max(1);
    let limit = limit.unwrap_or(200);
    let file = fs::File::open(regular_file(path)?).map_err(file_error)?;
    let mut reader = BufReader::new(file);
    for _ in 1..start {
        if interrupted.load(Ordering::Acquire) || reader.skip_until(b'\n').map_err(file_error)? == 0
        {
            return Ok(String::new());
        }
    }
    let mut text = String::new();
    let mut line = Vec::new();
    for number in start..start.saturating_add(limit) {
        if interrupted.load(Ordering::Acquire) {
            break;
        }
        line.clear();
        let cap = ITEM_TEXT_MAX_BYTES as u64;
        let bytes = reader
            .by_ref()
            .take(cap)
            .read_until(b'\n', &mut line)
            .map_err(file_error)?;
        if bytes == 0 {
            break;
        }
        let line = match std::str::from_utf8(&line) {
            Ok(line) => line,
            Err(error) if bytes as u64 == cap && error.error_len().is_none() => {
                std::str::from_utf8(&line[..error.valid_up_to()]).expect("valid UTF-8 prefix")
            }
            Err(_) => return Err("UTF-8 のテキストファイルを指定してください".into()),
        };
        text.push_str(&format!(
            "{number}: {}\n",
            line.trim_end_matches(['\r', '\n'])
        ));
        if text.len() >= ITEM_TEXT_MAX_BYTES {
            break;
        }
    }
    Ok(bound(&text, ITEM_TEXT_MAX_BYTES))
}

fn search_text(
    path: &Path,
    posix_display: bool,
    regex: &Regex,
    glob: Option<&str>,
    limit: usize,
    interrupted: &AtomicBool,
) -> Result<String, String> {
    fs::metadata(path).map_err(file_error)?;
    let glob = glob.map(path_glob).transpose()?;
    let mut output = String::new();
    let mut found = 0;
    let mut entries = WalkDir::new(path)
        .follow_root_links(false)
        .into_iter()
        .filter_entry(|entry| {
            !matches!(
                entry.file_name().to_str(),
                Some(".git" | "target" | "node_modules")
            )
        });
    while !interrupted.load(Ordering::Acquire) {
        let Some(entry) = entries.next() else { break };
        let Ok(entry) = entry else { continue };
        if !entry.file_type().is_file()
            || !entry
                .metadata()
                .is_ok_and(|meta| meta.len() <= SEARCH_FILE_MAX_BYTES)
        {
            continue;
        }
        let relative = entry.path().strip_prefix(path).unwrap_or(entry.path());
        let display = if relative.as_os_str().is_empty() {
            entry.file_name().to_string_lossy()
        } else {
            relative.to_string_lossy()
        };
        let display = if posix_display && cfg!(windows) {
            display.replace('\\', "/").into()
        } else {
            display
        };
        if glob
            .as_ref()
            .is_some_and(|glob| !glob.is_match(&display.replace('\\', "/")))
        {
            continue;
        }
        let Ok(text) = fs::read_to_string(entry.path()) else {
            continue;
        };
        if text.contains('\0') {
            continue;
        }
        for (index, line) in text
            .lines()
            .enumerate()
            .filter(|(_, line)| regex.is_match(line))
        {
            output.push_str(&format!("{display}:{}:{line}\n", index + 1));
            found += 1;
            if found == limit || output.len() >= ITEM_TEXT_MAX_BYTES {
                return Ok(bound(&output, ITEM_TEXT_MAX_BYTES));
            }
        }
    }
    Ok(output)
}

fn path_glob(pattern: &str) -> Result<Regex, String> {
    let pattern = pattern.trim_start_matches('/');
    let mut regex = if pattern.contains('/') {
        "^".to_owned()
    } else {
        "(?:^|/)".into()
    };
    let mut chars = pattern.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '*' if chars.next_if_eq(&'*').is_some() => {
                if chars.next_if_eq(&'/').is_some() {
                    regex.push_str("(?:.*/)?");
                } else {
                    regex.push_str(".*");
                }
            }
            '*' => regex.push_str("[^/]*"),
            '?' => regex.push_str("[^/]"),
            ch => regex.push_str(&regex::escape(ch.encode_utf8(&mut [0; 4]))),
        }
    }
    regex.push('$');
    Regex::new(&regex).map_err(|_| "検索する glob の形式が正しくありません".into())
}

fn append_output(
    text: &mut String,
    part: &str,
    truncated: &mut bool,
    delta: &mut impl FnMut(&str),
) {
    if !*truncated && !part.is_empty() {
        let part = bound(part, ITEM_TEXT_MAX_BYTES.saturating_sub(text.len()));
        *truncated = text.len() + part.len() >= ITEM_TEXT_MAX_BYTES
            || part.ends_with(super::super::BOUND_MARKER);
        text.push_str(&part);
        delta(&part);
    }
}

#[cfg(windows)]
fn cmd_working_directory(path: &Path) -> Result<PathBuf, String> {
    use std::path::{Component, Prefix};

    let unsupported = || "cmd.exe で使えるローカルドライブの作業フォルダが必要です".to_string();
    let Some(Component::Prefix(prefix)) = path.components().next() else {
        return Err(unsupported());
    };
    if !path.is_absolute() {
        return Err(unsupported());
    }
    let raw = path.to_str().ok_or_else(unsupported)?;
    let normal = match prefix.kind() {
        Prefix::Disk(_) => raw,
        Prefix::VerbatimDisk(_) => raw.strip_prefix(r"\\?\").ok_or_else(unsupported)?,
        _ => return Err(unsupported()),
    };
    let converted = Path::new(normal);
    // A verbatim path can name a different directory after Win32 normalization.
    // Never let cmd.exe silently switch to its fallback directory in that case.
    if normal.encode_utf16().count() >= 260
        || !matches!((converted.canonicalize(), path.canonicalize()), (Ok(a), Ok(b)) if a == b)
    {
        return Err(unsupported());
    }
    Ok(converted.to_path_buf())
}

#[cfg(test)]
mod tests {
    #[cfg(windows)]
    #[test]
    fn cmd_cwd_converts_only_equivalent_local_drive_paths() {
        use std::path::{Component, Path, Prefix};
        let home = tempfile::tempdir().unwrap();
        let approved = home.path().canonicalize().unwrap();
        let cwd = super::cmd_working_directory(&approved).unwrap();
        assert!(matches!(cwd.components().next(),
            Some(Component::Prefix(prefix)) if matches!(prefix.kind(), Prefix::Disk(_))));
        assert_eq!(cwd.canonicalize().unwrap(), approved);
        for unsupported in [r"\\?\UNC\server\share\folder", r"\\server\share\folder",
            r"\\?\Volume{00000000-0000-0000-0000-000000000000}\folder", r"C:relative"]
        {
            assert!(super::cmd_working_directory(Path::new(unsupported)).is_err());
        }
    }

    use super::*;

    #[test]
    fn shell_approval_is_scoped_to_cwd_and_reusable_prefix() {
        let home = tempfile::tempdir().unwrap();
        let cwd = home.path().join("work");
        fs::create_dir_all(cwd.join("sub")).unwrap();
        let workspace = Workspace::new(cwd, &[], Location::Native);
        let key = |command, cwd| {
            workspace
                .prepare("run_shell", &json!({"command": command, "cwd": cwd}).to_string())
                .unwrap()
                .approval()
                .2
        };
        let python = key("python3 a.py", ".");
        assert!(python.is_some());
        assert_eq!(python, key("python3 a.py --check", "."));
        assert_ne!(python, key("python3 b.py", "."));
        assert_eq!(key(r#"python3 -c "pass""#, "."), None);
        assert_eq!(key("bash -c true", "."), None);

        assert!(key("git status", ".").is_some());
        assert_eq!(key("git -c core.sshCommand=example status", "."), None);
        assert_eq!(key("git -C sub status", "."), None);
        assert_eq!(key("rm tmp.txt", "."), None);
        assert_eq!(key("rm -rf *", "."), None);

        let cargo = key("cargo check", ".");
        assert!(cargo.is_some());
        assert_eq!(cargo, key("cargo check -p app", "."));
        assert_ne!(cargo, key("cargo check", "sub"));
        assert_ne!(cargo, key("cargo test", "."));
        assert_ne!(cargo, key("./cargo check", "."));
    }

    #[test]
    fn wsl_paths_resolve_with_posix_rules_on_both_hosts() {
        for (host, cwd) in [
            (HostOs::Unix, "/home/test/project"),
            (HostOs::Windows, r"\\wsl.localhost\Ubuntu\home\test\project"),
        ] {
            let workspace = Workspace {
                cwd: cwd.into(),
                roots: Vec::new(),
                location: Location::Wsl { distro: "Ubuntu".into() },
            };
            for (input, expected) in [
                ("src/./file.rs", "/home/test/project/src/file.rs"),
                ("/var/tmp//./notes", "/var/tmp/notes"),
                ("../shared/notes", "/home/test/shared/notes"),
                ("/../../file", "/file"),
            ] {
                let (actual, display) = workspace.resolve_path(input, host).unwrap();
                assert_eq!(display.to_str(), Some(expected));
                let expected_host = if host == HostOs::Windows {
                    format!(r"\\wsl.localhost\Ubuntu{}", expected.replace('/', "\\"))
                } else {
                    expected.to_owned()
                };
                assert_eq!(actual.to_str(), Some(expected_host.as_str()));
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn wsl_file_tools_use_display_path_in_item_approval_and_result() {
        let home = tempfile::tempdir().unwrap();
        let workspace = Workspace::new(
            home.path().to_owned(),
            &[],
            Location::Wsl { distro: "Ubuntu".into() },
        );
        let args = json!({"path": "sub/../notes.txt", "content": "test"}).to_string();
        let tool = workspace.prepare("write_file", &args).unwrap();
        let expected = home.path().join("notes.txt");
        let display = expected.to_str().unwrap();
        assert_eq!(tool.item(&args).1, display);
        assert!(matches!(tool.approval().0, ApprovalKind::FileChange { paths, .. } if paths == [display]));
        let output = workspace
            .execute(&tool, &PermissionMode::Supervised, &AtomicBool::new(false), |_| {})
            .unwrap();
        assert_eq!(output.text, format!("{display} に書き込みました"));
        assert_eq!(fs::read_to_string(expected).unwrap(), "test");
    }

    #[test]
    fn authorization_uses_canonical_roots_for_missing_paths_and_symlinks() {
        let root = tempfile::tempdir().unwrap();
        let cwd = root.path().join("workspace");
        let extra = root.path().join("additional");
        let outside = root.path().join("outside");
        for path in [&cwd, &extra, &outside] {
            fs::create_dir(path).unwrap();
        }
        let workspace = Workspace::new(
            cwd.clone(),
            &[extra.to_string_lossy().into_owned()],
            Location::Native,
        );
        let write = |path: &Path| {
            workspace
                .prepare(
                    "write_file",
                    &json!({"path": path, "content": "test"}).to_string(),
                )
                .unwrap()
        };
        for path in [PathBuf::from("new/notes.txt"), extra.join("new/notes.txt")] {
            assert!(!write(&path).requires_approval(&PermissionMode::AutoEdits));
        }
        assert!(
            write(Path::new("../outside/new/notes.txt"))
                .requires_approval(&PermissionMode::AutoEdits)
        );
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&outside, cwd.join("escape")).unwrap();
            assert!(
                write(Path::new("escape/new/notes.txt"))
                    .requires_approval(&PermissionMode::AutoEdits)
            );
        }
    }

    #[test]
    fn shell_metacharacters_and_code_execution_require_approval() {
        let home = tempfile::tempdir().unwrap();
        let workspace = Workspace::new(home.path().to_owned(), &[], Location::Native);
        for command in [
            "pwd; pwd",
            "pwd && pwd",
            "cat /etc/passwd",
            "echo $(pwd)",
            "find . -exec printf x",
            "git branch -D main",
            "cargo check",
            "cargo test",
        ] {
            let tool = workspace
                .prepare("run_shell", &json!({"command": command}).to_string())
                .unwrap();
            assert!(tool.requires_approval(&PermissionMode::Auto), "{command}");
            assert!(
                !tool.requires_approval(&PermissionMode::FullAccess),
                "{command}"
            );
        }
    }
}
