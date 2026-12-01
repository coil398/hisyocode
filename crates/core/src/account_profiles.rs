//! Named CLI homes, scoped to the provider and the location that runs it.

use crate::agent::location::{self, CommandSpec, DataPlacement, Location};
use crate::agent::AgentError;
use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};

pub const PROVIDERS: [&str; 2] = ["codex", "claude"];
pub(crate) const CODEX_FILE_AUTH: &str = r#"cli_auth_credentials_store="file""#;
/// A Claude account folder holding this file signs in with the token
/// (`claude setup-token`) and otherwise uses the user's normal ~/.claude.
const CLAUDE_TOKEN_FILE: &str = "oauth-token";

pub fn supported(provider: &str) -> bool {
    PROVIDERS.contains(&provider)
}

fn valid(name: &str) -> bool {
    !name.is_empty()
        && name
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_'))
}

pub struct AccountHome {
    host: PathBuf,
    linux: Option<String>,
}

pub struct ProfilePaths {
    pub host: PathBuf,
    cli: String,
    token: Option<String>,
}

impl AccountHome {
    pub fn for_location(home: &Path, location: &Location) -> Result<Self, String> {
        match location {
            Location::Native => Ok(Self::native(home)),
            Location::Wsl { distro } => {
                let wsl_home = location::wsl_home(distro).map_err(|err| err.to_string())?;
                Self::wsl(home, location, &wsl_home)
            }
        }
    }

    fn native(home: &Path) -> Self {
        Self {
            host: home.join(".hisyocode"),
            linux: None,
        }
    }

    fn wsl(home: &Path, location: &Location, wsl_home: &str) -> Result<Self, String> {
        let base =
            location::hisyocode_base(location, home, Some(wsl_home), DataPlacement::Location)
                .map_err(|err| err.to_string())?;
        Ok(Self {
            host: base.as_seen_by_host,
            linux: Some(base.as_seen_by_location),
        })
    }

    fn profile(&self, provider: &str, name: &str) -> Result<ProfilePaths, String> {
        if !supported(provider) {
            return Err("このプロバイダーではアカウントを追加できない".into());
        }
        if !valid(name) {
            return Err("名前には英数字、ハイフン、アンダースコアが使えます".into());
        }
        let dir = format!("{provider}-profiles");
        let (host, cli) = if let Some(linux) = &self.linux {
            // The host spelling is a UNC path and the CLI spelling is a Linux path.
            (
                self.host.join(&dir).join(name),
                format!("{linux}/{dir}/{name}"),
            )
        } else {
            let host = self.host.join(&dir).join(name);
            let cli = host
                .to_str()
                .ok_or("アカウントのフォルダー名を確認してください")?
                .to_owned();
            (host, cli)
        };
        Ok(ProfilePaths { host, cli, token: None })
    }

    pub fn resolve(&self, provider: &str, name: &str) -> Result<ProfilePaths, String> {
        let mut profile = self.profile(provider, name)?;
        if !profile
            .host
            .symlink_metadata()
            .is_ok_and(|metadata| metadata.is_dir())
        {
            return Err(format!("{provider} のアカウント「{name}」が見つからない"));
        }
        if provider == "claude" {
            profile.token = std::fs::read_to_string(profile.host.join(CLAUDE_TOKEN_FILE))
                .ok()
                .map(|token| token.trim().to_owned())
                .filter(|token| !token.is_empty());
        }
        Ok(profile)
    }

    /// Stores the `claude setup-token` token: from now on the account runs with
    /// the user's normal ~/.claude and signs in with this token.
    pub fn save_token(&self, provider: &str, name: &str, token: &str) -> Result<ProfilePaths, String> {
        if provider != "claude" {
            return Err("トークンで使えるのは Claude だけです".into());
        }
        let token = token.trim();
        if token.is_empty() || token.chars().any(char::is_whitespace) {
            return Err("トークンを読み取れませんでした".into());
        }
        let profile = self.resolve(provider, name)?;
        let path = profile.host.join(CLAUDE_TOKEN_FILE);
        let fresh = path.with_extension("new");
        let _ = std::fs::remove_file(&fresh);
        write_private(&fresh, token)?;
        std::fs::rename(&fresh, &path).map_err(|err| err.to_string())?;
        self.resolve(provider, name)
    }

