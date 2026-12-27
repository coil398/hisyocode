use super::*;

#[derive(Clone, Debug)]
pub struct InstructionFolder {
    pub folder: PathBuf,
    pub global: bool,
    pub files: Vec<crate::settings::config_edit::Target>,
    pub create: Vec<InstructionKind>,
    pub(super) anchor: PathBuf,
    pub(super) provider: Provider,
}

#[derive(Clone, Copy, Debug)]
pub enum InstructionKind {
    Agents,
    Claude,
    ClaudeRule,
    CursorRule,
}

impl InstructionKind {
    pub fn label(self) -> &'static str {
        match self {
            Self::Agents => "AGENTS.md",
            Self::Claude => "CLAUDE.md",
            Self::ClaudeRule => ".claude/rules/*.md",
            Self::CursorRule => ".cursor/rules/*.mdc",
        }
    }

    pub fn rule(self) -> bool {
        matches!(self, Self::ClaudeRule | Self::CursorRule)
    }

    pub fn template(self) -> &'static str {
        match self {
            Self::Agents | Self::Claude => "# Instructions\n\n",
            Self::ClaudeRule => "---\npaths: []\n---\n\n",
            Self::CursorRule => "---\ndescription: \"\"\nglobs: \"\"\nalwaysApply: false\n---\n\n",
        }
    }
}

impl InstructionFolder {
    pub fn application(&self, path: &Path, text: &str) -> Application {
        if self.provider == Provider::Claude && self.global && path.starts_with(self.folder.join("rules")) {
            rule_application(text, false, true)
        } else {
            application(path, text)
        }
    }

    pub fn target(&self, kind: InstructionKind, name: &str) -> Result<crate::settings::config_edit::Target, crate::settings::config_edit::Error> {
        let path = match kind {
            InstructionKind::Agents | InstructionKind::Claude => self.folder.join(kind.label()),
            InstructionKind::ClaudeRule | InstructionKind::CursorRule => {
                if name.is_empty() || !name.chars().all(|c| c.is_alphanumeric() || matches!(c, '_' | '-')) {
                    return Err(crate::settings::config_edit::Error::Format);
                }
                let (directory, extension) = match (kind, self.global) {
                    (InstructionKind::ClaudeRule, false) => (".claude/rules", "md"),
                    (InstructionKind::CursorRule, false) => (".cursor/rules", "mdc"),
                    (InstructionKind::ClaudeRule, true) => ("rules", "md"),
                    _ => return Err(crate::settings::config_edit::Error::Boundary),
                };
                self.folder.join(directory).join(format!("{name}.{extension}"))
            }
        };
        Ok(if self.global {
            crate::settings::config_edit::Target::global(&self.anchor, path)
        } else {
            crate::settings::config_edit::Target::new(&self.anchor, path)
        })
    }
}

