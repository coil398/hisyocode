//! AI に共通の目的と指示を渡すプロジェクト。作業フォルダの設定とは別に保存する。

use std::collections::BTreeMap;
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::agent::{ProjectLaunch, location::Location};
use crate::session::Timestamp;
use crate::threads::ThreadKey;
use crate::project::{work_split::UuidString, workspaces};

pub mod accounts;
pub mod memory;
pub mod runner;
pub mod tasks;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentProject {
    pub id: UuidString,
    pub name: String,
    pub goal: String,
    pub instructions: String,
    pub folders: Vec<ProjectFolder>,
    #[serde(default)]
    pub confirm_tasks: bool,
    #[serde(default)]
    pub accounts: BTreeMap<String, Vec<String>>,
    #[serde(default)]
    pub roles: Vec<ProjectRole>,
    pub revision: u64,
    pub created_at: Timestamp,
    pub updated_at: Timestamp,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectRole {
    pub name: String,
    pub provider: crate::agent::ProviderId,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub effort: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectFolder {
    pub location: Location,
    pub remote: Option<String>,
    pub path: String,
}

impl AgentProject {
    pub fn local_folders(&self) -> impl Iterator<Item = &ProjectFolder> {
        self.folders.iter().filter(|folder| folder.remote.is_none())
    }

    /// `cwd` で動くスレッドに、作業場所のほかに渡すフォルダ。
    pub fn additional_folders(&self, provider: &str, location: &Location, cwd: &str) -> Vec<String> {
        if !workspaces::supports_additional_folders(provider) {
            return Vec::new();
        }
        self.local_folders()
            .filter(|folder| folder.location == *location && !workspaces::same_folder(&folder.path, cwd, location))
            .map(|folder| folder.path.clone())
            .collect()
    }
}

#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Member {
    pub project: Option<UuidString>,
    pub delivered: Option<Delivered>,
    #[serde(default)]
    pub coordinator: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Delivered {
    pub project: UuidString,
    pub revision: u64,
    #[serde(default)]
    pub memory: u64,
    /// The version of the coordinator guide it was given. 0 for other threads.
    #[serde(default)]
    pub guide: u32,
}

/// Raise this when the coordinator guide in `instructions_for` changes, so running coordinators get it.
const COORDINATOR_GUIDE: u32 = 1;

impl Delivered {
    pub(crate) fn current(project: &AgentProject, memory: &memory::Memory, coordinator: bool) -> Self {
        Self {
            memory: memory.revision,
            guide: if coordinator { COORDINATOR_GUIDE } else { 0 },
            ..Self::from(project)
        }
    }
}

impl From<&AgentProject> for Delivered {
    fn from(project: &AgentProject) -> Self {
        Self {
            project: project.id.clone(),
            revision: project.revision,
            memory: 0,
            guide: 0,
        }
    }
}

fn directory(home: &Path) -> PathBuf {
    home.join(".hisyocode/agent-projects")
}

pub fn list(home: &Path) -> Result<Vec<AgentProject>, String> {
    let entries = match fs::read_dir(directory(home)) {
        Ok(entries) => entries,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error.to_string()),
    };
    let mut projects = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|error| error.to_string())?;
        if let Some(id) = entry
            .file_name()
            .to_str()
            .and_then(|name| UuidString::try_from(name.to_owned()).ok())
        {
            if let Some(project) = load(home, &id)? {
                projects.push(project);
            }
        }
    }
    projects.sort_by(|a, b| a.id.cmp(&b.id));
    Ok(projects)
}

pub fn load(home: &Path, id: &UuidString) -> Result<Option<AgentProject>, String> {
    let project =
        read_json::<AgentProject>(&directory(home).join(id.to_string()).join("project.json"))?;
    if project.as_ref().is_some_and(|project| project.id != *id) {
        return Err("プロジェクトの ID が保存先と一致しません".into());
    }
    Ok(project)
}

