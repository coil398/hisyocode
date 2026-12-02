use serde::{Deserialize, Serialize};
use std::fs;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Serialize, Deserialize, Clone, Default)]
#[serde(rename_all = "camelCase")]
pub struct Job {
    pub id: String,
    pub title: String,
    pub body: String,
    pub status: String,
    #[serde(default)]
    pub agent_id: String,
    pub at: u64,
}

fn path() -> PathBuf {
    crate::secretary::home_dir().join("work/jobs.json")
}

pub fn list() -> Vec<Job> {
    let raw = fs::read_to_string(path()).unwrap_or_default();
    serde_json::from_str(&raw).unwrap_or_default()
}

fn save(rows: &[Job]) {
    let dir = crate::secretary::home_dir().join("work");
    let _ = fs::create_dir_all(&dir);
    let _ = fs::write(path(), serde_json::to_string_pretty(rows).unwrap_or_else(|_| "[]".into()));
    let open: Vec<_> = rows.iter().filter(|j| j.status == "open").cloned().collect();
    let _ = fs::write(
        crate::secretary::home_dir().join("state/jobs.json"),
        serde_json::to_string_pretty(&rows).unwrap_or_else(|_| "[]".into()),
    );
    let _ = open;
}

pub fn add(title: &str, body: &str) -> Job {
    let mut rows = list();
    let job = Job {
        id: format!("w-{}", now()),
        title: title.trim().into(),
        body: body.trim().into(),
        status: "open".into(),
        agent_id: String::new(),
        at: now(),
    };
    rows.insert(0, job.clone());
    if rows.len() > 80 {
        rows.truncate(80);
    }
    save(&rows);
    job
}

pub(crate) fn find(job_id: &str) -> Result<Job, String> {
    list().into_iter()
        .find(|j| j.id == job_id || j.title == job_id)
        .ok_or_else(|| "仕事がありません".into())
}

pub(crate) fn mark_assigned(job_id: &str, agent_id: &str) -> Result<Job, String> {
    let mut rows = list();
    let Some(job) = rows.iter_mut().find(|j| j.id == job_id) else {
        return Err("仕事がありません".into());
    };
    job.status = "assigned".into();
    job.agent_id = agent_id.into();
    let job = job.clone();
    save(&rows);
    Ok(job)
}

pub fn assign(job_id: &str, agent_id: &str) -> Result<Job, String> {
    let job = find(job_id)?;
    let agents = crate::scan::last_list();
    let Some(s) = agents
        .iter()
        .find(|s| s.id == agent_id || s.name == agent_id || s.session_id == agent_id)
    else {
        return Err("エージェントがありません".into());
    };
    crate::send::send(crate::send::SendReq {
        runtime: s.runtime.clone(),
        session_id: s.session_id.clone(),
        cwd: s.cwd.clone(),
        text: prompt(&job),
        mode: String::new(),
        client_id: String::new(),
    })?;
    let job = mark_assigned(&job.id, agent_id)?;
    crate::extra::audit("assign", &format!("{} → {}", job.id, s.name));
    Ok(job)
}

pub(crate) fn prompt(job: &Job) -> String {
    if job.body.is_empty() {
        job.title.clone()
    } else {
        format!("{}\n\n{}", job.title, job.body)
    }
}

pub fn done(job_id: &str) -> Result<Job, String> {
    let mut rows = list();
    let Some(job) = rows.iter_mut().find(|j| j.id == job_id || j.title == job_id) else {
        return Err("仕事がありません".into());
    };
    job.status = "done".into();
    let job = job.clone();
    save(&rows);
    Ok(job)
}

pub fn open_count() -> usize {
    list().iter().filter(|j| j.status == "open").count()
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_job() {
        let j = Job::default();
        assert_eq!(j.id, "");
        assert_eq!(j.status, "");
    }

    #[test]
    fn open_count_is_finite() {
        let n = open_count();
        assert!(n < 10_000);
    }
}