    pub fn names(&self, provider: &str) -> Result<Vec<String>, String> {
        if !supported(provider) {
            return Ok(Vec::new());
        }
        let entries = match std::fs::read_dir(self.host.join(format!("{provider}-profiles"))) {
            Ok(entries) => entries,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(error.to_string()),
        };
        let mut names = Vec::new();
        for entry in entries {
            let entry = entry.map_err(|err| err.to_string())?;
            if let Ok(name) = entry.file_name().into_string() {
                if valid(&name) && entry.file_type().map_err(|err| err.to_string())?.is_dir() {
                    names.push(name);
                }
            }
        }
        names.sort();
        Ok(names)
    }

    pub fn create(&self, provider: &str, name: &str) -> Result<ProfilePaths, String> {
        let profile = self.profile(provider, name)?;
        std::fs::create_dir_all(self.host.join(format!("{provider}-profiles")))
            .map_err(|err| err.to_string())?;
        let mut builder = std::fs::DirBuilder::new();
        #[cfg(unix)]
        std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
        builder.create(&profile.host).map_err(|err| {
            if err.kind() == io::ErrorKind::AlreadyExists {
                format!("アカウント「{name}」はすでにあります")
            } else {
                err.to_string()
            }
        })?;
        Ok(profile)
    }

    pub fn delete(&self, provider: &str, name: &str) -> Result<(), String> {
        let profile = self.resolve(provider, name)?;
        std::fs::remove_dir_all(profile.host).map_err(|err| err.to_string())?;
        // A stale label is harmless, so a failure here does not undo the delete.
        let _ = self.set_label(provider, Some(name), "");
        Ok(())
    }

    fn labels_path(&self, provider: &str) -> PathBuf {
        self.host.join(format!("{provider}-profiles")).join(LABELS_FILE)
    }

    /// Display names the user gave the accounts. The key is the folder name;
    /// the empty key is the default account.
    pub fn labels(&self, provider: &str) -> BTreeMap<String, String> {
        if !supported(provider) {
            return BTreeMap::new();
        }
        std::fs::read_to_string(self.labels_path(provider))
            .ok()
            .and_then(|raw| serde_json::from_str::<BTreeMap<String, String>>(&raw).ok())
            .unwrap_or_default()
            .into_iter()
            .filter(|(_, label)| !label.trim().is_empty())
            .collect()
    }

    /// `name` is `None` for the default account. An empty label removes it.
    pub fn set_label(&self, provider: &str, name: Option<&str>, label: &str) -> Result<(), String> {
        if !supported(provider) {
            return Err("このプロバイダーではアカウントを追加できない".into());
        }
        let mut labels = self.labels(provider);
        let key = name.unwrap_or_default().to_owned();
        let label = label.trim();
        if label.is_empty() {
            if labels.remove(&key).is_none() {
                return Ok(());
            }
        } else {
            labels.insert(key, label.to_owned());
        }
        let dir = self.host.join(format!("{provider}-profiles"));
        std::fs::create_dir_all(&dir).map_err(|err| err.to_string())?;
        let bytes = serde_json::to_vec_pretty(&labels).map_err(|err| err.to_string())?;
        crate::events::save_atomic(&dir, &self.labels_path(provider), &bytes)
            .map_err(|err| err.to_string())
    }

    /// Makes a folder name for an account the user named freely.
    pub fn folder_for(&self, provider: &str, label: &str) -> String {
        let label = label.trim();
        if valid(label) {
            return label.to_owned();
        }
        let taken = self.names(provider).unwrap_or_default();
        (1..)
            .map(|index| format!("account-{index}"))
            .find(|name| !taken.contains(name) && !self.host.join(format!("{provider}-profiles")).join(name).exists())
            .expect("a free account folder name")
    }
}

const LABELS_FILE: &str = "labels.json";

/// What the user sees for an account: its label, or else the folder name.
pub fn display_name(labels: &BTreeMap<String, String>, name: Option<&str>) -> String {
    labels
        .get(name.unwrap_or_default())
        .cloned()
        .or_else(|| name.map(str::to_owned))
        .unwrap_or_else(|| "既定のアカウント".into())
}

fn write_private(path: &Path, text: &str) -> Result<(), String> {
    use std::io::Write;
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let mut file = options.open(path).map_err(|err| err.to_string())?;
    file.write_all(text.as_bytes()).map_err(|err| err.to_string())
}

impl ProfilePaths {
    pub(crate) fn cli_path(&self) -> &str {
        &self.cli
    }

