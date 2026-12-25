//! Claude Code command discovery before init and descriptions for reported names.

use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use serde_json::Value;
use yaml_rust2::{Yaml, YamlLoader};

use super::location::{self, HostOs, Location};
use super::SlashCommand;
use crate::session::session_hooks::{installation_applies, installation_path, system_directory, Provider};

// Built-in commands and skills reported by Claude Code's SDK system/init.
const BUILTINS: &[(&str, &str)] = &[
    ("__remote-workflow", "サーバーから受け取ったワークフローを実行"),
    ("advisor", "別のモデルに相談"),
    ("agents", "サブエージェントを管理"),
    ("auto-mode-setup", "自動モードを設定"),
    ("autocompact", "自動圧縮の開始位置を設定"),
    ("batch", "大きな変更を分けて並行実装"),
    ("claude-api", "Claude API と SDK の使い方"),
    ("claude-approvals", "操作の許可ルールを設定"),
    ("clear", "会話をリセット"),
    ("code-review", "コードの変更をレビュー"),
    ("color", "入力バーの色を変更"),
    ("compact", "会話を圧縮"),
    ("config", "設定を変更"),
    ("context", "コンテキスト使用量を表示"),
    ("dataviz", "グラフや図を作る"),
    ("debug", "デバッグログを有効化"),
    ("deep-research", "情報源を調べて出典付きでまとめる"),
    ("design", "デザインへのアクセスを管理"),
    ("design-consent", "デザインへのアクセスを許可"),
    ("design-revoke", "デザインへのアクセス許可を取り消す"),
    ("design-sync", "デザインシステムを同期"),
    ("doctor", "Claude Code の動作を診断"),
    ("effort", "推論の強さを変更"),
    ("fast", "高速モードを切り替え"),
    ("fewer-permission-prompts", "よく使う読み取り操作の許可を整理"),
    ("focus", "表示する会話内容を絞る"),
    ("goal", "目標を設定"),
    ("heapdump", "ヒープの状態をファイルに保存"),
    ("import", "別のエージェントから設定を取り込む"),
    ("init", "プロジェクトの CLAUDE.md を作成"),
    ("insights", "セッションの分析レポートを作成"),
    ("list-agents", "エージェントを一覧表示"),
    ("loop", "コマンドを定期実行"),
    ("mcp", "MCP サーバーを管理"),
    ("model", "モデルを選択"),
    ("output-style", "出力スタイルを選ぶ"),
    ("plugin-authoring", "Claude Code のプラグインを作る"),
    ("recap", "セッションの要約を表示"),
    ("reload-plugins", "プラグインを読み込み直す"),
    ("reload-skills", "スキルを読み込み直す"),
    ("rename", "会話名を変更"),
    ("run", "アプリを起動して操作"),
    ("run-skill-generator", "アプリの起動手順をスキルにする"),
    ("security-review", "変更のセキュリティを確認"),
    ("simplify", "コードを整理"),
    ("skill-doctor", "読み込まれたスキルの使用状況を表示"),
    ("team-onboarding", "チーム向けの利用ガイドを作成"),
    ("update-config", "Claude Code の設定を更新"),
    ("usage", "使用量とセッション費用を表示"),
    ("verify", "変更を実際に動かして確認"),
    ("workflow-authoring", "ワークフローを書く"),
    ("workflow-launch-exec", "サーバーから引き継いだワークフローを実行"),
];

pub fn builtin_commands() -> &'static [SlashCommand] {
    static COMMANDS: LazyLock<Vec<SlashCommand>> = LazyLock::new(|| {
        BUILTINS.iter().map(|&(name, description)| SlashCommand {
            name: name.into(),
            description: description.into(),
        }).collect()
    });
    COMMANDS.as_slice()
}

#[derive(Default)]
struct Catalog {
    described: BTreeMap<String, String>,
    aliases: BTreeMap<String, String>,
}

