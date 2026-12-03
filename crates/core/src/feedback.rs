use serde::{Deserialize, Serialize};
use std::io::Write;
use std::process::{Command, Stdio};

use crate::sys::cmd;
use std::time::{SystemTime, UNIX_EPOCH};

const DEFAULT_REPO: &str = "coil398/hisyocode";

#[derive(Serialize, Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct FeedbackImage {
    pub name: String,
    pub mime: String,
    pub data: String,
}

#[derive(Serialize, Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct FeedbackIssue {
    pub number: u64,
    pub title: String,
    pub url: String,
    pub state: String,
    pub created_at: String,
    pub updated_at: String,
    pub body: String,
    pub comment_count: u64,
    pub labels: Vec<String>,
}

#[derive(Serialize, Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct FeedbackComment {
    pub id: String,
    pub author: String,
    pub body: String,
    pub created_at: String,
}

#[derive(Serialize, Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct FeedbackThread {
    pub number: u64,
    pub title: String,
    pub url: String,
    pub state: String,
    pub created_at: String,
    pub updated_at: String,
    pub body: String,
    pub author: String,
    pub labels: Vec<String>,
    pub comments: Vec<FeedbackComment>,
}

#[derive(Deserialize)]
struct GhAuthor {
    login: Option<String>,
}

