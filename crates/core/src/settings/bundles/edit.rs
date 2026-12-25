use super::{source, Error, Result};
use base64::{engine::general_purpose::STANDARD, Engine};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    collections::BTreeMap,
    fs,
    io::{self, Write},
    ops::Range,
    path::{Path, PathBuf},
};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct Edit {
    pub root: PathBuf,
    pub path: PathBuf,
    pub patch: Patch,
    #[serde(default)]
    pub execute: u32,
    #[serde(default)]
    pub remove_empty: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) enum Patch {
    File(String),
    Text {
        block: String,
        toml: bool,
    },
    Json {
        keys: Vec<String>,
        value: Value,
        array: bool,
    },
    JsonDefault {
        key: String,
        value: Value,
    },
}

impl Patch {
    pub fn file(bytes: &[u8]) -> Self {
        Self::File(STANDARD.encode(bytes))
    }

    pub fn key(keys: &[&str], value: Value) -> Self {
        Self::Json {
            keys: keys.iter().map(|key| (*key).to_owned()).collect(),
            value,
            array: false,
        }
    }

    pub fn element(keys: &[&str], value: Value) -> Self {
        Self::Json {
            keys: keys.iter().map(|key| (*key).to_owned()).collect(),
            value,
            array: true,
        }
    }