    /// True when the account signs in with a token and keeps the normal ~/.claude.
    pub fn uses_token(&self) -> bool {
        self.token.is_some()
    }

    /// The CLI config folder the account runs with; `None` means the default one.
    pub(crate) fn config_host(&self) -> Option<&Path> {
        (!self.uses_token()).then_some(self.host.as_path())
    }

    pub(crate) fn configure(&self, provider: &str, location: &Location, spec: &mut CommandSpec) {
        match provider {
            "codex" => spec.env.push(("CODEX_HOME".into(), self.cli.clone())),
            "claude" => {
                if let Some(token) = &self.token {
                    spec.env.push(("CLAUDE_CODE_OAUTH_TOKEN".into(), token.clone()));
                } else {
                    spec.env
                        .push(("CLAUDE_CONFIG_DIR".into(), self.cli.clone()));
                    spec.env.push((
                        "ANTHROPIC_CONFIG_DIR".into(),
                        format!("{}/anthropic", self.cli),
                    ));
                }
                if matches!(location, Location::Wsl { .. }) {
                    // Remove credentials inherited from the distro shell as well as from Windows.
                    let mut args = Vec::new();
                    for key in crate::agent::claude::PROFILE_ENV_REMOVE {
                        if self.token.is_some() && *key == "CLAUDE_CODE_OAUTH_TOKEN" {
                            continue;
                        }
                        args.extend(["-u".into(), (*key).into()]);
                    }
                    args.push(std::mem::replace(&mut spec.program, "env".into()));
                    args.append(&mut spec.args);
                    spec.args = args;
                }
            }
            _ => unreachable!("profile provider"),
        }
    }
}

/// Copies the account's own Claude history into the shared Claude folder so
/// its threads resume after switching to the token. Files already there and
/// at least as new are kept; memory indexes are merged line by line.
pub fn share_claude_history(profile_host: &Path, shared: &Path) -> Result<usize, String> {
    let source = profile_host.join("projects");
    if !source.is_dir() {
        return Ok(0);
    }
    copy_newer(&source, &shared.join("projects"))
}

fn copy_newer(from: &Path, to: &Path) -> Result<usize, String> {
    let mut copied = 0;
    for entry in std::fs::read_dir(from).map_err(|err| err.to_string())? {
        let entry = entry.map_err(|err| err.to_string())?;
        let kind = entry.file_type().map_err(|err| err.to_string())?;
        let target = to.join(entry.file_name());
        if kind.is_dir() {
            copied += copy_newer(&entry.path(), &target)?;
            continue;
        }
        if !kind.is_file() {
            continue;
        }
        if entry.file_name() == "MEMORY.md" && target.is_file() {
            let theirs = std::fs::read_to_string(entry.path()).map_err(|err| err.to_string())?;
            let mut mine = std::fs::read_to_string(&target).map_err(|err| err.to_string())?;
            let missing: Vec<&str> = theirs.lines()
                .filter(|line| !line.trim().is_empty() && !mine.lines().any(|have| have == *line))
                .collect();
            if !missing.is_empty() {
                if !mine.is_empty() && !mine.ends_with('\n') {
                    mine.push('\n');
                }
                for line in missing {
                    mine.push_str(line);
                    mine.push('\n');
                }
                std::fs::write(&target, mine).map_err(|err| err.to_string())?;
                copied += 1;
            }
            continue;
        }
        let newer = |path: &Path| std::fs::metadata(path).and_then(|meta| meta.modified()).ok();
        if target.exists() && newer(&target) >= newer(&entry.path()) {
            continue;
        }
        std::fs::create_dir_all(to).map_err(|err| err.to_string())?;
        std::fs::copy(entry.path(), &target).map_err(|err| err.to_string())?;
        copied += 1;
    }
    Ok(copied)
}

/// Before resuming a thread of a token account, bring over a transcript the
/// account wrote in its own folder before (or while) it switched.
pub(crate) fn sync_transcript(profile: &ProfilePaths, shared_projects: &Path, cwd: Option<&str>, id: &str) {
    if !profile.uses_token() {
        return;
    }
    let Some(own) = crate::agent::claude::transcript_path(&profile.host.join("projects"), cwd, id) else { return };
    let Some(project) = own.parent().and_then(Path::file_name) else { return };
    let target_dir = shared_projects.join(project);
    let _ = copy_newer_file(&own, &target_dir);
}

