//! 保存した計画と、会話が提示した計画の取り込み。

use std::{fs, path::{Path, PathBuf}};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::{
    agent::{ApprovalKind, ApprovalRequest},
    subagents::agy::Handoff,
    session::{PlanStepStatus, Timestamp, Turn, TurnItem, TurnStatus},
    threads::ThreadKey,
};

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ThreadPlan {
    pub planning: bool,
    pub content: String,
    pub saved_at: Option<Timestamp>,
    pub source_key: Option<String>,
    pub edited: bool,
}

fn hash(text: &str) -> String {
    format!("{:x}", Sha256::digest(text.as_bytes()))
}

fn path(home: &Path, key: &ThreadKey) -> PathBuf {
    home.join(".hisyocode").join("plans").join(format!("{}.json", hash(&key.0)))
}

pub fn load(home: &Path, key: &ThreadKey) -> Result<Option<ThreadPlan>, String> {
    match fs::read(path(home, key)) {
        Ok(bytes) => serde_json::from_slice(&bytes).map(Some).map_err(|error| error.to_string()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.to_string()),
    }
}

pub fn save(home: &Path, key: &ThreadKey, plan: &ThreadPlan) -> Result<(), String> {
    let dest = path(home, key);
    let dir = home.join(".hisyocode").join("plans");
    fs::create_dir_all(&dir).map_err(|error| error.to_string())?;
    let bytes = serde_json::to_vec_pretty(plan).map_err(|error| error.to_string())?;
    crate::events::save_atomic(&dir, &dest, &bytes).map_err(str::to_owned)
}

pub(crate) fn discover_aliases(
    home: &Path,
    known_ids: impl IntoIterator<Item = String>,
    prefix: &str,
) -> Result<Vec<ThreadKey>, String> {
    if !home.join(".hisyocode/plans").is_dir() {
        return Ok(Vec::new());
    }
    let mut keys = Vec::new();
    for id in known_ids.into_iter().chain(crate::event_replay::plan_candidate_ids(home)?) {
        let key = ThreadKey(format!("{prefix}{id}"));
        if path(home, &key).try_exists().map_err(|error| error.to_string())? {
            keys.push(key);
        }
    }
    Ok(keys)
}

pub(crate) fn migrate_key(home: &Path, old: &ThreadKey, next: Option<&ThreadKey>) -> Result<(), String> {
    let Some(saved) = load(home, old)? else { return Ok(()) };
    if let Some(next) = next {
        match load(home, next)? {
            None => save(home, next, &saved)?,
            Some(mut target) if target.content.is_empty() && !saved.content.is_empty() => {
                target.content = saved.content;
                target.saved_at = target.saved_at.or(saved.saved_at);
                target.source_key = target.source_key.or(saved.source_key);
                target.edited = saved.edited;
                save(home, next, &target)?;
            }
            Some(_) => {}
        }
    }
    fs::remove_file(path(home, old)).map_err(|error| error.to_string())
}

pub fn is_exit_plan(request: &ApprovalRequest) -> bool {
    matches!(&request.kind, ApprovalKind::Other { summary } if summary == "ExitPlanMode")
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlanSource {
    pub key: String,
    pub text: String,
    pub structured: bool,
}

pub fn extract_plan<'a>(
    approvals: impl IntoIterator<Item = &'a ApprovalRequest>,
    worker_plan: Option<&Handoff>,
    latest_turn: Option<&Turn>,
    planning: bool,
) -> Option<PlanSource> {
    if let Some(plan) = approvals.into_iter().filter_map(|request| {
        let text = request.detail.as_deref()?;
        (is_exit_plan(request) && !text.trim().is_empty())
            .then(|| PlanSource {
                key: format!("claude:{}:{}", request.id, hash(text)), text: text.to_owned(), structured: true,
            })
    }).last() {
        return Some(plan);
    }
    if let Some(plan) = worker_plan.filter(|plan| !plan.text.trim().is_empty()) {
        return Some(PlanSource {
            key: format!("agy:{}:{}", plan.step_index, hash(&plan.text)), text: plan.text.clone(), structured: true,
        });
    }
    let turn = latest_turn?;
    for (index, item) in turn.items.iter().enumerate().rev() {
        if let TurnItem::Plan { steps } = item {
            if steps.is_empty() { continue; }
            let text = steps.iter().map(|step| {
                let mark = if step.status == PlanStepStatus::Completed { 'x' } else { ' ' };
                format!("- [{mark}] {}", step.text.replace('\n', "\n  "))
            }).collect::<Vec<_>>().join("\n");
            return Some(PlanSource {
                key: format!("steps:{}:{index}:{}", turn.index, hash(&text)), text, structured: true,
            });
        }
    }
    if planning && turn.status == TurnStatus::Completed {
        for (index, item) in turn.items.iter().enumerate().rev() {
            if let TurnItem::AssistantMessage { text } = item {
                if !text.trim().is_empty() {
                    return Some(PlanSource {
                        key: format!("assistant:{}:{index}:{}", turn.index, hash(text)), text: text.clone(), structured: false,
                    });
                }
            }
        }
    }
    None
}

