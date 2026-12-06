//! `gh` があれば PR を作る・レビューする・マージする。トークンは読まない。

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;

use crate::github::Pull;
use crate::project_git::{git, project_output};
use crate::terminal::ProjectDirectory;
use std::process::Output;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PrView {
    pub number: u64,
    pub title: String,
    pub base: String,
    pub head: String,
    pub url: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CheckState { Passed, Pending, Failed, Skipped }

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Check { pub name: String, pub state: CheckState, pub url: Option<String>, pub run_id: Option<u64> }

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PrStatus {
    pub number: u64, pub title: String, pub url: String, pub state: String,
    pub head_sha: String, pub head_ref: String, pub base_ref: String,
    pub review_decision: Option<String>, pub checks: Vec<Check>,
}

impl PrStatus {
    pub fn summary(&self) -> String {
        let passed = self.checks.iter().filter(|c| c.state == CheckState::Passed).count();
        let pending = self.checks.iter().filter(|c| c.state == CheckState::Pending).count();
        let failed: Vec<_> = self.checks.iter().filter(|c| c.state == CheckState::Failed).map(|c| c.name.as_str()).collect();
        let mut lines = vec![format!("PR #{} {}", self.number, self.title), format!("通った {passed} / 実行中 {pending} / 落ちた {}", failed.len())];
        if !failed.is_empty() { lines.push(format!("落ちた: {}", failed.join(", "))); }
        if let Some(review) = self.review_decision.as_deref().and_then(review_label) { lines.push(format!("レビュー: {review}")); }
        lines.join("\n")
    }
}

fn review_label(value: &str) -> Option<&'static str> {
    match value { "APPROVED" => Some("承認"), "CHANGES_REQUESTED" => Some("修正依頼"), "REVIEW_REQUIRED" => Some("レビューが必要"), _ => None }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReviewThread { pub id: String, pub path: String, pub line: Option<u64>, pub comments: Vec<(String, String)> }

impl PrView {
    pub fn confirm_merge_text(&self) -> String {
        format!(
            "PR #{}「{}」を {} へマージする？",
            self.number, self.title, self.base
        )
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReviewAction {
    Approve,
    RequestChanges,
    Comment,
}

impl ReviewAction {
    pub fn parse(raw: &str) -> Result<Self, String> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "approve" | "lgtm" | "承認" => Ok(Self::Approve),
            "changes" | "request" | "request-changes" | "変更依頼" => Ok(Self::RequestChanges),
            "comment" | "コメント" | "" => Ok(Self::Comment),
            _ => Err("レビュー操作がありません".into()),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MergeMethod {
    Merge,
    Squash,
    Rebase,
}

impl MergeMethod {
    pub fn parse(raw: &str) -> Result<Self, String> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "" | "merge" | "マージ" => Ok(Self::Merge),
            "squash" | "スカッシュ" => Ok(Self::Squash),
            "rebase" | "リベース" => Ok(Self::Rebase),
            _ => Err("マージ方法がありません".into()),
        }
    }

    fn flag(self) -> &'static str {
        match self {
            Self::Merge => "--merge",
            Self::Squash => "--squash",
            Self::Rebase => "--rebase",
        }
    }
}

/// PR の宛先ブランチとドラフト指定。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CreateOptions {
    pub base: Option<String>,
    pub draft: bool,
}

pub fn create(cwd: &Path, title: &str, body: &str) -> Result<String, String> {
    let project = crate::terminal::ProjectDirectory::new(cwd, Default::default())?;
    create_in(&project, title, body, &CreateOptions::default())
}

pub fn create_in(
    project: &crate::terminal::ProjectDirectory,
    title: &str,
    body: &str,
    options: &CreateOptions,
) -> Result<String, String> {
    let title = title.trim();
    if title.is_empty() {
        return Err("タイトルを入力してください".into());
    }
    let mut args = vec!["pr", "create", "--title", title, "--body", body];
    if let Some(base) = options.base.as_deref().map(str::trim).filter(|base| !base.is_empty()) {
        args.extend(["--base", base]);
    }
    if options.draft {
        args.push("--draft");
    }
    finish(run_project(project, &args), "PR を作りました", "PR を作れません")
}

/// `origin/HEAD` が指すブランチ。分からなければ `main`。
pub fn default_base(project: &crate::terminal::ProjectDirectory) -> String {
    crate::project_git::git(project, &["symbolic-ref", "--short", "refs/remotes/origin/HEAD"])
        .ok()
        .and_then(|out| {
            let name = String::from_utf8_lossy(&out).trim().to_owned();
            name.strip_prefix("origin/").map(str::to_owned)
        })
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| "main".into())
}

/// 文案の材料。宛先との差分だけを読み、リモートには触れない。`conversation` は呼び出し側が入れる。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DraftContext {
    pub branch: String,
    pub base: String,
    pub log: String,
    pub diff: String,
    pub template: Option<String>,
    pub conversation: String,
}

const DIFF_LIMIT: usize = 24 * 1024;

pub fn draft_context(
    project: &crate::terminal::ProjectDirectory,
    base: &str,
) -> Result<DraftContext, String> {
    let git = |args: &[&str]| crate::project_git::git(project, args).map(|out| String::from_utf8_lossy(&out).into_owned());
    let base = base.trim();
    if base.is_empty() {
        return Err("宛先ブランチを入力してください".into());
    }
    if base.starts_with('-') {
        return Err("宛先ブランチが正しくありません".into());
    }
    let remote = format!("origin/{base}");
    let compare = if git(&["rev-parse", "--verify", "--quiet", &format!("{remote}^{{commit}}")]).is_ok() {
        remote
    } else {
        base.to_owned()
    };
    let range = format!("{compare}...HEAD");
    let branch = git(&["branch", "--show-current"])?.trim().to_owned();
    let log = git(&["log", "--format=%s%n%b", "--no-merges", &range])?;
    let mut diff = git(&["diff", "--stat", "--patch", &range])?;
    if diff.len() > DIFF_LIMIT {
        let mut end = DIFF_LIMIT;
        while !diff.is_char_boundary(end) {
            end -= 1;
        }
        diff.truncate(end);
    }
    if log.trim().is_empty() && diff.trim().is_empty() {
        return Err("宛先との差分がありません".into());
    }
    let root = crate::project_files::filesystem_root(project)?;
    let template = ["pull_request_template.md", "PULL_REQUEST_TEMPLATE.md"]
        .iter()
        .flat_map(|name| [root.join(".github").join(name), root.join(name)])
        .find_map(|path| std::fs::read_to_string(path).ok())
        .filter(|text| !text.trim().is_empty());
    Ok(DraftContext { branch, base: base.to_owned(), log, diff, template, conversation: String::new() })
}

pub fn view(cwd: &Path) -> Result<PrView, String> {
    if !cwd.is_dir() {
        return Err("フォルダがありません".into());
    }
    let out = run(
        cwd,
        &[
            "pr",
            "view",
            "--json",
            "number,title,baseRefName,headRefName,url",
        ],
    )?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
        return Err(if err.is_empty() { "PR がありません".into() } else { err });
    }
    parse_view(&String::from_utf8_lossy(&out.stdout))
}

pub fn parse_view(raw: &str) -> Result<PrView, String> {
    let value: serde_json::Value =
        serde_json::from_str(raw.trim()).map_err(|_| "PR の情報が読めません".to_string())?;
    let number = value
        .get("number")
        .and_then(|item| item.as_u64())
        .ok_or_else(|| "PR の情報が読めません".to_string())?;
    Ok(PrView {
        number,
        title: value
            .get("title")
            .and_then(|item| item.as_str())
            .unwrap_or("")
            .to_string(),
        base: value
            .get("baseRefName")
            .and_then(|item| item.as_str())
            .unwrap_or("")
            .to_string(),
        head: value
            .get("headRefName")
            .and_then(|item| item.as_str())
            .unwrap_or("")
            .to_string(),
        url: value
            .get("url")
            .and_then(|item| item.as_str())
            .unwrap_or("")
            .to_string(),
    })
}

pub fn review(cwd: &Path, action: ReviewAction, body: &str) -> Result<String, String> {
    review_inner(cwd, None, action, body)
}

pub fn review_number(cwd: &Path, number: u64, action: ReviewAction, body: &str) -> Result<String, String> {
    review_inner(cwd, Some(number), action, body)
}

fn review_inner(cwd: &Path, number: Option<u64>, action: ReviewAction, body: &str) -> Result<String, String> {
    if !cwd.is_dir() {
        return Err("フォルダがありません".into());
    }
    let mut args = vec!["pr".to_owned(), "review".to_owned()];
    if let Some(number) = number {
        args.push(number.to_string());
    }
    match action {
        ReviewAction::Approve => args.push("--approve".into()),
        ReviewAction::RequestChanges => args.push("--request-changes".into()),
        ReviewAction::Comment => args.push("--comment".into()),
    }
    let body = body.trim();
    if !body.is_empty() {
        args.push("--body".into());
        args.push(body.into());
    } else if matches!(action, ReviewAction::Comment | ReviewAction::RequestChanges) {
        return Err("コメントを入力してください".into());
    }
    finish(run_owned(cwd, &args), "レビューしました", "レビューできません")
}

/// AI の共著者が使うメールアドレス。名前は見ない。
fn is_ai_email(email: &str) -> bool {
    email == "noreply@anthropic.com"
        || email == "noreply@openai.com"
        || email.ends_with("[bot]@users.noreply.github.com")
        || email.ends_with("@cursor.com")
        || email.ends_with("@hisyocode.app")
}

fn is_ai_coauthor(line: &str) -> bool {
    let line = line.trim().to_lowercase();
    let Some(who) = line.strip_prefix("co-authored-by:") else { return false };
    let email = who.rsplit_once('<').and_then(|(_, rest)| rest.split_once('>')).map_or("", |(email, _)| email.trim());
    is_ai_email(email)
}

/// コミットメッセージから AI の共著者行だけを外す。人の共著者は残す。
pub fn strip_ai_coauthors(message: &str) -> String {
    let kept: Vec<&str> = message.lines().filter(|line| !is_ai_coauthor(line)).collect();
    kept.join("\n").trim_end().to_owned()
}

/// 外した行があるときだけ `Some`。なければリポジトリの既定の本文に任せる。
fn squash_body(commits: &[(String, String)]) -> Option<String> {
    let mut stripped = false;
    if let [(_, body)] = commits {
        let kept = strip_ai_coauthors(body);
        return (kept != body.trim_end()).then_some(kept);
    }
    let parts: Vec<String> = commits.iter().map(|(headline, body)| {
        let kept = strip_ai_coauthors(body);
        stripped |= kept != body.trim_end();
        if kept.trim().is_empty() { format!("* {headline}") } else { format!("* {headline}\n\n{kept}") }
    }).collect();
    stripped.then(|| parts.join("\n\n"))
}

fn pr_commits(raw: &str) -> Result<Vec<(String, String)>, String> {
    let value: serde_json::Value = serde_json::from_str(raw.trim()).map_err(|_| "PR の情報が読めません".to_string())?;
    let commits = value.get("commits").and_then(|v| v.as_array()).ok_or_else(|| "PR の情報が読めません".to_string())?;
    Ok(commits.iter().map(|commit| {
        let text = |key: &str| commit.get(key).and_then(|v| v.as_str()).unwrap_or("").to_owned();
        (text("messageHeadline"), text("messageBody"))
    }).collect())
}

