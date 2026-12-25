//! Editing the provider's hook records without rewriting unrelated JSON or comments.

use std::{
    ops::Range,
    path::{Path, PathBuf},
};

use serde_json::{Value, json};

use crate::{
    agent::location::{self, Location},
    settings::config_edit::{Error, Snapshot, Target},
    session::session_hooks::{Filesystem, Provider, codex_command_key},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Scope {
    User,
    Project,
    Local,
}

pub fn supports_prompt(provider: Provider) -> bool {
    matches!(provider, Provider::Claude | Provider::Cursor)
}

#[derive(Clone, Debug)]
pub struct Source {
    pub provider: Provider,
    pub scope: Scope,
    pub target: Target,
}

pub fn sources(
    provider: Provider,
    filesystem: &Filesystem,
    location: &Location,
    cwd: Option<&Path>,
) -> Vec<Source> {
    let home = filesystem.home();
    let (user, project): (PathBuf, &[&str]) = match provider {
        Provider::Claude => (
            filesystem
                .config_override(provider)
                .unwrap_or_else(|| home.join(".claude"))
                .join("settings.json"),
            &[".claude/settings.json", ".claude/settings.local.json"],
        ),
        Provider::Codex => (
            filesystem
                .config_override(provider)
                .unwrap_or_else(|| home.join(".codex"))
                .join("hooks.json"),
            &[".codex/hooks.json"],
        ),
        Provider::Cursor => (home.join(".cursor/hooks.json"), &[".cursor/hooks.json"]),
        Provider::Antigravity => return Vec::new(),
    };
    let anchor = if user.starts_with(home) {
        home
    } else {
        user.ancestors()
            .skip(1)
            .find(|dir| dir.is_dir())
            .unwrap_or(home)
    };
    let mut out = vec![Source {
        provider,
        scope: Scope::User,
        target: Target::global(anchor, user.clone()),
    }];
    if let Some(cwd) = cwd.and_then(|path| filesystem.project(path, location)) {
        let root = if provider == Provider::Codex {
            crate::session::session_hooks::codex_hook_root(&cwd, &user)
        } else {
            crate::session::session_hooks::project_hook_root(&cwd)
        };
        let dirs: Vec<&Path> = match provider {
            Provider::Codex => cwd
                .ancestors()
                .take_while(|path| *path != root)
                .collect::<Vec<_>>()
                .into_iter()
                .chain(std::iter::once(root))
                .rev()
                .collect(),
            Provider::Cursor => crate::session::session_hooks::cursor_hook_folders(&cwd).collect(),
            _ => vec![&cwd],
        };
        for folder in dirs {
            out.extend(project.iter().enumerate().map(|(i, name)| Source {
                provider,
                scope: if i == 0 { Scope::Project } else { Scope::Local },
                target: Target::new(root, folder.join(name)),
            }));
        }
    }
    out
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Command,
    Prompt,
}

impl Kind {
    fn key(self) -> &'static str {
        match self {
            Self::Command => "command",
            Self::Prompt => "prompt",
        }
    }
}

const CLAUDE_PROMPT_EVENTS: &[&str] = &[
    "PermissionDenied",
    "PermissionRequest",
    "PostToolBatch",
    "PostToolUse",
    "PostToolUseFailure",
    "PreToolUse",
    "Stop",
    "SubagentStop",
    "TaskCompleted",
    "TaskCreated",
    "TeammateIdle",
    "UserPromptExpansion",
    "UserPromptSubmit",
];

