//! `gh` があれば PR を作る・レビューする・マージする。トークンは読まない。

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;

use crate::git::github::Pull;
use crate::git::project_git::{git, project_output};
use crate::terminal::ProjectDirectory;
use std::process::Output;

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
    crate::git::project_git::git(project, &["symbolic-ref", "--short", "refs/remotes/origin/HEAD"])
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
    let git = |args: &[&str]| crate::git::project_git::git(project, args).map(|out| String::from_utf8_lossy(&out).into_owned());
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
    let root = crate::project::project_files::filesystem_root(project)?;
    let template = ["pull_request_template.md", "PULL_REQUEST_TEMPLATE.md"]
        .iter()
        .flat_map(|name| [root.join(".github").join(name), root.join(name)])
        .find_map(|path| std::fs::read_to_string(path).ok())
        .filter(|text| !text.trim().is_empty());
    Ok(DraftContext { branch, base: base.to_owned(), log, diff, template, conversation: String::new() })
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

pub fn merge_in(project: &crate::terminal::ProjectDirectory, method: MergeMethod, expected_head: &str, strip_ai: bool) -> Result<String, String> {
    merge_inner(project, None, method, expected_head, strip_ai, None)
}

pub fn merge_number(cwd: &Path, number: u64, method: MergeMethod, expected_head: &str, strip_ai: bool) -> Result<String, String> {
    merge_number_in(&ProjectDirectory::new(cwd, Default::default())?, number, method, expected_head, strip_ai, None)
}

pub fn merge_number_in(project: &ProjectDirectory, number: u64, method: MergeMethod, expected_head: &str, strip_ai: bool, repo: Option<&str>) -> Result<String, String> {
    merge_inner(project, Some(number), method, expected_head, strip_ai, repo)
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
            let run_id = url.and_then(crate::git::github::actions_run_id);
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
    let root = crate::project::project_files::git_path(root.strip_suffix(b"\n").unwrap_or(&root));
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
        let destination = crate::git::github::origin_repository(&push_url, |_| false);
        if !destination.is_some_and(|(host, slug)| host == crate::git::githost::GitHost::GitHub && slug == expected_slug) {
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
        .tempdir_in(crate::project::project_files::filesystem_root(&common)?)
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
    if !crate::project::project_files::filesystem_root(project)?.is_dir() {
        return Err("フォルダがありません".into());
    }
    let mut command = crate::git::project_git::project_command(project, &gh_bin(), args)?;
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
mod tests;