pub fn instruction_folders(query: &Query, filesystem: &Filesystem) -> Vec<InstructionFolder> {
    let paths = SessionPaths::new(query, filesystem);
    let mut folders = Vec::new();
    let discovered = if query.provider == Provider::Codex {
        Reader::default().instructions(query.provider, &paths)
    } else {
        Vec::new()
    };
    let mut add = |folder: &Path, anchor: &Path, global: bool, allow_create: bool| {
        use InstructionKind::*;
        let mut create = match (query.provider, global) {
            (Provider::Claude, _) => vec![Claude, ClaudeRule],
            (Provider::Cursor, false) => vec![Agents, Claude, CursorRule],
            (Provider::Codex | Provider::OpenCode | Provider::Grok, _) |
            (Provider::Devin | Provider::Antigravity, false) => vec![Agents],
            _ => Vec::new(),
        };
        let names: &[&str] = match query.provider {
            Provider::Claude if global => &["CLAUDE.md"],
            Provider::Claude => &["CLAUDE.md", ".claude/CLAUDE.md", "CLAUDE.local.md"],
            Provider::Codex => &["AGENTS.md", "AGENTS.override.md"],
            Provider::Cursor => &["AGENTS.md", "CLAUDE.md", ".cursorrules"],
            Provider::Antigravity => &["AGENTS.md", "GEMINI.md"],
            _ => &["AGENTS.md"],
        };
        let mut candidates = names.iter().map(|name| folder.join(name)).collect::<Vec<_>>();
        match (query.provider, global) {
            (Provider::Claude, true) => candidates.extend(rule_files(folder, "md", usize::MAX)),
            (Provider::Claude, false) => candidates.extend(rule_files(&folder.join(".claude"), "md", usize::MAX)),
            (Provider::Cursor, true) => candidates.extend(rule_files(folder, "mdc", usize::MAX)),
            (Provider::Cursor, false) => candidates.extend(rule_files(&folder.join(".cursor"), "mdc", usize::MAX)),
            (Provider::Grok, true) => candidates.extend(rule_files(folder, "md", 1)),
            (Provider::Grok, false) => candidates.extend(rule_files(&folder.join(".grok"), "md", 1)),
            _ => {}
        }
        // Include configured fallback filenames when the scanner selected them.
        if query.provider == Provider::Codex {
            candidates.extend(discovered.iter().map(|entry| PathBuf::from(&entry.source))
                .filter(|path| path.is_absolute() && path.parent() == Some(folder)));
        }
        candidates.sort();
        candidates.dedup();
        create.retain(|kind| allow_create && (kind.rule() || !candidates.iter()
            .any(|path| path == &folder.join(kind.label()) && fs::symlink_metadata(path).is_ok())));

        let files = candidates.into_iter()
            .filter(|path| fs::symlink_metadata(path).is_ok())
            .map(|path| {
                if global {
                    crate::settings::config_edit::Target::global(anchor, path)
                } else {
                    crate::settings::config_edit::Target::new(anchor, path)
                }
            })
            .collect();
        folders.push(InstructionFolder { folder: folder.to_owned(), anchor: anchor.to_owned(), global, files, create, provider: query.provider });
    };
    let global_anchor = if paths.config.starts_with(&paths.home) {
        paths.home.as_path()
    } else {
        paths.config.ancestors().skip(1).find(|dir| dir.is_dir()).unwrap_or(&paths.home)
    };
    add(&paths.config, global_anchor, true, true);
    if let Some(cwd) = &paths.cwd {
        let project = cwd.ancestors().find(|dir| dir.join(".git").exists()).unwrap_or(cwd);
        let chain = if query.provider == Provider::OpenCode && cwd.starts_with(&paths.home) {
            cwd.ancestors().take_while(|dir| *dir != paths.home).collect()
        } else {
            directory_chain(cwd, query.provider == Provider::Claude)
        };
        for folder in chain {
            let inside_project = folder.starts_with(project);
            let anchor = if inside_project { project } else { folder };
            add(folder, anchor, false, inside_project);
        }
    }
    folders
}

#[derive(Default, Deserialize)]
#[serde(default)]
pub(super) struct CodexSettings {
    pub(super) project_doc_max_bytes: Option<usize>,
    pub(super) project_doc_fallback_filenames: Vec<String>,
}

pub(super) fn directory_chain(cwd: &Path, claude: bool) -> Vec<&Path> {
    let mut dirs = vec![cwd];
    if !cwd.join(".git").exists() {
        for dir in cwd.ancestors().skip(1) {
            dirs.push(dir);
            if dir.join(".git").exists() {
                break;
            }
        }
        if !claude && dirs.last().is_some_and(|dir| !dir.join(".git").exists()) {
            dirs.truncate(1);
        }
    }
    dirs.reverse();
    dirs
}

pub(super) fn rule_files(config: &Path, extension: &str, depth: usize) -> Vec<PathBuf> {
    walkdir::WalkDir::new(config.join("rules"))
        .min_depth(1)
        .max_depth(depth)
        .sort_by_file_name()
        .into_iter()
        .filter_entry(|entry| !credential_path(&entry.path().to_string_lossy()))
        .filter_map(Result::ok)
        .filter(|entry| {
            (entry.file_type().is_file() || entry.path_is_symlink())
                && entry
                    .path()
                    .extension()
                    .is_some_and(|suffix| suffix == extension)
        })
        .map(walkdir::DirEntry::into_path)
        .collect()
}

pub(super) struct ClaudeMemory<'a> {
    pub(super) reader: &'a mut Reader,
    pub(super) paths: &'a SessionPaths,
    pub(super) out: &'a mut Vec<Instruction>,
    pub(super) seen: HashSet<PathBuf>,
}