pub fn event_examples(provider: Provider, kind: Kind) -> &'static str {
    match (provider, kind) {
        (Provider::Claude, Kind::Prompt) => "PreToolUse / PostToolUse / UserPromptSubmit / Stop",
        (Provider::Cursor, _) => "beforeShellExecution / beforeSubmitPrompt / stop",
        _ => "SessionStart / PreToolUse / PostToolUse / Stop",
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Form {
    pub event: String,
    pub matcher: String,
    pub kind: Kind,
    pub action: String,
    pub timeout: String,
}

#[derive(Clone, Debug)]
pub struct Entry {
    pub form: Form,
    action_key: &'static str,
    group: usize,
    handler: Option<usize>,
}

#[derive(Debug)]
pub struct Document {
    snapshot: Snapshot,
    provider: Provider,
    pub entries: Vec<Entry>,
}

impl Source {
    pub fn open(&self) -> Result<Document, Error> {
        self.open_for_platform(
            cfg!(windows) && location::unc_linux(&self.target.path().to_string_lossy()).is_none(),
        )
    }

    fn open_for_platform(&self, native_windows: bool) -> Result<Document, Error> {
        let snapshot = self.target.open()?;
        let text = snapshot.text().unwrap_or("{}");
        let root: Value = parse_jsonc(text).ok_or(Error::Format)?;
        if !root.is_object() || root.get("hooks").is_some_and(|hooks| !hooks.is_object()) {
            return Err(Error::Format);
        }
        let mut entries = Vec::new();
        for (event, groups) in root["hooks"].as_object().into_iter().flatten() {
            for (group, value) in groups.as_array().into_iter().flatten().enumerate() {
                let nested = value["hooks"].as_array();
                if nested.is_none() && self.provider != Provider::Cursor {
                    continue;
                }
                let handlers = nested.map_or(std::slice::from_ref(value), Vec::as_slice);
                for (handler, value) in handlers.iter().enumerate() {
                    let kind = match value["type"].as_str().unwrap_or("command") {
                        "command" => Kind::Command,
                        "prompt" if supports_prompt(self.provider) => Kind::Prompt,
                        _ => continue,
                    };
                    let action_key = if self.provider == Provider::Codex && kind == Kind::Command {
                        codex_command_key(value, native_windows)
                    } else {
                        kind.key()
                    };
                    let Some(action) = value[action_key].as_str() else {
                        continue;
                    };
                    let matcher = if nested.is_some() {
                        &groups[group]["matcher"]
                    } else {
                        &value["matcher"]
                    };
                    entries.push(Entry {
                        action_key,
                        group,
                        handler: nested.map(|_| handler),
                        form: Form {
                            event: event.clone(),
                            matcher: matcher.as_str().unwrap_or_default().to_owned(),
                            kind,
                            action: action.to_owned(),
                            timeout: value["timeout"]
                                .as_number()
                                .map_or_else(String::new, ToString::to_string),
                        },
                    });
                }
            }
        }
        Ok(Document {
            snapshot,
            provider: self.provider,
            entries,
        })
    }
}

impl Document {
    pub fn save(
        &self,
        home: &Path,
        index: Option<usize>,
        form: Option<&Form>,
    ) -> Result<(), Error> {
        self.snapshot.save(home, &self.updated(index, form)?)
    }

    fn updated(&self, index: Option<usize>, form: Option<&Form>) -> Result<String, Error> {
        let entry = index
            .map(|i| self.entries.get(i).ok_or(Error::Format))
            .transpose()?;
        let mut text = self.snapshot.text().unwrap_or("{}\n").to_owned();
        if let Some(entry) = entry {
            let event = [Key("hooks"), Key(&entry.form.event)];
            let group = [event[0], event[1], Index(entry.group)];
            let mut path = group.to_vec();
            if let Some(handler) = entry.handler {
                path.extend([Key("hooks"), Index(handler)]);
            }
            if let Some(form) = form {
                let timeout = self.validate(form)?;
                // Edit only handler fields. A changed event or group matcher moves this one handler.
                let mut handler = span(&text, &path)?.to_owned();
                let action_key = if entry.form.kind == form.kind {
                    entry.action_key
                } else {
                    property(&mut handler, &[], entry.action_key, None)?;
                    form.kind.key()
                };
                property(&mut handler, &[], "type", Some(&json!(form.kind.key())))?;
                property(
                    &mut handler,
                    &[],
                    action_key,
                    Some(&json!(form.action)),
                )?;
                property(&mut handler, &[], "timeout", timeout.as_ref())?;
                if entry.handler.is_none() {
                    property(
                        &mut handler,
                        &[],
                        "matcher",
                        optional_string(&form.matcher).as_ref(),
                    )?;
                }
                let group_count = entry
                    .handler
                    .map(|_| children_at(&text, &group, &[Key("hooks")]))
                    .transpose()?;
                if form.event.trim() == entry.form.event
                    && (entry.handler.is_none()
                        || form.matcher == entry.form.matcher
                        || group_count == Some(1))
                {
                    replace(&mut text, &path, &handler)?;
                    if entry.handler.is_some() && form.matcher != entry.form.matcher {
                        property(
                            &mut text,
                            &group,
                            "matcher",
                            optional_string(&form.matcher).as_ref(),
                        )?;
                    }
                } else {
                    let new_group = if group_count == Some(1) {
                        let mut raw_group = span(&text, &group)?.to_owned();
                        replace(&mut raw_group, &[Key("hooks"), Index(0)], &handler)?;
                        property(
                            &mut raw_group,
                            &[],
                            "matcher",
                            optional_string(&form.matcher).as_ref(),
                        )?;
                        remove(&mut text, &group, false)?;
                        Some(raw_group)
                    } else {
                        let raw_group = if entry.handler.is_some() {
                            let mut raw_group = span(&text, &group)?.to_owned();
                            replace(&mut raw_group, &[Key("hooks")], &format!("[{handler}]"))?;
                            property(
                                &mut raw_group,
                                &[],
                                "matcher",
                                optional_string(&form.matcher).as_ref(),
                            )?;
                            Some(raw_group)
                        } else {
                            None
                        };
                        remove(&mut text, &path, false)?;
                        raw_group
                    };
                    self.append(&mut text, form, &handler, new_group)?;
                }
            } else if entry.handler.is_some() {
                let sibling_count = children_at(&text, &group, &[Key("hooks")])?;
                if sibling_count == 1 {
                    let group_value: Value =
                        parse_jsonc(span(&text, &group)?).ok_or(Error::Format)?;
                    if group_value.as_object().is_some_and(|map| {
                        map.keys()
                            .all(|key| matches!(key.as_str(), "matcher" | "hooks"))
                    }) {
                        remove(&mut text, &group, true)?;
                    } else {
                        remove(&mut text, &path, true)?;
                    }
                } else {
                    remove(&mut text, &path, true)?;
                }
            } else {
                remove(&mut text, &path, true)?;
            }
        } else if let Some(form) = form {
            let timeout = self.validate(form)?;
            let mut handler = json!({"type": form.kind.key(), form.kind.key(): form.action});
            if let Some(timeout) = timeout {
                handler["timeout"] = timeout;
            }
            if self.provider == Provider::Cursor {
                if let Some(matcher) = optional_string(&form.matcher) {
                    handler["matcher"] = matcher;
                }
            }
            self.append(&mut text, form, &handler.to_string(), None)?;
        }
        Ok(text)
    }

    fn append(
        &self,
        text: &mut String,
        form: &Form,
        handler: &str,
        group: Option<String>,
    ) -> Result<(), Error> {
        if self.provider == Provider::Cursor && find(text, &[Key("version")])?.is_none() {
            property(text, &[], "version", Some(&json!(1)))?;
        }
        if find(text, &[Key("hooks")])?.is_none() {
            property(text, &[], "hooks", Some(&json!({})))?;
        }
        let event = form.event.trim();
        if find(text, &[Key("hooks"), Key(event)])?.is_none() {
            property(text, &[Key("hooks")], event, Some(&json!([])))?;
        }
        let raw = group.unwrap_or_else(|| {
            if self.provider == Provider::Cursor {
                handler.to_owned()
            } else if let Some(matcher) = optional_string(&form.matcher) {
                format!("{{\"matcher\": {matcher}, \"hooks\": [{handler}]}}")
            } else {
                format!("{{\"hooks\": [{handler}]}}")
            }
        });
        append(text, &[Key("hooks"), Key(event)], &raw, b'[')
    }

    fn validate(&self, form: &Form) -> Result<Option<Value>, Error> {
        let event = form.event.trim();
        if event.is_empty()
            || !event.bytes().all(|c| c.is_ascii_alphanumeric())
            || (form.kind == Kind::Prompt
                && (!supports_prompt(self.provider)
                    || (self.provider == Provider::Claude
                        && !CLAUDE_PROMPT_EVENTS.contains(&event))))
        {
            return Err(Error::Event);
        }
        if form.action.trim().is_empty() {
            return Err(Error::Action);
        }
        let timeout = form.timeout.trim();
        if timeout.is_empty() {
            return Ok(None);
        }
        timeout
            .parse::<serde_json::Number>()
            .ok()
            .filter(|number| {
                number.as_f64().is_some_and(|seconds| seconds > 0.)
                    && (self.provider != Provider::Codex || number.is_u64())
            })
            .map(|number| Some(Value::Number(number)))
            .ok_or(Error::Timeout)
    }
}

fn optional_string(text: &str) -> Option<Value> {
    (!text.is_empty()).then(|| json!(text))
}

// Mask trivia while keeping byte offsets in the source. The serde parser validates
// the resulting JSON before any offsets are used for edits.
pub(crate) fn parse_jsonc<T: serde::de::DeserializeOwned>(text: &str) -> Option<T> {
    if let Ok(value) = serde_json::from_str(text) {
        return Some(value);
    }
    let (clean, _) = mask(text);
    serde_json::from_slice(&clean).ok()
}

fn mask(text: &str) -> (Vec<u8>, Vec<Range<usize>>) {
    let mut clean = text.as_bytes().to_vec();
    let mut comments = Vec::new();
    let mut i = 0;
    while i < clean.len() {
        match clean[i] {
            b'"' => i = string_end(&clean, i),
            b'/' if matches!(clean.get(i + 1), Some(b'/' | b'*')) => {
                let start = i;
                if clean[i + 1] == b'/' {
                    i = clean[i..]
                        .iter()
                        .position(|&b| b == b'\n')
                        .map_or(clean.len(), |n| i + n);
                } else if let Some(end) = clean[i + 2..].windows(2).position(|pair| pair == b"*/") {
                    i += end + 4;
                } else {
                    break;
                }
                for byte in &mut clean[start..i] {
                    if !matches!(*byte, b'\r' | b'\n') {
                        *byte = b' ';
                    }
                }
                comments.push(start..i);
            }
            _ => i += 1,
        }
    }
    let mut i = 0;
    let mut previous = b'{';
    while i < clean.len() {
        let byte = clean[i];
        if byte == b'"' {
            i = string_end(&clean, i);
            previous = b'"';
            continue;
        }
        if byte == b',' && !matches!(previous, b'{' | b'[' | b',' | b':') {
            let next = skip_space(&clean, i + 1);
            if matches!(clean.get(next), Some(b'}' | b']')) {
                clean[i] = b' ';
            }
        }
        if !byte.is_ascii_whitespace() {
            previous = byte;
        }
        i += 1;
    }
    (clean, comments)
}

fn string_end(bytes: &[u8], start: usize) -> usize {
    let mut i = start + 1;
    while let Some(&byte) = bytes.get(i) {
        i += 1;
        match byte {
            b'"' => break,
            b'\\' => i += 1,
            _ => {}
        }
    }
    i.min(bytes.len())
}

fn skip_space(bytes: &[u8], mut i: usize) -> usize {
    while bytes.get(i).is_some_and(u8::is_ascii_whitespace) {
        i += 1;
    }
    i
}

fn value_end(bytes: &[u8], start: usize) -> usize {
    let mut i = start;
    let mut depth = 0;
    while let Some(&byte) = bytes.get(i) {
        match byte {
            b'"' => {
                i = string_end(bytes, i);
                if depth == 0 {
                    break;
                }
                continue;
            }
            b'{' | b'[' => depth += 1,
            b'}' | b']' if depth > 0 => {
                depth -= 1;
                if depth == 0 {
                    return i + 1;
                }
            }
            b',' | b'}' | b']' if depth == 0 => break,
            b if b.is_ascii_whitespace() && depth == 0 => break,
            _ => {}
        }
        i += 1;
    }
    i
}

#[derive(Clone, Copy)]
enum Part<'a> {
    Key(&'a str),
    Index(usize),
}
use Part::{Index, Key};

struct Member {
    key: Option<String>,
    start: usize,
    value: Range<usize>,
    comma: Option<usize>,
}

fn members(bytes: &[u8], container: &Range<usize>) -> Vec<Member> {
    if !matches!(bytes[container.start], b'{' | b'[') {
        return Vec::new();
    }
    let object = bytes[container.start] == b'{';
    let mut out = Vec::new();
    let mut start = skip_space(bytes, container.start + 1);
    while start < container.end - 1 {
        let (key, value_start) = if object {
            let end = string_end(bytes, start);
            (
                serde_json::from_slice(&bytes[start..end]).ok(),
                skip_space(bytes, skip_space(bytes, end) + 1),
            )
        } else {
            (None, start)
        };
        let end = value_end(bytes, value_start);
        let next = skip_space(bytes, end);
        let comma = (bytes[next] == b',').then_some(next);
        out.push(Member {
            key,
            start,
            value: value_start..end,
            comma,
        });
        start = skip_space(bytes, next + 1);
    }
    out
}

fn lookup(bytes: &[u8], path: &[Part<'_>]) -> Option<Range<usize>> {
    let start = skip_space(bytes, 0);
    let mut value = start..value_end(bytes, start);
    for part in path {
        let children = members(bytes, &value);
        value = match part {
            Key(key) => children
                .into_iter()
                .rfind(|member| member.key.as_deref() == Some(key)),
            Index(index) => children.into_iter().nth(*index),
        }?
        .value;
    }
    Some(value)
}

fn find(text: &str, path: &[Part<'_>]) -> Result<Option<Range<usize>>, Error> {
    let (bytes, _) = mask(text);
    serde_json::from_slice::<Value>(&bytes).map_err(|_| Error::Format)?;
    Ok(lookup(&bytes, path))
}

fn span<'a>(text: &'a str, path: &[Part<'_>]) -> Result<&'a str, Error> {
    Ok(&text[find(text, path)?.ok_or(Error::Format)?])
}

fn replace(text: &mut String, path: &[Part<'_>], content: &str) -> Result<(), Error> {
    let range = find(text, path)?.ok_or(Error::Format)?;
    text.replace_range(range, content);
    Ok(())
}

fn children_at(text: &str, path: &[Part<'_>], tail: &[Part<'_>]) -> Result<usize, Error> {
    let (bytes, _) = mask(text);
    let full_path = [path, tail].concat();
    let node = lookup(&bytes, &full_path).ok_or(Error::Format)?;
    Ok(members(&bytes, &node).len())
}

fn remove(text: &mut String, path: &[Part<'_>], keep_comments: bool) -> Result<(), Error> {
    let (last, parent) = path.split_last().ok_or(Error::Format)?;
    let (bytes, comments) = mask(text);
    let container = lookup(&bytes, parent).ok_or(Error::Format)?;
    let members = members(&bytes, &container);
    let index = match last {
        Key(key) => members.iter().rposition(|m| m.key.as_deref() == Some(key)),
        Index(index) => Some(*index),
    }
    .ok_or(Error::Format)?;
    let member = members.get(index).ok_or(Error::Format)?;
    let comma = member
        .comma
        .or_else(|| {
            // A masked trailing comma still needs removing when the only element is removed.
            let end = skip_space(&bytes, member.value.end);
            (member.value.end..end).find(|i| {
                text.as_bytes()[*i] == b',' && !comments.iter().any(|range| range.contains(i))
            })
        })
        .or_else(|| index.checked_sub(1).and_then(|i| members[i].comma));
    let range = member.start..member.value.end;
    let kept = if keep_comments {
        comments
            .into_iter()
            .filter(|comment| range.contains(&comment.start))
            .map(|comment| format!("{}\n", &text[comment]))
            .collect::<String>()
    } else {
        String::new()
    };
    if let Some(i) = comma.filter(|&i| i >= range.end) {
        text.remove(i);
    }
    text.replace_range(range.clone(), &kept);
    if let Some(i) = comma.filter(|&i| i < range.start) {
        text.remove(i);
    }
    Ok(())
}

fn append(text: &mut String, path: &[Part<'_>], raw: &str, kind: u8) -> Result<(), Error> {
    let (bytes, comments) = mask(text);
    let container = lookup(&bytes, path).ok_or(Error::Format)?;
    if bytes[container.start] != kind {
        return Err(Error::Format);
    }
    let members = members(&bytes, &container);
    let close = container.end - 1;
    let trailing = members.last().is_some_and(|last| {
        (last.value.end..close)
            .any(|i| text.as_bytes()[i] == b',' && !comments.iter().any(|range| range.contains(&i)))
    });
    let comma = if !members.is_empty() && !trailing {
        ","
    } else {
        ""
    };
    text.insert_str(close, &format!("{comma}\n{raw}\n"));
    Ok(())
}

fn property(
    text: &mut String,
    path: &[Part<'_>],
    key: &str,
    value: Option<&Value>,
) -> Result<(), Error> {
    let mut field = path.to_vec();
    field.push(Key(key));
    match (find(text, &field)?, value) {
        (Some(range), Some(value)) => text.replace_range(range, &value.to_string()),
        (Some(_), None) => remove(text, &field, true)?,
        (None, Some(value)) => append(text, path, &format!("{}: {value}", json!(key)), b'{')?,
        (None, None) => {}
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;
    use crate::session::session_hooks::Filesystems;

    fn form(kind: Kind, event: &str, action: &str) -> Form {
        Form {
            kind,
            event: event.into(),
            matcher: "Bash|Write".into(),
            action: action.into(),
            timeout: "30".into(),
        }
    }

    #[test]
    fn edits_and_removes_one_handler_without_rewriting_other_settings() {
        let home = tempfile::tempdir().unwrap();
        let project = home.path().join("repo");
        fs::create_dir_all(project.join(".claude")).unwrap();
        let filesystem = Filesystems::default()
            .resolve(home.path().into(), &Location::Native)
            .unwrap();
        let sources = sources(
            Provider::Claude,
            &filesystem,
            &Location::Native,
            Some(&project),
        );
        assert_eq!(
            sources.iter().map(|s| s.scope).collect::<Vec<_>>(),
            [Scope::User, Scope::Project, Scope::Local]
        );
        let source = &sources[2];
        let path = source.target.path();
        let seed = r#"{
  // keep comma, syntax
  "env": { "KEEP": "http://host/a/*b" },
  "hooks": {
    "PreToolUse": [
      { "matcher": "Bash", "groupExtra": 7, "hooks": [
        /* handler comment */
        { "type": "command", "command": "old", "extension": { "kept": true } },
        { "type": "http", "url": "https://example.test" },
      ] },
    ],
  },
}
"#
        .replace('\n', "\r\n");
        fs::write(path, &seed).unwrap();
        let document = source.open().unwrap();
        let command = form(Kind::Command, "PreToolUse", "new");
        document.save(home.path(), Some(0), Some(&command)).unwrap();
        assert_eq!(
            document.save(home.path(), Some(0), None),
            Err(Error::Changed)
        );
        let after = fs::read_to_string(path).unwrap();
        assert!(
            after.contains(
                "// keep comma, syntax\r\n  \"env\": { \"KEEP\": \"http://host/a/*b\" },"
            )
        );
        assert!(after.contains("/* handler comment */"));
        assert!(after.contains("{ \"type\": \"http\", \"url\": \"https://example.test\" },"));
        assert!(!after.replace("\r\n", "").contains('\n'));
        let json: Value = parse_jsonc(&after).unwrap();
        let groups = json["hooks"]["PreToolUse"].as_array().unwrap();
        assert_eq!(groups[0]["hooks"][0]["type"], "http");
        assert_eq!(groups[1]["groupExtra"], 7);
        assert_eq!(groups[1]["hooks"][0]["extension"]["kept"], true);
        assert_eq!(source.open().unwrap().entries[0].form, command);

        let prompt = form(Kind::Prompt, "Stop", "Check the result.\n$ARGUMENTS");
        source
            .open()
            .unwrap()
            .save(home.path(), None, Some(&prompt))
            .unwrap();
        let document = source.open().unwrap();
        let at = document
            .entries
            .iter()
            .position(|entry| entry.form.kind == Kind::Prompt)
            .unwrap();
        assert_eq!(document.entries[at].form, prompt);
        let changed = form(Kind::Prompt, "PostToolUse", "Check again.");
        document
            .save(home.path(), Some(at), Some(&changed))
            .unwrap();
        let document = source.open().unwrap();
        let at = document
            .entries
            .iter()
            .position(|entry| entry.form == changed)
            .unwrap();
        document.save(home.path(), Some(at), None).unwrap();
        let document = source.open().unwrap();
        assert_eq!(document.entries.len(), 1);
        assert_eq!(document.entries[0].form, command);
        document.save(home.path(), Some(0), None).unwrap();
        assert!(source.open().unwrap().entries.is_empty());
        let after = fs::read_to_string(path).unwrap();
        assert!(after.contains("/* handler comment */"));
        assert!(after.contains("https://example.test"));
    }

    #[test]
    fn native_windows_codex_edits_the_existing_windows_command_key() {
        let home = tempfile::tempdir().unwrap();
        let fs = Filesystems::default()
            .resolve(home.path().into(), &Location::Native)
            .unwrap();
        let source = &sources(Provider::Codex, &fs, &Location::Native, None)[0];
        let path = source.target.path();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        for key in ["commandWindows", "command_windows"] {
            let seed = json!({
                "hooks": {"Stop": [{"hooks": [
                    {"type": "command", (key): "old.cmd", "command": "keep.sh"}
                ]}]}
            });
            std::fs::write(path, seed.to_string()).unwrap();
            let document = source.open_for_platform(true).unwrap();
            let mut form = document.entries[0].form.clone();
            assert_eq!(form.action, "old.cmd");
            form.action = "new.cmd".into();
            document.save(home.path(), Some(0), Some(&form)).unwrap();
            let saved: Value = parse_jsonc(&fs::read_to_string(path).unwrap()).unwrap();
            let handler = &saved["hooks"]["Stop"][0]["hooks"][0];
            assert_eq!(handler[key], "new.cmd");
            assert_eq!(handler["command"], "keep.sh");
            assert_eq!(source.open_for_platform(true).unwrap().entries[0].form, form);
            assert_eq!(source.open_for_platform(false).unwrap().entries[0].form.action, "keep.sh");
        }
    }

    #[test]
    fn creates_for_each_supported_format_and_rejects_unsupported_prompts() {
        let home = tempfile::tempdir().unwrap();
        let fs = Filesystems::default()
            .resolve(home.path().into(), &Location::Native)
            .unwrap();
        for (provider, event) in [
            (Provider::Codex, "Stop"),
            (Provider::Cursor, "beforeShellExecution"),
            (Provider::Claude, "SessionStart"),
        ] {
            let source = &sources(provider, &fs, &Location::Native, None)[0];
            let document = source.open().unwrap();
            let prompt = form(Kind::Prompt, event, "Judge it.");
            if provider == Provider::Cursor {
                document.save(home.path(), None, Some(&prompt)).unwrap();
                assert_eq!(source.open().unwrap().entries[0].form, prompt);
            } else {
                assert_eq!(
                    document.save(home.path(), None, Some(&prompt)),
                    Err(Error::Event)
                );
                assert!(!source.target.path().exists());
            }
            let command = form(Kind::Command, event, "echo success");
            source
                .open()
                .unwrap()
                .save(home.path(), None, Some(&command))
                .unwrap();
            let hooks = crate::session::session_hooks::Reader::default().read(
                &[provider],
                &fs,
                &Location::Native,
                None,
            );
            assert!(
                hooks
                    .iter()
                    .any(|hook| hook.kind == "command" && hook.action == command.action)
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_project_hook_source_rejects_an_external_settings_directory() {
        use std::os::unix::fs::symlink;
        let home = tempfile::tempdir().unwrap();
        let project = home.path().join("project");
        let outside = home.path().join("other");
        fs::create_dir(&project).unwrap();
        fs::create_dir(&outside).unwrap();
        fs::write(outside.join("settings.json"), "{}").unwrap();
        symlink(&outside, project.join(".claude")).unwrap();
        let fs = Filesystems::default()
            .resolve(home.path().into(), &Location::Native)
            .unwrap();
        let project_source = &sources(Provider::Claude, &fs, &Location::Native, Some(&project))[1];
        assert_eq!(project_source.open().unwrap_err(), Error::Boundary);
        assert_eq!(
            std::fs::read_to_string(outside.join("settings.json")).unwrap(),
            "{}"
        );
    }
}
