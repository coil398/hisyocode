//! Event-triggered workflows and durable run state.

use crate::{
    agent::{AgentEvent, ProviderId, ThreadEvent, TurnOutcome, bound},
    project_actions, schedule,
    session::{ApprovalKind, PermissionMode, TurnItem},
    terminal::ProjectDirectory,
    threads::ThreadKey,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::File,
    io::{BufReader, ErrorKind},
    path::{Path, PathBuf},
    time::Duration,
};
use subtle::ConstantTimeEq;

const WAIT: Duration = Duration::from_millis(100);
const MAX_ACTIVE: usize = 256;
const MAX_HISTORY: usize = 200;
const RECEIPT_MS: u64 = 86_400_000;
pub const MAX_CONCURRENCY: usize = 32;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Trigger {
    PrCheckFailed,
    PrReviewChanged,
    CiFailed,
    SlackEvent,
    Webhook,
}

impl Trigger {
    pub const ALL: [Self; 5] = [
        Self::PrCheckFailed,
        Self::PrReviewChanged,
        Self::CiFailed,
        Self::SlackEvent,
        Self::Webhook,
    ];

    pub fn external(self) -> bool {
        matches!(self, Self::SlackEvent | Self::Webhook)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Event {
    pub trigger: Trigger,
    pub at_ms: u64,
    pub context: serde_json::Value,
    pub manual: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Step {
    Ai {
        provider: ProviderId,
        model: Option<String>,
        prompt: String,
        permission: PermissionMode,
    },
    Command {
        action: project_actions::ProjectAction,
    },
    Gate,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Rule {
    pub id: String,
    pub project: schedule::RegisteredProject,
    pub name: String,
    pub trigger: Trigger,
    pub enabled: bool,
    pub max_concurrency: usize,
    pub steps: Vec<Step>,
    secret: String,
}

impl Rule {
    pub fn new(project: &ProjectDirectory) -> Self {
        Self {
            id: new_id(),
            project: schedule::RegisteredProject {
                cwd: project.cwd.clone(),
                location: project.location.clone(),
            },
            name: String::new(),
            trigger: Trigger::PrCheckFailed,
            enabled: true,
            max_concurrency: 1,
            steps: vec![Step::Gate],
            secret: new_secret(),
        }
    }

    pub fn project_directory(&self) -> ProjectDirectory {
        ProjectDirectory {
            cwd: self.project.cwd.clone(),
            location: self.project.location.clone(),
        }
    }

    pub fn secret(&self) -> &str {
        &self.secret
    }

    pub fn rotate_secret(&mut self) {
        self.secret = new_secret();
    }

    pub fn set_signing_secret(&mut self, secret: &str) {
        self.secret = secret.to_owned();
    }

    pub fn verify_secret(&self, presented: &str) -> bool {
        Sha256::digest(self.secret.as_bytes())
            .ct_eq(&Sha256::digest(presented.as_bytes()))
            .into()
    }
}

fn new_id() -> String {
    uuid::Uuid::new_v4().simple().to_string()
}

fn new_secret() -> String {
    format!("{}{}", new_id(), new_id())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Status {
    Queued,
    Running,
    Approval,
    Completed,
    Failed,
    Stopped,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Decision {
    Continue,
    Stop,
    Retry,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Conversation {
    pub id: String,
    pub key: ThreadKey,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Approval {
    pub id: String,
    pub detail: String,
    pub can_approve: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StepRun {
    pub status: Status,
    pub output: Option<String>,
    pub error: Option<String>,
    pub conversation: Option<Conversation>,
    pub approval: Option<Approval>,
    pub started_ms: Option<u64>,
    pub finished_ms: Option<u64>,
}

impl Default for StepRun {
    fn default() -> Self {
        Self {
            status: Status::Queued,
            output: None,
            error: None,
            conversation: None,
            approval: None,
            started_ms: None,
            finished_ms: None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Run {
    pub id: String,
    pub rule_id: String,
    pub project: schedule::RegisteredProject,
    pub name: String,
    pub event: Event,
    pub steps: Vec<Step>,
    pub progress: Vec<StepRun>,
    pub current: usize,
    pub status: Status,
    pub decision: Option<Decision>,
}

impl Run {
    pub fn project_directory(&self) -> ProjectDirectory {
        ProjectDirectory {
            cwd: self.project.cwd.clone(),
            location: self.project.location.clone(),
        }
    }

    pub fn context(&self) -> String {
        serde_json::json!({
            "event": self.event,
            "previous_outputs": self.progress[..self.current].iter().map(|step| &step.output).collect::<Vec<_>>(),
        }).to_string()
    }

    pub fn occupies_slot(&self) -> bool {
        self.status == Status::Running
            || (self.status == Status::Approval
                && matches!(self.steps[self.current], Step::Ai { .. }))
    }

    fn advance(&mut self, now: u64) {
        self.progress[self.current].status = Status::Completed;
        self.progress[self.current].finished_ms = Some(now);
        self.current += 1;
        self.status = if self.current == self.steps.len() {
            Status::Completed
        } else {
            Status::Queued
        };
    }
}

#[derive(Default, Serialize, Deserialize)]
struct State {
    #[serde(default, skip_serializing)]
    rules: Vec<Rule>,
    runs: Vec<Run>,
    receipts: Vec<(String, u64)>,
    #[serde(default)]
    pr_receipts: BTreeMap<String, BTreeSet<String>>,
    max_concurrency: Option<usize>,
}

#[derive(Clone)]
pub struct Store(PathBuf);

pub struct Lease(File);

impl Drop for Lease {
    fn drop(&mut self) {
        if self.0.unlock().is_err() {
            crate::dlog::kv("automation.lease_unlock_failed", &[]);
        }
    }
}

#[derive(Clone)]
pub struct Snapshot {
    pub rules: Vec<Rule>,
    pub runs: Vec<Run>,
    pub max_concurrency: usize,
}

impl Store {
    pub fn new(home: &Path) -> Self {
        Self(home.join(".hisyocode/automation.json"))
    }

    fn rules_path(&self) -> PathBuf {
        self.0.with_file_name("automation-rules.json")
    }

    fn read_rules_file(&self) -> Result<Option<Vec<Rule>>, String> {
        match File::open(self.rules_path()) {
            Ok(file) => serde_json::from_reader(BufReader::new(file))
                .map(Some)
                .map_err(|error| format!("自動化を読み込めませんでした: {error}")),
            Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
            Err(error) => Err(format!("自動化を読み込めませんでした: {error}")),
        }
    }

    pub fn rules(&self) -> Result<Vec<Rule>, String> {
        if let Some(rules) = self.read_rules_file()? {
            return Ok(rules);
        }
        if !self.0.try_exists().map_err(|error| format!("自動化を読み込めませんでした: {error}"))? {
            return Ok(self.read_rules_file()?.unwrap_or_default());
        }
        let _lease = self.lock()?;
        if let Some(rules) = self.read_rules_file()? {
            return Ok(rules);
        }
        let rules = self.read_legacy_rules()?;
        self.write_rules(&rules)?;
        Ok(rules)
    }

    fn read_legacy_rules(&self) -> Result<Vec<Rule>, String> {
        #[derive(Deserialize)]
        struct LegacyRules {
            rules: Vec<Rule>,
        }
        match File::open(&self.0) {
            Ok(file) => serde_json::from_reader::<_, LegacyRules>(BufReader::new(file))
                .map(|state| state.rules)
                .map_err(|error| format!("自動化を読み込めませんでした: {error}")),
            Err(error) if error.kind() == ErrorKind::NotFound => Ok(Vec::new()),
            Err(error) => Err(format!("自動化を読み込めませんでした: {error}")),
        }
    }

    fn read_history(&self) -> Result<State, String> {
        schedule::read_json(&self.0).map_err(|error| format!("自動化を読み込めませんでした: {error}"))
    }

    fn read(&self) -> Result<State, String> {
        let mut state = self.read_history()?;
        if let Some(rules) = self.read_rules_file()? {
            state.rules = rules;
        }
        Ok(state)
    }

    fn lock(&self) -> Result<Lease, String> {
        schedule::lock_store(&self.0.with_extension("lease"), WAIT)
            .map(Lease)
            .map_err(|error| format!("自動化を保存できませんでした: {error}"))
    }

    fn write_rules(&self, rules: &[Rule]) -> Result<(), String> {
        schedule::write_json(&self.rules_path(), &rules)
            .map_err(|error| format!("自動化を保存できませんでした: {error}"))
    }

    fn write_history(&self, state: &State) -> Result<(), String> {
        schedule::write_json(&self.0, state)
            .map_err(|error| format!("自動化を保存できませんでした: {error}"))
    }

    fn update<T>(&self, edit: impl FnOnce(&mut State) -> Result<T, String>) -> Result<T, String> {
        let _lease = self.lock()?;
        let mut state = self.read_history()?;
        let rules = self.read_rules_file()?;
        let migrate = rules.is_none();
        if let Some(rules) = rules {
            state.rules = rules;
        }
        let result = edit(&mut state)?;
        if migrate {
            self.write_rules(&state.rules)?;
        }
        self.write_history(&state)?;
        Ok(result)
    }

    fn update_rules(&self, edit: impl FnOnce(&mut Vec<Rule>) -> Result<(), String>) -> Result<(), String> {
        let _lease = self.lock()?;
        let mut rules = match self.read_rules_file()? {
            Some(rules) => rules,
            None => self.read_legacy_rules()?,
        };
        edit(&mut rules)?;
        self.write_rules(&rules)
    }

    pub fn snapshot(&self) -> Result<Snapshot, String> {
        let state = self.read()?;
        Ok(Snapshot {
            max_concurrency: state.limit(),
            rules: state.rules,
            runs: state.runs,
        })
    }

    /// Only the desktop owning this lease claims steps. Other processes can enqueue and edit.
    pub fn worker_lease(&self, now: u64, connected: impl Fn(&Conversation) -> bool) -> Result<Option<Lease>, String> {
        let home = self.0.parent().and_then(Path::parent).expect("automation store home");
        let lease = self.0.with_file_name("automation-worker.lease");
        let file = match crate::schedule::try_store_lease(&lease)? {
            Some(file) => file,
            None => return Ok(None),
        };
        let lease = Lease(file);
        if self.read()?.runs.iter().any(Run::occupies_slot) {
            self.update(|state| {
                for run in state.runs.iter_mut().filter(|run| run.occupies_slot()) {
                    let conversation = run.progress[run.current].conversation.as_ref();
                    let restored = match conversation {
                        Some(conversation) => match crate::events::load(home, &conversation.id) {
                            Ok(events) => Some(ai_progress(&conversation.id, &events)),
                            Err(error) => {
                                crate::dlog::kv("automation.restore_log_failed",
                                    &[("run", &run.id), ("thread", &conversation.id), ("error", &error)]);
                                continue;
                            }
                        },
                        None => None,
                    };
                    match restored {
                        Some(AiProgress::Finished { output, error }) => finish(run, now, Some(output), error),
                        Some(AiProgress::Waiting(approval)) if run.decision != Some(Decision::Stop)
                            && conversation.is_some_and(&connected) => {
                            set_approval(run, Some(approval));
                            log_transition(run, now, run.current);
                        }
                        _ => finish(run, now, None, Some("実行が中断されました".into())),
                    }
                }
                Ok(())
            })?;
        }
        Ok(Some(lease))
    }

    pub fn create_rule(&self, rule: Rule) -> Result<(), String> {
        self.save_rule_settings(rule, None)
    }

    pub fn update_rule(&self, rule: Rule, replace_secret: bool) -> Result<(), String> {
        self.save_rule_settings(rule, Some(replace_secret))
    }

    fn save_rule_settings(&self, mut rule: Rule, update: Option<bool>) -> Result<(), String> {
        if rule.name.trim().is_empty() {
            return Err("名前を入力してください".into());
        }
        if !valid_limit(rule.max_concurrency)
            || rule.steps.is_empty()
            || rule.steps.len() > 32
            || rule.steps.iter().any(|step| match step {
                Step::Ai {
                    provider, prompt, ..
                } => provider.as_str().trim().is_empty() || prompt.trim().is_empty(),
                Step::Command { action } => action.program.trim().is_empty(),
                Step::Gate => false,
            })
        {
            return Err("工程と同時実行数を確認してください".into());
        }
        if rule.steps.iter().any(|step| matches!(step,
            Step::Ai { model: Some(model), .. } if model.chars().any(char::is_control)))
        {
            return Err("モデル ID に制御文字は使えません".into());
        }
        self.update_rules(|rules| {
            let existing = rules.iter_mut().find(|old| old.id == rule.id);
            match (update, existing) {
                (Some(replace_secret), Some(old)) => {
                    if !replace_secret {
                        rule.secret = old.secret.clone();
                    }
                    validate_secret(&rule)?;
                    *old = rule;
                }
                (Some(_), None) => return Err("自動化ルールが見つかりませんでした".into()),
                (None, Some(_)) => return Err("自動化ルールはすでにあります".into()),
                (None, None) => {
                    validate_secret(&rule)?;
                    rules.push(rule);
                }
            }
            Ok(())
        })
    }

    pub fn set_enabled(&self, id: &str, enabled: bool) -> Result<(), String> {
        self.update_rules(|rules| {
            rules
                .iter_mut()
                .find(|rule| rule.id == id)
                .ok_or("自動化ルールが見つかりませんでした")?
                .enabled = enabled;
            Ok(())
        })
    }

    pub fn remove_rule(&self, id: &str, now: u64) -> Result<(), String> {
        let _lease = self.lock()?;
        let mut state = self.read_history()?;
        let saved_rules = self.read_rules_file()?;
        let migrate = saved_rules.is_none();
        let mut rules = saved_rules.unwrap_or_else(|| std::mem::take(&mut state.rules));
        if migrate {
            self.write_rules(&rules)?;
        }
        rules.retain(|rule| rule.id != id);
        for run in state.runs.iter_mut().filter(|run| {
            run.rule_id == id
                && (run.status == Status::Queued
                    || (run.status == Status::Approval && !run.occupies_slot()))
        }) {
            stop(run, now);
        }
        self.write_history(&state)?;
        self.write_rules(&rules)
    }

    pub fn set_limit(&self, limit: usize) -> Result<(), String> {
        if !valid_limit(limit) {
            return Err("工程と同時実行数を確認してください".into());
        }
        self.update(|state| {
            state.max_concurrency = Some(limit);
            Ok(())
        })
    }

    /// Authentication is rechecked under the same lease through the predicate.
    pub fn enqueue_rule(
        &self,
        id: &str,
        event: Event,
        delivery: Option<&str>,
        accepts: impl Fn(&Rule) -> bool,
    ) -> Result<bool, String> {
        self.update(|state| {
            let rule = state
                .rules
                .iter()
                .find(|rule| {
                    rule.id == id
                        && (event.manual || rule.trigger == event.trigger)
                        && accepts(rule)
                })
                .ok_or("自動化ルールが見つかりませんでした")?
                .clone();
            if !rule.enabled && !event.manual {
                return Ok(false);
            }
            state.enqueue(&rule, event, delivery)
        })
    }

    pub fn enqueue_project(
        &self,
        cwd: &Path,
        event: Event,
        delivery: &PrDelivery,
    ) -> Result<usize, String> {
        let target = crate::diff_comments::project_key(cwd);
        let matches = |rule: &Rule| {
            rule.enabled
                && rule.trigger == event.trigger
                && project_actions::config_root(&rule.project_directory())
                    .is_ok_and(|root| crate::diff_comments::project_key(&root) == target)
        };
        if !self.rules()?.iter().any(&matches) {
            return Ok(0);
        }
        self.update(|state| {
            let rules: Vec<_> = state
                .rules
                .iter()
                .filter(|rule| matches(rule))
                .cloned()
                .collect();
            let mut count = 0;
            for rule in rules {
                let mut event = event.clone();
                let receipt = match delivery {
                    PrDelivery::Checks(checks) => {
                        let receipts = state.pr_receipts.entry(rule.id.clone()).or_default();
                        let unseen: Vec<_> = checks.iter()
                            .filter_map(|(key, detail)| receipts.insert(key.clone()).then(|| detail.clone()))
                            .collect();
                        if unseen.is_empty() {
                            continue;
                        }
                        event.context["failed_checks"] = serde_json::Value::Array(unseen);
                        None
                    }
                    PrDelivery::Review(receipt) => Some(receipt.as_str()),
                };
                count += usize::from(state.enqueue(&rule, event, receipt)?);
            }
            Ok(count)
        })
    }

    pub fn claim(&self, now: u64) -> Result<Vec<Run>, String> {
        let ready = |state: &State, run: &Run| {
            if run.status != Status::Queued
                || state.runs.iter().filter(|r| r.occupies_slot()).count() >= state.limit()
            {
                return false;
            }
            let rule = state.rules.iter().find(|rule| rule.id == run.rule_id);
            let enabled = run.event.manual
                || run.current > 0
                || run.progress[run.current].started_ms.is_some()
                || rule.is_some_and(|rule| rule.enabled);
            let limit = rule.map_or(1, |rule| rule.max_concurrency);
            enabled
                && state
                    .runs
                    .iter()
                    .filter(|r| r.rule_id == run.rule_id && r.occupies_slot())
                    .count()
                    < limit
        };
        let state = self.read()?;
        if !state.runs.iter().any(|run| ready(&state, run)) {
            return Ok(Vec::new());
        }
        self.update(|state| {
            let mut claims = Vec::new();
            for index in 0..state.runs.len() {
                if !ready(state, &state.runs[index]) {
                    continue;
                }
                let run = &mut state.runs[index];
                let gate = run.steps[run.current] == Step::Gate;
                run.status = if gate {
                    Status::Approval
                } else {
                    Status::Running
                };
                run.progress[run.current].status = run.status;
                run.progress[run.current].started_ms = Some(now);
                log_transition(run, now, run.current);
                if !gate {
                    claims.push(run.clone());
                }
            }
            Ok(claims)
        })
    }

    pub fn decide(
        &self,
        id: &str,
        index: usize,
        approval_id: Option<&str>,
        choice: Decision,
        now: u64,
    ) -> Result<(), String> {
        self.update(|state| {
            let run = state
                .runs
                .iter_mut()
                .find(|run| run.id == id && run.current == index)
                .ok_or("実行状況が変わりました")?;
            match (run.status, choice) {
                (Status::Approval, _) if run.decision.is_some() => {
                    return Err("実行状況が変わりました".into());
                }
                (Status::Approval, Decision::Continue) if run.steps[index] == Step::Gate => {
                    run.advance(now)
                }
                (Status::Approval, Decision::Stop) if run.steps[index] == Step::Gate => {
                    stop(run, now)
                }
                (Status::Approval, Decision::Continue)
                    if run.progress[index]
                        .approval
                        .as_ref()
                        .is_some_and(|approval| {
                            approval.can_approve && Some(approval.id.as_str()) == approval_id
                        }) =>
                {
                    run.decision = Some(choice)
                }
                (Status::Approval, Decision::Stop) => run.decision = Some(choice),
                (Status::Failed, Decision::Retry) => {
                    run.status = Status::Queued;
                    run.progress[index] = StepRun {
                        started_ms: Some(now),
                        ..StepRun::default()
                    };
                }
                _ => return Err("実行状況が変わりました".into()),
            }
            log_transition(run, now, index);
            Ok(())
        })
    }

    pub fn record_conversation(&self, id: &str, conversation: Conversation) -> Result<(), String> {
        self.active_run(id, |run| {
            run.progress[run.current].conversation = Some(conversation)
        })
    }

    pub fn record_approval(&self, id: &str, approval: Option<Approval>) -> Result<(), String> {
        self.active_run(id, |run| {
            if run.decision != Some(Decision::Stop) {
                set_approval(run, approval);
            }
        })
    }

    pub fn decision_result(
        &self,
        id: &str,
        decision: Decision,
        now: u64,
        error: Option<String>,
    ) -> Result<(), String> {
        self.active_run(id, |run| {
            let progress = &mut run.progress[run.current];
            progress.error = error;
            run.decision = None;
            if decision == Decision::Stop {
                stop(run, now);
                log_transition(run, now, run.current);
            } else if progress.error.is_none() {
                progress.approval = None;
                run.status = Status::Running;
                progress.status = run.status;
            }
        })
    }

    pub fn finish(
        &self,
        id: &str,
        now: u64,
        output: Option<String>,
        error: Option<String>,
    ) -> Result<(), String> {
        self.active_run(id, |run| finish(run, now, output, error))
    }

    fn active_run(&self, id: &str, edit: impl FnOnce(&mut Run)) -> Result<(), String> {
        self.update(|state| {
            let run = state
                .runs
                .iter_mut()
                .find(|run| run.id == id && run.occupies_slot())
                .ok_or("実行状況が変わりました")?;
            edit(run);
            Ok(())
        })
    }
}

impl State {
    fn limit(&self) -> usize {
        self.max_concurrency.unwrap_or(2)
    }

    fn enqueue(
        &mut self,
        rule: &Rule,
        event: Event,
        delivery: Option<&str>,
    ) -> Result<bool, String> {
        let key = delivery.map(|delivery| {
            format!(
                "{:x}",
                Sha256::digest(format!("{}:{delivery}", rule.id).as_bytes())
            )
        });
        self.receipts
            .retain(|(_, time)| event.at_ms.saturating_sub(*time) < RECEIPT_MS);
        if key
            .as_ref()
            .is_some_and(|key| self.receipts.iter().any(|(seen, _)| seen == key))
        {
            return Ok(false);
        }
        if !event.manual
            && event.trigger.external()
            && self.runs.iter().filter(|r| !terminal(r.status)).count() >= MAX_ACTIVE
        {
            return Err("自動化の待機上限に達しました".into());
        }
        let mut retained = 0;
        self.runs.reverse();
        self.runs.retain(|run| {
            if !terminal(run.status) {
                return true;
            }
            retained += 1;
            retained < MAX_HISTORY
        });
        self.runs.reverse();
        if let Some(key) = key {
            self.receipts.push((key, event.at_ms));
        }
        let run = Run {
            id: new_id(),
            rule_id: rule.id.clone(),
            project: rule.project.clone(),
            name: rule.name.clone(),
            event,
            steps: rule.steps.clone(),
            progress: vec![StepRun::default(); rule.steps.len()],
            current: 0,
            status: Status::Queued,
            decision: None,
        };
        log_transition(&run, run.event.at_ms, 0);
        self.runs.push(run);
        Ok(true)
    }
}

fn terminal(status: Status) -> bool {
    matches!(status, Status::Completed | Status::Failed | Status::Stopped)
}

fn valid_limit(limit: usize) -> bool {
    (1..=MAX_CONCURRENCY).contains(&limit)
}

fn validate_secret(rule: &Rule) -> Result<(), String> {
    if rule.trigger.external() && rule.secret.trim().is_empty() {
        Err("工程と同時実行数を確認してください".into())
    } else {
        Ok(())
    }
}

fn set_approval(run: &mut Run, approval: Option<Approval>) {
    let progress = &mut run.progress[run.current];
    if progress.approval != approval {
        run.decision = None;
    }
    run.status = if approval.is_some() { Status::Approval } else { Status::Running };
    progress.status = run.status;
    progress.approval = approval;
}

fn stop(run: &mut Run, now: u64) {
    for step in &mut run.progress[run.current..] {
        step.status = Status::Stopped;
        step.approval = None;
        step.finished_ms = Some(now);
    }
    run.status = Status::Stopped;
    run.decision = None;
}

fn finish(run: &mut Run, now: u64, output: Option<String>, error: Option<String>) {
    let index = run.current;
    if run.decision == Some(Decision::Stop) {
        stop(run, now);
        log_transition(run, now, index);
        return;
    }
    let progress = &mut run.progress[index];
    progress.output = output.map(|text| bound(&text, 4000));
    progress.error = error.map(|text| bound(&text, 4000));
    progress.approval = None;
    progress.finished_ms = Some(now);
    run.decision = None;
    if progress.error.is_some() {
        progress.status = Status::Failed;
        run.status = Status::Failed;
    } else {
        run.advance(now);
    }
    log_transition(run, now, index);
}

fn log_transition(run: &Run, now: u64, index: usize) {
    let elapsed = run.progress[index]
        .started_ms
        .map(|started| now.saturating_sub(started));
    crate::dlog::kv(
        "automation.transition",
        &[
            ("rule", &run.rule_id),
            ("run", &run.id),
            ("trigger", &format!("{:?}", run.event.trigger)),
            ("step", &index.to_string()),
            ("status", &format!("{:?}", run.status)),
            (
                "elapsed_ms",
                &elapsed.map(|ms| ms.to_string()).unwrap_or_default(),
            ),
        ],
    );
}

pub enum AiProgress {
    Finished { output: String, error: Option<String> },
    Waiting(Approval),
    Running,
}

pub fn ai_progress(thread: &str, events: &[ThreadEvent]) -> AiProgress {
    let outcome = events.iter().enumerate().find_map(|(index, event)| {
        let error = match &event.event {
            AgentEvent::TurnCompleted { outcome, .. } => match outcome {
                TurnOutcome::Completed => None,
                TurnOutcome::Failed { message } => Some(format!("AI の実行が失敗しました: {message}")),
                TurnOutcome::Interrupted => Some("実行が中断されました".into()),
            },
            AgentEvent::Exited { .. } => Some("AI の実行が失敗しました".into()),
            AgentEvent::Error { fatal: true, message } => Some(format!("AI の実行が失敗しました: {message}")),
            _ => return None,
        };
        Some((index, error))
    });
    if let Some((index, error)) = outcome {
        let session = crate::event_replay::session_from_events(thread, None, &events[..=index]);
        let output = session.turns.iter().flat_map(|turn| &turn.items)
            .filter_map(|item| match item {
                TurnItem::AssistantMessage { text } => Some(text.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n");
        return AiProgress::Finished { output, error };
    }
    let session = crate::event_replay::session_from_events(thread, None, events);
    match session.pending_approvals.first() {
        Some(request) => AiProgress::Waiting(Approval {
            id: request.call_id.clone(),
            detail: bound(&request.detail, 2000),
            can_approve: request.kind != ApprovalKind::UserInput && !request.call_id.is_empty(),
        }),
        None => AiProgress::Running,
    }
}

#[derive(Clone)]
pub enum PrDelivery {
    Checks(Vec<(String, serde_json::Value)>),
    Review(String),
}

pub fn pr_events(
    status: &crate::pr_open::PrStatus,
    change: &crate::pr_watch::WatchEvent,
    at_ms: u64,
) -> Vec<(Event, PrDelivery)> {
    use crate::pr_watch::WatchEvent;
    let event = |trigger, context| Event {
        trigger,
        at_ms,
        context,
        manual: false,
    };
    match change {
        WatchEvent::ChecksDone { new_failures: checks, .. } if !checks.is_empty() => {
            let mut events = Vec::new();
            for trigger in [Trigger::PrCheckFailed, Trigger::CiFailed] {
                let failures: Vec<_> = checks.iter()
                    .filter(|check| trigger == Trigger::PrCheckFailed || check.run_id.is_some())
                    .map(|check| {
                        let job_url = check.url.as_deref()
                            .filter(|url| crate::github::actions_job_id(url).is_some());
                        let key = if let Some(url) = job_url {
                            serde_json::json!(["url", url])
                        } else {
                            serde_json::json!(["check", status.url, status.number, status.head_sha, check.name, check.run_id])
                        };
                        let detail = if trigger == Trigger::PrCheckFailed {
                            serde_json::json!(check.name)
                        } else {
                            serde_json::json!({ "name": check.name, "run_id": check.run_id, "url": check.url })
                        };
                        (key.to_string(), detail)
                    })
                    .collect();
                if !failures.is_empty() {
                    events.push((event(trigger, serde_json::json!({
                        "pr_number": status.number, "url": status.url,
                    })), PrDelivery::Checks(failures)));
                }
            }
            events
        }
        WatchEvent::ReviewChanged(review) => vec![(
            event(
                Trigger::PrReviewChanged,
                serde_json::json!({
                    "pr_number": status.number, "url": status.url, "review": review,
                }),
            ),
            PrDelivery::Review(new_id()),
        )],
        WatchEvent::ChecksDone { .. } => Vec::new(),
    }
}

pub fn require_permission(home: &Path, project: &ProjectDirectory) -> Result<(), String> {
    if project_actions::permission(home, project)? == Some(true) {
        Ok(())
    } else {
        Err("フォルダの実行許可がありません".into())
    }
}

pub fn execute_command(
    home: &Path,
    run: &Run,
    action: &project_actions::ProjectAction,
) -> Result<project_actions::ActionOutput, String> {
    let project = run.project_directory();
    require_permission(home, &project)?;
    project_actions::run_with_input(&project, action, run.context().as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::location::Location;

    fn fixture(steps: Vec<Step>) -> (tempfile::TempDir, Store, Rule) {
        let home = tempfile::tempdir().unwrap();
        let project = ProjectDirectory::new(home.path(), Location::Native).unwrap();
        let store = Store::new(home.path());
        let mut rule = Rule::new(&project);
        rule.name = "Workflow".into();
        rule.trigger = Trigger::Webhook;
        rule.steps = steps;
        store.create_rule(rule.clone()).unwrap();
        (home, store, rule)
    }

    fn event() -> Event {
        Event {
            trigger: Trigger::Webhook,
            at_ms: 1,
            context: serde_json::json!({"summary": "request"}),
            manual: false,
        }
    }

    fn command() -> Step {
        Step::Command {
            action: project_actions::ProjectAction {
                id: "a1".into(),
                label: "Read stdin".into(),
                program: "cat".into(),
                args: Vec::new(),
                when: None,
            },
        }
    }

    #[test]
    fn gate_approval_and_failed_step_retry_keep_the_previous_output() {
        let (_home, store, rule) = fixture(vec![command(), Step::Gate, command()]);
        store
            .enqueue_rule(&rule.id, event(), None, |_| true)
            .unwrap();
        let first = store.claim(2).unwrap().remove(0);
        store
            .finish(&first.id, 3, Some("first output".into()), None)
            .unwrap();
        assert!(store.claim(4).unwrap().is_empty());
        let gate = store.snapshot().unwrap().runs.remove(0);
        assert_eq!((gate.current, gate.status), (1, Status::Approval));
        store
            .decide(&gate.id, 1, None, Decision::Continue, 5)
            .unwrap();
        let final_step = store.claim(6).unwrap().remove(0);
        assert_eq!(final_step.current, 2);
        assert!(final_step.context().contains("first output"));
        assert!(final_step.context().contains("request"));
        store
            .finish(&gate.id, 7, Some("stdout".into()), Some("failed".into()))
            .unwrap();
        let failed = store.snapshot().unwrap().runs.remove(0);
        assert_eq!(failed.progress[2].output.as_deref(), Some("stdout"));
        assert_eq!(failed.progress[2].error.as_deref(), Some("failed"));
        store.decide(&gate.id, 2, None, Decision::Retry, 8).unwrap();
        let retry = store.claim(9).unwrap().remove(0);
        assert_eq!(retry.current, 2);
        assert_eq!(&retry.progress[..2], &final_step.progress[..2]);
        store.finish(&retry.id, 10, None, None).unwrap();
        assert_eq!(store.snapshot().unwrap().runs[0].status, Status::Completed);
    }

    #[test]
    fn ai_approval_records_conversation_and_requires_matching_approval() {
        let ai = Step::Ai {
            provider: ProviderId("codex".into()),
            model: None,
            prompt: "Check".into(),
            permission: PermissionMode::Supervised,
        };
        let (_home, store, rule) = fixture(vec![ai, command()]);
        store
            .enqueue_rule(&rule.id, event(), None, |_| true)
            .unwrap();
        let run = store.claim(2).unwrap().remove(0);
        let conversation = Conversation {
            id: "thread".into(),
            key: ThreadKey("codex/thread".into()),
        };
        store
            .record_conversation(&run.id, conversation.clone())
            .unwrap();
        store
            .record_approval(
                &run.id,
                Some(Approval {
                    id: "call".into(),
                    detail: "Review this command".into(),
                    can_approve: true,
                }),
            )
            .unwrap();
        assert!(
            store
                .decide(&run.id, 0, Some("stale"), Decision::Continue, 3)
                .is_err()
        );
        store
            .decide(&run.id, 0, Some("call"), Decision::Continue, 3)
            .unwrap();
        assert_eq!(
            store.snapshot().unwrap().runs[0].decision,
            Some(Decision::Continue)
        );
        store
            .decision_result(&run.id, Decision::Continue, 4, None)
            .unwrap();
        store
            .finish(&run.id, 5, Some("response".into()), None)
            .unwrap();
        let next = store.claim(6).unwrap().remove(0);
        assert_eq!(next.current, 1);
        assert_eq!(next.progress[0].conversation, Some(conversation));
        assert!(next.context().contains("response"));
    }

    fn ai_step() -> Step {
        Step::Ai {
            provider: ProviderId("codex".into()),
            model: None,
            prompt: "Check".into(),
            permission: PermissionMode::Supervised,
        }
    }

    fn approval_event() -> AgentEvent {
        use crate::agent::{ApprovalKind, ApprovalRequest};
        AgentEvent::Approval {
            request: ApprovalRequest {
                id: "approve".into(),
                turn_id: "turn".into(),
                item_id: None,
                kind: ApprovalKind::Permissions { summary: "Review permissions".into() },
                detail: None,
                reason: None,
                diff: None,
            },
        }
    }

    #[test]
    fn automation_stop_wins_against_approval_updates_and_successful_ai_completion() {
        let (_home, store, rule) = fixture(vec![ai_step(), command(), ai_step()]);
        store.enqueue_rule(&rule.id, event(), None, |_| true).unwrap();
        let run = store.claim(2).unwrap().remove(0);
        store.record_approval(&run.id, Some(Approval {
            id: "call".into(), detail: "Review".into(), can_approve: true,
        })).unwrap();
        store.decide(&run.id, 0, None, Decision::Stop, 3).unwrap();
        store.record_approval(&run.id, None).unwrap();
        store.finish(&run.id, 4, Some("late response".into()), None).unwrap();
        assert!(store.claim(5).unwrap().is_empty());
        let stopped = store.snapshot().unwrap().runs.remove(0);
        assert_eq!((stopped.status, stopped.current, stopped.decision), (Status::Stopped, 0, None));
        assert!(stopped.progress.iter().all(|step| step.status == Status::Stopped));
        assert!(stopped.progress[0].output.is_none());
    }

    #[test]
    fn automation_worker_recovers_saved_ai_completion_approval_and_interruption() {
        use crate::agent::{ItemKind, ItemPhase, ThreadId};
        let (home, store, mut rule) = fixture(vec![ai_step(), Step::Gate]);
        rule.max_concurrency = 4;
        store.update_rule(rule.clone(), false).unwrap();
        store.set_limit(4).unwrap();
        let worker = store.worker_lease(1, |_| true).unwrap().unwrap();
        let turn_started = AgentEvent::TurnStarted { turn_id: "turn".into() };
        let completed = vec![
            turn_started.clone(),
            AgentEvent::Item {
                turn_id: "turn".into(),
                item_id: "answer".into(),
                kind: ItemKind::AgentMessage,
                phase: ItemPhase::Completed,
                text: "saved response".into(),
                exit_code: None,
                outcome: None,
            },
            AgentEvent::TurnCompleted { turn_id: "turn".into(), outcome: TurnOutcome::Completed },
            AgentEvent::Exited { code: Some(0) },
        ];
        let interrupted = vec![turn_started.clone()];
        let exited = vec![turn_started.clone(), approval_event(), AgentEvent::Exited { code: Some(1) }];
        for (id, events) in [
            ("completed", completed),
            ("waiting", vec![turn_started, approval_event()]),
            ("interrupted", interrupted),
            ("exited", exited),
        ] {
            store.enqueue_rule(&rule.id, event(), None, |_| true).unwrap();
            let run = store.claim(2).unwrap().remove(0);
            store.record_conversation(&run.id, Conversation {
                id: id.into(), key: ThreadKey(id.into()),
            }).unwrap();
            for (offset, event) in events.into_iter().enumerate() {
                crate::events::append(home.path(), &ThreadEvent {
                    thread_id: ThreadId(id.into()), seq: offset as u64 + 1, at_ms: 3, event,
                }).unwrap();
            }
        }

        drop(worker);
        let _worker = store.worker_lease(4, |_| true).unwrap().unwrap();
        let runs = store.snapshot().unwrap().runs;
        assert_eq!((runs[0].status, runs[0].current), (Status::Queued, 1));
        assert!(runs[0].context().contains("saved response"));
        assert_eq!(runs[1].status, Status::Approval);
        assert_eq!(runs[1].progress[0].approval.as_ref().unwrap().id, "approve");
        assert_eq!(runs[2].status, Status::Failed);
        assert_eq!(runs[3].status, Status::Failed);
        store.claim(5).unwrap();
        assert_eq!(store.snapshot().unwrap().runs[0].status, Status::Approval);
    }

    #[test]
    fn missing_approval_session_releases_slot_and_can_be_retried() {
        let (home, store, rule) = fixture(vec![ai_step()]);
        store.set_limit(1).unwrap();
        let worker = store.worker_lease(1, |_| false).unwrap().unwrap();
        for _ in 0..2 {
            store.enqueue_rule(&rule.id, event(), None, |_| true).unwrap();
        }
        let run = store.claim(2).unwrap().remove(0);
        let thread_id = crate::agent::ThreadId("gone".into());
        store.record_conversation(&run.id, Conversation {
            id: thread_id.0.clone(), key: ThreadKey(thread_id.0.clone()),
        }).unwrap();
        for (seq, event) in [
            AgentEvent::TurnStarted { turn_id: "turn".into() },
            approval_event(),
        ].into_iter().enumerate() {
            crate::events::append(home.path(), &ThreadEvent {
                thread_id: thread_id.clone(), seq: seq as u64 + 1, at_ms: 3, event,
            }).unwrap();
        }
        let events = crate::events::load(home.path(), &thread_id.0).unwrap();
        let AiProgress::Waiting(approval) = ai_progress(&thread_id.0, &events) else { panic!("expected saved approval") };
        store.record_approval(&run.id, Some(approval)).unwrap();
        assert!(store.claim(4).unwrap().is_empty());

        drop(worker);
        let _worker = store.worker_lease(5, |_| false).unwrap().unwrap();
        let failed = &store.snapshot().unwrap().runs[0];
        assert_eq!(failed.status, Status::Failed);
        assert_eq!(failed.progress[0].status, Status::Failed);
        assert!(failed.progress[0].approval.is_none());
        let next = store.claim(6).unwrap().remove(0);
        assert_ne!(next.id, run.id);
        store.decide(&run.id, 0, None, Decision::Retry, 7).unwrap();
        assert_eq!(store.snapshot().unwrap().runs[0].status, Status::Queued);
    }

    #[test]
    fn worker_defers_restoration_after_transient_log_io_error() {
        let (home, store, rule) = fixture(vec![ai_step()]);
        store.enqueue_rule(&rule.id, event(), None, |_| true).unwrap();
        let run = store.claim(2).unwrap().remove(0);
        let id = "transient";
        store.record_conversation(&run.id, Conversation { id: id.into(), key: ThreadKey(id.into()) }).unwrap();
        let approval = Approval { id: "approve".into(), detail: String::new(), can_approve: true };
        store.record_approval(&run.id, Some(approval.clone())).unwrap();
        let path = crate::events::log_path(home.path(), id).unwrap();
        std::fs::create_dir_all(&path).unwrap();
        assert!(crate::events::load(home.path(), id).is_err());
        let worker = store.worker_lease(3, |_| false).unwrap().unwrap();
        let runs = store.snapshot().unwrap().runs;
        assert_eq!(runs[0].status, Status::Approval);
        assert_eq!(runs[0].progress[0].approval, Some(approval));
        assert!(runs[0].progress[0].finished_ms.is_none());

        drop(worker);
        std::fs::remove_dir(path).unwrap();
        let _worker = store.worker_lease(4, |_| false).unwrap().unwrap();
        assert_eq!(store.snapshot().unwrap().runs[0].status, Status::Failed);
    }

    #[test]
    fn reading_legacy_rules_migrates_settings_without_rewriting_history() {
        let (home, store, rule) = fixture(vec![Step::Gate]);
        let legacy = serde_json::json!({
            "rules": [rule],
            "runs": [],
            "receipts": [],
            "max_concurrency": 5,
        });
        std::fs::remove_file(store.rules_path()).unwrap();
        schedule::write_json(&store.0, &legacy).unwrap();

        let reopened = Store::new(home.path());
        assert_eq!(reopened.rules().unwrap()[0].id, rule.id);
        let history: serde_json::Value = schedule::read_json(&store.0).unwrap();
        assert_eq!(history, legacy);
        reopened.remove_rule(&rule.id, 1).unwrap();
        assert!(Store::new(home.path()).rules().unwrap().is_empty());
        assert_eq!(reopened.snapshot().unwrap().max_concurrency, 5);
    }

    #[test]
    fn deleted_rule_cannot_be_recreated_by_a_stale_update() {
        let (_home, store, mut draft) = fixture(vec![Step::Gate]);
        store.remove_rule(&draft.id, 1).unwrap();
        draft.trigger = Trigger::Webhook;
        for replace_secret in [false, true] {
            assert_eq!(store.update_rule(draft.clone(), replace_secret).unwrap_err(),
                "自動化ルールが見つかりませんでした");
        }
        assert!(store.rules().unwrap().is_empty());
    }

    #[test]
    fn rejects_control_characters_in_model_ids_on_create_and_update() {
        let (_home, store, mut draft) = fixture(vec![ai_step()]);
        let mut new_rule = Rule::new(&draft.project_directory());
        new_rule.name = draft.name.clone();
        for model_id in ["model\n", "model\u{7f}", "provider\0model"] {
            let Step::Ai { model, .. } = &mut draft.steps[0] else { unreachable!() };
            *model = Some(model_id.into());
            new_rule.steps = draft.steps.clone();
            assert_eq!(store.create_rule(new_rule.clone()).unwrap_err(), "モデル ID に制御文字は使えません");
            assert_eq!(store.update_rule(draft.clone(), false).unwrap_err(), "モデル ID に制御文字は使えません");
        }
        assert_eq!(store.rules().unwrap()[0].steps, vec![ai_step()]);
    }

    #[test]
    fn automation_saving_stale_settings_preserves_a_rotated_secret() {
        let (home, store, mut draft) = fixture(vec![Step::Gate]);
        draft.trigger = Trigger::Webhook;
        store.update_rule(draft.clone(), false).unwrap();

        let mut other = draft.clone();
        other.rotate_secret();
        let other_store = Store::new(home.path());
        other_store.update_rule(other.clone(), true).unwrap();

        draft.name = "Updated settings".into();
        draft.steps.push(Step::Gate);
        store.update_rule(draft.clone(), false).unwrap();
        let saved = store.snapshot().unwrap().rules.remove(0);
        assert_eq!(saved.name, draft.name);
        assert_eq!(saved.steps, draft.steps);
        assert!(saved.verify_secret(other.secret()));
        assert!(!saved.verify_secret(draft.secret()));
    }

    #[test]
    fn limits_pause_deduplication_and_worker_recovery() {
        let (home, store, rule) = fixture(vec![command()]);
        let mut other = Rule::new(&rule.project_directory());
        other.name = "Other workflow".into();
        other.trigger = Trigger::Webhook;
        other.steps = vec![command()];
        store.create_rule(other.clone()).unwrap();
        let worker = store.worker_lease(1, |_| true).unwrap().unwrap();
        assert!(Store::new(home.path()).worker_lease(1, |_| true).unwrap().is_none());
        assert!(
            store
                .enqueue_rule(&rule.id, event(), Some("delivery"), |_| true)
                .unwrap()
        );
        assert!(
            !Store::new(home.path())
                .enqueue_rule(&rule.id, event(), Some("delivery"), |_| true)
                .unwrap()
        );
        store
            .enqueue_rule(&rule.id, event(), Some("second"), |_| true)
            .unwrap();
        store
            .enqueue_rule(&other.id, event(), Some("delivery"), |_| true)
            .unwrap();
        store.set_limit(1).unwrap();
        let first = store.claim(2).unwrap().remove(0);
        assert!(store.claim(3).unwrap().is_empty());
        store.set_limit(2).unwrap();
        let second = store.claim(4).unwrap();
        assert_eq!(second.len(), 1);
        assert_eq!(second[0].rule_id, other.id);
        store.set_enabled(&rule.id, false).unwrap();
        assert!(
            !store
                .enqueue_rule(&rule.id, event(), Some("paused"), |_| true)
                .unwrap()
        );
        let mut manual = event();
        manual.manual = true;
        assert!(
            store
                .enqueue_rule(&rule.id, manual, None, |_| true)
                .unwrap()
        );
        store.finish(&first.id, 5, None, None).unwrap();
        assert!(store.claim(6).unwrap().remove(0).event.manual);
        drop(worker);
        let _recovered = store.worker_lease(7, |_| true).unwrap().unwrap();
        let runs = store.snapshot().unwrap().runs;
        assert_eq!(
            runs.iter().map(|run| run.status).collect::<Vec<_>>(),
            vec![
                Status::Completed,
                Status::Queued,
                Status::Failed,
                Status::Failed
            ]
        );
        assert!(home.path().join(".hisyocode/automation.lease").is_file());
        let path = home.path().join(".hisyocode/automation.lease");
        let lease = schedule::try_store_lease(&path).unwrap().unwrap();
        assert!(store.set_limit(3).is_err());
        lease.unlock().unwrap();
        drop(lease);
        assert_eq!(store.snapshot().unwrap().max_concurrency, 2);
        store.set_limit(3).unwrap();
    }

    #[test]
    fn stopped_gate_does_not_start_remaining_steps() {
        let (_home, store, rule) = fixture(vec![Step::Gate, command()]);
        store
            .enqueue_rule(&rule.id, event(), None, |_| true)
            .unwrap();
        store.claim(2).unwrap();
        let run = store.snapshot().unwrap().runs.remove(0);
        assert!(!run.occupies_slot());
        store.decide(&run.id, 0, None, Decision::Stop, 3).unwrap();
        let run = store.snapshot().unwrap().runs.remove(0);
        assert!(
            run.progress
                .iter()
                .all(|step| step.status == Status::Stopped)
        );
        assert!(store.claim(4).unwrap().is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn command_context_is_stdin_and_folder_permission_is_checked_at_execution() {
        let (home, store, rule) = fixture(vec![command()]);
        let project = rule.project_directory();
        // Commands in a rule keep their configured executable even if an action ID is reused.
        project_actions::add(&project.cwd, "Replacement", "false", Vec::new()).unwrap();
        store
            .enqueue_rule(&rule.id, event(), None, |_| true)
            .unwrap();
        let run = store.claim(2).unwrap().remove(0);
        let Step::Command { action } = &run.steps[0] else {
            panic!("command step");
        };
        assert_eq!(
            execute_command(home.path(), &run, action).unwrap_err(),
            "フォルダの実行許可がありません"
        );
        project_actions::set_permission(home.path(), &project, true).unwrap();
        let output = execute_command(home.path(), &run, action).unwrap();
        assert_eq!(output.status, 0);
        assert_eq!(output.stdout, run.context());
        project_actions::set_permission(home.path(), &project, false).unwrap();
        assert!(execute_command(home.path(), &run, action).is_err());
    }

    #[test]
    fn pr_watch_restart_deduplicates_each_failure_and_groups_unseen_checks() {
        use crate::pr_open::{Check, CheckState, PrStatus};
        use crate::pr_watch::PrWatch;

        let (home, store, mut rule) = fixture(vec![Step::Gate]);
        rule.trigger = Trigger::PrCheckFailed;
        store.update_rule(rule.clone(), false).unwrap();
        let check = |name: &str, job: Option<u64>| Check {
            name: name.into(),
            state: CheckState::Failed,
            url: job.map(|id| format!("https://github.com/example/project/actions/runs/27/job/{id}")),
            run_id: job.map(|_| 27),
        };
        let (a, b, no_url) = (check("A", Some(42)), check("B", Some(43)), check("no URL", None));
        let mut status = PrStatus {
            number: 13, title: "Change".into(), url: "https://example.test/pull/13".into(),
            state: "OPEN".into(), head_sha: "head".into(), head_ref: "branch".into(),
            base_ref: "main".into(), review_decision: None, checks: vec![a.clone()],
        };
        let dispatch = |watch: &mut PrWatch, status: &PrStatus, now| {
            let store = Store::new(home.path());
            pr_events(status, &watch.step(status).unwrap(), now)
                .into_iter()
                .map(|(event, receipts)| store.enqueue_project(home.path(), event, &receipts).unwrap())
                .sum::<usize>()
        };
        let new_watch = || PrWatch::new(home.path().to_owned(), 13);
        let mut watch = new_watch();
        assert_eq!(dispatch(&mut watch, &status, 1), 1);
        status.checks.push(b);
        assert_eq!(dispatch(&mut watch, &status, 2), 1);
        assert_eq!(dispatch(&mut new_watch(), &status, RECEIPT_MS + 2), 0);

        status.checks.extend([no_url, check("C", Some(44))]);
        assert_eq!(dispatch(&mut new_watch(), &status, RECEIPT_MS + 3), 1);
        assert_eq!(dispatch(&mut new_watch(), &status, RECEIPT_MS + 4), 0);
        let mut status_check = check("status", None);
        status_check.url = Some("https://example.test/status".into());
        status.checks = vec![status_check];
        assert_eq!(dispatch(&mut new_watch(), &status, RECEIPT_MS + 5), 1);
        status.head_sha = "new-head".into();
        assert_eq!(dispatch(&mut new_watch(), &status, RECEIPT_MS + 6), 1);
        let runs = Store::new(home.path()).snapshot().unwrap().runs;
        assert_eq!(runs.len(), 5);
        assert!(runs.iter().all(|run| run.rule_id == rule.id));
        assert_eq!(runs[0].event.context["failed_checks"], serde_json::json!(["A"]));
        assert_eq!(runs[1].event.context["failed_checks"], serde_json::json!(["B"]));
        assert_eq!(runs[2].event.context["failed_checks"], serde_json::json!(["no URL", "C"]));
    }

    #[test]
    fn pr_events_dispatch_to_matching_project_and_trigger() {
        use crate::{
            pr_open::{Check, CheckState, PrStatus},
            pr_watch::WatchEvent,
        };
        let (home, store, mut rule) = fixture(vec![Step::Gate]);
        rule.trigger = Trigger::CiFailed;
        store.update_rule(rule, false).unwrap();
        let status = PrStatus {
            number: 13,
            title: "Change".into(),
            url: "https://example.test/pull/13".into(),
            state: "OPEN".into(),
            head_sha: "test-sha".into(),
            head_ref: "branch".into(),
            base_ref: "main".into(),
            review_decision: None,
            checks: vec![Check {
                name: "build".into(),
                state: CheckState::Failed,
                url: Some("https://github.com/example/project/actions/runs/27/job/42".into()),
                run_id: Some(27),
            }],
        };
        let change = WatchEvent::ChecksDone {
            passed: 0,
            failed: vec!["build".into()],
            new_failures: status.checks.clone(),
        };
        let events = pr_events(&status, &change, 1);
        assert_eq!(
            events
                .iter()
                .map(|(event, _)| event.trigger)
                .collect::<Vec<_>>(),
            vec![Trigger::PrCheckFailed, Trigger::CiFailed]
        );
        for (event, receipt) in events.clone().into_iter().chain(events) {
            store
                .enqueue_project(home.path(), event, &receipt)
                .unwrap();
        }
        let run = store.snapshot().unwrap().runs.remove(0);
        assert_eq!(run.event.context["pr_number"], 13);
        assert_eq!(run.event.context["failed_checks"][0]["run_id"], 27);
        assert_eq!(store.snapshot().unwrap().runs.len(), 1);
        let review = pr_events(&status, &WatchEvent::ReviewChanged("APPROVED".into()), 2);
        assert_eq!(review[0].0.trigger, Trigger::PrReviewChanged);
    }
}