/// 確認済みのときだけ呼ぶ。`--auto` は付けない。
/// `strip_ai` のスカッシュでは、コミットメッセージから AI の共著者行を外した本文で確定する。
pub fn merge(cwd: &Path, method: MergeMethod, expected_head: &str, strip_ai: bool) -> Result<String, String> {
    merge_in(&crate::terminal::ProjectDirectory::new(cwd, Default::default())?, method, expected_head, strip_ai)
}

pub fn merge_in(project: &crate::terminal::ProjectDirectory, method: MergeMethod, expected_head: &str, strip_ai: bool) -> Result<String, String> {
    merge_inner(project, None, method, expected_head, strip_ai, None)
}

pub fn merge_number(cwd: &Path, number: u64, method: MergeMethod, expected_head: &str, strip_ai: bool) -> Result<String, String> {
    merge_number_in(&ProjectDirectory::new(cwd, Default::default())?, number, method, expected_head, strip_ai, None)
}

pub fn merge_number_in(project: &ProjectDirectory, number: u64, method: MergeMethod, expected_head: &str, strip_ai: bool, repo: Option<&str>) -> Result<String, String> {
    merge_inner(project, Some(number), method, expected_head, strip_ai, repo)
}

pub fn enable_auto_merge_in(project: &crate::terminal::ProjectDirectory, number: u64, method: MergeMethod) -> Result<String, String> {
    change_auto_merge_in(project, number, Some(method), None)
}

pub fn disable_auto_merge_in(project: &crate::terminal::ProjectDirectory, number: u64) -> Result<String, String> {
    change_auto_merge_in(project, number, None, None)
}

pub(crate) fn change_auto_merge_in(
    project: &crate::terminal::ProjectDirectory, number: u64, method: Option<MergeMethod>, repo: Option<&str>,
) -> Result<String, String> {
    let number = number.to_string();
    let mut args = vec!["pr", "merge", &number];
    let (ok, fail) = if let Some(method) = method {
        args.extend(["--auto", method.flag()]);
        ("自動マージを設定しました", "自動マージを設定できませんでした")
    } else {
        args.push("--disable-auto");
        ("自動マージを解除しました", "自動マージを解除できませんでした")
    };
    if let Some(repo) = repo {
        args.extend(["--repo", repo]);
    }
    finish(run_project(project, &args), ok, fail)
}

fn merge_args(number: Option<u64>, method: MergeMethod, expected_head: &str) -> Vec<String> {
    let mut args = vec!["pr".into(), "merge".into()];
    if let Some(number) = number {
        args.push(number.to_string());
    }
    args.push(method.flag().into());
    args.extend(["--match-head-commit".into(), expected_head.into()]);
    args
}

fn merge_inner(project: &crate::terminal::ProjectDirectory, number: Option<u64>, method: MergeMethod, expected_head: &str, strip_ai: bool, repo: Option<&str>) -> Result<String, String> {
    let run = |args: &[String]| {
        let mut args: Vec<_> = args.iter().map(String::as_str).collect();
        if let Some(repo) = repo {
            args.extend(["--repo", repo]);
        }
        run_project(project, &args)
    };
    let mut args = merge_args(number, method, expected_head);
    let body;
    if strip_ai && method == MergeMethod::Squash {
        let mut view_args = vec!["pr".to_owned(), "view".to_owned()];
        if let Some(number) = number {
            view_args.push(number.to_string());
        }
        view_args.extend(["--json".into(), "commits".into()]);
        let out = run(&view_args)?;
        if !out.status.success() {
            let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
            return Err(if err.is_empty() { "PR がありません".into() } else { err });
        }
        body = squash_body(&pr_commits(&String::from_utf8_lossy(&out.stdout))?);
        if let Some(body) = &body {
            args.extend(["--body".into(), body.clone()]);
        }
    }
    finish(run(&args), "マージしました", "マージできません")
}

pub fn status(cwd: &Path, number: Option<u64>) -> Result<PrStatus, String> {
    let project = crate::terminal::ProjectDirectory::new(cwd, Default::default())?;
    status_in(&project, number)
}

pub fn status_in(project: &crate::terminal::ProjectDirectory, number: Option<u64>) -> Result<PrStatus, String> {
    let n = number.map(|n| n.to_string());
    let mut args = vec!["pr", "view"];
    if let Some(n) = n.as_deref() { args.push(n); }
    args.extend(["--json", "number,title,url,state,headRefOid,headRefName,baseRefName,reviewDecision,statusCheckRollup"]);
    let out = run_project(project, &args)?;
    if !out.status.success() { let err = String::from_utf8_lossy(&out.stderr).trim().to_string(); return Err(if err.is_empty() { "PR がありません".into() } else { err }); }
    parse_status(&String::from_utf8_lossy(&out.stdout))
}

pub fn parse_status(raw: &str) -> Result<PrStatus, String> {
    let value: serde_json::Value = serde_json::from_str(raw.trim()).map_err(|_| "PR の情報が読めません".to_string())?;
    let number = value.get("number").and_then(|v| v.as_u64()).ok_or_else(|| "PR の情報が読めません".to_string())?;
    let text = |key: &str| value.get(key).and_then(|v| v.as_str()).unwrap_or("").to_string();
    let checks = parse_checks(&value["statusCheckRollup"]);
    Ok(PrStatus { number, title: text("title"), url: text("url"), state: text("state"), head_sha: text("headRefOid"), head_ref: text("headRefName"), base_ref: text("baseRefName"), review_decision: value.get("reviewDecision").and_then(|v| v.as_str()).map(str::to_string), checks })
}

pub(crate) fn parse_checks(items: &serde_json::Value) -> Vec<Check> {
    let mut checks = Vec::new();
    if let Some(items) = items.as_array() {
        for item in items {
            let (name, url, state) = if item.get("__typename").and_then(|v| v.as_str()) == Some("StatusContext") || item.get("context").is_some() {
                let state = match item.get("state").and_then(|v| v.as_str()).unwrap_or("").to_ascii_uppercase().as_str() { "SUCCESS" => CheckState::Passed, "PENDING" | "EXPECTED" => CheckState::Pending, _ => CheckState::Failed };
                (item.get("context").and_then(|v| v.as_str()).unwrap_or("check"), item.get("targetUrl").and_then(|v| v.as_str()), state)
            } else {
                let status = item.get("status").and_then(|v| v.as_str()).unwrap_or("");
                let conclusion = item.get("conclusion").and_then(|v| v.as_str()).unwrap_or("").to_ascii_uppercase();
                let state = if status != "COMPLETED" { CheckState::Pending } else { match conclusion.as_str() { "SUCCESS" | "NEUTRAL" => CheckState::Passed, "SKIPPED" => CheckState::Skipped, _ => CheckState::Failed } };
                (item.get("name").and_then(|v| v.as_str()).unwrap_or("check"), item.get("detailsUrl").and_then(|v| v.as_str()), state)
            };
            let run_id = url.and_then(crate::github::actions_run_id);
            checks.push(Check { name: name.to_string(), state, url: url.map(str::to_string), run_id });
        }
    }
    checks
}

pub fn failed_logs(cwd: &Path, number: Option<u64>, tail_lines: usize) -> Result<String, String> {
    let status = status(cwd, number)?;
    let ids: Vec<_> = status.checks.iter().filter(|c| c.state == CheckState::Failed).filter_map(|c| c.run_id).collect::<std::collections::BTreeSet<_>>().into_iter().collect();
    if ids.is_empty() { return Ok(if status.checks.iter().any(|c| c.state == CheckState::Failed) { "ログを取れるチェックがありません".into() } else { "落ちたチェックはありません".into() }); }
    let mut sections = Vec::new();
    for id in ids {
        let id = id.to_string();
        let out = run(cwd, &["run", "view", &id, "--log-failed"])?;
        let body = finish(Ok(out), "ログがありません", "ログを取れません")?;
        let lines: Vec<_> = body.lines().collect();
        sections.push(format!("--- run {} ---\n{}", id, lines[lines.len().saturating_sub(tail_lines)..].join("\n")));
    }
    Ok(sections.join("\n\n"))
}

pub fn rerun_failed(cwd: &Path, number: Option<u64>) -> Result<String, String> {
    let status = status(cwd, number)?;
    let ids: Vec<_> = status.checks.iter().filter(|c| c.state == CheckState::Failed).filter_map(|c| c.run_id).collect::<std::collections::BTreeSet<_>>().into_iter().collect();
    if ids.is_empty() { return Ok("やり直すチェックはありません".into()); }
    let mut done = Vec::new();
    for id in ids { let id = id.to_string(); finish(run(cwd, &["run", "rerun", &id, "--failed"]), "", "チェックをやり直せません")?; done.push(id); }
    Ok(format!("run {} をやり直しました", done.join(", ")))
}

pub fn review_threads(cwd: &Path, number: u64) -> Result<Vec<ReviewThread>, String> {
    let repo = run(cwd, &["repo", "view", "--json", "owner,name"])?;
    if !repo.status.success() { return Err(String::from_utf8_lossy(&repo.stderr).trim().to_string()); }
    let repo: serde_json::Value = serde_json::from_slice(&repo.stdout).map_err(|_| "リポジトリ情報が読めません".to_string())?;
    let owner = repo.pointer("/owner/login").or_else(|| repo.get("owner")).and_then(|v| v.as_str()).ok_or_else(|| "リポジトリ情報が読めません".to_string())?;
    let name = repo.get("name").and_then(|v| v.as_str()).ok_or_else(|| "リポジトリ情報が読めません".to_string())?;
    let query = "query($owner:String!,$name:String!,$number:Int!){repository(owner:$owner,name:$name){pullRequest(number:$number){reviewThreads(first:50){nodes{id isResolved path line comments(first:20){nodes{author{login} body}}}}}}}";
    let args = vec!["api".to_string(), "graphql".into(), "-f".into(), format!("query={query}"), "-f".into(), format!("owner={owner}"), "-f".into(), format!("name={name}"), "-F".into(), format!("number={number}")];
    let out = run_owned(cwd, &args)?;
    if !out.status.success() { return Err(String::from_utf8_lossy(&out.stderr).trim().to_string()); }
    parse_review_threads(&String::from_utf8_lossy(&out.stdout))
}

pub fn parse_review_threads(raw: &str) -> Result<Vec<ReviewThread>, String> {
    let value: serde_json::Value = serde_json::from_str(raw.trim()).map_err(|_| "レビューの指摘が読めません".to_string())?;
    let nodes = value.pointer("/data/repository/pullRequest/reviewThreads/nodes").and_then(|v| v.as_array()).ok_or_else(|| "レビューの指摘が読めません".to_string())?;
    Ok(nodes.iter().filter(|n| n.get("isResolved").and_then(|v| v.as_bool()) == Some(false)).filter_map(|n| {
        let id = n.get("id")?.as_str()?.to_string();
        let comments = n.pointer("/comments/nodes")?.as_array()?.iter().map(|c| (c.pointer("/author/login").and_then(|v| v.as_str()).unwrap_or("").to_string(), c.get("body").and_then(|v| v.as_str()).unwrap_or("").to_string())).collect();
        Some(ReviewThread { id, path: n.get("path").and_then(|v| v.as_str()).unwrap_or("").into(), line: n.get("line").and_then(|v| v.as_u64()), comments })
    }).collect())
}