impl ClaudeMemory<'_> {
    pub(super) fn external_imports_approved(&mut self, chain: &[&Path]) -> bool {
        let Ok(raw) = fs::read_to_string(self.paths.home.join(".claude.json")) else {
            return false;
        };
        let Ok(config) = serde_json::from_str::<Value>(&raw) else {
            return false;
        };
        chain
            .iter()
            .rev()
            .find_map(|dir| {
                config["projects"][source_path(dir)]["hasClaudeMdExternalIncludesApproved"]
                    .as_bool()
            })
            .unwrap_or(false)
    }

    pub(super) fn add(&mut self, path: &Path, depth: u8, boundary: Option<&Path>) {
        // Check the resolved path before reading an unapproved external import.
        if depth > 0
            && boundary
                .is_some_and(|root| path.canonicalize().map_or(true, |p| !p.starts_with(root)))
        {
            return;
        }
        let Some((target, raw)) = self.reader.file(path) else {
            return;
        };
        if raw.trim().is_empty() || !self.seen.insert(target.clone()) {
            return;
        }
        // The source file is shown whole, followed by its imports in reference order.
        self.out
            .push(instruction(if depth == 0 { path } else { &target }, &raw));
        // Claude documents a maximum of four hops from the original memory file.
        if depth < 4 {
            for import in imports(&raw) {
                self.add(&self.resolve(path, &import), depth + 1, boundary);
            }
        }
    }

    pub(super) fn resolve(&self, source: &Path, import: &str) -> PathBuf {
        if let Some(relative) = import.strip_prefix("~/") {
            return self.paths.home.join(relative);
        }
        if import.starts_with('/') {
            if let Some((distro, _)) = location::unc_linux(&self.paths.home.to_string_lossy()) {
                if let Ok(path) = location::wsl_unc(import, &distro) {
                    return PathBuf::from(path);
                }
            }
        }
        source.parent().unwrap_or(&self.paths.home).join(import)
    }
}

fn imports(text: &str) -> Vec<String> {
    static IMPORT: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r#"(?m)(?:^|[\s(\[])@((?:\\ |[^\s`"'<>|])+)"#).unwrap());
    let mut ignored = Vec::new();
    let mut block = None;
    for (event, range) in Parser::new(text).into_offset_iter() {
        match event {
            Event::Start(Tag::CodeBlock(_) | Tag::HtmlBlock) => block = Some(range.start),
            Event::End(TagEnd::CodeBlock | TagEnd::HtmlBlock) => {
                if let Some(start) = block.take() {
                    ignored.push(start..range.end);
                }
            }
            Event::Code(_) => ignored.push(range),
            _ => {}
        }
    }
    IMPORT
        .captures_iter(text)
        .filter_map(|capture| {
            let path = capture.get(1)?;
            (!ignored.iter().any(|range| range.contains(&path.start()))).then(|| {
                path.as_str()
                    .trim_end_matches([',', ';', '.', ')', ']'])
                    .replace("\\ ", " ")
            })
        })
        .collect()
}

pub(super) fn source_path(path: &Path) -> String {
    let display = path.to_string_lossy();
    let display = if let Some(unc) = display.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{unc}").into()
    } else if let Some(drive) = display.strip_prefix(r"\\?\") {
        drive.to_owned().into()
    } else {
        display
    };
    location::unc_linux(&display).map_or_else(|| display.into_owned(), |(_, linux)| linux)
}

pub(super) fn instruction(path: &Path, text: &str) -> Instruction {
    Instruction {
        source: redact(&source_path(path)),
        text: redact(text).into(),
    }
}

pub(super) fn readable_file(path: &Path) -> io::Result<(PathBuf, Stamp)> {
    let denied = || io::Error::from(io::ErrorKind::PermissionDenied);
    if credential_path(&path.to_string_lossy()) {
        return Err(denied());
    }
    let target = path.canonicalize().or_else(|error| {
        wsl_link_target(path).map_or(Err(error), |target| target.canonicalize())
    })?;
    if credential_path(&target.to_string_lossy()) {
        return Err(denied());
    }
    let meta = target.metadata()?;
    if !meta.is_file() {
        return Err(io::Error::from(io::ErrorKind::InvalidInput));
    }
    Ok((target, (meta.modified().ok(), meta.len())))
}

pub(super) fn credential_path(path: &str) -> bool {
    path.split(['/', '\\', ':']).any(|part| {
        let part = part.to_ascii_lowercase();
        matches!(
            part.as_str(),
            ".aws"
                | ".ssh"
                | ".gnupg"
                | "gcloud"
                | "keyrings"
                | "credentials"
                | ".credentials"
                | "secrets"
                | ".secrets"
                | "auth.json"
                | ".claude.json"
                | "oauth.json"
                | "oauth_creds.json"
                | "tokens.json"
                | "hosts.yml"
                | "login data"
                | ".netrc"
                | "_netrc"
                | ".npmrc"
                | ".pypirc"
                | ".git-credentials"
                | "login.keychain-db"
                | "shadow"
                | "gshadow"
        ) || part.starts_with(".env.")
            || part == ".env"
            || part.starts_with("credentials.")
            || part.starts_with(".credentials.")
            || part.ends_with("_credentials.json")
            || part.starts_with("secrets.")
            || part.starts_with("id_rsa")
            || part.starts_with("id_ed25519")
            || part.starts_with("id_ecdsa")
            || [".pem", ".key", ".p12", ".pfx", ".kdbx"]
                .iter()
                .any(|suffix| part.ends_with(suffix))
    })
}