pub fn create(
    home: &Path,
    name: String,
    goal: String,
    instructions: String,
    folders: Vec<ProjectFolder>,
) -> Result<AgentProject, String> {
    transact(home, |dir| {
        let now = crate::sys::now_ms();
        let project = AgentProject {
            id: UuidString::new_v4(),
            name,
            goal,
            instructions,
            folders,
            confirm_tasks: false,
            accounts: BTreeMap::new(),
            roles: Vec::new(),
            revision: 1,
            created_at: now,
            updated_at: now,
        };
        save_project(dir, &project)?;
        Ok(project)
    })
}

pub fn update(
    home: &Path,
    id: &UuidString,
    change: impl FnOnce(&mut AgentProject),
) -> Result<AgentProject, String> {
    transact(home, |dir| {
        let previous = load(home, id)?.ok_or("プロジェクトが見つかりません")?;
        let mut project = previous.clone();
        change(&mut project);
        project.id = previous.id.clone();
        project.created_at = previous.created_at;
        project.updated_at = previous.updated_at;
        project.revision = previous.revision;
        if project.name != previous.name
            || project.goal != previous.goal
            || project.instructions != previous.instructions
            || project.confirm_tasks != previous.confirm_tasks
            || project.roles != previous.roles
        {
            project.revision += 1;
        }
        if project != previous {
            project.updated_at = crate::sys::now_ms();
            save_project(dir, &project)?;
        }
        Ok(project)
    })
}

pub fn remove(home: &Path, id: &UuidString) -> Result<(), String> {
    transact(home, |dir| {
        match fs::remove_dir_all(dir.join(id.to_string())) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error.to_string()),
        }
    })
}

pub fn members(home: &Path) -> Result<BTreeMap<ThreadKey, Member>, String> {
    Ok(read_json(&directory(home).join("members.json"))?.unwrap_or_default())
}

pub(crate) fn edit_members(
    home: &Path,
    edit: impl FnOnce(&mut BTreeMap<ThreadKey, Member>) -> bool,
) -> Result<(), String> {
    transact(home, |dir| {
        let mut members = members(home)?;
        if edit(&mut members) {
            save_json(dir, "members.json", &members)?;
        }
        Ok(())
    })
}

pub fn project_of(home: &Path, thread: &ThreadKey) -> Result<Option<UuidString>, String> {
    Ok(members(home)?
        .get(thread)
        .and_then(|member| member.project.clone()))
}

pub fn set_project(
    home: &Path,
    thread: &ThreadKey,
    project: Option<UuidString>,
) -> Result<(), String> {
    set_projects(home, std::slice::from_ref(thread), project)
}

pub fn set_projects(
    home: &Path,
    threads: &[ThreadKey],
    project: Option<UuidString>,
) -> Result<(), String> {
    transact(home, |dir| {
        let mut members = members(home)?;
        let mut changed = false;
        for thread in threads {
            let member = members.entry(thread.clone()).or_default();
            if member.project != project {
                changed = true;
                member.project.clone_from(&project);
                member.coordinator = false;
            }
            if *member == Member::default() {
                members.remove(thread);
            }
        }
        if changed {
            save_json(dir, "members.json", &members)?;
        }
        Ok(())
    })
}

pub fn launch_for_thread(home: &Path, thread: &ThreadKey) -> Option<ProjectLaunch> {
    match project_of(home, thread) {
        Ok(project) => project.map(|id| ProjectLaunch {
            id: id.to_string(),
            instructions: None,
            coordinator: false,
        }),
        Err(error) => {
            crate::dlog::err(
                "agent_projects.inherit",
                &format!("thread={} {error}", thread.0),
            );
            None
        }
    }
}

pub(crate) fn update_member(
    home: &Path,
    thread: &ThreadKey,
    change: impl FnOnce(&mut Member),
) -> Result<(), String> {
    transact(home, |dir| {
        let mut members = members(home)?;
        let before = members.get(thread).cloned().unwrap_or_default();
        let mut member = before.clone();
        change(&mut member);
        if member != before {
            if member == Member::default() {
                members.remove(thread);
            } else {
                members.insert(thread.clone(), member);
            }
            save_json(dir, "members.json", &members)?;
        }
        Ok(())
    })
}