    fn apply(&self, current: Option<&[u8]>, on: bool, bundled: bool) -> Result<Option<Vec<u8>>> {
        if let Self::File(encoded) = self {
            let bytes = STANDARD.decode(encoded).map_err(|_| Error::Read)?;
            return match (on, current) {
                (true, None) => Ok(Some(bytes)),
                (true, Some(current)) if bundled && current == bytes => Ok(Some(bytes)),
                (false, Some(current)) if current == bytes => Ok(None),
                (false, None) => Ok(None),
                _ => Err(Error::Conflict),
            };
        }
        let raw = current.unwrap_or_default();
        let mut text = std::str::from_utf8(raw)
            .map_err(|_| Error::Read)?
            .to_owned();
        match self {
            Self::Text { block, toml } => {
                if *toml && !on && current.is_some() {
                    text.parse::<toml::Table>().map_err(|_| Error::Read)?;
                }
                if on {
                    text.push_str(block);
                } else if let Some(index) = text.find(block) {
                    text.replace_range(index..index + block.len(), "");
                } else {
                    return Ok(current.map(<[u8]>::to_vec));
                }
                if *toml {
                    text.parse::<toml::Table>().map_err(|_| Error::Conflict)?;
                }
            }
            Self::Json { keys, value, array } => {
                if !on && current.is_none() {
                    return Ok(None);
                }
                if current.is_none() {
                    text = "{}\n".into();
                }
                json_change(&mut text, keys, value, *array, on)?;
                Document::parse(&text)?;
            }
            Self::JsonDefault { key, value } => {
                if !on {
                    return Ok(current.map(<[u8]>::to_vec));
                }
                if current.is_none() {
                    text = "{}\n".into();
                }
                let document = Document::parse(&text)?;
                if document.value.get(key).is_none() {
                    json_change(&mut text, std::slice::from_ref(key), value, false, true)?;
                } else if document.value[key] != *value {
                    return Err(Error::Conflict);
                }
            }
            Self::File(_) => unreachable!(),
        }
        Ok((!text.is_empty() || current.is_some()).then(|| text.into_bytes()))
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct Change {
    root: PathBuf,
    path: PathBuf,
    #[serde(default)]
    resolved: Option<PathBuf>,
    #[serde(default)]
    execute: u32,
    before: Option<String>,
    after: Option<String>,
}

pub(super) struct Transaction;

impl Transaction {
    pub fn plan(
        edits: &mut [Edit],
        on: bool,
        global: bool,
        package: Option<&Path>,
    ) -> Result<Vec<Change>> {
        let mut files = BTreeMap::new();
        let mut order = Vec::new();
        let ordered: Box<dyn Iterator<Item = &mut Edit>> = if on {
            Box::new(edits.iter_mut())
        } else {
            Box::new(edits.iter_mut().rev())
        };
        for edit in ordered {
            let key = (edit.root.clone(), edit.path.clone());
            let bundled = package.is_some_and(|package| edit.path.starts_with(package));
            let result = (|| {
                let (_, before, current, _, _) = match files.entry(key.clone()) {
                    std::collections::btree_map::Entry::Occupied(entry) => entry.into_mut(),
                    std::collections::btree_map::Entry::Vacant(entry) => {
                        let path = safe_path(&edit.root, &edit.path, false, global)?;
                        let before = read(&path)?;
                        order.push(key.clone());
                        let configuration = !matches!(edit.patch, Patch::File(_));
                        entry.insert((path, before.clone(), before, edit.execute, configuration))
                    }
                };
                let mut next = edit.patch.apply(current.as_deref(), on, bundled)?;
                let linked_file = !on
                    && global
                    && fs::symlink_metadata(edit.root.join(&edit.path))
                        .is_ok_and(|meta| linked(&meta));
                if matches!(edit.patch, Patch::Text { .. }) {
                    if on && before.is_none() {
                        edit.remove_empty = true;
                    }
                    if !on
                        && !linked_file
                        && edit.remove_empty
                        && next.as_ref().is_some_and(Vec::is_empty)
                    {
                        next = None;
                    }
                }
                if next.is_none() && linked_file {
                    return Ok(());
                }
                if next
                    .as_ref()
                    .is_some_and(|bytes| bytes.len() > super::MAX_BYTES)
                {
                    return Err(Error::TooLarge);
                }
                *current = next;
                Ok(())
            })();
            match result {
                Err(error @ (Error::UnsafePath | Error::Conflict)) if !on => {
                    warn("bundles.cleanup.skipped", &key.0, &key.1, error);
                }
                result => result?,
            }
        }
        let retained_package = package.filter(|_| !on).filter(|package| {
            let reference = package.to_string_lossy().replace('\\', "/");
            files.values().any(|(_, _, after, _, configuration)| {
                *configuration
                    && after.as_deref().is_some_and(|bytes| {
                        String::from_utf8_lossy(bytes)
                            .replace("\\\\", "/")
                            .replace("\\/", "/")
                            .replace('\\', "/")
                            .contains(&reference)
                    })
            })
        });
        Ok(order
            .into_iter()
            .filter_map(|(root, path)| {
                let (resolved, before, after, execute, _) =
                    files.remove(&(root.clone(), path.clone())).unwrap();
                let retained = retained_package.is_some_and(|package| path.starts_with(package));
                (before != after && !retained).then(|| Change {
                    root,
                    path,
                    resolved: global.then_some(resolved),
                    execute,
                    before: before.map(|b| STANDARD.encode(b)),
                    after: after.map(|b| STANDARD.encode(b)),
                })
            })
            .collect())
    }

    pub fn apply(changes: &[Change]) -> std::result::Result<(), (Error, usize)> {
        for (index, change) in changes.iter().enumerate() {
            if let Err(error) = change.write(false) {
                warn("bundles.apply.failed", &change.root, &change.path, error);
                return Err((error, index));
            }
        }
        Ok(())
    }

    pub fn rollback(changes: &[Change]) {
        for change in changes.iter().rev() {
            if let Err(error) = change.write(true) {
                warn(
                    "bundles.rollback.skipped",
                    &change.root,
                    &change.path,
                    error,
                );
            }
        }
    }
}

fn warn(event: &str, root: &Path, path: &Path, error: Error) {
    crate::dlog::kv(
        event,
        &[
            ("level", "warn"),
            ("path", &root.join(path).to_string_lossy()),
            ("reason", error.label()),
        ],
    );
}

impl Change {
    fn destination(&self, create: bool) -> Result<PathBuf> {
        let path = safe_path(&self.root, &self.path, create, self.resolved.is_some())?;
        if self
            .resolved
            .as_ref()
            .is_some_and(|resolved| *resolved != path)
        {
            return Err(Error::UnsafePath);
        }
        Ok(path)
    }

    fn write(&self, undo: bool) -> Result<()> {
        let path = self.destination(false)?;
        let before = self.before.as_deref();
        let after = self.after.as_deref();
        let (expected, desired) = if undo {
            (after, before)
        } else {
            (before, after)
        };
        let current = read(&path)?.map(|bytes| STANDARD.encode(bytes));
        if undo && current.as_deref() == desired {
            return Ok(());
        }
        if current.as_deref() != expected {
            return Err(Error::Conflict);
        }
        if let Some(desired) = desired {
            let bytes = STANDARD.decode(desired).map_err(|_| Error::Read)?;
            let path = self.destination(true)?;
            persist_with_mode(&path, &bytes, self.execute)
        } else {
            fs::remove_file(path).map_err(|_| Error::Write)
        }
    }
}

fn read(path: &Path) -> Result<Option<Vec<u8>>> {
    match fs::metadata(path) {
        Ok(meta) if meta.len() > super::MAX_BYTES as u64 => return Err(Error::TooLarge),
        _ => {}
    }
    match fs::read(path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(_) => Err(Error::Read),
    }
}

pub(super) fn root(path: &Path) -> Result<PathBuf> {
    let metadata = fs::symlink_metadata(path).map_err(path_read_error)?;
    if linked(&metadata) || !metadata.is_dir() {
        return Err(Error::UnsafePath);
    }
    let path = fs::canonicalize(path).map_err(path_read_error)?;
    if !path.is_dir() {
        return Err(Error::UnsafePath);
    }
    Ok(crate::git::checkpoint::strip_verbatim(path))
}

fn path_read_error(error: io::Error) -> Error {
    if matches!(error.kind(), io::ErrorKind::NotFound | io::ErrorKind::NotADirectory) {
        Error::UnsafePath
    } else {
        Error::Read
    }
}

pub(super) fn linked(meta: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        return meta.file_attributes() & 0x400 != 0;
    }
    #[cfg(not(windows))]
    meta.file_type().is_symlink()
}

pub(super) fn safe_path(
    root: &Path,
    relative: &Path,
    create: bool,
    global: bool,
) -> Result<PathBuf> {
    let root = crate::git::checkpoint::strip_verbatim(root.to_owned());
    if !root.is_absolute() || self::root(&root)? != root {
        return Err(Error::UnsafePath);
    }
    let relative = source::portable(relative)?;
    let mut path = root;
    let mut parts = relative.iter().peekable();
    while let Some(part) = parts.next() {
        path.push(part);
        let file = parts.peek().is_none();
        match fs::symlink_metadata(&path) {
            Ok(meta) => {
                let meta = if linked(&meta) && global {
                    path = crate::git::checkpoint::strip_verbatim(
                        fs::canonicalize(&path).map_err(path_read_error)?,
                    );
                    fs::symlink_metadata(&path).map_err(path_read_error)?
                } else {
                    meta
                };
                if linked(&meta) || !(if file { meta.is_file() } else { meta.is_dir() }) {
                    return Err(Error::UnsafePath);
                }
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                if create && !file {
                    match fs::create_dir(&path) {
                        Ok(()) => {}
                        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                            let meta =
                                fs::symlink_metadata(&path).map_err(|_| Error::UnsafePath)?;
                            if linked(&meta) || !meta.is_dir() {
                                return Err(Error::UnsafePath);
                            }
                        }
                        Err(_) => return Err(Error::Write),
                    }
                }
            }
            Err(_) => return Err(Error::Read),
        }
    }
    Ok(path)
}

