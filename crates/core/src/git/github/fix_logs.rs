use super::*;

pub(super) fn log_lines(bytes: &[u8]) -> Vec<String> {
    // Workflow stdout can include ANSI terminal escapes. The panel renders plain text.
    String::from_utf8_lossy(bytes)
        .lines()
        .map(|mut line| {
            let mut cleaned = String::new();
            while let Some((before, escape)) = line.split_once("\x1b[") {
                cleaned.push_str(before);
                line = escape
                    .bytes()
                    .position(|c| (0x40..=0x7e).contains(&c))
                    .map_or("", |end| &escape[end + 1..]);
            }
            cleaned.push_str(line);
            cleaned
        })
        .collect()
}

pub(super) fn log_tail(bytes: &[u8]) -> String {
    let bytes = &bytes[bytes.len().saturating_sub(24 * 1024)..];
    let lines = log_lines(bytes);
    lines[lines.len().saturating_sub(80)..].join("\n").trim_end().to_owned()
}

pub fn actions_run_id(url: &str) -> Option<u64> {
    let (path, _) = url.split_once(['?', '#']).unwrap_or((url, ""));
    path.split_once("/actions/runs/")?.1.split('/').next()?.parse().ok()
}

pub fn actions_job_id(url: &str) -> Option<u64> {
    let (path, _) = url.split_once(['?', '#']).unwrap_or((url, ""));
    let job_path = if let Some((_, run)) = path.split_once("/actions/runs/") {
        let (id, rest) = run.split_once('/')?;
        id.parse::<u64>().ok()?;
        rest
    } else {
        path.strip_prefix('/')?
    };
    let (kind, id) = job_path.split_once('/')?;
    if !matches!(kind, "job" | "jobs") {
        return None;
    }
    id.split('/').next()?.parse().ok()
}

pub fn failed_job_log(repo: &Repository, job_id: u64) -> Option<String> {
    let read = |flag: &str| {
        gh(repo, vec!["run".into(), "view".into(), "--job".into(), job_id.to_string(), flag.into()])
            .ok().and_then(|bytes| fix_log_tail(&bytes))
    };
    read("--log-failed").or_else(|| read("--log"))
}

pub fn failed_check_log(repo: &Repository, check: &Check) -> Option<String> {
    if repo.host != GitHost::GitHub {
        return None;
    }
    let url = check.url.as_deref()?;
    if !url.starts_with('/') {
        let (_, target) = url.split_once("://")?;
        let (host, path) = target.split_once('/')?;
        let (repo_host, slug) = repo.slug.split_once('/')?;
        let (check_slug, _) = path.split_once("/actions/runs/")?;
        if !host.eq_ignore_ascii_case(repo_host) || !check_slug.eq_ignore_ascii_case(slug) {
            return None;
        }
    }
    if let Some(id) = actions_job_id(url) {
        return failed_job_log(repo, id);
    }
    let id = actions_run_id(url)?;
    let bytes = gh(repo, vec!["run".into(), "view".into(), id.to_string(), "--log-failed".into()]).ok()?;
    fix_log_tail(&bytes)
}

pub(super) fn fix_log_tail(bytes: &[u8]) -> Option<String> {
    let text = log_tail(bytes);
    let mut start = text.len().saturating_sub(4096);
    while !text.is_char_boundary(start) {
        start += 1;
    }
    let tail = text[start..].trim_end();
    (!tail.is_empty()).then(|| tail.to_owned())
}

#[derive(Debug)]
pub struct SelectedCheckFix {
    pub name: String,
    pub url: Option<String>,
    pub log_tail: Option<String>,
}

#[derive(Debug)]
pub struct SelectedReviewFix {
    pub author: String,
    pub path: Option<String>,
    pub line: Option<u64>,
    pub body: String,
}

pub fn format_ci_and_review_fix_prompt(
    pr_number: u64,
    pr_title: &str,
    checks: &[SelectedCheckFix],
    reviews: &[SelectedReviewFix],
) -> Option<String> {
    use std::fmt::Write as _;
    let request = match (checks.is_empty(), reviews.is_empty()) {
        (false, false) => "失敗したチェックと指摘",
        (false, true) => "失敗したチェック",
        (true, false) => "レビューの指摘",
        (true, true) => return None,
    };
    let mut prompt = format!("PR #{pr_number}「{pr_title}」の{request}を修正してください。");
    if !checks.is_empty() {
        prompt.push_str("\n\n## 失敗したチェック");
        for check in checks {
            let _ = write!(prompt, "\n\n- {}", check.name);
            if let Some(url) = &check.url {
                let _ = write!(prompt, "\n  {url}");
            }
            append_fix_log(&mut prompt, check.log_tail.as_deref());
        }
    }
    if !reviews.is_empty() {
        prompt.push_str("\n\n## レビューの指摘");
        for review in reviews {
            let _ = write!(prompt, "\n\n- {}", review.author);
            if let Some(path) = &review.path {
                let _ = write!(prompt, " · {path}");
                if let Some(line) = review.line {
                    let _ = write!(prompt, ":{line}");
                }
            }
            let _ = write!(prompt, "\n{}", review.body);
        }
    }
    Some(prompt)
}

pub fn format_failed_job_prompt(workflow: &str, run_id: u64, job_name: &str, log_tail: Option<&str>) -> String {
    let mut prompt = format!("Actions「{workflow}」（実行 #{run_id}）の失敗したジョブ「{job_name}」を修正してください。");
    append_fix_log(&mut prompt, log_tail);
    prompt
}

fn append_fix_log(prompt: &mut String, log: Option<&str>) {
    use std::fmt::Write as _;
    if let Some(log) = log.filter(|log| !log.is_empty()) {
        let longest = log.split(|ch| ch != '`').map(str::len).max().unwrap_or(0);
        let fence = "`".repeat(3.max(longest + 1));
        let _ = write!(prompt, "\n\n失敗ログ末尾\n{fence}text\n{log}\n{fence}");
    }
}