pub(crate) fn redact(text: &str) -> String {
    static PRIVATE_KEY: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
            r"(?s)-----BEGIN [^\r\n-]*PRIVATE KEY-----.*?(?:-----END [^\r\n-]*PRIVATE KEY-----|\z)",
        )
        .unwrap()
    });
    static TOKEN: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?i)\b(?:sk-[a-z0-9_-]{10,}|(?:gh[pousr]_|github_pat_|xox[baprs]-|AIza|AKIA|ASIA|ya29\.|eyJ)[a-z0-9_.-]{12,})\b").unwrap()
    });
    static ASSIGNMENT: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r#"(?i)(\b(?:[a-z0-9_-]*(?:api[_-]?key|token|secret|password|passwd|credential|private[_-]?key)|cookie|set-cookie|authorization)["']?\s*[:=][ \t]*)(?:"(?:\\.|[^"\\\r\n])*"|'(?:\\.|[^'\\\r\n])*'|(?:bearer|basic)[ \t]+[^\s,;<>]+|[^\s,;<>]+)"#).unwrap()
    });
    static AUTH: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?i)\b(bearer|basic)[ \t]+[a-z0-9_./+=-]{12,}").unwrap());
    static URL_AUTH: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?i)([a-z][a-z0-9+.-]*://)[^/\s:@]+:[^/\s@]+@").unwrap());
    static COOKIE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?im)^([ \t]*(?:set-cookie|cookie)[ \t]*:[ \t]*).+").unwrap()
    });
    let private = PRIVATE_KEY.replace_all(text, "[伏字]");
    let cookies = COOKIE.replace_all(&private, "${1}[伏字]");
    let named = ASSIGNMENT.replace_all(&cookies, "${1}[伏字]");
    let auth = AUTH.replace_all(&named, "${1} [伏字]");
    let url = URL_AUTH.replace_all(&auth, "${1}[伏字]@");
    TOKEN.replace_all(&url, "[伏字]").into_owned()
}

pub(super) fn transcript_path(home: &Path, query: &Query, paths: &SessionPaths) -> Option<PathBuf> {
    if matches!(
        query.provider,
        Provider::Cursor | Provider::OpenCode | Provider::Grok
    ) {
        return None;
    }
    let native_id = query
        .native_id
        .clone()
        .or_else(|| crate::event_replay::native_session_id(home, &query.thread));
    let id = native_id.as_deref().unwrap_or(&query.thread);
    let runtime = match query.provider {
        Provider::Claude => "claude",
        Provider::Codex => "codex",
        Provider::Antigravity => {
            let id = uuid::Uuid::parse_str(id).ok()?;
            return Some(
                paths
                    .config
                    .join("brain")
                    .join(id.to_string())
                    .join(".system_generated/logs/transcript.jsonl"),
            )
            .filter(|path| path.is_file());
        }
        Provider::Devin => {
            if id.is_empty()
                || !id
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
            {
                return None;
            }
            let path = paths
                .home
                .join(".local/share/devin/cli/transcripts")
                .join(format!("{id}.json"));
            return path.is_file().then_some(path);
        }
        Provider::Cursor | Provider::OpenCode | Provider::Grok => return None,
    };
    let in_location = |path: &Path| {
        let unc = location::unc_linux(&path.to_string_lossy());
        path.is_absolute()
            && match &query.location {
                Location::Native => unc.is_none(),
                Location::Wsl { distro } => {
                    unc.is_some_and(|(found, _)| found.eq_ignore_ascii_case(distro))
                }
            }
    };
    if let Some(path) =
        scan::transcript_path(runtime, id, in_location).filter(|path| path.is_file())
    {
        return Some(path);
    }
    match query.provider {
        Provider::Claude => crate::agent::claude::transcript_path(
            &paths.config.join("projects"),
            paths.cwd.as_deref().map(source_path).as_deref(),
            id,
        ),
        Provider::Codex => {
            // Codex の会話 ID は UUIDv7 で、先頭 48 ビットが作成時刻。
            let started_at = uuid::Uuid::parse_str(id)
                .ok()
                .filter(|id| id.get_version_num() == 7)
                .map(|id| (id.as_u128() >> 80) as u64);
            crate::agent::codex::transcript_path(&paths.config, id, started_at)
        }
        _ => None,
    }
}