pub(super) fn persist(path: &Path, bytes: &[u8]) -> Result<()> {
    persist_with_mode(path, bytes, 0)
}

fn persist_with_mode(path: &Path, bytes: &[u8], _execute: u32) -> Result<()> {
    let mut tmp = tempfile::NamedTempFile::new_in(path.parent().ok_or(Error::UnsafePath)?)
        .map_err(|_| Error::Write)?;
    if let Ok(metadata) = fs::symlink_metadata(path) {
        if linked(&metadata) || !metadata.is_file() {
            return Err(Error::UnsafePath);
        }
        tmp.as_file()
            .set_permissions(metadata.permissions())
            .map_err(|_| Error::Write)?;
    } else {
        #[cfg(unix)]
        if _execute != 0 || bytes.starts_with(b"#!") {
            use std::os::unix::fs::PermissionsExt;
            let shebang = if bytes.starts_with(b"#!") { 0o100 } else { 0 };
            tmp.as_file()
                .set_permissions(fs::Permissions::from_mode(
                    0o600 | (_execute & 0o111) | shebang,
                ))
                .map_err(|_| Error::Write)?;
        }
    }
    tmp.write_all(bytes).map_err(|_| Error::Write)?;
    tmp.as_file().sync_all().map_err(|_| Error::Write)?;
    tmp.persist(path).map_err(|_| Error::Write)?;
    Ok(())
}

