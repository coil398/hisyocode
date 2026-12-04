//! アプリ起動中だけ実行する、プロジェクトアクションの予約。Webhook は持たない。

use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Job {
    pub id: String,
    pub action_id: String,
    pub every_mins: u32,
    pub next_ms: u64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct JobList {
    #[serde(default)]
    pub jobs: Vec<Job>,
}

pub fn path(project: &Path) -> PathBuf {
    project.join(".hisyocode/schedule.json")
}

pub fn load(project: &Path) -> JobList {
    let Ok(raw) = fs::read_to_string(path(project)) else {
        return JobList::default();
    };
    serde_json::from_str(&raw).unwrap_or_default()
}

pub fn save(project: &Path, list: &JobList) -> Result<(), String> {
    if !project.is_dir() {
        return Err("フォルダがありません".into());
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

fn next_id(list: &JobList) -> String {
    let max = list
        .jobs
        .iter()
        .filter_map(|item| item.id.strip_prefix('s').and_then(|s| s.parse::<u32>().ok()))
        .max()
        .unwrap_or(0);
    format!("s{}", max + 1)
}

pub fn add(project: &Path, action_id: &str, every_mins: u32, now_ms: u64) -> Result<Job, String> {
    let action_id = action_id.trim();
    if action_id.is_empty() {
        return Err("アクションを入力してください".into());
    }
    if every_mins == 0 {
        return Err("間隔が不正".into());
    }
    let mut list = load(project);
    let job = Job {
        id: next_id(&list),
        action_id: action_id.to_string(),
        every_mins,
        next_ms: now_ms.saturating_add(u64::from(every_mins).saturating_mul(60_000)),
    };
    list.jobs.push(job.clone());
    save(project, &list)?;
    Ok(job)
}

/// 試験や手動実行のため、次回時刻を直接書く。
pub fn set_next(project: &Path, id: &str, next_ms: u64) -> Result<Job, String> {
    let mut list = load(project);
    let Some(job) = list.jobs.iter_mut().find(|item| item.id == id) else {
        return Err("予定がありません".into());
    };
    job.next_ms = next_ms;
    let out = job.clone();
    save(project, &list)?;
    Ok(out)
}

pub fn remove(project: &Path, id: &str) -> Result<(), String> {
    let mut list = load(project);
    let before = list.jobs.len();
    list.jobs.retain(|item| item.id != id);
    if list.jobs.len() == before {
        return Err("予定がありません".into());
    }
    save(project, &list)
}

pub(crate) fn remove_for_action(project: &Path, actions: &crate::project_actions::ActionList, id: &str) -> Result<(), String> {
    let raw = match fs::read(path(project)) {
        Ok(raw) => raw,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e.to_string()),
    };
    let mut list: JobList = serde_json::from_slice(&raw).map_err(|e| e.to_string())?;
    let count = list.jobs.len();
    list.jobs.retain(|job| crate::project_actions::find(actions, &job.action_id).is_none_or(|action| action.id != id));
    if list.jobs.len() != count { save(project, &list)?; }
    Ok(())
}

pub fn due<'a>(list: &'a JobList, now_ms: u64) -> Vec<&'a Job> {
    list.jobs.iter().filter(|job| job.next_ms <= now_ms).collect()
}

pub fn advance(project: &Path, id: &str, now_ms: u64) -> Result<Job, String> {
    let mut list = load(project);
    let Some(job) = list.jobs.iter_mut().find(|item| item.id == id) else {
        return Err("予定がありません".into());
    };
    let step = u64::from(job.every_mins).saturating_mul(60_000);
    let mut next = now_ms.saturating_add(step);
    if next <= now_ms {
        next = now_ms.saturating_add(60_000);
    }
    job.next_ms = next;
    let out = job.clone();
    save(project, &list)?;
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp() -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "hisyocode-sched-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn add_due_advance() {
        let dir = tmp();
        let job = add(&dir, "a1", 10, 1_000).unwrap();
        assert_eq!(job.next_ms, 1_000 + 10 * 60_000);
        assert!(due(&load(&dir), 1_000).is_empty());
        set_next(&dir, &job.id, 50).unwrap();
        assert_eq!(due(&load(&dir), 50).len(), 1);
        let advanced = advance(&dir, &job.id, 50).unwrap();
        assert!(advanced.next_ms > 50);
        remove(&dir, &job.id).unwrap();
        assert!(load(&dir).jobs.is_empty());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn rejects_bad_input() {
        let dir = tmp();
        assert_eq!(add(&dir, "", 10, 0).unwrap_err(), "アクションを入力してください");
        assert_eq!(add(&dir, "a1", 0, 0).unwrap_err(), "間隔が不正");
        let _ = fs::remove_dir_all(&dir);
    }
}