pub fn reply_thread(cwd: &Path, thread_id: &str, body: &str) -> Result<String, String> {
    graphql_mutation(cwd, "mutation($id:ID!,$body:String!){addPullRequestReviewThreadReply(input:{pullRequestReviewThreadId:$id,body:$body}){comment{id}}}", thread_id, body)
}

pub fn resolve_thread(cwd: &Path, thread_id: &str) -> Result<String, String> {
    graphql_mutation(cwd, "mutation($id:ID!){resolveReviewThread(input:{threadId:$id}){thread{id}}}", thread_id, "")
}

fn graphql_mutation(cwd: &Path, query: &str, id: &str, body: &str) -> Result<String, String> {
    let mut args = vec!["api".into(), "graphql".into(), "-f".into(), format!("query={query}"), "-f".into(), format!("id={id}")];
    if !body.is_empty() { args.extend(["-f".into(), format!("body={body}")]); }
    finish(run_owned(cwd, &args), "完了", "操作できません")
}


#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StackPr {
    pub number: u64,
    pub title: String,
    pub base: String,
    pub head: String,
    pub url: String,
    pub state: String,
}

#[derive(Clone, Debug, PartialEq)]
pub struct PrStack {
    pub root_base: String,
    pub nodes: Vec<StackNode>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct StackNode {
    pub pr: Pull,
    pub depth: usize,
    pub parent_number: Option<u64>,
}

pub fn build_stacks(pulls: &[Pull]) -> Vec<PrStack> {
    let pulls: BTreeMap<_, _> = pulls.iter()
        .filter(|pr| !pr.is_cross_repository && !pr.head_ref_name.is_empty() && !pr.base_ref_name.is_empty())
        .map(|pr| (pr.number, pr)).collect();
    let mut by_head = HashMap::new();
    for pr in pulls.values() {
        by_head.entry(pr.head_ref_name.as_str()).and_modify(|number| *number = None).or_insert(Some(pr.number));
    }
    let mut children = HashMap::<u64, Vec<u64>>::new();
    let mut roots = Vec::new();
    for pr in pulls.values() {
        if by_head[pr.head_ref_name.as_str()].is_none() {
            continue;
        }
        match by_head.get(pr.base_ref_name.as_str()) {
            Some(Some(parent)) => children.entry(*parent).or_default().push(pr.number),
            None => roots.push(pr.number),
            Some(None) => {}
        }
    }
    let mut visited = HashSet::new();
    let mut stacks = Vec::new();
    // Components without a root are cycles and have no valid execution order.
    for root in roots {
        let mut pending = vec![(root, 0, None)];
        let mut nodes = Vec::new();
        while let Some((number, depth, parent_number)) = pending.pop() {
            if !visited.insert(number) {
                continue;
            }
            nodes.push(StackNode { pr: pulls[&number].clone(), depth, parent_number });
            if let Some(children) = children.get(&number) {
                pending.extend(children.iter().rev().map(|&child| (child, depth + 1, Some(number))));
            }
        }
        if nodes.len() > 1 {
            stacks.push(PrStack { root_base: pulls[&root].base_ref_name.clone(), nodes });
        }
    }
    stacks
}

#[derive(Clone, Debug)]
pub struct StackRebaseTarget {
    pub number: u64,
    pub title: String,
    pub head: String,
    pub base: String,
    pub parent_base: Option<String>,
    pub expected_head_sha: String,
}

#[derive(Clone, Debug)]
pub struct StackMergeTarget {
    pub number: u64,
    pub title: String,
    pub head: String,
    pub base: String,
    pub expected_head_sha: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StackAction {
    Rebase,
    Merge,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StackStepStatus {
    Rebased,
    UpToDate,
    Merged,
    AlreadyMerged,
    Conflict { files: Vec<String>, message: String },
    Failed(String),
    Skipped(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StackStepOutcome {
    pub number: u64,
    pub title: String,
    pub status: StackStepStatus,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StackRunReport {
    pub action: StackAction,
    pub steps: Vec<StackStepOutcome>,
    pub cleanup_error: Option<String>,
}

fn run_stack<'a, T: 'a>(
    action: StackAction,
    nodes: impl IntoIterator<Item = (u64, &'a str, &'a T)>,
    mut run: impl FnMut(&T) -> Result<StackStepStatus, String>,
) -> StackRunReport {
    let mut stop: Option<&str> = None;
    let steps = nodes.into_iter().map(|(number, title, node)| {
        let status = match stop {
            Some(message) => StackStepStatus::Skipped(message.into()),
            None => run(node).unwrap_or_else(StackStepStatus::Failed),
        };
        let outcome = match &status {
            StackStepStatus::Conflict { .. } => {
                stop = Some("前の PR で競合したため中止しました");
                "conflict"
            }
            StackStepStatus::Failed(_) => {
                stop = Some("前の PR で失敗したため中止しました");
                "failed"
            }
            StackStepStatus::Skipped(_) => "skipped",
            StackStepStatus::UpToDate | StackStepStatus::AlreadyMerged => "unchanged",
            StackStepStatus::Rebased | StackStepStatus::Merged => "updated",
        };
        crate::dlog::kv("github.stack.step", &[
            ("action", match action { StackAction::Rebase => "rebase", StackAction::Merge => "merge" }),
            ("pr", &number.to_string()),
            ("result", outcome),
        ]);
        StackStepOutcome { number, title: title.into(), status }
    }).collect();
    StackRunReport { action, steps, cleanup_error: None }
}

fn git_line(project: &ProjectDirectory, args: &[&str]) -> Result<String, String> {
    git(project, args).map(|out| String::from_utf8_lossy(&out).trim_end_matches(['\r', '\n']).into())
}

fn branch_name(project: &ProjectDirectory, name: &str) -> Result<(), String> {
    if name.starts_with('-') || git(project, &["check-ref-format", &format!("refs/heads/{name}")]).is_err() {
        return Err("ブランチ名が正しくありません".into());
    }
    Ok(())
}

fn stack_push_url(project: &ProjectDirectory) -> Result<String, String> {
    let urls = git_line(project, &["remote", "get-url", "--push", "--all", "origin"])?;
    let mut urls = urls.lines();
    let url = urls.next().filter(|url| !url.is_empty());
    match (url, urls.next()) {
        (Some(url), None) => Ok(url.into()),
        _ => Err("origin のプッシュ先を1つに特定できませんでした".into()),
    }
}

fn is_ancestor(project: &ProjectDirectory, ancestor: &str, descendant: &str) -> Result<bool, String> {
    match project_output(project, "git", &["merge-base", "--is-ancestor", ancestor, descendant])?.status.code() {
        Some(0) => Ok(true),
        Some(1) => Ok(false),
        _ => Err("ブランチの履歴を確認できませんでした".into()),
    }
}

pub fn rebase_stack_in(project: &ProjectDirectory, nodes: &[StackRebaseTarget], repo: Option<&str>) -> Result<StackRunReport, String> {
    let root = git(project, &["rev-parse", "--show-toplevel"])?;
    let root = crate::project_files::git_path(root.strip_suffix(b"\n").unwrap_or(&root));
    let project = ProjectDirectory::new(&root, project.location.clone())?;
    let mut branches = std::collections::BTreeSet::new();
    for node in nodes {
        branch_name(&project, &node.head)?;
        branch_name(&project, &node.base)?;
        branches.extend([node.head.as_str(), node.base.as_str()]);
    }
    if nodes.is_empty() {
        return Ok(StackRunReport { action: StackAction::Rebase, steps: Vec::new(), cleanup_error: None });
    }
    let push_url = stack_push_url(&project)?;
    if let Some(expected_slug) = repo {
        let destination = crate::github::origin_repository(&push_url, |_| false);
        if !destination.is_some_and(|(host, slug)| host == crate::githost::GitHost::GitHub && slug == expected_slug) {
            return Err("origin のプッシュ先が対象のリポジトリと一致しません".into());
        }
    }
    let original = git_line(&project, &["rev-parse", "--verify", "HEAD"])?;
    let refs: Vec<_> = branches.into_iter().map(|branch| format!("+refs/heads/{branch}:refs/remotes/origin/{branch}")).collect();
    let mut fetch = vec!["fetch", "--no-tags", "--no-prune", "--no-prune-tags", "--refmap=", "origin"];
    fetch.extend(refs.iter().map(String::as_str));
    git(&project, &fetch)?;

    // Keep the user's HEAD, index and files (including ignored files) in their own worktree.
    let common = git_line(&project, &["rev-parse", "--path-format=absolute", "--git-common-dir"])?;
    let common = ProjectDirectory::new(Path::new(&common), project.location.clone())?;
    let temporary = tempfile::Builder::new().prefix("hisyocode-stack-")
        .tempdir_in(crate::project_files::filesystem_root(&common)?)
        .map_err(|e| e.to_string())?;
    let worktree = ProjectDirectory::new(
        &common.cwd.join(temporary.path().file_name().unwrap()),
        project.location.clone(),
    )?;
    let path = worktree.cwd.to_string_lossy();
    if let Err(error) = git(&project, &["worktree", "add", "--detach", &path, &original]) {
        if let Err(cleanup_error) = git(&project, &["worktree", "remove", "--force", &path]) {
            let path = temporary.keep();
            return Err(format!("{error}\nリベース用の作業ツリーを片づけられませんでした。{}\n{cleanup_error}", path.display()));
        }
        return Err(error);
    }
    let mut rewritten = HashMap::new();
    let mut report = run_stack(
        StackAction::Rebase,
        nodes.iter().map(|node| (node.number, node.title.as_str(), node)),
        |node| rebase_stack_step(&project, &worktree, node, repo, &push_url, &mut rewritten),
    );
    if let Err(error) = git(&project, &["worktree", "remove", "--force", &path]) {
        let path = temporary.keep();
        report.cleanup_error = Some(format!("リベース用の作業ツリーを片づけられませんでした。{}
{error}", path.display()));
    }
    Ok(report)
}

fn rebase_stack_step(
    project: &ProjectDirectory,
    worktree: &ProjectDirectory,
    node: &StackRebaseTarget,
    repo: Option<&str>,
    push_url: &str,
    rewritten: &mut HashMap<String, (String, String)>,
) -> Result<StackStepStatus, String> {
    if let Some(repo) = repo {
        let (_, pr) = stack_pull_view(project, Some(repo), node.number, &node.head, STACK_VIEW_FIELDS)?;
        if pr.state != "OPEN" {
            return Err(format!("クローズされています（現在のベース: `{}`）", pr.base_ref_name));
        }
        if pr.base_ref_name != node.base {
            return Err("ベースブランチが変わりました".into());
        }
        if !node.expected_head_sha.is_empty() && pr.head_ref_oid != node.expected_head_sha {
            return Err("PR の HEAD が変わりました".into());
        }
    }
    let head = format!("refs/remotes/origin/{}", node.head);
    let base = format!("refs/remotes/origin/{}", node.base);
    let local = format!("refs/heads/{}", node.head);
    let old_head = git_line(worktree, &["rev-parse", "--verify", &head])?;
    if !node.expected_head_sha.is_empty() && old_head != node.expected_head_sha {
        return Err("PR の HEAD が変わりました".into());
    }
    let verify_local = project_output(worktree, "git", &["show-ref", "--verify", "--quiet", &local])?;
    match verify_local.status.code() {
        Some(0) => {
            let count = git_line(worktree, &["rev-list", "--count", &format!("{old_head}..{local}")])?;
            if count != "0" {
                let log = git_line(worktree, &["log", "-g", "--format=%H", &head])?;
                let mut previously_pushed = false;
                for oid in log.lines() {
                    if is_ancestor(worktree, &local, oid)? {
                        previously_pushed = true;
                        break;
                    }
                }
                if !previously_pushed {
                    return Err("ローカルに未送信のコミットがあります".into());
                }
            }
        }
        Some(1) => {}
        _ => return Err("ローカルブランチを確認できませんでした".into()),
    }
    let (parent_old, new_base) = match rewritten.get(&node.base) {
        Some((old, new)) => (old.clone(), new.clone()),
        None => {
            let oid = git_line(worktree, &["rev-parse", "--verify", &base])?;
            (oid.clone(), oid)
        }
    };
    let old_base = if node.parent_base.is_none() {
        parent_old
    } else if is_ancestor(worktree, &parent_old, &old_head)? {
        let log = git_line(worktree, &["log", "-g", "--format=%H", &base])?;
        for entry in log.lines() {
            if entry != parent_old
                && is_ancestor(worktree, &parent_old, entry)?
                && is_ancestor(worktree, entry, &old_head)?
            {
                return Err("親ブランチが巻き戻されているため分岐点を確認できませんでした".into());
            }
        }
        parent_old
    } else {
        let uncertain_fork = "親ブランチの履歴が書き換わっているため分岐点を確認できませんでした";
        let fork = project_output(worktree, "git", &["merge-base", "--fork-point", &base, &old_head])?;
        match fork.status.code() {
            Some(0) => {
                let oid = String::from_utf8_lossy(&fork.stdout);
                let oid = oid.trim();
                if oid.is_empty() || !is_ancestor(worktree, oid, &old_head)? {
                    return Err(uncertain_fork.into());
                }
                oid.to_owned()
            }
            Some(1) => return Err(uncertain_fork.into()),
            _ => return Err("親ブランチとの分岐点を確認できませんでした".into()),
        }
    };
    if is_ancestor(worktree, &new_base, &old_head)? {
        return Ok(StackStepStatus::UpToDate);
    }
    if git_line(worktree, &["rev-list", "--merges", "--count", &format!("{old_base}..{old_head}")])? != "0" {
        return Err("マージコミットを含むため自動でリベースできませんでした".into());
    }

    git(worktree, &["checkout", "--detach", &old_head])?;
    let result = git(worktree, &["-c", "rebase.updateRefs=false", "rebase", "--no-autostash", "--onto", &new_base, &old_base]);
    if let Err(message) = result {
        let files = git(worktree, &["diff", "--name-only", "--diff-filter=U", "-z"]);
        if let Ok(files) = files.as_ref() {
            let files: Vec<_> = files.split(|&byte| byte == 0).filter(|file| !file.is_empty())
                .map(|file| String::from_utf8_lossy(file).into_owned()).collect();
            if !files.is_empty() {
                let aborted = git(worktree, &["rebase", "--abort"]);
                let message = match aborted {
                    Ok(_) => "ベースブランチと競合しています".into(),
                    Err(error) => format!("リベースを中止できませんでした: {error}"),
                };
                return Ok(StackStepStatus::Conflict { files, message });
            }
        }
        return Err(message);
    }
    let new_head = git_line(worktree, &["rev-parse", "--verify", "HEAD"])?;
    if stack_push_url(project)? != push_url {
        return Err("origin のプッシュ先が変わりました".into());
    }
    // Push through origin to record each successful rewrite in its tracking reflog.
    git(project, &["push", "--no-follow-tags", &format!("--force-with-lease={local}:{old_head}"), "origin", &format!("{new_head}:{local}")])?;
    rewritten.insert(node.head.clone(), (old_head, new_head));
    Ok(StackStepStatus::Rebased)
}

const STACK_VIEW_FIELDS: &str =
    "number,title,url,state,headRefOid,headRefName,baseRefName,reviewDecision,statusCheckRollup,mergeable,mergeStateStatus,isDraft,isCrossRepository";

fn stack_gh(project: &ProjectDirectory, repo: Option<&str>, args: &[&str], failure: &str) -> Result<String, String> {
    let mut args = args.to_vec();
    if let Some(repo) = repo {
        args.extend(["--repo", repo]);
    }
    finish(run_project(project, &args), "", failure)
}

fn stack_pull_view(
    project: &ProjectDirectory, repo: Option<&str>, number: u64, head: &str, fields: &str,
) -> Result<(String, Pull), String> {
    let raw = stack_gh(project, repo, &["pr", "view", &number.to_string(), "--json", fields], "PR を確認できませんでした")?;
    let pr: Pull = serde_json::from_str(&raw).map_err(|_| "PR の情報を読めませんでした")?;
    if pr.number != number || pr.is_cross_repository || pr.head_ref_name != head {
        return Err("PR のブランチが変わりました".into());
    }
    Ok((raw, pr))
}

pub fn merge_stack_in(
    project: &ProjectDirectory,
    nodes: &[StackMergeTarget],
    method: MergeMethod,
    strip_ai: bool,
    repo: Option<&str>,
) -> StackRunReport {
    let include_commits = strip_ai && method == MergeMethod::Squash;
    let merge_fields = if include_commits { format!("{STACK_VIEW_FIELDS},commits") } else { STACK_VIEW_FIELDS.into() };
    let mut merged_bases = HashMap::<String, String>::new();
    run_stack(StackAction::Merge, nodes.iter().map(|node| (node.number, node.title.as_str(), node)), |node| {
        let number = node.number.to_string();
        let view = |fields| stack_pull_view(project, repo, node.number, &node.head, fields);
        let expected = &node.expected_head_sha;
        let head_matches = |pr: &Pull| expected.is_empty() || pr.head_ref_oid == *expected;
        let verify_open = |pr: &Pull| {
            if pr.state == "CLOSED" {
                return Err(format!("クローズされています（現在のベース: `{}`）", pr.base_ref_name));
            }
            if pr.state != "OPEN" {
                return Err("PR の状態が変わりました".into());
            }
            if pr.head_ref_oid.is_empty() || !head_matches(pr) {
                return Err("PR の HEAD が変わりました".into());
            }
            Ok(())
        };
        let new_base = merged_bases.get(&node.base);
        let target_base = new_base.unwrap_or(&node.base);
        let (mut raw, mut pr) = view(&merge_fields)?;
        if pr.state == "MERGED" {
            if pr.base_ref_name != *target_base || !head_matches(&pr) {
                return Err(format!("予定と異なる状態でマージされています（ベース: `{}`）", pr.base_ref_name));
            }
            merged_bases.insert(node.head.clone(), pr.base_ref_name);
            return Ok(StackStepStatus::AlreadyMerged);
        }
        verify_open(&pr)?;
        let mut base_updated = None;
        let result = (|| {
            if pr.base_ref_name != *target_base {
                if new_base.is_none() || pr.base_ref_name != node.base {
                    return Err("ベースブランチが変わりました".into());
                }
                stack_gh(project, repo, &["pr", "edit", &number, "--base", target_base], "ベースを変更できませんでした")?;
                base_updated = Some(target_base);
                for attempt in 0..=3 {
                    if attempt > 0 {
                        #[cfg(not(test))]
                        std::thread::sleep(std::time::Duration::from_millis(350));
                    }
                    (raw, pr) = view(&merge_fields)?;
                    verify_open(&pr)?;
                    if pr.base_ref_name != *target_base {
                        return Err("ベースブランチが変わりました".into());
                    }
                    if pr.mergeable != "UNKNOWN" && pr.merge_state_status != "UNKNOWN" {
                        break;
                    }
                    if attempt == 3 {
                        return Err("マージ可能か確認できませんでした".into());
                    }
                }
            }
            if pr.is_draft {
                return Err("ドラフトのままです".into());
            }
            if pr.has_conflict() {
                return Ok(StackStepStatus::Conflict { files: Vec::new(), message: "ベースブランチと競合しています".into() });
            }
            let counts = pr.check_counts();
            if counts.failed > 0 {
                return Err("失敗したチェックがあります".into());
            }
            if counts.pending > 0 {
                return Err("チェックが実行中です".into());
            }
            if matches!(pr.merge_state_status.as_str(), "BLOCKED" | "BEHIND") {
                return Err("ブランチ保護やチェックの条件を満たしていません".into());
            }
            let expected_head = if expected.is_empty() { &pr.head_ref_oid } else { expected };
            let mut args = merge_args(Some(node.number), method, expected_head);
            if include_commits {
                if let Some(body) = squash_body(&pr_commits(&raw)?) {
                    args.extend(["--body".into(), body]);
                }
            }
            let args: Vec<_> = args.iter().map(String::as_str).collect();
            stack_gh(project, repo, &args, "マージできませんでした")?;
            let (_, merged) = view(STACK_VIEW_FIELDS)
                .map_err(|_| "マージ要求は送信しましたが、完了を確認できませんでした".to_string())?;
            match merged.state.as_str() {
                "OPEN" => return Err("マージキューに入ったか、完了を確認できませんでした".into()),
                "CLOSED" => return Err(format!("クローズされています（現在のベース: `{}`）", merged.base_ref_name)),
                "MERGED" if merged.head_ref_oid != *expected_head => {
                    return Err("確認した HEAD と異なるコミットがマージされました".into());
                }
                "MERGED" if merged.base_ref_name != *target_base => {
                    return Err(format!("想定と異なるベース（`{}`）へマージされました", merged.base_ref_name));
                }
                "MERGED" => {}
                _ => return Err("マージ要求は送信しましたが、完了を確認できませんでした".into()),
            }
            Ok(StackStepStatus::Merged)
        })();
        if matches!(result, Ok(StackStepStatus::Merged)) {
            merged_bases.insert(node.head.clone(), target_base.clone());
            return result;
        }
        if let Some(base) = base_updated {
            return match result {
                Err(error) => Err(format!("ベースを `{base}` に変更しました。{error}")),
                Ok(StackStepStatus::Conflict { files, message }) => Ok(StackStepStatus::Conflict {
                    files, message: format!("ベースを `{base}` に変更しました。{message}"),
                }),
                status => status,
            };
        }
        result
    })
}

pub fn list_stack(cwd: &Path) -> Result<Vec<Vec<StackPr>>, String> {
    list_stack_in(&crate::terminal::ProjectDirectory::new(cwd, Default::default())?)
}

pub fn list_stack_in(project: &crate::terminal::ProjectDirectory) -> Result<Vec<Vec<StackPr>>, String> {
    let out = run_project(
        project,
        &[
            "pr",
            "list",
            "--state",
            "open",
            "--json",
            "number,title,baseRefName,headRefName,url,state",
        ],
    )?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
        return Err(if err.is_empty() { "PR を列挙できません".into() } else { err });
    }
    parse_stack(&String::from_utf8_lossy(&out.stdout))
}

pub fn parse_stack(raw: &str) -> Result<Vec<Vec<StackPr>>, String> {
    parse_prs(raw).map(stack_chains)
}

pub fn parse_prs(raw: &str) -> Result<Vec<StackPr>, String> {
    let value: serde_json::Value =
        serde_json::from_str(raw.trim()).map_err(|_| "PR の情報が読めません".to_string())?;
    let items = value.as_array().ok_or_else(|| "PR の情報が読めません".to_string())?;
    let mut prs = Vec::new();
    for item in items {
        prs.push(StackPr {
            number: item.get("number").and_then(|v| v.as_u64()).unwrap_or(0),
            title: item.get("title").and_then(|v| v.as_str()).unwrap_or("").to_string(),
            base: item.get("baseRefName").and_then(|v| v.as_str()).unwrap_or("").to_string(),
            head: item.get("headRefName").and_then(|v| v.as_str()).unwrap_or("").to_string(),
            url: item.get("url").and_then(|v| v.as_str()).unwrap_or("").to_string(),
            state: item.get("state").and_then(|v| v.as_str()).unwrap_or("").to_string(),
        });
    }
    Ok(prs)
}

pub fn list_open_in(project: &crate::terminal::ProjectDirectory) -> Result<Vec<StackPr>, String> {
    let out = run_project(
        project,
        &["pr", "list", "--state", "open", "--limit", "30", "--json", "number,title,baseRefName,headRefName,url,state"],
    )?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
        return Err(if err.is_empty() { "PR を列挙できません".into() } else { err });
    }
    parse_prs(&String::from_utf8_lossy(&out.stdout))
}

pub fn stack_chains(prs: Vec<StackPr>) -> Vec<Vec<StackPr>> {
    let mut by_base = std::collections::BTreeMap::<String, Vec<usize>>::new();
    for (i, pr) in prs.iter().enumerate() {
        if !pr.base.is_empty() {
            by_base.entry(pr.base.clone()).or_default().push(i);
        }
    }
    let mut used = vec![false; prs.len()];
    let is_root = |pr: &StackPr, prs: &[StackPr]| !prs.iter().any(|other| other.head == pr.base);
    let mut stacks = Vec::new();
    let mut roots: Vec<usize> = prs
        .iter()
        .enumerate()
        .filter(|(_, pr)| is_root(pr, &prs))
        .map(|(i, _)| i)
        .collect();
    roots.sort_by_key(|i| prs[*i].number);
    for root in roots {
        if used[root] {
            continue;
        }
        let mut chain = Vec::new();
        let mut current = Some(root);
        while let Some(i) = current {
            if used[i] {
                break;
            }
            used[i] = true;
            chain.push(prs[i].clone());
            let head = prs[i].head.clone();
            current = by_base
                .get(&head)
                .and_then(|ids| ids.iter().copied().find(|j| !used[*j] && prs[*j].base == head));
        }
        if !chain.is_empty() {
            stacks.push(chain);
        }
    }
    for (i, pr) in prs.iter().enumerate() {
        if !used[i] {
            stacks.push(vec![pr.clone()]);
        }
    }
    stacks
}

pub fn format_stack(stacks: &[Vec<StackPr>]) -> String {
    if stacks.is_empty() {
        return "開いている PR はありません".into();
    }
    let mut lines = Vec::new();
    for (i, chain) in stacks.iter().enumerate() {
        if i > 0 {
            lines.push(String::new());
        }
        for (depth, pr) in chain.iter().enumerate() {
            let indent = "  ".repeat(depth);
            lines.push(format!(
                "{indent}#{} {} → {}",
                pr.number,
                if pr.title.is_empty() { pr.head.as_str() } else { pr.title.as_str() },
                pr.base
            ));
        }
    }
    lines.join("\n")
}

pub fn available() -> bool {
    match crate::sys::cmd(gh_bin()).arg("--version").output() {
        Ok(out) => out.status.success(),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => false,
        Err(_) => false,
    }
}

pub(crate) fn gh_bin() -> String {
    std::env::var("HISYOCODE_GH").unwrap_or_else(|_| "gh".into())
}

fn run_project(project: &crate::terminal::ProjectDirectory, args: &[&str]) -> Result<Output, String> {
    if !crate::project_files::filesystem_root(project)?.is_dir() {
        return Err("フォルダがありません".into());
    }
    let mut command = crate::project_git::project_command(project, &gh_bin(), args)?;
    match command.output() {
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Err("gh がありません".into()),
        Err(err) => Err(err.to_string()),
        Ok(out) => Ok(out),
    }
}

fn run(cwd: &Path, args: &[&str]) -> Result<Output, String> {
    let mut cmd = crate::sys::cmd(gh_bin());
    cmd.current_dir(cwd).args(args);
    match cmd.output() {
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Err("gh がありません".into()),
        Err(err) => Err(err.to_string()),
        Ok(out) => Ok(out),
    }
}

fn run_owned(cwd: &Path, args: &[String]) -> Result<Output, String> {
    let mut cmd = crate::sys::cmd(gh_bin());
    cmd.current_dir(cwd).args(args);
    match cmd.output() {
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Err("gh がありません".into()),
        Err(err) => Err(err.to_string()),
        Ok(out) => Ok(out),
    }
}

fn finish(got: Result<Output, String>, ok: &str, fail: &str) -> Result<String, String> {
    match got {
        Err(err) => Err(err),
        Ok(out) if out.status.success() => {
            let text = String::from_utf8_lossy(&out.stdout).trim().to_string();
            if text.is_empty() {
                Ok(ok.into())
            } else {
                Ok(text)
            }
        }
        Ok(out) => {
            let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
            Err(if err.is_empty() { fail.into() } else { err })
        }
    }
}

#[cfg(test)]
mod tests {
    fn stack_pull(number: u64, head: &str, base: &str, fork: bool) -> Pull {
        serde_json::from_value(serde_json::json!({
            "number": number, "title": format!("PR {number}"), "headRefName": head, "baseRefName": base,
            "url": format!("https://github.com/o/r/pull/{number}"), "isCrossRepository": fork,
            "statusCheckRollup": [], "state": "OPEN",
        })).unwrap()
    }

    #[test]
    fn build_stacks_orders_chains_and_branches() {
        let root = stack_pull(1, "one", "main", false);
        let child = stack_pull(2, "two", "one", false);
        let chain = build_stacks(&[stack_pull(3, "three", "two", false), child.clone(), root.clone()]);
        assert_eq!(chain.len(), 1);
        assert_eq!(chain[0].root_base, "main");
        let order = |stack: &PrStack| stack.nodes.iter()
            .map(|node| (node.pr.number, node.depth, node.parent_number)).collect::<Vec<_>>();
        assert_eq!(order(&chain[0]), [(1, 0, None), (2, 1, Some(1)), (3, 2, Some(2))]);
        let branches = build_stacks(&[stack_pull(3, "three", "one", false), child, root]);
        assert_eq!(branches.len(), 1);
        assert_eq!(order(&branches[0]), [(1, 0, None), (2, 1, Some(1)), (3, 1, Some(1))]);
    }

    #[test]
    fn build_stacks_excludes_cycles_singletons_and_forks() {
        let stacks = build_stacks(&[
            stack_pull(1, "one", "two", false),
            stack_pull(2, "two", "one", false),
            stack_pull(3, "three", "two", false),
            stack_pull(4, "four", "main", false),
            stack_pull(5, "five", "four", true),
            stack_pull(6, "six", "five", false),
            stack_pull(7, "seven", "main", false),
            stack_pull(8, "eight", "seven", false),
        ]);
        assert_eq!(stacks.len(), 1);
        assert_eq!(stacks[0].nodes.iter().map(|node| node.pr.number).collect::<Vec<_>>(), [7, 8]);
    }

    struct RebaseFixture {
        _directory: tempfile::TempDir,
        project: ProjectDirectory,
        nodes: Vec<StackRebaseTarget>,
    }

    impl RebaseFixture {
        fn new(conflict: bool) -> Self {
            let directory = tempfile::tempdir().unwrap();
            let project = ProjectDirectory::new(directory.path(), Default::default()).unwrap();
            let git = |args: &[&str]| git_line(&project, args).unwrap();
            git(&["init", "-b", "main", "work"]);
            git(&["init", "--bare", "remote.git"]);
            let project = ProjectDirectory::new(&directory.path().join("work"), Default::default()).unwrap();
            let git = |args: &[&str]| git_line(&project, args).unwrap();
            git(&["config", "user.email", "test@example.org"]);
            git(&["config", "user.name", "Stack test"]);
            git(&["remote", "add", "origin", "../remote.git"]);
            let commit = |file: &str, content: &str, message: &str| {
                fs::write(project.cwd.join(file), content).unwrap();
                git(&["add", "--", file]);
                git(&["commit", "-m", message]);
            };
            commit("shared", "initial\n", "main before stack");
            git(&["checkout", "-b", "feat-1"]);
            commit("parent", "parent\n", "parent PR");
            git(&["checkout", "-b", "feat-2"]);
            if conflict {
                commit("shared", "child change\n", "child PR");
                git(&["checkout", "-b", "feat-3"]);
                commit("third", "third\n", "third PR");
            } else {
                commit("child", "child\n", "child PR");
            }
            git(&["checkout", "main"]);
            git(&["push", "--all", "origin"]);
            commit("shared", "main change\n", "main after stack");
            git(&["push", "origin", "main"]);
            git(&["checkout", "-b", "work-in-progress"]);

            let mut nodes = vec![
                StackRebaseTarget { number: 1, title: "Parent".into(), head: "feat-1".into(), base: "main".into(), parent_base: None, expected_head_sha: String::new() },
                StackRebaseTarget { number: 2, title: "Child".into(), head: "feat-2".into(), base: "feat-1".into(), parent_base: Some("main".into()), expected_head_sha: String::new() },
            ];
            if conflict {
                nodes.push(StackRebaseTarget { number: 3, title: "Third".into(), head: "feat-3".into(),
                    base: "feat-2".into(), parent_base: Some("feat-1".into()), expected_head_sha: String::new() });
            }
            Self { _directory: directory, project, nodes }
        }

        fn git(&self, args: &[&str]) -> String {
            git_line(&self.project, args).unwrap()
        }
    }

    #[test]
    fn rebase_stack_pushes_the_parent_then_only_the_child_commits() {
        let repo = RebaseFixture::new(false);
        let original = repo.git(&["rev-parse", "HEAD", "feat-1", "feat-2"]);
        let report = rebase_stack_in(&repo.project, &repo.nodes, None).unwrap();
        assert_eq!(report.steps.iter().map(|step| &step.status).collect::<Vec<_>>(),
            [&StackStepStatus::Rebased, &StackStepStatus::Rebased]);
        assert_eq!(repo.git(&["branch", "--show-current"]), "work-in-progress");
        assert_eq!(repo.git(&["rev-parse", "HEAD", "feat-1", "feat-2"]), original);
        assert_eq!(repo.git(&["log", "--format=%s", "origin/main..origin/feat-2"]), "child PR\nparent PR");
        assert_eq!(repo.git(&["rev-parse", "origin/feat-2^"]), repo.git(&["rev-parse", "origin/feat-1"]));
        assert_eq!(repo.git(&["rev-parse", "origin/feat-1^"]), repo.git(&["rev-parse", "origin/main"]));
        let heads = repo.git(&["ls-remote", "--heads", "origin"]);
        for &name in &["feat-1", "feat-2"] {
            assert!(heads.contains(&format!("{}\trefs/heads/{name}", repo.git(&["rev-parse", &format!("origin/{name}")]))));
        }
        assert_eq!(repo.git(&["worktree", "list", "--porcelain"]).matches("worktree ").count(), 1);
        assert!(repo.git(&["status", "--porcelain"]).is_empty());
    }

    #[test]
    fn rebase_stack_aborts_child_conflict_and_keeps_detached_head() {
        let repo = RebaseFixture::new(true);
        repo.git(&["checkout", "--detach"]);
        let original = repo.git(&["rev-parse", "HEAD"]);
        let child = repo.git(&["ls-remote", "--heads", "origin", "feat-2", "feat-3"]);
        let report = rebase_stack_in(&repo.project, &repo.nodes, None).unwrap();
        assert_eq!(report.steps[0].status, StackStepStatus::Rebased);
        assert!(matches!(&report.steps[1].status, StackStepStatus::Conflict { files, .. } if files == &["shared"]));
        assert_eq!(report.steps[2].status, StackStepStatus::Skipped("前の PR で競合したため中止しました".into()));
        assert_eq!(repo.git(&["ls-remote", "--heads", "origin", "feat-2", "feat-3"]), child);
        assert_eq!(repo.git(&["rev-parse", "origin/feat-1^"]), repo.git(&["rev-parse", "origin/main"]));
        assert_eq!(repo.git(&["rev-parse", "HEAD"]), original);
        assert!(repo.git(&["branch", "--show-current"]).is_empty());
        assert_eq!(repo.git(&["worktree", "list", "--porcelain"]).matches("worktree ").count(), 1);
        assert!(repo.git(&["status", "--porcelain"]).is_empty());
    }

    #[test]
    fn rebase_stack_keeps_dirty_worktree_and_in_progress_merge() {
        let repo = RebaseFixture::new(false);
        let original = repo.git(&["rev-parse", "HEAD", "feat-1", "feat-2"]);
        fs::write(repo.project.cwd.join("shared"), "staged\n").unwrap();
        repo.git(&["add", "--", "shared"]);
        fs::write(repo.project.cwd.join("shared"), "unstaged\n").unwrap();
        let git_dir = repo.git(&["rev-parse", "--absolute-git-dir"]);
        let merge_head = Path::new(&git_dir).join("MERGE_HEAD");
        let merging = format!("{}\n", repo.git(&["rev-parse", "feat-1"]));
        fs::write(&merge_head, &merging).unwrap();

        let report = rebase_stack_in(&repo.project, &repo.nodes, None).unwrap();
        assert!(report.steps.iter().all(|step| step.status == StackStepStatus::Rebased), "{report:?}");
        assert_eq!(repo.git(&["rev-parse", "HEAD", "feat-1", "feat-2"]), original);
        assert_eq!(repo.git(&["branch", "--show-current"]), "work-in-progress");
        assert_eq!(repo.git(&["show", ":shared"]), "staged");
        assert_eq!(fs::read_to_string(repo.project.cwd.join("shared")).unwrap(), "unstaged\n");
        assert_eq!(fs::read_to_string(merge_head).unwrap(), merging);
    }

    #[test]
    fn rebase_stack_can_repeat_until_local_branch_has_unpushed_commits() {
        let repo = RebaseFixture::new(false);
        let local = repo.git(&["rev-parse", "feat-1", "feat-2"]);
        let first = rebase_stack_in(&repo.project, &repo.nodes, None).unwrap();
        assert!(first.steps.iter().all(|step| step.status == StackStepStatus::Rebased), "{first:?}");
        repo.git(&["checkout", "main"]);
        repo.git(&["commit", "--allow-empty", "-m", "main after first rebase"]);
        repo.git(&["push", "origin", "main"]);
        let second = rebase_stack_in(&repo.project, &repo.nodes, None).unwrap();
        assert!(second.steps.iter().all(|step| step.status == StackStepStatus::Rebased), "{second:?}");
        assert_eq!(repo.git(&["rev-parse", "feat-1", "feat-2"]), local);
        assert_eq!(repo.git(&["log", "--format=%s", "origin/main..origin/feat-2"]), "child PR\nparent PR");

        let remote = repo.git(&["ls-remote", "--heads", "origin"]);
        repo.git(&["checkout", "feat-1"]);
        repo.git(&["commit", "--allow-empty", "-m", "local work"]);
        let local_head = repo.git(&["rev-parse", "HEAD"]);
        let report = rebase_stack_in(&repo.project, &repo.nodes, None).unwrap();
        assert_eq!(report.steps[0].status, StackStepStatus::Failed("ローカルに未送信のコミットがあります".into()));
        assert!(matches!(report.steps[1].status, StackStepStatus::Skipped(_)));
        assert_eq!(repo.git(&["rev-parse", "HEAD"]), local_head);
        assert_eq!(repo.git(&["ls-remote", "--heads", "origin"]), remote);
    }

    #[test]
    fn rebase_stack_uses_the_child_fork_after_parent_review_commits() {
        let repo = RebaseFixture::new(false);
        repo.git(&["checkout", "feat-1"]);
        fs::write(repo.project.cwd.join("review"), "review change\n").unwrap();
        repo.git(&["add", "--", "review"]);
        repo.git(&["commit", "-m", "parent review"]);
        repo.git(&["push", "origin", "feat-1"]);
        repo.git(&["checkout", "main"]);
        repo.git(&["commit", "--allow-empty", "-m", "main after review"]);
        repo.git(&["push", "origin", "main"]);

        let report = rebase_stack_in(&repo.project, &repo.nodes, None).unwrap();
        assert!(report.steps.iter().all(|step| step.status == StackStepStatus::Rebased), "{report:?}");
        assert_eq!(repo.git(&["log", "--format=%s", "origin/main..origin/feat-1"]), "parent review\nparent PR");
        assert_eq!(repo.git(&["log", "--format=%s", "origin/feat-1..origin/feat-2"]), "child PR");
        assert_eq!(repo.git(&["rev-parse", "origin/feat-2^"]), repo.git(&["rev-parse", "origin/feat-1"]));
    }

    #[test]
    fn rebase_stack_stops_before_replaying_a_rolled_back_parent_commit() {
        let repo = RebaseFixture::new(false);
        repo.git(&["checkout", "feat-1"]);
        fs::write(repo.project.cwd.join("withdrawn"), "withdrawn change\n").unwrap();
        repo.git(&["add", "--", "withdrawn"]);
        repo.git(&["commit", "-m", "withdrawn parent change"]);
        repo.git(&["push", "origin", "feat-1"]);
        repo.git(&["checkout", "feat-2"]);
        repo.git(&["rebase", "feat-1"]);
        repo.git(&["push", "--force", "origin", "feat-2"]);
        repo.git(&["branch", "-f", "feat-1", "feat-1^"]);
        repo.git(&["push", "--force", "origin", "feat-1"]);
        repo.git(&["checkout", "main"]);
        repo.git(&["commit", "--allow-empty", "-m", "main after rollback"]);
        repo.git(&["push", "origin", "main"]);

        let child = repo.git(&["ls-remote", "--heads", "origin", "feat-2"]);
        let report = rebase_stack_in(&repo.project, &repo.nodes, None).unwrap();
        assert_eq!(report.steps[0].status, StackStepStatus::Rebased);
        assert_eq!(report.steps[1].status, StackStepStatus::Failed(
            "親ブランチが巻き戻されているため分岐点を確認できませんでした".into()));
        assert_eq!(repo.git(&["log", "--format=%s", "origin/main..origin/feat-1"]), "parent PR");
        assert_eq!(repo.git(&["ls-remote", "--heads", "origin", "feat-2"]), child);
    }

    #[test]
    fn rebase_stack_stops_when_rewritten_parent_cannot_identify_child_fork() {
        for rewrite_in_run in [true, false] {
            let repo = RebaseFixture::new(false);
            repo.git(&["checkout", "--detach", "feat-1"]);
            if !rewrite_in_run {
                repo.git(&["rebase", "main"]);
            }
            repo.git(&["commit", "--amend", "-m", "amended parent"]);
            repo.git(&["push", "--force", "origin", "HEAD:refs/heads/feat-1"]);
            // With the old tip unavailable, there is no trustworthy cut point for the child.
            repo.git(&["reflog", "expire", "--expire=all", "refs/remotes/origin/feat-1"]);
            repo.git(&["branch", "-f", "feat-1", "HEAD"]);
            let child = repo.git(&["ls-remote", "--heads", "origin", "feat-2"]);
            let report = rebase_stack_in(&repo.project, &repo.nodes, None).unwrap();
            assert_eq!(report.steps[0].status,
                if rewrite_in_run { StackStepStatus::Rebased } else { StackStepStatus::UpToDate });
            assert_eq!(report.steps[1].status, StackStepStatus::Failed(
                "親ブランチの履歴が書き換わっているため分岐点を確認できませんでした".into()));
            assert_eq!(repo.git(&["ls-remote", "--heads", "origin", "feat-2"]), child);
        }
    }

    #[test]
    fn rebase_stack_stops_before_flattening_merge_commits() {
        let repo = RebaseFixture::new(false);
        repo.git(&["checkout", "-b", "side", "feat-1^"]);
        fs::write(repo.project.cwd.join("side"), "side\n").unwrap();
        repo.git(&["add", "--", "side"]);
        repo.git(&["commit", "-m", "side change"]);
        repo.git(&["checkout", "feat-1"]);
        repo.git(&["merge", "--no-ff", "--no-edit", "side"]);
        repo.git(&["push", "origin", "feat-1"]);
        let remote = repo.git(&["ls-remote", "--heads", "origin"]);
        let report = rebase_stack_in(&repo.project, &repo.nodes, None).unwrap();
        assert_eq!(report.steps[0].status, StackStepStatus::Failed("マージコミットを含むため自動でリベースできませんでした".into()));
        assert!(matches!(report.steps[1].status, StackStepStatus::Skipped(_)));
        assert_eq!(repo.git(&["ls-remote", "--heads", "origin"]), remote);
    }

    #[test]
    fn rebase_stack_fetch_keeps_local_tags_and_unrelated_refs() {
        let repo = RebaseFixture::new(false);
        repo.git(&["config", "fetch.prune", "true"]);
        repo.git(&["config", "fetch.pruneTags", "true"]);
        repo.git(&["tag", "local-only"]);
        repo.git(&["update-ref", "refs/remotes/origin/unrelated", "HEAD"]);
        let refs = repo.git(&["rev-parse", "refs/tags/local-only", "refs/remotes/origin/unrelated"]);
        let report = rebase_stack_in(&repo.project, &repo.nodes, None).unwrap();
        assert!(report.steps.iter().all(|step| step.status == StackStepStatus::Rebased), "{report:?}");
        assert_eq!(repo.git(&["rev-parse", "refs/tags/local-only", "refs/remotes/origin/unrelated"]), refs);
    }

    #[test]
    fn rebase_stack_does_not_push_local_annotated_tags() {
        let repo = RebaseFixture::new(false);
        repo.git(&["config", "push.followTags", "true"]);
        repo.git(&["tag", "-a", "local-only", "-m", "local tag", "main"]);
        let tag = repo.git(&["rev-parse", "refs/tags/local-only"]);

        let report = rebase_stack_in(&repo.project, &repo.nodes, None).unwrap();
        assert!(report.steps.iter().all(|step| step.status == StackStepStatus::Rebased), "{report:?}");
        assert!(repo.git(&["ls-remote", "--tags", "origin"]).is_empty());
        assert_eq!(repo.git(&["rev-parse", "refs/tags/local-only"]), tag);
    }

    #[test]
    fn rebase_stack_rejects_invalid_refs_push_destinations_and_fetched_head() {
        let mut repo = RebaseFixture::new(false);
        let mut invalid = repo.nodes.clone();
        invalid[0].head = "../bad".into();
        assert!(rebase_stack_in(&repo.project, &invalid, None).unwrap_err().contains("ブランチ名"));

        let remote = repo.git(&["ls-remote", "--heads", "origin"]);
        repo.git(&["remote", "set-url", "--push", "origin", "git@github.com:other/repo.git"]);
        assert!(rebase_stack_in(&repo.project, &repo.nodes, Some("github.com/o/r")).unwrap_err().contains("一致しません"));
        repo.git(&["remote", "set-url", "--add", "--push", "origin", "../remote.git"]);
        assert!(rebase_stack_in(&repo.project, &repo.nodes, None).unwrap_err().contains("1つに特定できませんでした"));
        repo.git(&["config", "--unset-all", "remote.origin.pushurl"]);

        repo.nodes[0].expected_head_sha = repo.git(&["rev-parse", "main"]);
        let report = rebase_stack_in(&repo.project, &repo.nodes, None).unwrap();
        assert_eq!(report.steps[0].status, StackStepStatus::Failed("PR の HEAD が変わりました".into()));
        assert_eq!(repo.git(&["ls-remote", "--heads", "origin"]), remote);
    }

    #[cfg(unix)]
    #[test]
    fn rebase_stack_lease_preserves_a_remote_update_during_rebase() {
        use std::os::unix::fs::PermissionsExt;

        let repo = RebaseFixture::new(false);
        let main = repo.git(&["rev-parse", "main"]);
        let hooks = repo.project.cwd.join(".git/hooks");
        fs::create_dir_all(&hooks).unwrap();
        let hook = hooks.join("pre-rebase");
        fs::write(&hook, format!(r#"#!/bin/sh
common=$(git rev-parse --path-format=absolute --git-common-dir) || exit 1
git --git-dir="$common/../../remote.git" update-ref refs/heads/feat-1 {main}
"#)).unwrap();
        fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();
        repo.git(&["config", "core.hooksPath", hooks.to_str().unwrap()]);

        let report = rebase_stack_in(&repo.project, &repo.nodes, None).unwrap();
        assert!(matches!(&report.steps[0].status, StackStepStatus::Failed(message) if message.contains("stale info")));
        assert!(matches!(report.steps[1].status, StackStepStatus::Skipped(_)));
        assert_eq!(repo.git(&["ls-remote", "--heads", "origin", "feat-1"]), format!("{main}\trefs/heads/feat-1"));
        assert_eq!(repo.git(&["branch", "--show-current"]), "work-in-progress");
    }

    #[test]
    fn rebase_stack_reports_up_to_date_when_base_is_already_an_ancestor() {
        let repo = RebaseFixture::new(false);
        repo.git(&["push", "--force", "origin", "feat-1:refs/heads/main"]);
        let previous = repo.git(&["ls-remote", "--heads", "origin"]);
        let report = rebase_stack_in(&repo.project, &repo.nodes, None).unwrap();
        assert!(report.steps.iter().all(|step| step.status == StackStepStatus::UpToDate));
        assert_eq!(repo.git(&["ls-remote", "--heads", "origin"]), previous);
    }

    #[cfg(unix)]
    #[test]
    fn merge_stack_retargets_children_then_stops_on_conflict_or_checks() {
        use std::os::unix::fs::PermissionsExt;
        const CHILD: &str = "HISYOCODE_TEST_STACK_MERGE_MODE";
        if let Ok(mode) = std::env::var(CHILD) {
            let cwd = std::env::current_dir().unwrap();
            let project = ProjectDirectory::new(&cwd, Default::default()).unwrap();
            let mut nodes = vec![
                StackMergeTarget { number: 1, title: "Parent".into(), head: "feat-1".into(), base: "main".into(), expected_head_sha: "parent-oid".into() },
                StackMergeTarget { number: 2, title: "Child".into(), head: "feat-2".into(), base: "feat-1".into(), expected_head_sha: "old-child-oid".into() },
            ];
            if matches!(mode.as_str(), "conflict" | "failed" | "pending") {
                nodes.push(StackMergeTarget { number: 3, title: "Third".into(),
                    head: "feat-3".into(), base: "feat-2".into(), expected_head_sha: "third-oid".into() });
            }
            let report = merge_stack_in(&project, &nodes, MergeMethod::Squash, mode == "strip", Some("github.com/o/r"));
            let parent_error = match mode.as_str() {
                "changed" => Some("PR の HEAD が変わりました"),
                "queued" => Some("マージキューに入ったか、完了を確認できませんでした"),
                "unverified" => Some("マージ要求は送信しましたが、完了を確認できませんでした"),
                "wrong-result-base" => Some("想定と異なるベース（`other`）へマージされました"),
                "wrong-result-head" => Some("確認した HEAD と異なるコミットがマージされました"),
                "closed-result" => Some("クローズされています（現在のベース: `other`）"),
                "already-other-base" => Some("予定と異なる状態でマージされています（ベース: `other`）"),
                "already-other-head" => Some("予定と異なる状態でマージされています（ベース: `main`）"),
                _ => None,
            };
            if let Some(error) = parent_error {
                assert_eq!(report.steps[0].status, StackStepStatus::Failed(error.into()));
                assert!(matches!(report.steps[1].status, StackStepStatus::Skipped(_)));
                assert!(!cwd.join("retargeted").exists());
                assert_eq!(cwd.join("merged-1").exists(),
                    matches!(mode.as_str(), "queued" | "unverified" | "wrong-result-base" | "wrong-result-head" | "closed-result"));
                assert!(!cwd.join("unexpected").exists());
                return;
            }
            assert_eq!(report.steps[0].status,
                if mode == "already" { StackStepStatus::AlreadyMerged } else { StackStepStatus::Merged });
            let partial = |message| StackStepStatus::Failed(format!("ベースを `main` に変更しました。{message}"));
            let child_status = match mode.as_str() {
                "ok" | "already" | "retry" | "strip" => StackStepStatus::Merged,
                "conflict" => StackStepStatus::Conflict {
                    files: Vec::new(),
                    message: "ベースを `main` に変更しました。ベースブランチと競合しています".into(),
                },
                "failed" => partial("失敗したチェックがあります"),
                "pending" => partial("チェックが実行中です"),
                "unknown" => partial("マージ可能か確認できませんでした"),
                "blocked" | "behind" => partial("ブランチ保護やチェックの条件を満たしていません"),
                "edit-head-changed" => partial("PR の HEAD が変わりました"),
                "child-changed" => StackStepStatus::Failed("PR の HEAD が変わりました".into()),
                "child-closed" => StackStepStatus::Failed("クローズされています（現在のベース: `feat-1`）".into()),
                _ => panic!("unknown fixture"),
            };
            assert_eq!(report.steps[1].status, child_status, "{report:?}");
            assert_eq!(cwd.join("retargeted").exists(), !matches!(mode.as_str(), "child-changed" | "child-closed"));
            assert_eq!(cwd.join("merged-2").exists(), child_status == StackStepStatus::Merged);
            if mode == "retry" {
                assert!(cwd.join("recalculated").exists());
            }
            if mode == "unknown" {
                assert_eq!(fs::read_to_string(cwd.join("retries")).unwrap().lines().count(), 4);
            }
            if nodes.len() == 3 {
                assert!(matches!(report.steps[2].status, StackStepStatus::Skipped(_)));
                assert!(!cwd.join("merged-2").exists());
            }
            assert!(!cwd.join("unexpected").exists());
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let fake = dir.path().join("gh");
        fs::write(&fake, r#"#!/bin/sh
mode="$HISYOCODE_TEST_STACK_MERGE_MODE"
case "$*" in *" --repo github.com/o/r") ;; *) exit 20 ;; esac
state=OPEN
checks='[]'
mergeable=MERGEABLE
merge_status=CLEAN
case "$2:$3" in
  view:1)
    base=main; head=parent-oid
    case "$mode" in
      changed) head=new-parent-oid ;;
      already) state=MERGED ;;
      already-other-base) state=MERGED; base=other ;;
      already-other-head) state=MERGED; head=new-parent-oid ;;
    esac
    if [ -f merged-1 ]; then
      case "$mode" in
        queued) ;;
        unverified) exit 1 ;;
        wrong-result-base) state=MERGED; base=other ;;
        wrong-result-head) state=MERGED; head=new-parent-oid ;;
        closed-result) state=CLOSED; base=other ;;
        *) state=MERGED ;;
      esac
    fi ;;
  view:2)
    base=feat-1; head=old-child-oid
    case "$mode" in
      child-changed) head=new-child-oid ;;
      child-closed) state=CLOSED ;;
    esac
    if [ -f retargeted ]; then
      base=main
      case "$mode" in
        conflict) merge_status=DIRTY ;;
        failed) checks='[{"name":"CI","status":"COMPLETED","conclusion":"FAILURE"}]' ;;
        pending) checks='[{"name":"CI","status":"IN_PROGRESS"}]' ;;
        blocked) merge_status=BLOCKED ;;
        behind) merge_status=BEHIND ;;
        edit-head-changed) head=new-child-oid ;;
        retry)
          if [ ! -f recalculated ]; then merge_status=UNKNOWN; touch recalculated; fi ;;
        unknown) mergeable=UNKNOWN; echo view >> retries ;;
      esac
    fi
    if [ -f merged-2 ]; then state=MERGED; fi ;;
  merge:1|merge:2)
    if [ "$3" = 1 ]; then head=parent-oid; else head=old-child-oid; fi
    [ "$4 $5 $6" = "--squash --match-head-commit $head" ] || exit 21
    if [ "$mode" = strip ]; then [ "$7 $8" = "--body Keep this" ] || exit 21; fi
    touch "merged-$3"; exit ;;
  edit:2) [ "$4 $5" = "--base main" ] || exit 21; touch retargeted; exit ;;
  *) touch unexpected; exit 22 ;;
