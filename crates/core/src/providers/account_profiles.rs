//! Named CLI homes, scoped to the provider and the location that runs it.

use crate::agent::location::{self, CommandSpec, DataPlacement, Location};
use crate::agent::AgentError;
use crate::session::thread_details::EnvEdit;
use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

pub const PROVIDERS: [&str; 2] = ["codex", "claude"];
static LAUNCH_WRITE: Mutex<()> = Mutex::new(());
pub(crate) const CODEX_FILE_AUTH: &str = r#"cli_auth_credentials_store="file""#;
/// What a Claude account folder links from the normal Claude folder, so every
/// account runs with the same settings, instructions, hooks, skills and
/// history. Sign-in is not shared: the CLI keeps it per account folder.
const CLAUDE_SHARED: [&str; 10] = [
    "settings.json", "CLAUDE.md", "keybindings.json", "hooks", "skills",
    "agents", "commands", "output-styles", "plugins", "projects",
];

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
    /// The normal Claude folder as seen by the CLI location.
    claude: Option<PathBuf>,
}

pub struct ProfilePaths {
    pub host: PathBuf,
    cli: String,
    shared: Option<PathBuf>,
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

    /// Background-reader variant that shares the `wsl_home` cache and negative-caches failures.
    pub fn for_location_cached(home: &Path, location: &Location) -> Result<Self, String> {
        match location {
            Location::Native => Ok(Self::native(home)),
            Location::Wsl { distro } => {
                let wsl_home = location::wsl_home_cached(distro).map_err(|err| err.to_string())?;
                Self::wsl(home, location, &wsl_home)
            }
        }
    }

    fn native(home: &Path) -> Self {
        Self {
            host: home.join(".hisyocode"),
            linux: None,
            // hisyocode itself may run with CLAUDE_CONFIG_DIR pointing at an account folder.
            claude: Some(crate::providers::provider_paths::ProviderPaths::resolve(home, &Location::Native)
                .ok()
                .map(|paths| paths.claude().to_path_buf())
                .filter(|path| !path.starts_with(home.join(".hisyocode")))
                .unwrap_or_else(|| home.join(".claude"))),
        }
    }

    fn wsl(home: &Path, location: &Location, wsl_home: &str) -> Result<Self, String> {
        let base =
            location::hisyocode_base(location, home, Some(wsl_home), DataPlacement::Location)
                .map_err(|err| err.to_string())?;
        Ok(Self {
            host: base.as_seen_by_host,
            linux: Some(base.as_seen_by_location),
            claude: Some(PathBuf::from(format!(
                "{}/.claude",
                wsl_home.trim_end_matches('/')
            ))),
        })
    }