fn transact<T>(home: &Path, action: impl FnOnce(&Path) -> Result<T, String>) -> Result<T, String> {
    let dir = directory(home);
    crate::events::ensure_dir(&dir)?;
    let lease = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(home.join(".hisyocode/agent-projects.lease"))
        .map_err(|error| error.to_string())?;
    lease.lock().map_err(|error| error.to_string())?;
    action(&dir)
}

fn read_json<T: serde::de::DeserializeOwned>(path: &Path) -> Result<Option<T>, String> {
    match fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes)
            .map(Some)
            .map_err(|error| error.to_string()),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.to_string()),
    }
}

fn save_project(dir: &Path, project: &AgentProject) -> Result<(), String> {
    let dir = dir.join(project.id.to_string());
    crate::events::ensure_dir(&dir)?;
    save_json(&dir, "project.json", project)
}

fn save_json(dir: &Path, name: &str, value: &impl Serialize) -> Result<(), String> {
    let bytes = serde_json::to_vec_pretty(value).map_err(|error| error.to_string())?;
    crate::events::save_atomic(dir, &dir.join(name), &bytes).map_err(str::to_owned)
}

pub fn instructions_text(project: &AgentProject) -> String {
    let project_text = [
        ("プロジェクト", &project.name),
        ("目的", &project.goal),
        ("指示", &project.instructions),
    ]
    .into_iter()
    .filter(|(_, text)| !text.trim().is_empty())
    .map(|(label, text)| format!("# {label}\n{text}"))
    .collect::<Vec<_>>()
    .join("\n\n");
    format!(
        "hisyocode のプロジェクトの指示です。このスレッドのこれから先のすべての依頼に適用してください。\n後の依頼に <hisyocode_project> が付いていたら、そこに書かれた内容が利用者の最新の指示です。プロジェクトの指示が書き直されていたら、開始時のものを含む以前の指示はすべて無効になり、最新のものだけに従ってください。\n\n{project_text}"
    )
}

pub(crate) fn instructions_for(
    project: &AgentProject,
    memory: &memory::Memory,
    coordinator: bool,
) -> String {
    let mut text = memory::instructions(project, memory);
    if coordinator {
        text.push_str(concat!(
            "\n\n# 調整役\n",
            "あなたはこのプロジェクトの調整役です。利用者の依頼を仕事に分け、`hisyocode_project_task_start` で別のスレッドに始めさせてください。\n",
            "- ファイルの編集・実装・調査・ビルド・試験・生成のような手を動かす仕事は、頼みが1つだけでも、小さく見えても、自分でせず別のスレッドに任せてください。自分の中のサブエージェントに代わりにさせることもしないでください。\n",
            "- 自分でするのは、利用者とのやりとり、仕事の切り分けと依頼文、報告の確認とまとめ、この会話や仕事の状況を見れば答えられる質問への返答だけです。\n",
            "- 仕事は `hisyocode_thread_launch` でなく `hisyocode_project_task_start` で始めてください。報告が自動で届くのはこちらだけです。\n",
            "- 始める前に `hisyocode_project_status` で、いまの仕事と使えるフォルダを確かめてください。\n",
            "- 仕事のスレッドはこの会話を見られません。依頼文には目的・対象・守ること・終わりの条件・最後の返答に書いてほしいことを書いてください。最後の返答がそのまま報告として届くので、調整役への送信は頼まないでください。\n",
            "- 互いに待たなくてよい仕事は並べて始めてください。同じファイルを触る仕事を並べるときは `worktree` を true にしてください。\n",
            "- 始めたら待たずに返答を終えてください。仕事の報告はこの会話に自動で届きます。届くまで状況を繰り返し確かめたり、代わりに調べたりしないでください。終える前に確認を求められても、報告待ちならその旨だけ答えて返答を終えてください。\n",
            "- 報告を読み、足りなければ `hisyocode_project_task_send` で同じスレッドに続きを頼んでください。済んだら `hisyocode_project_task_close` で終わりにしてください。\n",
            "- 終わりにした仕事のスレッドは、続けて `hisyocode_thread_archive` に `thread_id` を渡してアーカイブしてください。利用者に確かめる必要はありません。未コミットの変更などを理由に断られたら、スレッドを残して理由を利用者に伝えてください。\n",
            "- 利用上限で止まった仕事は自動で続きます。頼み直さないでください。\n",
            "- 利用者には、何を始めたか、何が終わったか、判断してほしいことだけを短く伝えてください。",
        ));
        if project.confirm_tasks {
            text.push_str("\n- 仕事を始めると提案として残り、利用者が画面で始めるまで動きません。提案したことを利用者に伝えてください。");
        }
        if !project.roles.is_empty() {
            text.push_str("\n\n# 担当\n");
            for role in &project.roles {
                text.push_str(&format!(
                    "- {}: {} / {} / {}\n",
                    role.name,
                    role.provider.as_str(),
                    role.model.as_deref().unwrap_or("指定なし"),
                    role.effort.as_deref().unwrap_or("指定なし"),
                ));
            }
            text.push_str("合う担当があれば `role` に名前を渡してください。利用者が AI を指定したときはそちらを優先してください。");
        }
    }
    text
}