impl Catalog {
    fn insert(&mut self, name: String, description: String) {
        self.described.entry(name).or_insert(description);
    }

    fn description(&self, name: &str) -> String {
        self.described
            .get(name)
            .or_else(|| self.aliases.get(name))
            .cloned()
            .or_else(|| {
                BUILTINS
                    .iter()
                    .find_map(|(id, text)| (*id == name).then(|| (*text).to_owned()))
            })
            .unwrap_or_default()
    }

    fn skill(&mut self, path: &Path, directory_name: &str, namespace: Option<&str>) {
        let Ok(raw) = fs::read_to_string(path) else {
            return;
        };
        let metadata = frontmatter(&raw);
        if metadata["user-invocable"].as_bool() == Some(false) {
            return;
        }
        let name = metadata["name"]
            .as_str()
            .filter(|name| !name.is_empty())
            .unwrap_or(directory_name);
        let description = description(&metadata);
        let qualified = qualify(namespace, name);
        let alias = qualify(namespace, directory_name);
        if alias != qualified {
            self.aliases
                .entry(alias)
                .or_insert_with(|| description.clone());
        }
        self.insert(qualified, description);
    }

    fn skills(&mut self, dir: &Path, namespace: Option<&str>) {
        for entry in fs::read_dir(dir)
            .into_iter()
            .flatten()
            .filter_map(Result::ok)
        {
            let name = entry.file_name();
            let Some(name) = name.to_str().filter(|name| !name.starts_with('.')) else {
                continue;
            };
            self.skill(&entry.path().join("SKILL.md"), name, namespace);
        }
    }

    fn command(&mut self, path: &Path, name: &str, namespace: Option<&str>) {
        let Ok(raw) = fs::read_to_string(path) else {
            return;
        };
        let metadata = frontmatter(&raw);
        if metadata["user-invocable"].as_bool() != Some(false) {
            self.insert(qualify(namespace, name), description(&metadata));
        }
    }

    fn commands(&mut self, dir: &Path, namespace: Option<&str>) {
        for entry in walkdir::WalkDir::new(dir)
            .follow_links(true)
            .sort_by_file_name()
            .into_iter()
            .filter_entry(|entry| {
                entry.depth() == 0 || !entry.file_name().to_string_lossy().starts_with('.')
            })
            .filter_map(Result::ok)
        {
            if !entry.file_type().is_file()
                || entry.path().extension().is_none_or(|ext| ext != "md")
            {
                continue;
            }
            let Ok(relative) = entry.path().strip_prefix(dir) else {
                continue;
            };
            let name = relative
                .with_extension("")
                .iter()
                .map(|part| part.to_string_lossy())
                .collect::<Vec<_>>()
                .join(":");
            self.command(entry.path(), &name, namespace);
        }
    }

    fn plugin(&mut self, root: &Path, namespace: &str) {
        let scope = Some(namespace);
        self.skills(&root.join("skills"), scope);
        self.commands(&root.join("commands"), scope);
        self.skill(&root.join("SKILL.md"), namespace, scope);
        let manifest = read_json(&root.join(".claude-plugin/plugin.json"));
        for path in manifest_paths(&manifest["skills"]) {
            let path = root.join(path);
            if path.is_file() {
                if let Some(name) = path
                    .parent()
                    .and_then(Path::file_name)
                    .and_then(|name| name.to_str())
                {
                    self.skill(&path, name, scope);
                }
            } else if let Some(name) = path.file_name().and_then(|name| name.to_str()) {
                self.skill(&path.join("SKILL.md"), name, scope);
                self.skills(&path, scope);
            }
        }
        for path in manifest_paths(&manifest["commands"]) {
            let path = root.join(path);
            if path.is_dir() {
                self.commands(&path, scope);
            } else if let Some(name) = path.file_stem().and_then(|name| name.to_str()) {
                self.command(&path, name, scope);
            }
        }
        for (name, entry) in manifest["commands"].as_object().into_iter().flatten() {
            let description = entry["description"]
                .as_str()
                .map(str::to_owned)
                .unwrap_or_else(|| {
                    entry["source"]
                        .as_str()
                        .and_then(|path| fs::read_to_string(root.join(path)).ok())
                        .map_or_else(String::new, |raw| description(&frontmatter(&raw)))
                });
            self.insert(qualify(scope, name), description);
        }
    }
}