esac
commits=
case "$5" in
  *,commits) commits=',"commits":[{"messageHeadline":"PR","messageBody":"Keep this\n\nCo-Authored-By: Claude <noreply@anthropic.com>"}]' ;;
  commits) touch unexpected; exit 22 ;;
esac
printf '{"number":%s,"title":"PR","url":"","state":"%s","headRefOid":"%s","headRefName":"feat-%s","baseRefName":"%s","mergeable":"%s","mergeStateStatus":"%s","statusCheckRollup":%s,"isCrossRepository":false%s}\n' "$3" "$state" "$head" "$3" "$base" "$mergeable" "$merge_status" "$checks" "$commits"
"#).unwrap();
        fs::set_permissions(&fake, fs::Permissions::from_mode(0o755)).unwrap();
        for mode in [
            "ok", "already", "conflict", "failed", "pending", "changed", "queued", "strip", "unverified",
            "wrong-result-base", "wrong-result-head", "closed-result", "already-other-base", "already-other-head", "child-changed", "child-closed",
            "edit-head-changed", "retry", "unknown", "blocked", "behind",
        ] {
            let project = dir.path().join(mode);
            fs::create_dir(&project).unwrap();
            let output = crate::sys::cmd(std::env::current_exe().unwrap())
                .args(["--exact", "pr_open::tests::merge_stack_retargets_children_then_stops_on_conflict_or_checks"])
                .env(CHILD, mode).env("HISYOCODE_GH", &fake).current_dir(project).output().unwrap();
            assert!(output.status.success() && String::from_utf8_lossy(&output.stdout).contains("1 passed"),
                "{mode}: {}\n{}", String::from_utf8_lossy(&output.stdout), String::from_utf8_lossy(&output.stderr));
        }
    }

    #[test]
    fn squash_body_drops_only_ai_coauthors() {
        let message = "本文\n\nCo-Authored-By: Claude Sonnet <noreply@anthropic.com>\nCo-authored-by: Hanako <hanako@example.com>\nCo-authored-by: copilot[bot] <x[bot]@users.noreply.github.com>\nCo-authored-by: Claude Tanaka <claude@example.com>";
        assert_eq!(strip_ai_coauthors(message), "本文\n\nCo-authored-by: Hanako <hanako@example.com>\nCo-authored-by: Claude Tanaka <claude@example.com>");
        let raw = r#"{"commits":[{"messageHeadline":"直す","messageBody":"Co-Authored-By: Claude <noreply@anthropic.com>"},{"messageHeadline":"足す","messageBody":"詳細"}]}"#;
        assert_eq!(squash_body(&pr_commits(raw).unwrap()).as_deref(), Some("* 直す\n\n* 足す\n\n詳細"));
        let single = r#"{"commits":[{"messageHeadline":"直す","messageBody":"詳細\n\nCo-Authored-By: Claude <noreply@anthropic.com>"}]}"#;
        assert_eq!(squash_body(&pr_commits(single).unwrap()).as_deref(), Some("詳細"));
        let plain = r#"{"commits":[{"messageHeadline":"直す","messageBody":"詳細"}]}"#;
        assert_eq!(squash_body(&pr_commits(plain).unwrap()), None);
    }

    use super::*;
    use std::fs;

    fn tmp() -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "hisyocode-pr-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn empty_title_or_missing_dir_is_refused() {
        let dir = tmp();
        assert_eq!(create(&dir, "", "body").unwrap_err(), "タイトルを入力してください");
        assert_eq!(
            create(Path::new("/tmp/example-missing-hisyocode-pr"), "t", "").unwrap_err(),
            "フォルダがありません"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn missing_dir_is_refused_for_review_and_merge() {
        let missing = Path::new("/tmp/example-missing-hisyocode-pr-review");
        assert_eq!(
            review(missing, ReviewAction::Approve, "").unwrap_err(),
            "フォルダがありません"
        );
        assert_eq!(
            merge(missing, MergeMethod::Merge, "sha", false).unwrap_err(),
            "フォルダがありません"
        );
        assert_eq!(ReviewAction::parse("不明").unwrap_err(), "レビュー操作がありません");
    }

    #[test]
    fn view_text_names_the_base_branch() {
        let view = parse_view(
            r#"{"number":12,"title":"fix typo","baseRefName":"main","headRefName":"feat/x","url":"https://example.invalid/pr/12"}"#,
        )
        .unwrap();
        assert_eq!(view.number, 12);
        assert_eq!(view.base, "main");
        let text = view.confirm_merge_text();
        assert!(text.contains("main"), "{text}");
        assert!(text.contains("#12"), "{text}");
        assert!(text.contains("マージする"));
    }

    #[test]
    fn comment_review_requires_body() {
        let dir = tmp();
        assert_eq!(
            review(&dir, ReviewAction::Comment, "  ").unwrap_err(),
            "コメントを入力してください"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn auto_merge_commands_use_the_project_and_report_gh_errors() {
        use std::os::unix::fs::PermissionsExt;
        const CHILD: &str = "HISYOCODE_TEST_AUTO_MERGE_PROJECT";
        if let Some(cwd) = std::env::var_os(CHILD) {
            let project = crate::terminal::ProjectDirectory::new(Path::new(&cwd), Default::default()).unwrap();
            for method in [MergeMethod::Merge, MergeMethod::Squash, MergeMethod::Rebase] {
                assert_eq!(enable_auto_merge_in(&project, 42, method).unwrap(), format!("enabled {}", method.flag()));
            }
            assert_eq!(disable_auto_merge_in(&project, 42).unwrap(), "自動マージを解除しました");
            assert_eq!(change_auto_merge_in(&project, 42, Some(MergeMethod::Merge), Some("github.com/o/r")).unwrap(), "enabled --merge");
            assert_eq!(change_auto_merge_in(&project, 42, None, Some("github.com/o/r")).unwrap(), "自動マージを解除しました");
            assert_eq!(enable_auto_merge_in(&project, 43, MergeMethod::Merge).unwrap_err(), "permission denied");
            assert_eq!(disable_auto_merge_in(&project, 43).unwrap_err(), "自動マージを解除できませんでした");
            return;
        }
        let dir = tmp();
        let fake = dir.join("gh");
        fs::write(&fake, r#"#!/bin/sh
[ "$PWD" = "$HISYOCODE_TEST_AUTO_MERGE_PROJECT" ] || exit 20
case "$*" in
  'pr merge 42 --auto --merge'|'pr merge 42 --auto --squash'|'pr merge 42 --auto --rebase'|'pr merge 42 --auto --merge --repo github.com/o/r')
    printf 'enabled %s
' "$5" ;;
  'pr merge 42 --disable-auto'|'pr merge 42 --disable-auto --repo github.com/o/r') exit 0 ;;
  'pr merge 43 --auto --merge') printf 'permission denied
' >&2; exit 1 ;;
  'pr merge 43 --disable-auto') exit 1 ;;
  *) printf 'unexpected args: %s