fn copy_newer_file(file: &Path, to: &Path) -> Result<(), String> {
    let name = file.file_name().ok_or("file name")?;
    let target = to.join(name);
    let newer = |path: &Path| std::fs::metadata(path).and_then(|meta| meta.modified()).ok();
    if target.exists() && newer(&target) >= newer(file) {
        return Ok(());
    }
    std::fs::create_dir_all(to).map_err(|err| err.to_string())?;
    std::fs::copy(file, target).map(|_| ()).map_err(|err| err.to_string())
}

pub(crate) fn native_env_remove(provider: &str) -> &'static [&'static str] {
    if provider == "claude" {
        crate::agent::claude::PROFILE_ENV_REMOVE
    } else {
        &[]
    }
}

pub(crate) fn selected(
    home: &Path,
    location: &Location,
    provider: &str,
    name: Option<&str>,
) -> Result<Option<ProfilePaths>, AgentError> {
    name.map(|name| AccountHome::for_location(home, location)?.resolve(provider, name))
        .transpose()
        .map_err(|message| AgentError::Rejected { message })
}

pub fn names(home: &Path, provider: &str) -> Vec<String> {
    AccountHome::native(home)
        .names(provider)
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accounts_keep_free_display_names() {
        let dir = tempfile::tempdir().unwrap();
        let home = AccountHome::native(dir.path());
        let folder = home.folder_for("claude", "仕事用");
        assert_eq!(folder, "account-1");
        home.create("claude", &folder).unwrap();
        home.set_label("claude", Some(&folder), " 仕事用 ").unwrap();
        home.set_label("claude", None, "個人").unwrap();
        assert_eq!(home.folder_for("claude", "別の"), "account-2");
        assert_eq!(home.folder_for("claude", "work"), "work");
        assert_eq!(home.names("claude").unwrap(), ["account-1"]);
        let labels = home.labels("claude");
        assert_eq!(display_name(&labels, Some("account-1")), "仕事用");
        assert_eq!(display_name(&labels, None), "個人");
        assert_eq!(display_name(&labels, Some("other")), "other");
        home.delete("claude", "account-1").unwrap();
        assert!(!home.labels("claude").contains_key("account-1"));
        home.set_label("claude", None, "").unwrap();
        assert_eq!(display_name(&home.labels("claude"), None), "既定のアカウント");
    }

    #[test]
    fn create_list_and_delete_in_a_temporary_home() {
        let dir = tempfile::tempdir().unwrap();
        let home = AccountHome::native(dir.path());
        assert!(home.names("codex").unwrap().is_empty());
        let work = home.create("codex", "work-2").unwrap();
        assert_eq!(
            work.host,
            dir.path().join(".hisyocode/codex-profiles/work-2")
        );
        assert_eq!(home.resolve("codex", "work-2").unwrap().host, work.host);
        home.create("codex", "first").unwrap();
        home.create("claude", "work-2").unwrap();
        std::fs::write(work.host.with_file_name("file"), []).unwrap();
        assert!(home.create("codex", "work-2").is_err());
        for name in ["", "../outside", "a/b", r"a\b", "a b"] {
            assert!(home.create("codex", name).is_err());
            assert!(home.delete("codex", name).is_err());
        }
        assert_eq!(names(dir.path(), "codex"), ["first", "work-2"]);
        home.delete("codex", "work-2").unwrap();
        assert!(!work.host.exists());
        assert_eq!(home.names("codex").unwrap(), ["first"]);
        assert_eq!(home.names("claude").unwrap(), ["work-2"]);
    }

    #[test]
    fn token_account_keeps_the_default_claude_folder_and_passes_its_token() {
        let dir = tempfile::tempdir().unwrap();
        let home = AccountHome::native(dir.path());
        home.create("claude", "t").unwrap();
        home.create("codex", "c").unwrap();
        assert!(home.save_token("codex", "c", "tok").is_err());
        assert!(home.save_token("claude", "t", "two words").is_err());
        assert!(!home.resolve("claude", "t").unwrap().uses_token());
        let profile = home.save_token("claude", "t", " sk-ant-oat01-abc\n").unwrap();
        assert!(profile.uses_token());
        assert_eq!(profile.config_host(), None);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(profile.host.join(CLAUDE_TOKEN_FILE)).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        home.save_token("claude", "t", "sk-ant-oat01-new").unwrap();
        let mut spec = CommandSpec { program: "claude".into(), args: vec![], cwd: None, env: vec![] };
        home.resolve("claude", "t").unwrap().configure("claude", &Location::Native, &mut spec);
        assert_eq!(spec.env, [("CLAUDE_CODE_OAUTH_TOKEN".to_owned(), "sk-ant-oat01-new".to_owned())]);
        let plain = home.create("claude", "plain").unwrap();
        assert_eq!(home.resolve("claude", "plain").unwrap().config_host(), Some(plain.host.as_path()));
    }

    #[test]
    fn switching_to_the_token_shares_history_and_merges_memory() {
        let dir = tempfile::tempdir().unwrap();
        let own = dir.path().join("own");
        let shared = dir.path().join("shared");
        let project = "-work-app";
        let id = "664d2f46-d0c5-4440-a544-0740c67bba56";
        std::fs::create_dir_all(own.join("projects").join(project).join("memory")).unwrap();
        std::fs::create_dir_all(shared.join("projects").join(project).join("memory")).unwrap();
        std::fs::write(own.join("projects").join(project).join(format!("{id}.jsonl")), "a\n").unwrap();
        std::fs::write(own.join("projects").join(project).join("memory/MEMORY.md"), "- [A](a.md)\n- [B](b.md)\n").unwrap();
        std::fs::write(own.join("projects").join(project).join("memory/b.md"), "b").unwrap();
        std::fs::write(shared.join("projects").join(project).join("memory/MEMORY.md"), "- [A](a.md)\n- [C](c.md)").unwrap();
        assert_eq!(share_claude_history(&own, &shared).unwrap(), 3);
        let memory = std::fs::read_to_string(shared.join("projects").join(project).join("memory/MEMORY.md")).unwrap();
        assert_eq!(memory, "- [A](a.md)\n- [C](c.md)\n- [B](b.md)\n");
        assert_eq!(share_claude_history(&own, &shared).unwrap(), 0);

        // Later turns written in the account's own folder follow on resume.
        let id = "11111111-2222-4333-8444-555555555555";
        let home = AccountHome::native(dir.path());
        let profile = home.create("claude", "t").unwrap();
        std::fs::create_dir_all(profile.host.join("projects").join(project)).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(20));
        std::fs::write(profile.host.join("projects").join(project).join(format!("{id}.jsonl")), "a\nb\n").unwrap();
        let plain = home.resolve("claude", "t").unwrap();
        sync_transcript(&plain, &shared.join("projects"), Some("/work/app"), id);
        assert!(!shared.join("projects").join(project).join(format!("{id}.jsonl")).exists());
        let token = home.save_token("claude", "t", "sk-ant-oat01-x").unwrap();
        sync_transcript(&token, &shared.join("projects"), Some("/work/app"), id);
        assert_eq!(std::fs::read_to_string(shared.join("projects").join(project).join(format!("{id}.jsonl"))).unwrap(), "a\nb\n");
    }

    #[test]
    fn wsl_profile_uses_its_distro_home_and_linux_environment() {
        let location = Location::Wsl {
            distro: "Ubuntu".into(),
        };
        let home =
            AccountHome::wsl(Path::new(r"C:\Users\me"), &location, "/home/test user").unwrap();
        for (provider, key) in [("codex", "CODEX_HOME"), ("claude", "CLAUDE_CONFIG_DIR")] {
            let profile = home.profile(provider, "work").unwrap();
            let linux = format!("/home/test user/.hisyocode/{provider}-profiles/work");
            assert_eq!(profile.cli, linux);
            assert_eq!(
                profile.host,
                PathBuf::from(r"\\wsl.localhost\Ubuntu\home\test user\.hisyocode")
                    .join(format!("{provider}-profiles"))
                    .join("work")
            );
            let mut spec = CommandSpec {
                program: provider.into(),
                args: vec!["start".into()],
                cwd: Some("/work".into()),
                env: vec![],
            };
            profile.configure(provider, &location, &mut spec);
            let launch =
                location::build_launch(&location, &spec, location::HostOs::Windows).unwrap();
            assert_eq!(&launch.args[..4], ["-d", "Ubuntu", "--cd", "/work"]);
            assert!(launch.args.contains(&format!("{key}={linux}")));
            assert!(launch.args.ends_with(&[provider.into(), "start".into()]));
            if provider == "claude" {
                assert!(launch
                    .args
                    .windows(2)
                    .any(|args| args == ["-u", "ANTHROPIC_API_KEY"]));
            }
        }
    }
}