fn qualify(namespace: Option<&str>, name: &str) -> String {
    match namespace {
        Some(prefix)
            if !name
                .strip_prefix(prefix)
                .is_some_and(|rest| rest.starts_with(':')) =>
        {
            format!("{prefix}:{name}")
        }
        _ => name.to_owned(),
    }
}

fn frontmatter(raw: &str) -> Yaml {
    let raw = raw.trim_start_matches('\u{feff}');
    let Some((start, body)) = raw.split_once('\n') else {
        return Yaml::BadValue;
    };
    if start.trim_end() != "---" {
        return Yaml::BadValue;
    }
    let Some(end) = body.lines().position(|line| line.trim_end() == "---") else {
        return Yaml::BadValue;
    };
    let metadata = body.lines().take(end).collect::<Vec<_>>().join("\n");
    YamlLoader::load_from_str(&metadata)
        .ok()
        .and_then(|docs| docs.into_iter().next())
        .unwrap_or(Yaml::BadValue)
}

fn description(metadata: &Yaml) -> String {
    metadata["description"]
        .as_str()
        .unwrap_or_default()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn manifest_paths(value: &Value) -> impl Iterator<Item = &str> {
    value
        .as_array()
        .map_or(std::slice::from_ref(value), Vec::as_slice)
        .iter()
        .filter_map(Value::as_str)
}

fn read_json(path: &Path) -> Value {
    fs::read(path)
        .ok()
        .and_then(|raw| serde_json::from_slice(&raw).ok())
        .unwrap_or_default()
}

struct Paths {
    home: PathBuf,
    user: PathBuf,
    cwd: Option<PathBuf>,
    additional: Vec<PathBuf>,
    managed: Option<PathBuf>,
}

impl Paths {
    fn resolve(location: &Location, cwd: Option<&Path>, additional: &[String]) -> Option<Self> {
        let host_path = |path: &Path| match location {
            Location::Native => Some(path.to_owned()),
            Location::Wsl { distro } => {
                let linux =
                    location::location_cwd(&path.to_string_lossy(), location, HostOs::current())
                        .ok()?;
                location::wsl_unc(&linux, distro).ok().map(PathBuf::from)
            }
        };
        let (home, user, managed) = match location {
            Location::Native => {
                let home = crate::sys::home_dir();
                let user = std::env::var_os("CLAUDE_CONFIG_DIR")
                    .filter(|dir| !dir.is_empty())
                    .map(PathBuf::from)
                    .map(|dir| cwd.map_or_else(|| dir.clone(), |cwd| cwd.join(&dir)))
                    .unwrap_or_else(|| home.join(".claude"));
                (home, user, system_directory(Provider::Claude))
            }
            Location::Wsl { distro } => {
                let args = vec![
                    "-d".into(),
                    distro.clone(),
                    "--exec".into(),
                    "bash".into(),
                    "-lc".into(),
                    r#"printf '%s\n%s' "$HOME" "${CLAUDE_CONFIG_DIR:-$HOME/.claude}""#.into(),
                ];
                let bytes = location::capture_wsl(&args).ok()?;
                let values = location::decode_wsl_text(&bytes);
                let (home, user) = values.split_once('\n')?;
                let home = Path::new(home.trim_end_matches('\r'));
                let user = Path::new(user);
                let user = if user.to_string_lossy().starts_with('/') {
                    user.to_owned()
                } else {
                    let cwd = location::location_cwd(
                        &cwd?.to_string_lossy(),
                        location,
                        HostOs::current(),
                    )
                    .ok()?;
                    PathBuf::from(cwd).join(user)
                };
                (
                    host_path(home)?,
                    host_path(&user)?,
                    host_path(Path::new("/etc/claude-code")),
                )
            }
        };
        Some(Self {
            home,
            user,
            managed,
            cwd: cwd.and_then(host_path),
            additional: additional
                .iter()
                .filter_map(|path| host_path(Path::new(path)))
                .collect(),
        })
    }

    fn catalog(&self, reported_plugins: Option<&[Value]>) -> Catalog {
        let mut catalog = Catalog::default();
        let project = self
            .cwd
            .as_deref()
            .into_iter()
            .flat_map(Path::ancestors)
            .take_while(|path| *path != self.home && path.parent().is_some())
            .scan(false, |done, path| {
                if *done {
                    return None;
                }
                *done = path.join(".git").exists();
                Some(path.join(".claude"))
            })
            .collect::<Vec<_>>();
        let roots = self
            .managed
            .iter()
            .chain(std::iter::once(&self.user))
            .chain(&project);
        for root in roots.clone() {
            catalog.skills(&root.join("skills"), None);
        }
        for root in roots {
            catalog.commands(&root.join("commands"), None);
        }
        for folder in &self.additional {
            let mut added = Catalog::default();
            let config = folder.join(".claude");
            added.skills(&config.join("skills"), None);
            catalog.aliases.extend(added.aliases);
            for (name, description) in added.described {
                let prefix = folder.file_name().and_then(|name| name.to_str());
                let name = if catalog.described.contains_key(&name) {
                    qualify(prefix, &name)
                } else {
                    name
                };
                catalog.insert(name, description);
            }
        }

        if let Some(plugins) = reported_plugins {
            for plugin in plugins {
                if let Some((name, path)) = plugin["name"].as_str().zip(plugin["path"].as_str()) {
                    if let Some(root) = installation_path(&self.user, path) {
                        catalog.plugin(&root, name);
                    }
                }
            }
        } else {
            let mut enabled = BTreeMap::new();
            let mut settings = vec![self.user.join("settings.json")];
            for root in project.iter().rev() {
                settings.extend([root.join("settings.json"), root.join("settings.local.json")]);
            }
            if let Some(managed) = &self.managed {
                settings.push(managed.join("managed-settings.json"));
            }
            for path in settings {
                if let Some(plugins) = read_json(&path)["enabledPlugins"].as_object() {
                    enabled.extend(plugins.iter().filter_map(|(key, value)| {
                        value.as_bool().map(|enabled| (key.clone(), enabled))
                    }));
                }
            }
            let installed = read_json(&self.user.join("plugins/installed_plugins.json"));
            for (key, enabled) in enabled {
                if !enabled {
                    continue;
                }
                let entry = installed["plugins"][&key]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter(|entry| installation_applies(entry, self.cwd.as_deref()))
                    .max_by_key(|entry| match entry["scope"].as_str() {
                        Some("local") => 2,
                        Some("project") => 1,
                        _ => 0,
                    });
                if let Some(root) = entry
                    .and_then(|entry| entry["installPath"].as_str())
                    .and_then(|path| installation_path(&self.user, path))
                {
                    let manifest = read_json(&root.join(".claude-plugin/plugin.json"));
                    let namespace = manifest["name"]
                        .as_str()
                        .unwrap_or_else(|| key.split('@').next().unwrap_or(&key));
                    catalog.plugin(&root, namespace);
                }
            }
        }
        catalog
    }
}

pub fn discover(
    location: &Location,
    cwd: Option<&Path>,
    additional: &[String],
) -> Vec<SlashCommand> {
    let _span = crate::dlog::slow("claude.commands.discover");
    let mut catalog = Paths::resolve(location, cwd, additional)
        .map_or_else(Catalog::default, |paths| paths.catalog(None));
    for (name, description) in BUILTINS {
        catalog.insert((*name).into(), (*description).into());
    }
    crate::dlog::kv(
        "claude.commands.discover",
        &[("count", &catalog.described.len().to_string())],
    );
    catalog
        .described
        .into_iter()
        .map(|(name, description)| SlashCommand { name, description })
        .collect()
}

#[derive(Default, PartialEq, Eq)]
pub(super) struct Report {
    names: Vec<String>,
    plugins: Option<Vec<Value>>,
    cwd: Option<PathBuf>,
}

impl Report {
    pub(super) fn from_init(value: &Value) -> Option<Self> {
        if !value["slash_commands"].is_array() && !value["skills"].is_array() {
            return None;
        }
        let mut seen = HashSet::new();
        let names = [&value["slash_commands"], &value["skills"]]
            .into_iter()
            .filter_map(Value::as_array)
            .flatten()
            .filter_map(Value::as_str)
            .filter(|name| !name.is_empty() && seen.insert(*name))
            .map(str::to_owned)
            .collect();
        Some(Self {
            names,
            plugins: value["plugins"].as_array().cloned(),
            cwd: value["cwd"].as_str().map(PathBuf::from),
        })
    }

    pub(super) fn command_names(&self, previous: &[SlashCommand]) -> Vec<SlashCommand> {
        let fallback = Catalog::default();
        self.names.iter().map(|name| SlashCommand {
            name: name.clone(),
            description: previous.iter().find(|command| command.name == *name && !command.description.is_empty())
                .map_or_else(|| fallback.description(name), |command| command.description.clone()),
        }).collect()
    }

    pub(super) fn commands(
        &self,
        location: &Location,
        cwd: Option<&Path>,
        additional: &[String],
    ) -> Vec<SlashCommand> {
        let catalog = Paths::resolve(location, self.cwd.as_deref().or(cwd), additional)
            .map_or_else(Catalog::default, |paths| {
                paths.catalog(self.plugins.as_deref())
            });
        self.names
            .iter()
            .map(|name| SlashCommand {
                name: name.clone(),
                description: catalog.description(name),
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn write(root: &Path, relative: &str, contents: &str) {
        let path = root.join(relative);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, contents).unwrap();
    }

    #[test]
    fn init_command_names_keep_previous_descriptions_before_discovery() {
        let report = Report::from_init(&json!({
            "slash_commands": ["compact", "project-command", "undiscovered", "compact"],
        })).unwrap();
        let previous = [SlashCommand { name: "project-command".into(), description: "Project".into() }];
        let commands = report.command_names(&previous);
        assert_eq!(commands.iter().map(|command| command.name.as_str()).collect::<Vec<_>>(),
            ["compact", "project-command", "undiscovered"]);
        assert!(!commands[0].description.is_empty());
        assert_eq!(commands[1].description, "Project");
        assert!(commands[2].description.is_empty());
    }

    #[test]
    fn filesystem_catalog_resolves_claude_sources_and_plugin_scopes() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().join("home");
        let user = home.join(".claude");
        let project = temp.path().join("project");
        let plugin = temp.path().join("cache/plugin");
        write(
            &user,
            "skills/personal/SKILL.md",
            "---\ndescription: >-\n  Shared description\n  across lines\n---\n",
        );
        write(
            &user,
            "skills/model-only/SKILL.md",
            "---\nuser-invocable: false\n---\n",
        );
        write(
            &user,
            "skills/with-alias/SKILL.md",
            "---\nname: label\ndescription: 'Name: description'\n---\n",
        );
        write(
            &user,
            "commands/personal.md",
            "---\ndescription: Duplicate command\n---\n",
        );
        write(&project, ".git", "gitdir: elsewhere");
        write(
            &project,
            ".claude/commands/check/deploy.md",
            "---\r\ndescription: Project deploy\r\n---\r\n",
        );
        write(
            &project,
            "sub/.claude/skills/local/SKILL.md",
            "---\ndescription: Nested skill\n---\n",
        );
        write(
            &user,
            "settings.json",
            r#"{"enabledPlugins":{"tools@test":true,"disabled@test":true,"foreign@test":true}}"#,
        );
        write(
            &project,
            ".claude/settings.local.json",
            r#"{"enabledPlugins":{"disabled@test":false}}"#,
        );
        write(
            &plugin,
            ".claude-plugin/plugin.json",
            r#"{"name":"tools","commands":["./extra"]}"#,
        );
        write(
            &plugin,
            "extra/custom.md",
            "---\ndescription: Custom path\n---\n",
        );
        write(
            &plugin,
            "commands/review.md",
            "---\ndescription: Plugin command\n---\n",
        );
        write(
            &plugin,
            "skills/verify/SKILL.md",
            "---\ndescription: Plugin skill\n---\n",
        );
        write(&user, "plugins/installed_plugins.json", &json!({"plugins": {
            "tools@test": [{"scope":"user","installPath":plugin}],
            "disabled@test": [{"scope":"user","installPath":temp.path().join("disabled")}],
            "foreign@test": [{"scope":"project","projectPath":temp.path().join("other"),"installPath":temp.path().join("foreign")}]
        }}).to_string());
        write(temp.path(), "disabled/commands/no.md", "Disabled");
        write(temp.path(), "foreign/commands/no.md", "Other project");
        write(
            &home,
            ".hisyocode/home/skills/hisyocode-guide/SKILL.md",
            "---\ndescription: Secretary\n---\n",
        );
        let paths = Paths {
            home,
            user,
            cwd: Some(project.join("sub")),
            additional: vec![],
            managed: None,
        };
        let catalog = paths.catalog(None);
        let names: Vec<_> = catalog.described.keys().map(String::as_str).collect();
        assert_eq!(
            names,
            [
                "check:deploy",
                "label",
                "local",
                "personal",
                "tools:custom",
                "tools:review",
                "tools:verify"
            ]
        );
        assert_eq!(
            catalog.description("personal"),
            "Shared description across lines"
        );
        assert_eq!(catalog.description("with-alias"), "Name: description");
        assert_eq!(catalog.description("check:deploy"), "Project deploy");
        assert_eq!(catalog.description("tools:review"), "Plugin command");
        assert_eq!(catalog.description("tools:custom"), "Custom path");
    }

    #[cfg(unix)]
    #[test]
    fn filesystem_catalog_follows_skill_symlinks() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path();
        write(
            home,
            ".agents/skills/shared/SKILL.md",
            "---\ndescription: Shared skill\n---\n",
        );
        fs::create_dir(home.join(".claude")).unwrap();
        std::os::unix::fs::symlink(home.join(".agents/skills"), home.join(".claude/skills"))
            .unwrap();
        let paths = Paths {
            home: home.into(),
            user: home.join(".claude"),
            cwd: None,
            additional: vec![],
            managed: None,
        };
        assert_eq!(paths.catalog(None).description("shared"), "Shared skill");
    }

    #[test]
    fn reported_names_are_enriched_without_adding_filesystem_commands() {
        let temp = tempfile::tempdir().unwrap();
        write(
            temp.path(),
            ".claude/commands/project-command.md",
            "---\ndescription: Project command\n---\n",
        );
        write(temp.path(), ".claude/commands/other.md", "Unused command");
        let init = json!({"cwd": temp.path(), "slash_commands": ["project-command", "model"], "skills": ["project-command"]});
        let report = Report::from_init(&init).unwrap();
        let commands = report.commands(&Location::Native, None, &[]);
        assert_eq!(
            commands
                .iter()
                .map(|item| item.name.as_str())
                .collect::<Vec<_>>(),
            ["project-command", "model"]
        );
        assert_eq!(commands[0].description, "Project command");
    }
}
