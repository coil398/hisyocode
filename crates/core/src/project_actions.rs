//! プロジェクトに置いたユーザー定義コマンド。シェルは通さない。

use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Stdio;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProjectAction {
    pub id: String,
    pub label: String,
    pub program: String,
    #[serde(default)]
    pub args: Vec<String>,
    /// `settle` のとき、スレッド完了に連動して実行する。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub when: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ActionList {
    #[serde(default)]
    pub actions: Vec<ProjectAction>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ActionOutput {
    pub id: String,
    pub status: i32,
    pub stdout: String,
    pub stderr: String,
}

pub fn path(project: &Path) -> PathBuf {
    project.join(".hisyocode/actions.json")
}

pub fn load(project: &Path) -> ActionList {
    let Ok(raw) = fs::read_to_string(path(project)) else {
        return ActionList::default();
    };
    serde_json::from_str(&raw).unwrap_or_default()
}

pub fn save(project: &Path, list: &ActionList) -> Result<(), String> {
    if !project.is_dir() {
        return Err("フォルダがない".into());
    }
    if let Some(dir) = path(project).parent() {
        fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    }
    fs::write(
        path(project),
        serde_json::to_string_pretty(list).map_err(|e| e.to_string())?,
    )
    .map_err(|e| e.to_string())
}

fn next_id(list: &ActionList) -> String {
    let max = list
        .actions
        .iter()
        .filter_map(|item| item.id.strip_prefix('a').and_then(|s| s.parse::<u32>().ok()))
        .max()
        .unwrap_or(0);
    format!("a{}", max + 1)
}

pub fn add(project: &Path, label: &str, program: &str, args: Vec<String>) -> Result<ProjectAction, String> {
    let label = label.trim();
    let program = program.trim();
    if label.is_empty() {
        return Err("名前が空".into());
    }
    if program.is_empty() {
        return Err("コマンドが空".into());
    }
    if program.contains('/') || program.contains('\\') {
        // 絶対・相対パスは許可。空や制御文字だけ拒む。
    }
    if program.chars().any(|c| c.is_control()) {
        return Err("コマンドが不正".into());
    }
    let mut list = load(project);
    let action = ProjectAction {
        id: next_id(&list),
        label: label.to_string(),
        program: program.to_string(),
        args,
        when: None,
    };
    list.actions.push(action.clone());
    save(project, &list)?;
    Ok(action)
}


pub fn set_when(project: &Path, id: &str, when: Option<&str>) -> Result<ProjectAction, String> {
    let mut list = load(project);
    let Some(action) = list.actions.iter_mut().find(|item| item.id == id || item.label == id) else {
        return Err("アクションがない".into());
    };
    let value = when.map(str::trim).filter(|s| !s.is_empty()).map(|s| s.to_string());
    if let Some(raw) = &value {
        if raw != "settle" {
            return Err("タイミングは settle だけ".into());
        }
    }
    action.when = value;
    let out = action.clone();
    save(project, &list)?;
    Ok(out)
}

pub fn for_when(list: &ActionList, when: &str) -> Vec<ProjectAction> {
    list.actions
        .iter()
        .filter(|item| item.when.as_deref() == Some(when))
        .cloned()
        .collect()
}

pub fn remove(project: &Path, id: &str) -> Result<(), String> {
    let mut list = load(project);
    let action = find(&list, id).ok_or("アクションがない")?;
    crate::schedule::remove_for_action(project, &action.id, &action.label)?;
    let id = action.id.clone();
    list.actions.retain(|item| item.id != id);
    save(project, &list)
}

pub fn find<'a>(list: &'a ActionList, id_or_label: &str) -> Option<&'a ProjectAction> {
    list.actions
        .iter()
        .find(|item| item.id == id_or_label || item.label == id_or_label)
}

fn truncate(text: &str) -> String {
    const MAX: usize = 4000;
    if text.len() <= MAX {
        text.to_string()
    } else {
        format!("{}…", &text[..text.floor_char_boundary(MAX)])
    }
}

pub fn run(project: &Path, id_or_label: &str) -> Result<ActionOutput, String> {
    let list = load(project);
    let action = find(&list, id_or_label).ok_or_else(|| "アクションがない".to_string())?;
    let mut cmd = crate::sys::cmd(&action.program);
    cmd.args(&action.args)
        .current_dir(project)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let out = cmd.output().map_err(|e| format!("起動できない: {e}"))?;
    Ok(ActionOutput {
        id: action.id.clone(),
        status: out.status.code().unwrap_or(-1),
        stdout: truncate(&String::from_utf8_lossy(&out.stdout)),
        stderr: truncate(&String::from_utf8_lossy(&out.stderr)),
    })
}

/// 長時間走らせる用。呼び出し側が Child を保持して止める。
pub fn spawn(project: &Path, id_or_label: &str) -> Result<(String, std::process::Child), String> {
    let list = load(project);
    let action = find(&list, id_or_label).ok_or_else(|| "アクションがない".to_string())?;
    let child = crate::sys::cmd(&action.program)
        .args(&action.args)
        .current_dir(project)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("起動できない: {e}"))?;
    Ok((action.id.clone(), child))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp() -> PathBuf {
        let path = std::env::temp_dir().join(format!(
            "hisyocode-pact-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        fs::create_dir_all(&path).unwrap();
        path
    }

    #[test]
    fn add_and_run_echo() {
        let project = temp();
        let added = add(&project, "hello", "echo", vec!["ok-action".into()]).unwrap();
        assert_eq!(added.id, "a1");
        let out = run(&project, "hello").unwrap();
        assert_eq!(out.status, 0);
        assert!(out.stdout.contains("ok-action"), "{}", out.stdout);
        remove(&project, "a1").unwrap();
        assert!(load(&project).actions.is_empty());
        let _ = fs::remove_dir_all(&project);
    }

    #[test]
    fn long_japanese_output_ends_on_a_character_boundary() {
        assert_eq!(truncate(&"字".repeat(1334)), format!("{}…", "字".repeat(1333)));
    }

    #[test]
    fn removing_an_action_drops_its_schedules_before_reusing_its_id() {
        let project = temp();
        let action = add(&project, "古い予定", "echo", vec![]).unwrap();
        for name in [&action.id, &action.label] { crate::schedule::add(&project, name, 1, 0).unwrap(); }
        crate::schedule::add(&project, "other", 1, 0).unwrap();
        remove(&project, &action.label).unwrap();
        assert_eq!(add(&project, "新しい予定", "echo", vec![]).unwrap().id, action.id);
        let jobs = crate::schedule::load(&project).jobs;
        assert_eq!(jobs.len(), 1);
        assert_eq!(jobs[0].action_id, "other");
        fs::remove_dir_all(project).unwrap();
    }

    #[test]
    fn resident_action_has_no_unread_output_pipes() {
        let project = temp();
        add(&project, "ログ", "echo", vec![]).unwrap();
        let (_, mut child) = spawn(&project, "ログ").unwrap();
        assert!(child.stdout.is_none() && child.stderr.is_none());
        assert!(child.wait().unwrap().success());
        fs::remove_dir_all(project).unwrap();
    }

    #[test]
    fn run_missing_is_refused() {
        let project = temp();
        assert_eq!(run(&project, "nope").unwrap_err(), "アクションがない");
        let _ = fs::remove_dir_all(&project);
    }
}