' "$*" >&2; exit 21 ;;
esac
"#).unwrap();
        fs::set_permissions(&fake, fs::Permissions::from_mode(0o755)).unwrap();
        let output = crate::sys::cmd(std::env::current_exe().unwrap())
            .args(["--exact", "pr_open::tests::auto_merge_commands_use_the_project_and_report_gh_errors"])
            .env(CHILD, &dir).env("HISYOCODE_GH", fake)
            .output().unwrap();
        fs::remove_dir_all(&dir).unwrap();
        assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stdout));
        assert!(String::from_utf8_lossy(&output.stdout).contains("1 passed"));
    }

    #[test]
    fn merge_args_put_optional_number_before_flags() {
        assert_eq!(
            merge_args(Some(42), MergeMethod::Squash, "abc"),
            ["pr", "merge", "42", "--squash", "--match-head-commit", "abc"]
        );
        assert_eq!(
            merge_args(None, MergeMethod::Merge, "def"),
            ["pr", "merge", "--merge", "--match-head-commit", "def"]
        );
    }

    #[test]
    fn stack_chains_follow_base_to_head() {
        let raw = r#"[{"number":12,"title":"base change","baseRefName":"main","headRefName":"feat/a","url":"https://example.invalid/12","state":"OPEN"},
{"number":15,"title":"mid","baseRefName":"feat/a","headRefName":"feat/b","url":"https://example.invalid/15","state":"OPEN"},
{"number":3,"title":"other","baseRefName":"main","headRefName":"feat/c","url":"https://example.invalid/3","state":"OPEN"}]"#;
        let stacks = parse_stack(raw).unwrap();
        assert_eq!(stacks.len(), 2);
        assert_eq!(stacks[0][0].number, 3);
        assert_eq!(stacks[1].iter().map(|p| p.number).collect::<Vec<_>>(), vec![12, 15]);
        let text = format_stack(&stacks);
        assert!(text.contains("#12 base change → main"));
        assert!(text.contains("#15 mid → feat/a"));
        assert!(text.contains("#3 other → main"));
        assert_eq!(list_stack(Path::new("/tmp/example-missing-hisyocode-pr-stack")).unwrap_err(), "フォルダがありません");
    }

    #[test]
    fn parses_status_counts_and_run_ids() {
        let raw = r#"{"number":12,"title":"CI","url":"u","state":"OPEN","headRefOid":"abc","headRefName":"fix","baseRefName":"main","reviewDecision":"APPROVED","statusCheckRollup":[{"__typename":"CheckRun","name":"cargo (ubuntu)","status":"COMPLETED","conclusion":"SUCCESS","detailsUrl":"https://github.com/o/r/actions/runs/123/job/1"},{"__typename":"CheckRun","name":"build","status":"IN_PROGRESS","conclusion":null,"detailsUrl":"https://github.com/o/r/actions/runs/456/job/2"},{"__typename":"CheckRun","name":"guard","status":"COMPLETED","conclusion":"FAILURE","detailsUrl":"https://github.com/o/r/actions/runs/123/job/3"},{"__typename":"StatusContext","context":"deploy","state":"PENDING","targetUrl":"https://example.invalid"}]}"#;
        let parsed = parse_status(raw).unwrap();
        assert_eq!(parsed.checks.iter().map(|c| c.state).collect::<Vec<_>>(), vec![CheckState::Passed, CheckState::Pending, CheckState::Failed, CheckState::Pending]);
        assert_eq!(parsed.checks[0].run_id, Some(123));
        assert_eq!(parsed.summary(), "PR #12 CI\n通った 1 / 実行中 2 / 落ちた 1\n落ちた: guard\nレビュー: 承認");
        assert_eq!(crate::github::actions_run_id("https://github.com/o/r/actions/runs/8/job/4"), Some(8));
    }

    #[test]
    fn keeps_only_unresolved_review_threads() {
        let raw = r#"{"data":{"repository":{"pullRequest":{"reviewThreads":{"nodes":[{"id":"T1","isResolved":false,"path":"src/a.rs","line":7,"comments":{"nodes":[{"author":{"login":"alice"},"body":"直してください"}]}},{"id":"T2","isResolved":true,"path":"b","line":1,"comments":{"nodes":[]}}]}}}}}"#;
        let threads = parse_review_threads(raw).unwrap();
        assert_eq!(threads.len(), 1);
        assert_eq!(threads[0].id, "T1");
        assert_eq!(threads[0].comments[0], ("alice".into(), "直してください".into()));
    }
}