pub fn wrap_planning_prompt(text: &str) -> String {
    format!("<hisyocode_plan_mode>今は計画段階です。調査だけを行い、ファイルの変更や破壊的なコマンドの実行はしないでください。不明点があれば質問し、実装計画を Markdown で提示してください。</hisyocode_plan_mode>\n\n{text}")
}

pub fn strip_planning_prompt(text: &str) -> String {
    text.strip_prefix("<hisyocode_plan_mode>")
        .and_then(|wrapped| wrapped.split_once("</hisyocode_plan_mode>"))
        .map(|(_, user)| user.strip_prefix("\n\n").unwrap_or(user))
        .unwrap_or(text)
        .to_owned()
}

pub fn build_execution_prompt(plan_content: &str) -> String {
    format!("以下の確定した計画に沿って作業を開始してください。\n\n{plan_content}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strip_plan_prefix_preserves_the_user_body() {
        let original = "  計画を作る\n\n<hisyocode_plan_mode>引用</hisyocode_plan_mode>\n";
        assert_eq!(strip_planning_prompt(&wrap_planning_prompt(original)), original);
        assert_eq!(strip_planning_prompt(original), original);
        assert_eq!(strip_planning_prompt(&wrap_planning_prompt("")), "");
        assert_eq!(strip_planning_prompt("<hisyocode_plan_mode>"), "<hisyocode_plan_mode>");
        assert_eq!(strip_planning_prompt("<hisyocode_plan_mode>前置き</hisyocode_plan_mode>本文"), "本文");
    }

    #[test]
    fn plan_round_trips_with_thread_isolation() {
        let home = tempfile::tempdir().unwrap();
        let key = ThreadKey("claude/../../id".into());
        let mut plan = ThreadPlan { planning: true, content: "# 計画".into(), ..Default::default() };
        assert_eq!(load(home.path(), &key).unwrap(), None);
        save(home.path(), &key, &plan).unwrap();
        plan.edited = true;
        plan.saved_at = Some(42);
        save(home.path(), &key, &plan).unwrap();
        assert_eq!(load(home.path(), &key).unwrap(), Some(plan));
        assert_eq!(load(home.path(), &ThreadKey("codex/id".into())).unwrap(), None);
        assert_eq!(fs::read_dir(home.path().join(".hisyocode/plans")).unwrap().count(), 1);
    }

    #[test]
    fn plan_extraction_obeys_priority_and_keeps_raw_markdown() {
        let turn = serde_json::from_value(serde_json::json!({
            "index": 3, "status": "Completed",
            "items": [{"AssistantMessage":{"text":"回答"}}, {"Plan":{"steps":[
                {"text":"調査","status":"Completed"},{"text":"実装","status":"Pending"}
            ]}}]
        })).unwrap();
        let worker = Handoff { step_index: 2, at: None, text: "# Worker".into() };
        let approval = ApprovalRequest {
            id: "approval".into(), turn_id: "turn".into(), item_id: None,
            kind: ApprovalKind::Other { summary: "ExitPlanMode".into() },
            detail: Some("# Claude\n\n本文".into()), reason: None, diff: None,
        };
        for (approvals, worker, expected) in [
            (Some(&approval), Some(&worker), "# Claude\n\n本文"),
            (None, Some(&worker), "# Worker"),
            (None, None, "- [x] 調査\n- [ ] 実装"),
        ] {
            let source = extract_plan(approvals, worker, Some(&turn), true).unwrap();
            assert!(source.structured);
            assert_eq!(source.text, expected);
        }
        let mut turn: Turn = turn;
        turn.items.pop();
        let source = extract_plan([], None, Some(&turn), true).unwrap();
        assert!(!source.structured);
        assert_eq!(source.text, "回答");
        assert_eq!(extract_plan([], None, Some(&turn), false), None);
        turn.status = TurnStatus::Running;
        assert_eq!(extract_plan([], None, Some(&turn), true), None);
    }
}