struct Document {
    value: Value,
    tokens: Vec<Range<usize>>,
}

impl Document {
    fn parse(text: &str) -> Result<Self> {
        let bytes = text.as_bytes();
        let mut clean = bytes.to_vec();
        let mut tokens = Vec::new();
        let mut i = 0;
        while i < bytes.len() {
            let start = i;
            match bytes[i] {
                b if b.is_ascii_whitespace() => {
                    i += 1;
                    continue;
                }
                b'"' => {
                    i += 1;
                    loop {
                        match bytes.get(i) {
                            Some(b'\\') => i += 2,
                            Some(b'"') => {
                                i += 1;
                                break;
                            }
                            Some(_) => i += 1,
                            None => return Err(Error::Read),
                        }
                    }
                }
                b'/' if bytes.get(i + 1) == Some(&b'/') => {
                    i += 2;
                    while i < bytes.len() && !matches!(bytes[i], b'\n' | b'\r') {
                        i += 1;
                    }
                    clean[start..i].fill(b' ');
                    continue;
                }
                b'/' if bytes.get(i + 1) == Some(&b'*') => {
                    i += 2;
                    let end = bytes[i..]
                        .windows(2)
                        .position(|pair| pair == b"*/")
                        .ok_or(Error::Read)?;
                    i += end + 2;
                    clean[start..i].fill(b' ');
                    continue;
                }
                b'{' | b'}' | b'[' | b']' | b',' | b':' => i += 1,
                _ => {
                    i += 1;
                    while i < bytes.len()
                        && !bytes[i].is_ascii_whitespace()
                        && !b"{}[],:/".contains(&bytes[i])
                    {
                        i += 1;
                    }
                }
            }
            tokens.push(start..i);
        }
        for window in tokens.windows(3) {
            if !matches!(bytes[window[0].start], b'{' | b'[' | b',' | b':')
                && bytes[window[1].start] == b','
                && matches!(bytes[window[2].start], b'}' | b']')
            {
                clean[window[1].start] = b' ';
            }
        }
        let value = serde_json::from_slice(&clean).map_err(|_| Error::Read)?;
        Ok(Self { value, tokens })
    }
}

#[derive(Debug)]
struct Member {
    name: Option<String>,
    first: usize,
    value: usize,
    end: usize,
    comma: Option<usize>,
}

fn members(text: &str, tokens: &[Range<usize>], start: usize, object: bool) -> Result<Vec<Member>> {
    let byte = |i: usize| text.as_bytes()[tokens[i].start];
    let (open, close) = if object { (b'{', b'}') } else { (b'[', b']') };
    if byte(start) != open {
        return Err(Error::Conflict);
    }
    let mut result = Vec::new();
    let mut index = start + 1;
    while byte(index) != close {
        let first = index;
        let name = if object {
            let key: String =
                serde_json::from_str(&text[tokens[index].clone()]).map_err(|_| Error::Read)?;
            index += 2;
            Some(key)
        } else {
            None
        };
        let value = index;
        let mut depth = 0;
        loop {
            match byte(index) {
                b'{' | b'[' => depth += 1,
                b'}' | b']' if depth > 0 => depth -= 1,
                b'}' | b']' | b',' if depth == 0 => break,
                _ => {}
            }
            index += 1;
        }
        let end = index - 1;
        let comma = (byte(index) == b',').then_some(index);
        index += usize::from(comma.is_some());
        result.push(Member {
            name,
            first,
            value,
            end,
            comma,
        });
    }
    Ok(result)
}

