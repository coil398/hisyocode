//! `gh` があれば PR を作る・レビューする・マージする。スタックは扱わない。トークンは読まない。

use std::path::Path;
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
    merge_inner(project, None, method, expected_head, strip_ai)
}

pub fn merge_number(cwd: &Path, number: u64, method: MergeMethod, expected_head: &str, strip_ai: bool) -> Result<String, String> {
    merge_inner(&crate::terminal::ProjectDirectory::new(cwd, Default::default())?, Some(number), method, expected_head, strip_ai)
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

fn merge_inner(project: &crate::terminal::ProjectDirectory, number: Option<u64>, method: MergeMethod, expected_head: &str, strip_ai: bool) -> Result<String, String> {
    let run = |args: &[String]| run_project(project, &args.iter().map(String::as_str).collect::<Vec<_>>());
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
        let output = std::process::Command::new(std::env::current_exe().unwrap())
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