    fn profile(&self, provider: &str, name: &str) -> Result<ProfilePaths, String> {
        if !supported(provider) {
            return Err("このプロバイダーではアカウントを追加できません".into());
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
        let shared = self.claude.clone().filter(|_| provider == "claude");
        Ok(ProfilePaths { host, cli, shared })
    }

    pub fn resolve(&self, provider: &str, name: &str) -> Result<ProfilePaths, String> {
        let profile = self.profile(provider, name)?;
        if !profile
            .host
            .symlink_metadata()
            .is_ok_and(|metadata| metadata.is_dir())
        {
            return Err(format!("{provider} のアカウント「{name}」が見つかりません"));
        }
        Ok(profile)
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
        crate::providers::provider_status::invalidate_account_path(provider, &profile.host);
        Ok(profile)
    }

    pub fn delete(&self, provider: &str, name: &str) -> Result<(), String> {
        let profile = self.resolve(provider, name)?;
        std::fs::remove_dir_all(&profile.host).map_err(|err| err.to_string())?;
        crate::providers::provider_status::invalidate_account_path(provider, &profile.host);
        // A stale label is harmless, so a failure here does not undo the delete.
        let _ = self.set_label(provider, Some(name), "");
        Ok(())
    }

    /// Reset the remembered launch account if it is the account just signed out or deleted.
    pub fn forget_claude(&self, name: &str) -> Result<(), String> {
        let home = self.host.parent().ok_or("実行場所のホームが見つかりません")?;
        crate::settings_catalog::update(|| {
            let defaults = crate::providers::defaults::load(home);
            if defaults.providers.get("claude").and_then(|choice| choice.account.as_deref()) == Some(name) {
                let models = crate::providers::model_catalog::snapshot(None).unwrap_or_default();
                crate::settings_catalog::set_provider_default(home, &models, "claude.account", "")?;
            }
            Ok(())
        })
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
            return Err("このプロバイダーではアカウントを追加できません".into());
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

impl ProfilePaths {
    pub(crate) fn cli_path(&self) -> &str {
        &self.cli
    }

    /// 端末の CLI をこのアカウントで動かすための環境変数。起動時と同じものを整える。
    pub fn terminal_env(&self, provider: &str) -> EnvEdit {
        match provider {
            "codex" => EnvEdit {
                set: vec![("CODEX_HOME".into(), self.cli.clone())],
                unset: Vec::new(),
                // アカウントの起動と同じく、サインインをファイルで持ち、OpenAI を使う。
                // 値は TOML でなければそのまま文字列になるので、シェルで引用符を扱わずに済む。
                flags: ["-c", "cli_auth_credentials_store=file", "-c", "model_provider=openai"].map(String::from).into(),
            },
            "claude" => EnvEdit {
                set: vec![
                    ("CLAUDE_CONFIG_DIR".into(), self.cli.clone()),
                    ("ANTHROPIC_CONFIG_DIR".into(), format!("{}/anthropic", self.cli)),
                ],
                unset: crate::agent::claude::PROFILE_ENV_REMOVE.iter().map(|name| (*name).to_owned()).collect(),
                flags: Vec::new(),
            },
            _ => EnvEdit::default(),
        }
    }

    pub(crate) fn configure(&self, provider: &str, location: &Location, spec: &mut CommandSpec) {
        match provider {
            "codex" => spec.env.push(("CODEX_HOME".into(), self.cli.clone())),
            "claude" => {
                spec.env
                    .push(("CLAUDE_CONFIG_DIR".into(), self.cli.clone()));
                spec.env.push((
                    "ANTHROPIC_CONFIG_DIR".into(),
                    format!("{}/anthropic", self.cli),
                ));
                if matches!(location, Location::Wsl { .. }) {
                    // Remove credentials inherited from the distro shell as well as from Windows.
                    let mut args = Vec::new();
                    for key in crate::agent::claude::PROFILE_ENV_REMOVE {
                        args.extend(["-u".into(), (*key).into()]);
                    }
                    if let Some(shared) = &self.shared {
                        // Create Linux symlinks in the distro, outside the UNC view.
                        args.extend([
                            "sh".into(),
                            "-c".into(),
                            WSL_LINK_SHARED_CLAUDE.into(),
                            "hisyocode-claude".into(),
                            shared.to_string_lossy().into_owned(),
                            self.cli.clone(),
                            CLAUDE_SHARED.join(" "),
                        ]);
                    }
                    args.push(std::mem::replace(&mut spec.program, "env".into()));
                    args.append(&mut spec.args);
                    spec.args = args;
                } else if let Some(shared) = &self.shared {
                    link_shared_claude(&self.host, shared);
                }
            }
            _ => unreachable!("profile provider"),
        }
    }
}

const WSL_LINK_SHARED_CLAUDE: &str = r#"
shared=$1
account=$2
for name in $3; do
    source=$shared/$name
    link=$account/$name
    [ -e "$source" ] && [ ! -L "$link" ] || continue
    if [ -e "$link" ]; then
        aside=$link.own
        [ ! -e "$aside" ] && [ ! -L "$aside" ] || continue
        if [ "$name" = projects ] && [ -d "$link" ]; then
            find "$link" -type f -exec sh -c '
                from=$1
                to=$2
                shift 2
                for file do
                    target=$to/${file#"$from"/}
                    if [ "${file##*/}" = MEMORY.md ] && [ -f "$target" ]; then
                        while IFS= read -r line || [ -n "$line" ]; do
                            case "$line" in *[![:space:]]*) ;; *) continue ;; esac
                            if grep -qxF -- "$line" "$target"; then
                                continue
                            else
                                [ "$?" -eq 1 ] || exit 1
                            fi
                            last_byte=$(tail -c 1 -- "$target") || exit 1
                            if [ -n "$last_byte" ]; then
                                printf "\n" >> "$target" || exit 1
                            fi
                            printf "%s\n" "$line" >> "$target" || exit 1
                        done < "$file" || exit 1
                    elif [ ! -e "$target" ] || [ "$file" -nt "$target" ]; then
                        mkdir -p -- "${target%/*}" && cp -T -- "$file" "$target" || exit 1
                    fi
                done
            ' hisyocode-projects "$link" "$source" {} + || continue
        fi
        mv -nT -- "$link" "$aside" || continue
    fi
    ln -sT -- "$source" "$link"
done
shift 3
exec "$@"
"#;

/// Points the account folder at the normal Claude folder's settings and
/// history. What the account had of its own is moved to `<name>.own`; its
/// history is first copied over so its threads keep resuming.
fn link_shared_claude(account: &Path, shared: &Path) {
    for name in CLAUDE_SHARED {
        let source = shared.join(name);
        let link = account.join(name);
        if !source.exists() {
            continue;
        }
        match link.symlink_metadata() {
            Ok(meta) if meta.file_type().is_symlink() => continue,
            Ok(meta) => {
                if name == "projects" && meta.is_dir() && copy_newer(&link, &source).is_err() {
                    continue;
                }
                let aside = account.join(format!("{name}.own"));
                if aside.symlink_metadata().is_ok() || std::fs::rename(&link, &aside).is_err() {
                    continue;
                }
            }
            Err(_) => {}
        }
        #[cfg(unix)]
        let linked = std::os::unix::fs::symlink(&source, &link);
        #[cfg(windows)]
        let linked = if source.is_dir() {
            std::os::windows::fs::symlink_dir(&source, &link)
        } else {
            std::os::windows::fs::symlink_file(&source, &link)
        };
        if let Err(error) = linked {
            crate::dlog::err("account.share_claude", &format!("{}: {error}", link.display()));
        }
    }
}

/// Copies files that are missing or older in `to`. Memory indexes are merged
/// line by line instead of replaced.
fn copy_newer(from: &Path, to: &Path) -> Result<(), String> {
    for entry in std::fs::read_dir(from).map_err(|err| err.to_string())? {
        let entry = entry.map_err(|err| err.to_string())?;
        let kind = entry.file_type().map_err(|err| err.to_string())?;
        let target = to.join(entry.file_name());
        if kind.is_dir() {
            copy_newer(&entry.path(), &target)?;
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
            }
            continue;
        }
        let modified = |path: &Path| std::fs::metadata(path).and_then(|meta| meta.modified()).ok();
        if target.exists() && modified(&target) >= modified(&entry.path()) {
            continue;
        }
        std::fs::create_dir_all(to).map_err(|err| err.to_string())?;
        std::fs::copy(entry.path(), &target).map_err(|err| err.to_string())?;
    }
    Ok(())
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

/// The last explicit choice belongs to the PC and CLI location running Claude.
pub fn last_claude(home: &Path, location: &Location) -> Option<String> {
    let accounts = AccountHome::for_location(home, location).ok()?;
    let prefs = crate::providers::defaults::load(accounts.host.parent()?);
    let name = prefs.providers.get("claude")?.account.as_ref()?;
    accounts.resolve("claude", name).ok().map(|_| name.clone())
}

pub fn remember_claude(home: &Path, location: &Location, name: Option<&str>) -> Result<(), String> {
    let accounts = AccountHome::for_location(home, location)?;
    if let Some(name) = name {
        accounts.resolve("claude", name)?;
    }
    let home = accounts.host.parent().ok_or("実行場所のホームが見つかりません")?;
    crate::settings_catalog::update(|| {
        let models = crate::providers::model_catalog::snapshot(None).unwrap_or_default();
        crate::settings_catalog::set_provider_default(home, &models, "claude.account", name.unwrap_or_default())
    })
}

pub fn names(home: &Path, provider: &str) -> Result<Vec<String>, String> {
    AccountHome::native(home).names(provider)
}

/// 新規スレッドで使うアカウントを設定から選ぶ。
pub fn launch_choice_from(
    defaults: &crate::providers::defaults::Defaults,
    prefs: &crate::ui_prefs::UiPrefs,
    last: &BTreeMap<String, String>,
    provider: &str,
    location: &Location,
) -> Option<String> {
    if *location != Location::Native || !supported(provider) {
        return None;
    }
    if let Some(account) = last.get(&format!("{provider}@native")) {
        return (!account.is_empty()).then(|| account.clone());
    }
    if let Some(choice) = prefs.new_thread.as_ref().filter(|choice| {
        choice.provider.as_ref().is_some_and(|id| id.0 == provider)
            && choice.location == *location
            && choice.remote.is_none()
    }) {
        return choice.account_profile.clone();
    }
    defaults.providers.get(provider).and_then(|choice| choice.account.as_ref())
        .filter(|account| !account.is_empty()).cloned()
}

/// 成功した新規スレッドで使ったアカウントを記録する。
/// Claude は明示して選んだものだけを `remember_claude` で覚える。
pub fn remember_launch(home: &Path, provider: &str, location: &Location, account: Option<&str>) {
    if provider == "claude" || *location != Location::Native || !supported(provider) {
        return;
    }
    let _guard = LAUNCH_WRITE.lock().unwrap_or_else(|error| error.into_inner());
    let mut launches = last_launches(home);
    launches.insert(format!("{provider}@native"), account.unwrap_or_default().to_owned());
    let dir = home.join(".hisyocode");
    let result = (|| {
        crate::events::ensure_dir(&dir)?;
        let bytes = serde_json::to_vec_pretty(&launches).map_err(|_| "起動アカウントを保存できませんでした")?;
        crate::events::save_atomic(&dir, &dir.join("launch-accounts.json"), &bytes)
    })();
    if let Err(error) = result {
        crate::dlog::err("account_profiles.remember_launch", error);
    }
}

/// 新規スレッドで最後に使ったアカウントを読み込む。
pub fn last_launches(home: &Path) -> BTreeMap<String, String> {
    std::fs::read(home.join(".hisyocode/launch-accounts.json"))
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default()
}

/// 新規スレッドのアカウント設定を読み込む。Claude は実行先で最後に選んだものを使う。
pub fn launch_choice(home: &Path, provider: &str, location: &Location) -> Option<String> {
    if provider == "claude" {
        return last_claude(home, location);
    }
    launch_choice_from(
        &crate::providers::defaults::load(home),
        &crate::ui_prefs::load(home),
        &last_launches(home),
        provider,
        location,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn forgetting_the_selected_claude_account_restores_the_cli_default() {
        let home = tempfile::tempdir().unwrap();
        let accounts = AccountHome::native(home.path());
        accounts.create("claude", "work").unwrap();
        accounts.create("claude", "personal").unwrap();
        remember_claude(home.path(), &Location::Native, Some("work")).unwrap();

        accounts.forget_claude("personal").unwrap();
        assert_eq!(last_claude(home.path(), &Location::Native).as_deref(), Some("work"));

        accounts.forget_claude("work").unwrap();
        assert_eq!(last_claude(home.path(), &Location::Native), None);
        assert_eq!(accounts.names("claude").unwrap(), ["personal", "work"]);
    }

    fn saved_codex_choice() -> crate::ui_prefs::UiPrefs {
        let mut prefs = crate::ui_prefs::UiPrefs::default();
        prefs.new_thread = Some(crate::ui_prefs::NewThreadChoice {
            service_tier: None,
            account_profile: Some("new-codex".into()),
            location: Location::Native,
            remote: None,
            provider: Some(crate::agent::ProviderId("codex".into())),
            model: Some("opus".into()),
            effort: Some("medium".into()),
            ultracode: false,
            permission: crate::session::PermissionMode::Auto,
        });
        prefs
    }

    #[test]
    fn launch_choice_uses_saved_native_codex_account_when_defaults_have_no_provider_entry() {
        let defaults = crate::providers::defaults::Defaults::default();
        let prefs = saved_codex_choice();
        assert_eq!(launch_choice_from(&defaults, &prefs, &BTreeMap::new(), "codex", &Location::Native).as_deref(), Some("new-codex"));

        let home = tempfile::tempdir().unwrap();
        crate::providers::defaults::save(home.path(), &defaults).unwrap();
        crate::ui_prefs::save(home.path(), &prefs).unwrap();
        assert_eq!(launch_choice(home.path(), "codex", &Location::Native).as_deref(), Some("new-codex"));
    }

    #[test]
    fn launch_choice_saved_account_overrides_empty_provider_default() {
        let mut defaults = crate::providers::defaults::Defaults::default();
        defaults.providers.insert("codex".into(), crate::providers::defaults::ProviderDefaults {
            account: Some(String::new()), ..Default::default()
        });
        assert_eq!(launch_choice_from(&defaults, &saved_codex_choice(), &BTreeMap::new(), "codex", &Location::Native).as_deref(), Some("new-codex"));
    }

    #[test]
    fn launch_choice_uses_provider_default_only_without_matching_history() {
        let mut defaults = crate::providers::defaults::Defaults::default();
        defaults.providers.insert("codex".into(), crate::providers::defaults::ProviderDefaults {
            account: Some("work".into()), ..Default::default()
        });
        let mut prefs = saved_codex_choice();
        assert_eq!(launch_choice_from(&defaults, &prefs, &BTreeMap::new(), "codex", &Location::Native).as_deref(), Some("new-codex"));
        prefs.new_thread.as_mut().unwrap().account_profile = None;
        assert_eq!(launch_choice_from(&defaults, &prefs, &BTreeMap::new(), "codex", &Location::Native), None);
        prefs.new_thread.as_mut().unwrap().provider = Some(crate::agent::ProviderId("claude".into()));
        assert_eq!(launch_choice_from(&defaults, &prefs, &BTreeMap::new(), "codex", &Location::Native).as_deref(), Some("work"));
    }

    #[test]
    fn launch_choice_requires_matching_provider_and_native_location() {
        let defaults = crate::providers::defaults::Defaults::default();
        let mut prefs = saved_codex_choice();
        prefs.new_thread.as_mut().unwrap().provider = Some(crate::agent::ProviderId("claude".into()));
        assert_eq!(launch_choice_from(&defaults, &prefs, &BTreeMap::new(), "codex", &Location::Native), None);
        assert_eq!(launch_choice_from(&defaults, &saved_codex_choice(), &BTreeMap::new(), "codex", &Location::Wsl { distro: "Ubuntu".into() }), None);
    }

    #[test]
    fn last_launch_overrides_new_thread_choice_and_explicit_default_is_preserved() {
        let defaults = crate::providers::defaults::Defaults::default();
        let prefs = saved_codex_choice();
        let work = BTreeMap::from([("codex@native".into(), "work".into())]);
        assert_eq!(launch_choice_from(&defaults, &prefs, &work, "codex", &Location::Native).as_deref(), Some("work"));
        let default = BTreeMap::from([("codex@native".into(), String::new())]);
        assert_eq!(launch_choice_from(&defaults, &prefs, &default, "codex", &Location::Native), None);
        let claude = BTreeMap::from([("claude@native".into(), "work".into())]);
        assert_eq!(launch_choice_from(&defaults, &prefs, &claude, "codex", &Location::Native).as_deref(), Some("new-codex"));
    }

    #[test]
    fn remember_launch_round_trips() {
        let home = tempfile::tempdir().unwrap();
        remember_launch(home.path(), "codex", &Location::Native, Some("work"));
        assert_eq!(last_launches(home.path()).get("codex@native").map(String::as_str), Some("work"));
        remember_launch(home.path(), "codex", &Location::Native, None);
        assert_eq!(last_launches(home.path()).get("codex@native").map(String::as_str), Some(""));
    }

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
        assert_eq!(names(dir.path(), "codex").unwrap(), ["first", "work-2"]);
        home.delete("codex", "work-2").unwrap();
        assert!(!work.host.exists());
        assert_eq!(home.names("codex").unwrap(), ["first"]);
        assert_eq!(home.names("claude").unwrap(), ["work-2"]);
    }

    #[cfg(unix)]
    #[test]
    fn claude_accounts_share_the_normal_folder_but_not_the_sign_in() {
        let dir = tempfile::tempdir().unwrap();
        let shared = dir.path().join(".claude");
        let project = "-work-app";
        std::fs::create_dir_all(shared.join("projects").join(project).join("memory")).unwrap();
        std::fs::write(shared.join("settings.json"), "{}").unwrap();
        std::fs::write(shared.join("projects").join(project).join("memory/MEMORY.md"), "- [A](a.md)\n").unwrap();
        let home = AccountHome { host: dir.path().join(".hisyocode"), linux: None, claude: Some(shared.clone()) };
        let profile = home.create("claude", "work").unwrap();
        std::fs::write(profile.host.join("settings.json"), "{\"own\":1}").unwrap();
        std::fs::write(profile.host.join(".credentials.json"), "secret").unwrap();
        std::fs::create_dir_all(profile.host.join("projects").join(project).join("memory")).unwrap();
        std::fs::write(profile.host.join("projects").join(project).join("a.jsonl"), "turn").unwrap();
        std::fs::write(profile.host.join("projects").join(project).join("memory/MEMORY.md"), "- [B](b.md)\n").unwrap();

        let mut spec = CommandSpec { program: "claude".into(), args: vec![], cwd: None, env: vec![] };
        home.resolve("claude", "work").unwrap().configure("claude", &Location::Native, &mut spec);
        assert_eq!(spec.env[0], ("CLAUDE_CONFIG_DIR".to_owned(), profile.cli_path().to_owned()));
        assert_eq!(std::fs::read_link(profile.host.join("settings.json")).unwrap(), shared.join("settings.json"));
        assert_eq!(std::fs::read_to_string(profile.host.join("settings.json.own")).unwrap(), "{\"own\":1}");
        assert_eq!(std::fs::read_link(profile.host.join("projects")).unwrap(), shared.join("projects"));
        assert_eq!(std::fs::read_to_string(shared.join("projects").join(project).join("a.jsonl")).unwrap(), "turn");
        assert_eq!(
            std::fs::read_to_string(shared.join("projects").join(project).join("memory/MEMORY.md")).unwrap(),
            "- [A](a.md)\n- [B](b.md)\n",
        );
        assert!(!profile.host.join("CLAUDE.md").exists(), "nothing to link");
        assert_eq!(std::fs::read_to_string(profile.host.join(".credentials.json")).unwrap(), "secret");
        // Linking again changes nothing.
        home.resolve("claude", "work").unwrap().configure("claude", &Location::Native, &mut spec);
        assert!(std::fs::symlink_metadata(profile.host.join("projects")).unwrap().file_type().is_symlink());
    }

    #[test]
    fn terminal_env_points_the_cli_at_the_account_folder() {
        let dir = tempfile::tempdir().unwrap();
        let home = AccountHome { host: dir.path().join(".hisyocode"), linux: None, claude: None };
        let codex = home.create("codex", "work").unwrap().terminal_env("codex");
        assert_eq!(codex.set.len(), 1);
        assert_eq!(codex.set[0].0, "CODEX_HOME");
        assert!(codex.unset.is_empty());
        assert_eq!(codex.flags.len(), 4);
        let claude = home.create("claude", "work").unwrap().terminal_env("claude");
        let names: Vec<_> = claude.set.iter().map(|(name, _)| name.as_str()).collect();
        assert_eq!(names, ["CLAUDE_CONFIG_DIR", "ANTHROPIC_CONFIG_DIR"]);
        assert!(claude.unset.contains(&"ANTHROPIC_API_KEY".to_owned()));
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
                let wrapper = launch
                    .args
                    .windows(2)
                    .position(|args| args == ["sh", "-c"])
                    .unwrap();
                assert!(launch.args[..wrapper]
                    .windows(2)
                    .any(|args| args == ["-u", "ANTHROPIC_API_KEY"]));
                assert_eq!(
                    &launch.args[wrapper + 2..launch.args.len() - 2],
                    [
                        WSL_LINK_SHARED_CLAUDE,
                        "hisyocode-claude",
                        "/home/test user/.claude",
                        &linux,
                        &CLAUDE_SHARED.join(" "),
                    ],
                );
            } else {
                assert_eq!(
                    &launch.args[8..],
                    [
                        "env".into(),
                        format!("{key}={linux}"),
                        provider.into(),
                        "start".into()
                    ],
                );
            }
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn wsl_claude_shares_settings_and_projects_but_keeps_sign_in() {
        use std::fs;
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().unwrap();
        let wsl_home = dir.path().join("test user");
        let location = Location::Wsl {
            distro: "Ubuntu".into(),
        };
        let home = AccountHome::wsl(dir.path(), &location, wsl_home.to_str().unwrap()).unwrap();
        let profile = home.profile("claude", "work").unwrap();
        let account = Path::new(profile.cli_path());
        let shared = wsl_home.join(".claude");
        let account_project = account.join("projects/-work app");
        let shared_project = shared.join("projects/-work app");
        fs::create_dir_all(account_project.join("memory")).unwrap();
        fs::create_dir_all(shared_project.join("memory")).unwrap();
        fs::create_dir(shared.join("hooks")).unwrap();
        fs::create_dir(shared.join("skills")).unwrap();
        symlink("missing-skills", account.join("skills")).unwrap();
        for (path, contents) in [
            (shared.join("settings.json"), "shared settings"),
            (account.join("settings.json"), "account settings"),
            (shared.join("keybindings.json"), "shared keys"),
            (account.join("keybindings.json"), "account keys"),
            (account.join("keybindings.json.own"), "existing backup"),
            (shared.join(".credentials.json"), "shared sign-in"),
            (account.join(".credentials.json"), "account sign-in"),
            (shared_project.join("memory/MEMORY.md"), "- [A](a.md)"),
            (
                account_project.join("memory/MEMORY.md"),
                "- [A](a.md)\n \n- [B](b.md)",
            ),
            (account_project.join("new.jsonl"), "new transcript"),
            (account_project.join("replace.jsonl"), "newer transcript"),
            (shared_project.join("replace.jsonl"), "old transcript"),
            (account_project.join("keep.jsonl"), "old transcript"),
            (shared_project.join("keep.jsonl"), "newer shared transcript"),
        ] {
            fs::write(path, contents).unwrap();
        }
        for path in [
            shared_project.join("replace.jsonl"),
            account_project.join("keep.jsonl"),
        ] {
            fs::File::options()
                .write(true)
                .open(path)
                .unwrap()
                .set_modified(std::time::UNIX_EPOCH)
                .unwrap();
        }

        let mut spec = CommandSpec {
            program: "sh".into(),
            args: [
                "-c",
                r#"[ -z "${ANTHROPIC_API_KEY+x}" ] || exit 1; printf '%s\0' "$CLAUDE_CONFIG_DIR" "$@""#,
                "test-claude",
                "argument with 'quotes' and $sign",
                "",
            ].into_iter().map(str::to_owned).collect(),
            cwd: None,
            env: vec![],
        };
        profile.configure("claude", &location, &mut spec);
        for _ in 0..2 {
            let output = std::process::Command::new(&spec.program)
                .args(&spec.args)
                .envs(spec.env.iter().cloned())
                .env("ANTHROPIC_API_KEY", "inherited")
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            assert!(
                output.stderr.is_empty(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            assert_eq!(
                output.stdout,
                format!(
                    "{}\0argument with 'quotes' and $sign\0\0",
                    account.display()
                )
                .as_bytes()
            );
            for name in ["settings.json", "hooks", "projects"] {
                assert_eq!(
                    fs::read_link(account.join(name)).unwrap(),
                    shared.join(name)
                );
            }
            assert_eq!(
                fs::read_link(account.join("skills")).unwrap(),
                Path::new("missing-skills")
            );
            assert!(!account.join("CLAUDE.md").exists());
            for (path, contents) in [
                (account.join("settings.json.own"), "account settings"),
                (account.join("keybindings.json"), "account keys"),
                (account.join("keybindings.json.own"), "existing backup"),
                (shared.join(".credentials.json"), "shared sign-in"),
                (account.join(".credentials.json"), "account sign-in"),
                (shared_project.join("new.jsonl"), "new transcript"),
                (shared_project.join("replace.jsonl"), "newer transcript"),
                (shared_project.join("keep.jsonl"), "newer shared transcript"),
                (
                    account.join("projects.own/-work app/keep.jsonl"),
                    "old transcript",
                ),
                (
                    shared_project.join("memory/MEMORY.md"),
                    "- [A](a.md)\n- [B](b.md)\n",
                ),
            ] {
                assert_eq!(
                    fs::read_to_string(&path).unwrap(),
                    contents,
                    "{}",
                    path.display()
                );
            }
        }
    }
}