fn json_change(
    text: &mut String,
    keys: &[String],
    value: &Value,
    array: bool,
    on: bool,
) -> Result<()> {
    let document = Document::parse(text)?;
    let tokens = &document.tokens;
    let mut node = &document.value;
    let mut start = 0;
    for (depth, key) in keys.iter().enumerate() {
        let entries = members(text, tokens, start, true)?;
        let mut matches = entries
            .iter()
            .enumerate()
            .filter(|(_, entry)| entry.name.as_ref() == Some(key));
        let found = matches.next();
        if matches.next().is_some() {
            return Err(Error::Conflict);
        }
        let leaf = depth + 1 == keys.len() && !array;
        if let Some((index, entry)) = found {
            if leaf {
                return if on || node[key] != *value {
                    Err(Error::Conflict)
                } else {
                    remove_member(text, tokens, &entries, index);
                    Ok(())
                };
            }
            start = entry.value;
            node = &node[key];
        } else {
            if on {
                let mut branch = if array {
                    Value::Array(vec![value.clone()])
                } else {
                    value.clone()
                };
                for key in keys[depth + 1..].iter().rev() {
                    branch = serde_json::json!({(key): branch});
                }
                let key = serde_json::to_string(key).map_err(|_| Error::Write)?;
                insert_member(
                    text,
                    tokens[start].end,
                    &entries,
                    &format!("{key}: {branch}"),
                );
            }
            return Ok(());
        }
    }
    let entries = members(text, tokens, start, false)?;
    let mut matches = node
        .as_array()
        .ok_or(Error::Conflict)?
        .iter()
        .enumerate()
        .filter(|(_, item)| *item == value);
    match (on, matches.next(), matches.next()) {
        (true, None, _) => insert_member(text, tokens[start].end, &entries, &value.to_string()),
        (false, Some((index, _)), None) => remove_member(text, tokens, &entries, index),
        (false, None, _) => {}
        _ => return Err(Error::Conflict),
    }
    Ok(())
}

fn insert_member(text: &mut String, index: usize, entries: &[Member], content: &str) {
    let comma = if entries.is_empty() { "" } else { "," };
    text.insert_str(index, &format!("{content}{comma}"));
}

fn remove_member(text: &mut String, tokens: &[Range<usize>], entries: &[Member], index: usize) {
    let item = &entries[index];
    if let Some(comma) = item.comma {
        text.replace_range(tokens[comma].clone(), "");
    }
    text.replace_range(tokens[item.first].start..tokens[item.end].end, "");
    if item.comma.is_none() && index > 0 {
        let comma = entries[index - 1].comma.unwrap();
        text.replace_range(tokens[comma].clone(), "");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn preserves_jsonc_comments_and_existing_entries() {
        let original = "{/*top*/\"hooks\":{\"Start\":[// keep\n{\"command\":\"existing\"},],},}";
        let mut text = original.to_owned();
        let keys = ["hooks".into(), "Start".into()];
        let hook = json!({"command":"new"});
        json_change(&mut text, &keys, &hook, true, true).unwrap();
        assert_eq!(
            Document::parse(&text).unwrap().value["hooks"]["Start"]
                .as_array()
                .unwrap()
                .len(),
            2
        );
        json_change(&mut text, &keys, &hook, true, false).unwrap();
        assert_eq!(text, original);
    }

    #[test]
    fn handles_object_paths_and_refuses_collisions() {
        let mut text = r#"{"mcpServers":{"other":{"url":"https://example.org/"}}}"#.to_owned();
        let original = text.clone();
        let keys = ["mcpServers".into(), "new".into()];
        let server = json!({"command":"new"});
        json_change(&mut text, &keys, &server, false, true).unwrap();
        assert_eq!(
            json_change(&mut text, &keys, &server, false, true),
            Err(Error::Conflict)
        );
        json_change(&mut text, &keys, &server, false, false).unwrap();
        assert_eq!(text, original);
    }
}