#[derive(Deserialize)]
struct GhLabel {
    name: String,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum GhComments {
    Count(u64),
    List(Vec<GhComment>),
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct GhComment {
    id: Option<serde_json::Value>,
    author: Option<GhAuthor>,
    body: Option<String>,
    created_at: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct GhIssue {
    number: u64,
    title: String,
    url: String,
    state: String,
    created_at: Option<String>,
    updated_at: Option<String>,
    body: Option<String>,
    comments: Option<GhComments>,
    labels: Option<Vec<GhLabel>>,
    author: Option<GhAuthor>,
}

pub fn repo() -> String {
    let home = crate::sys::home_dir();
    let cfg = crate::plugins::load_config(&home);
    cfg.feedback_repo.filter(|s| !s.is_empty()).unwrap_or_else(|| DEFAULT_REPO.into())
}

pub fn create(title: String, body: String, images: Vec<FeedbackImage>) -> Result<String, String> {
    create_labeled(title, body, images, &["feedback"])
}

pub fn report_bug(title: String, body: String, mut images: Vec<FeedbackImage>) -> Result<String, String> {
    if images.is_empty() {
        if let Ok(shot) = capture_front() {
            images.push(shot);
        }
    }
    let mut md = body.trim().to_string();
    if !md.is_empty() {
        md.push_str("\n\n");
    }
    md.push_str(&diagnostics());
    let _ = ensure_label("bug");
    create_labeled(title, md, images, &["feedback", "bug"])
}

pub fn create_labeled(
    title: String,
    body: String,
    images: Vec<FeedbackImage>,
    labels: &[&str],
) -> Result<String, String> {
    let title = title.trim();
    let body = body.trim();
    if title.is_empty() && body.is_empty() && images.is_empty() {
        return Err("内容を入力してください".into());
    }
    let title = if title.is_empty() {
        body.lines().next().unwrap_or("フィードバック").chars().take(72).collect::<String>()
    } else {
        title.to_string()
    };
    let repo = repo();
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let mut md = String::new();
    md.push_str(body);
    if md.is_empty() {
        md.push_str(title.as_str());
    }
    md.push_str("\n\n---\nhisyocode から送信\n");
    for (i, img) in images.iter().take(6).enumerate() {
        let safe = sanitize(&img.name);
        let path = format!("feedback/{ts}-{i}-{safe}");
        upload(&repo, &path, &strip_b64(&img.data), &img.mime)?;
        md.push_str(&format!(
            "\n\n![{}](https://raw.githubusercontent.com/{}/main/{})",
            img.name, repo, path
        ));
    }
    let out = submit_issue(cmd("gh"), &repo, &title, &md, labels)?;
    let url = out
        .lines()
        .rev()
        .find(|l| l.contains("github.com"))
        .unwrap_or(out.trim())
        .trim()
        .to_string();
    Ok(url)
}

fn submit_issue(mut gh: Command, repo: &str, title: &str, body: &str, labels: &[&str]) -> Result<String, String> {
    gh.args(["issue", "create", "--repo", repo, "--title", title, "--body-file", "-"]);
    if labels.iter().all(|label| label.is_empty()) {
        gh.args(["--label", "feedback"]);
    } else {
        for label in labels.iter().filter(|label| !label.is_empty()) {
            gh.args(["--label", label]);
        }
    }
    run_gh(&mut gh, Some(body))
}

pub fn list() -> Result<Vec<FeedbackIssue>, String> {
    let out = run_gh(cmd("gh").args([
        "issue", "list", "--repo", &repo(), "--label", "feedback", "--state", "all",
        "--limit", "50", "--json", "number,title,url,state,createdAt,updatedAt,body,comments,labels",
    ]), None)?;
    let rows: Vec<GhIssue> = serde_json::from_str(&out).map_err(|e| e.to_string())?;
    Ok(rows.into_iter().map(issue_from_gh).collect())
}

pub fn thread(number: u64) -> Result<FeedbackThread, String> {
    let out = run_gh(cmd("gh").args([
        "issue", "view", &number.to_string(), "--repo", &repo(), "--comments", "--json",
        "number,title,url,state,createdAt,updatedAt,body,author,comments,labels",
    ]), None)?;
    let row: GhIssue = serde_json::from_str(&out).map_err(|e| e.to_string())?;
    let comments = match row.comments {
        Some(GhComments::List(list)) => list
            .into_iter()
            .map(|c| FeedbackComment {
                id: json_id(c.id),
                author: login(c.author.as_ref()),
                body: c.body.unwrap_or_default(),
                created_at: c.created_at.unwrap_or_default(),
            })
            .collect(),
        Some(GhComments::Count(_)) | None => Vec::new(),
    };
    Ok(FeedbackThread {
        number: row.number,
        title: row.title,
        url: row.url,
        state: row.state,
        created_at: row.created_at.unwrap_or_default(),
        updated_at: row.updated_at.unwrap_or_default(),
        body: row.body.unwrap_or_default(),
        author: login(row.author.as_ref()),
        labels: labels_of(&row.labels),
        comments,
    })
}

pub fn reply(number: u64, body: String) -> Result<String, String> {
    let body = body.trim().to_string();
    if body.is_empty() {
        return Err("内容を入力してください".into());
    }
    run_gh(cmd("gh").args([
        "issue", "comment", &number.to_string(), "--repo", &repo(), "--body-file", "-",
    ]), Some(&body))
}

fn issue_from_gh(row: GhIssue) -> FeedbackIssue {
    let comment_count = match &row.comments {
        Some(GhComments::Count(n)) => *n,
        Some(GhComments::List(list)) => list.len() as u64,
        None => 0,
    };
    FeedbackIssue {
        number: row.number,
        title: row.title,
        url: row.url,
        state: row.state,
        created_at: row.created_at.unwrap_or_default(),
        updated_at: row.updated_at.unwrap_or_default(),
        body: row.body.unwrap_or_default(),
        comment_count,
        labels: labels_of(&row.labels),
    }
}

fn login(author: Option<&GhAuthor>) -> String {
    author
        .and_then(|a| a.login.clone())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "unknown".into())
}

fn json_id(v: Option<serde_json::Value>) -> String {
    match v {
        Some(serde_json::Value::String(s)) => s,
        Some(serde_json::Value::Number(n)) => n.to_string(),
        Some(other) => other.to_string(),
        None => String::new(),
    }
}

fn labels_of(labels: &Option<Vec<GhLabel>>) -> Vec<String> {
    labels
        .as_ref()
        .map(|xs| xs.iter().map(|l| l.name.clone()).collect())
        .unwrap_or_default()
}

fn upload(repo: &str, path: &str, b64: &str, _mime: &str) -> Result<(), String> {
    if b64.is_empty() {
        return Ok(());
    }
    let payload = serde_json::json!({
        "message": format!("feedback {path}"),
        "content": b64,
    });
    run_gh(cmd("gh").args([
        "api", "--method", "PUT", "--input", "-", &format!("repos/{repo}/contents/{path}"),
    ]), Some(&payload.to_string()))?;
    Ok(())
}

fn strip_b64(s: &str) -> String {
    if let Some((_, rest)) = s.split_once("base64,") {
        rest.trim().to_string()
    } else {
        s.trim().to_string()
    }
}

fn sanitize(name: &str) -> String {
    let base = name.rsplit('/').next().unwrap_or(name);
    let mut out = String::new();
    for c in base.chars() {
        if c.is_ascii_alphanumeric() || c == '.' || c == '-' || c == '_' {
            out.push(c);
        } else {
            out.push('-');
        }
    }
    if out.is_empty() {
        "image.png".into()
    } else {
        out.chars().take(64).collect()
    }
}

pub fn capture_front() -> Result<FeedbackImage, String> {
    let bytes = crate::sys::screenshot()?;
    let b64 = crate::oauth::b64_bytes(&bytes);
    if b64.is_empty() {
        return Err("画面の変換ができません".into());
    }
    Ok(FeedbackImage {
        name: "screen.png".into(),
        mime: "image/png".into(),
        data: format!("data:image/png;base64,{b64}"),
    })
}

pub fn diagnostics() -> String {
    let v = env!("CARGO_PKG_VERSION");
    let agents = crate::scan::last_list();
    let running = agents.iter().filter(|s| s.status == "running").count();
    let waiting = agents.iter().filter(|s| s.status == "waiting").count();
    let logs = crate::dlog::feedback_tail(32);
    let mut s = format!(
        "---\nhisyocode {v}\nエージェント {} · 実行中 {running} · 要対応 {waiting}\n",
        agents.len()
    );
    if !logs.is_empty() {
        s.push_str("\n```\n");
        s.push_str(&logs);
        if !logs.ends_with('\n') {
            s.push('\n');
        }
        s.push_str("```\n");
    }
    s
}

fn ensure_label(name: &str) -> Result<(), String> {
    match run_gh(cmd("gh").args([
        "label", "create", name, "--repo", &repo(), "--color", "d73a4a", "--description", "バグ",
    ]), None) {
        Ok(_) => Ok(()),
        Err(e) if e.to_lowercase().contains("already") => Ok(()),
        Err(_) => Ok(()),
    }
}

fn run_gh(command: &mut Command, input: Option<&str>) -> Result<String, String> {
    let mut child = command
        .stdin(if input.is_some() { Stdio::piped() } else { Stdio::null() })
        .stdout(Stdio::piped()).stderr(Stdio::piped()).spawn()
        .map_err(|error| match error.kind() {
            std::io::ErrorKind::NotFound => "gh が入っていません".into(),
            _ => error.to_string(),
        })?;
    let (out, written) = std::thread::scope(|scope| {
        let writer = child.stdin.take().zip(input).map(|(mut pipe, body)| {
            scope.spawn(move || pipe.write_all(body.as_bytes()))
        });
        let out = child.wait_with_output();
        (out, writer.map(|thread| thread.join().expect("gh stdin writer")))
    });
    let out = out.map_err(|e| e.to_string())?;
    let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        let msg = if stderr.trim().is_empty() { &stdout } else { stderr.trim() };
        return Err(if msg.to_lowercase().contains("auth") {
            "gh にログインして".into()
        } else if msg.is_empty() {
            "送信に失敗".into()
        } else {
            msg.into()
        });
    }
    written.transpose().map_err(|e| e.to_string())?;
    Ok(stdout)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn issue_preserves_title_labels_and_long_multiline_body() {
        let mut gh = cmd("python3");
        gh.args(["-c", "import json, sys; print(json.dumps([sys.argv[1:], sys.stdin.read()]))"]);
        let title = "読み取り & 書き込み | '案'";
        let body = "長い本文と改行\n".repeat(12_000);
        let output = submit_issue(gh, "owner/project", title, &body, &["feedback", "要 確認"]).unwrap();
        let (args, received): (Vec<String>, String) = serde_json::from_str(&output).unwrap();
        assert_eq!(args, ["issue", "create", "--repo", "owner/project", "--title", title,
            "--body-file", "-", "--label", "feedback", "--label", "要 確認"]);
        assert_eq!(received, body);
    }

    #[test]
    fn diagnostics_has_version() {
        let s = diagnostics();
        assert!(s.contains("hisyocode"));
        assert!(s.contains(env!("CARGO_PKG_VERSION")));
    }
}