pub fn wrap_prompt(body: &str, user_text: &str) -> String {
    let body = body.replace("</hisyocode_project>", "&lt;/hisyocode_project&gt;");
    format!("<hisyocode_project>\n{body}\n</hisyocode_project>\n\n{user_text}")
}

pub fn strip_prompt(text: &str) -> &str {
    text.strip_prefix("<hisyocode_project>\n")
        .and_then(|wrapped| wrapped.split_once("\n</hisyocode_project>\n\n"))
        .map_or(text, |(_, user_text)| user_text)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn revision_tracks_only_the_text_sent_to_the_agent() {
        let home = tempfile::tempdir().unwrap();
        let home = home.path();
        let project = create(home, "名前".into(), String::new(), String::new(), vec![]).unwrap();
        let id = project.id.clone();
        let revision = project.revision;
        assert!(!instructions_for(&project, &memory::Memory::default(), true).contains("# 担当"));
        assert_eq!(list(home).unwrap(), [project]);

        assert_eq!(
            update(home, &id, |project| project.instructions = "指示".into())
                .unwrap()
                .revision,
            revision + 1
        );
        assert_eq!(
            update(home, &id, |project| project.name = "新しい名前".into())
                .unwrap()
                .revision,
            revision + 2
        );
        assert_eq!(
            update(home, &id, |project| project.goal = "目的".into())
                .unwrap()
                .revision,
            revision + 3
        );
        let saved = update(home, &id, |project| {
            project.folders.push(ProjectFolder {
                location: Location::Native,
                remote: None,
                path: "/docs".into(),
            });
        })
        .unwrap();
        assert_eq!(saved.revision, revision + 3);
        assert_eq!(load(home, &id).unwrap(), Some(saved));
        let saved = update(home, &id, |project| project.confirm_tasks = true).unwrap();
        assert_eq!(saved.revision, revision + 4);
        assert!(load(home, &id).unwrap().unwrap().confirm_tasks);

        let saved = update(home, &id, |project| project.roles.push(ProjectRole {
            name: "実装".into(),
            provider: crate::agent::ProviderId("codex".into()),
            model: Some("gpt-x".into()),
            effort: Some("high".into()),
        })).unwrap();
        assert_eq!(saved.revision, revision + 5);
        let instructions = instructions_for(&saved, &memory::Memory::default(), true);
        assert!(instructions.contains("# 担当\n- 実装: codex / gpt-x / high"));
        assert!(instructions.contains("合う担当があれば `role` に名前を渡してください。利用者が AI を指定したときはそちらを優先してください。"));
        assert!(!instructions_for(&saved, &memory::Memory::default(), false).contains("# 担当"));
        assert!(wrap_prompt(&instructions, "次の依頼").contains("# 担当\n- 実装: codex / gpt-x / high"));

        remove(home, &id).unwrap();
        assert!(list(home).unwrap().is_empty());
    }

    #[test]
    fn wrapper_preserves_the_original_prompt_with_a_literal_closing_tag_in_instructions() {
        let user = "\n  </hisyocode_project> 本文";
        let wrapped = wrap_prompt("例: </hisyocode_project>", user);
        assert!(wrapped.contains("&lt;/hisyocode_project&gt;"));
        assert_eq!(strip_prompt(&wrapped), user);
    }
}
