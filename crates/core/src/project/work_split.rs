use std::{
    fs, io,
    path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::{agent::ProviderId, i18n, threads::ThreadKey, ui_prefs::UiLanguage};

pub const TITLE: &str = "秘書に作業を分けてもらう";
pub const INVALID: &str = "依頼文と各作業のタイトル・依頼内容・担当・順番を入力してください";

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Proposal {
    #[serde(default)]
    pub instructions: String,
    #[serde(default)]
    pub steps: Vec<Assignment>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Assignment {
    pub title: String,
    pub task: String,
    pub provider: ProviderId,
    pub model: Option<String>,
    pub remote: Option<String>,
    pub folder: Option<String>,
    pub order: u32,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum State {
    #[default]
    Waiting,
    Running,
    Approval,
    Stopping,
    Done,
    Failed,
    Stopped,
}

impl State {
    pub fn active(self) -> bool {
        matches!(self, Self::Running | Self::Approval | Self::Stopping)
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Waiting => "待機",
            Self::Running => "実行中",
            Self::Approval => "承認の確認",
            Self::Stopping => "停止要求中",
            Self::Done => "完了",
            Self::Failed => "失敗",
            Self::Stopped => "停止",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Step {
    #[serde(default)]
    pub id: UuidString,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attempt: Option<UuidString>,
    #[serde(flatten)]
    pub assignment: Assignment,
    pub state: State,
    pub child: Option<ThreadKey>,
    pub result: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Plan {
    pub id: UuidString,
    pub parent: ThreadKey,
    pub request: String,
    pub instructions: String,
    pub steps: Vec<Step>,
    pub started: bool,
}

/// Parsed on input so a plan ID can safely be used as a file name.
#[derive(Clone, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct UuidString(Uuid);

impl UuidString {
    pub(crate) fn new_v4() -> Self {
        Self(Uuid::new_v4())
    }
}

impl TryFrom<String> for UuidString {
    type Error = uuid::Error;
    fn try_from(value: String) -> Result<Self, Self::Error> {
        Uuid::parse_str(&value).map(Self)
    }
}

impl From<UuidString> for String {
    fn from(value: UuidString) -> Self {
        value.0.to_string()
    }
}

impl std::fmt::Display for UuidString {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(formatter)
    }
}

impl Plan {
    pub fn new(parent: ThreadKey, request: String, proposal: Proposal) -> Self {
        Self {
            id: UuidString(Uuid::new_v4()),
            parent,
            request,
            instructions: proposal.instructions,
            steps: proposal.steps.into_iter().map(Step::new).collect(),
            started: false,
        }
    }

    pub fn validate(&self) -> Result<(), &'static str> {
        if self.request.trim().is_empty()
            || self.steps.is_empty()
            || self.steps.iter().any(|step| {
                let item = &step.assignment;
                item.order == 0
                    || item.title.trim().is_empty()
                    || item.task.trim().is_empty()
                    || item.provider.0.trim().is_empty()
            })
        {
            return Err(INVALID);
        }
        Ok(())
    }

    pub fn start(&mut self) -> Result<(), &'static str> {
        self.validate()?;
        self.started = true;
        Ok(())
    }

    pub fn settled(&self) -> bool {
        self.started && !self.can_stop()
    }

    pub fn can_stop(&self) -> bool {
        self.started
            && self
                .steps
                .iter()
                .any(|step| step.state.active() || step.state == State::Waiting)
    }

    pub fn ready(&self) -> Vec<usize> {
        if !self.started {
            return Vec::new();
        }
        let order = self
            .steps
            .iter()
            .filter(|step| step.state != State::Done)
            .map(|step| step.assignment.order)
            .min();
        self.steps
            .iter()
            .enumerate()
            .filter_map(|(index, step)| {
                (step.state == State::Waiting && Some(step.assignment.order) == order)
                    .then_some(index)
            })
            .collect()
    }

    pub fn retry(&mut self, index: usize) {
        if let Some(step) = self
            .steps
            .get_mut(index)
            .filter(|step| matches!(step.state, State::Failed | State::Stopped))
        {
            step.state = State::Waiting;
            step.attempt = None;
            step.child = None;
            step.result = None;
        }
    }

    pub fn stop(&mut self) {
        for step in &mut self.steps {
            step.state = match step.state {
                State::Running | State::Approval => State::Stopping,
                State::Waiting => State::Stopped,
                state => state,
            };
        }
    }

    pub fn prompt(&self, index: usize, lang: UiLanguage) -> String {
        let label = |key| i18n::ui_label(lang, key);
        let item = &self.steps[index].assignment;
        let mut text = format!(
            "# {}\n{}\n\n# {}\n{}",
            label("元の依頼"),
            self.request,
            label("共通の指示"),
            self.instructions
        );
        let previous: Vec<_> = self
            .ordered()
            .into_iter()
            .filter(|step| step.assignment.order < item.order && step.state == State::Done)
            .collect();
        if !previous.is_empty() {
            text.push_str(&format!("\n\n# {}", label("先行作業の結果")));
            for step in previous {
                text.push_str(&format!(
                    "\n\n## {}\n{}",
                    step.assignment.title,
                    step.result.as_deref().unwrap_or("")
                ));
            }
        }
        text.push_str(&format!(
            "\n\n# {}\n{}\n\n{}\n\n{}",
            label("担当する作業"),
            item.title,
            item.task,
            label("結果と次の担当への引き継ぎを最後の返答にまとめてください。")
        ));
        text
    }

    pub fn ordered(&self) -> Vec<&Step> {
        let mut steps: Vec<_> = self.steps.iter().collect();
        steps.sort_by_key(|step| step.assignment.order);
        steps
    }

    pub fn summary(&self, lang: UiLanguage) -> String {
        let mut lines = vec![format!(
            "# {}\n\n{}",
            i18n::ui_label(lang, "作業分割の結果"),
            self.request
        )];
        for step in self.ordered() {
            lines.push(format!(
                "{}. {} · {} · {}",
                step.assignment.order,
                step.assignment.title,
                step.assignment.assignee(),
                i18n::ui_label(lang, step.state.label())
            ));
            if let Some(result) = &step.result {
                lines.push(result.clone());
            }
        }
        lines.join("\n\n")
    }
}

impl Assignment {
    pub fn assignee(&self) -> String {
        std::iter::once(self.provider.0.as_str())
            .chain(self.model.as_deref())
            .chain(self.remote.as_deref())
            .collect::<Vec<_>>()
            .join(" / ")
    }
}

impl Step {
    pub fn new(assignment: Assignment) -> Self {
        Self {
            id: UuidString(Uuid::new_v4()),
            attempt: None,
            assignment,
            state: State::Waiting,
            child: None,
            result: None,
        }
    }
}

pub fn directory(home: &Path) -> PathBuf {
    home.join(".hisyocode").join("work-splits")
}

/// Creates a plan under the same lease used for changes to existing plans.
pub fn save(home: &Path, plan: &Plan) -> Result<(), String> {
    transact(home, &plan.id, |saved| {
        if saved.is_some() {
            return Err("Work split already exists".into());
        }
        *saved = Some(plan.clone());
        Ok(())
    })
    .map(drop)
}

pub fn update<T>(
    home: &Path,
    id: &UuidString,
    change: impl FnOnce(&mut Plan) -> Result<T, String>,
) -> Result<(Plan, T), String> {
    let (plan, result) = transact(home, id, |saved| {
        change(saved.as_mut().ok_or("Work split not found")?)
    })?;
    Ok((plan.expect("updated plan"), result))
}

pub(crate) fn remove_for_migration(home: &Path, id: &UuidString) -> Result<(), String> {
    transact(home, id, |saved| {
        *saved = None;
        Ok(())
    }).map(drop)
}

fn transact<T>(
    home: &Path,
    id: &UuidString,
    change: impl FnOnce(&mut Option<Plan>) -> Result<T, String>,
) -> Result<(Option<Plan>, T), String> {
    let dir = directory(home);
    fs::create_dir_all(&dir).map_err(|error| error.to_string())?;
    let lease = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(home.join(".hisyocode/work-split.lease"))
        .map_err(|error| error.to_string())?;
    lease.lock().map_err(|error| error.to_string())?;
    let path = dir.join(format!("{id}.json"));
    let mut saved = match fs::read(&path) {
        Ok(bytes) => Some(decode(&bytes, id)?),
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        Err(error) => return Err(error.to_string()),
    };
    let previous = saved.clone();
    let result = change(&mut saved)?;
    if let Some(plan) = saved.as_ref().filter(|_| saved != previous) {
        let bytes = serde_json::to_vec_pretty(plan).map_err(|error| error.to_string())?;
        crate::events::save_atomic(&dir, &path, &bytes).map_err(str::to_owned)?;
    } else if saved.is_none() && previous.is_some() {
        fs::remove_file(&path).map_err(|error| error.to_string())?;
    }
    Ok((saved, result))
}

fn decode(bytes: &[u8], id: &UuidString) -> Result<Plan, String> {
    let mut plan: Plan = serde_json::from_slice(bytes).map_err(|error| error.to_string())?;
    if &plan.id != id {
        return Err("Work split ID differs from its filename".into());
    }
    for (i, step) in plan.steps.iter_mut().enumerate() {
        if step.id.0.is_nil() {
            step.id = UuidString(Uuid::from_u128(i as u128 + 1));
        }
    }
    Ok(plan)
}

pub struct LaunchLease {
    file: Option<fs::File>,
    path: PathBuf,
}

impl Drop for LaunchLease {
    fn drop(&mut self) {
        drop(self.file.take());
        let _ = fs::remove_file(&self.path);
    }
}

fn launch_path(home: &Path, attempt: &UuidString) -> PathBuf {
    directory(home).join(format!("{attempt}.lease"))
}

pub fn launch_in_progress(home: &Path, attempt: &UuidString) -> Result<bool, String> {
    let file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(launch_path(home, attempt));
    match file {
        Ok(file) => match file.try_lock() {
            Ok(()) => Ok(false),
            Err(std::fs::TryLockError::WouldBlock) => Ok(true),
            Err(error) => Err(error.to_string()),
        },
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error.to_string()),
    }
}

impl Step {
    pub fn claim(&mut self, home: &Path) -> Result<LaunchLease, String> {
        let attempt = UuidString(Uuid::new_v4());
        let path = launch_path(home, &attempt);
        let file = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(&path)
            .map_err(|error| error.to_string())?;
        let lease = LaunchLease {
            file: Some(file),
            path,
        };
        lease
            .file
            .as_ref()
            .unwrap()
            .lock()
            .map_err(|error| error.to_string())?;
        self.state = State::Running;
        self.attempt = Some(attempt);
        Ok(lease)
    }
}

pub fn load_new(
    home: &Path,
    mut known: impl FnMut(&UuidString) -> bool,
) -> Result<Vec<Plan>, String> {
    let entries = match fs::read_dir(directory(home)) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error.to_string()),
    };
    let mut plans = Vec::new();
    for entry in entries {
        let path = entry.map_err(|error| error.to_string())?.path();
        if path.extension().and_then(|ext| ext.to_str()) != Some("json") {
            continue;
        }
        let Some(id) = path
            .file_stem()
            .and_then(|stem| stem.to_str())
            .and_then(|stem| UuidString::try_from(stem.to_owned()).ok())
        else {
            continue;
        };
        if known(&id) {
            continue;
        }
        let parsed = fs::read(path)
            .ok()
            .and_then(|bytes| decode(&bytes, &id).ok());
        match parsed {
            Some(plan) => plans.push(plan),
            _ => crate::dlog::kv(
                "work_split.load",
                &[("id", &id.to_string()), ("outcome", "invalid")],
            ),
        }
    }
    Ok(plans)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(title: &str, order: u32) -> Assignment {
        Assignment {
            title: title.into(),
            task: format!("task for {title}"),
            provider: ProviderId("codex".into()),
            model: Some("model".into()),
            remote: None,
            folder: None,
            order,
        }
    }

    fn plan() -> Plan {
        Plan::new(
            ThreadKey("codex/parent".into()),
            "original".into(),
            Proposal {
                instructions: "shared constraint".into(),
                steps: vec![item("handoff", 8), item("one", 2), item("two", 2)],
            },
        )
    }

    #[test]
    fn waves_share_instructions_and_only_inherit_completed_earlier_results() {
        let mut plan = plan();
        assert!(plan.ready().is_empty());
        plan.start().unwrap();
        assert_eq!(plan.ready(), [1, 2]);
        plan.steps[1].state = State::Done;
        plan.steps[1].result = Some("result one".into());
        assert_eq!(plan.ready(), [2]);
        let sibling = plan.prompt(2, UiLanguage::En);
        assert!(
            sibling.contains("original")
                && sibling.contains("shared constraint")
                && sibling.contains("task for two")
        );
        assert!(!sibling.contains("result one"));
        plan.steps[2].state = State::Approval;
        assert!(plan.ready().is_empty());
        plan.steps[2].state = State::Done;
        plan.steps[2].result = Some("result two".into());
        assert_eq!(plan.ready(), [0]);
        let prompt = plan.prompt(0, UiLanguage::En);
        for required in [
            "Shared instructions",
            "shared constraint",
            "Earlier results",
            "result one",
            "result two",
            "task for handoff",
        ] {
            assert!(prompt.contains(required), "{prompt}");
        }
    }

    #[test]
    fn retry_is_individual_and_stopping_prevents_new_launches() {
        let mut plan = plan();
        plan.start().unwrap();
        for index in [1, 2] {
            plan.steps[index].state = State::Failed;
            plan.steps[index].child = Some(ThreadKey("codex/failed".into()));
            plan.steps[index].result = Some("failed result".into());
        }
        assert!(plan.ready().is_empty());
        plan.retry(1);
        assert_eq!(plan.ready(), [1]);
        assert!(plan.steps[1].child.is_none());
        assert!(plan.steps[1].result.is_none());
        assert!(plan.steps[2].result.is_some());
        plan.steps[1].state = State::Running;
        plan.stop();
        assert!(!plan.settled());
        assert_eq!(plan.steps[1].state, State::Stopping);
        plan.steps[1].state = State::Stopped;
        assert!(plan.settled());
        assert!(plan.ready().is_empty());
        assert_eq!(plan.steps[0].state, State::Stopped);
        assert_eq!(plan.steps[2].state, State::Failed);
        assert!(plan
            .summary(UiLanguage::En)
            .contains("2. two · codex / model · Failed\n\nfailed result"));
    }

    #[test]
    fn concurrent_updates_claim_a_waiting_step_only_once() {
        let home = tempfile::tempdir().unwrap();
        let home = home.path();
        let mut plan = plan();
        plan.steps.truncate(1);
        plan.start().unwrap();
        save(home, &plan).unwrap();
        let barrier = std::sync::Barrier::new(2);
        let id = &plan.id;
        let claim = || {
            barrier.wait();
            let (saved, lease) = update(home, id, |latest| {
                latest
                    .ready()
                    .first()
                    .map(|&i| latest.steps[i].claim(home))
                    .transpose()
            })
            .unwrap();
            if lease.is_some() {
                assert!(
                    launch_in_progress(home, saved.steps[0].attempt.as_ref().unwrap()).unwrap()
                );
            }
            usize::from(lease.is_some())
        };
        let claims = std::thread::scope(|scope| {
            let first = scope.spawn(&claim);
            let second = claim();
            first.join().unwrap() + second
        });
        assert_eq!(claims, 1);
        assert!(save(home, &plan).is_err());
        let latest = load_new(home, |_| false).unwrap().pop().unwrap();
        assert_eq!(latest.steps[0].state, State::Running);
        assert!(!launch_in_progress(home, latest.steps[0].attempt.as_ref().unwrap()).unwrap());
    }

    #[test]
    fn failure_keeps_parallel_work_and_blocked_successors_open() {
        let mut plan = plan();
        plan.start().unwrap();
        plan.steps[1].state = State::Failed;
        for state in [State::Running, State::Approval] {
            plan.steps[2].state = state;
            assert!(!plan.settled());
            assert!(plan.can_stop());
        }
        plan.steps[2].state = State::Done;
        assert!(plan.ready().is_empty());
        assert!(plan.can_stop());
        assert!(!plan.settled());
        plan.stop();
        assert_eq!(plan.steps[0].state, State::Stopped);
        assert!(plan.settled());
    }

    #[test]
    fn atomic_replacement_round_trips_progress_and_cleans_failed_writes() {
        let home = tempfile::tempdir().unwrap();
        let mut plan = plan();
        save(home.path(), &plan).unwrap();
        assert_eq!(load_new(home.path(), |_| false).unwrap(), [plan.clone()]);
        assert!(load_new(home.path(), |id| id == &plan.id)
            .unwrap()
            .is_empty());
        plan.start().unwrap();
        plan.steps[1].state = State::Done;
        plan.steps[1].child = Some(ThreadKey("@pc:h-1".into()));
        plan.steps[1].result = Some("result".into());

        let dir = directory(home.path());
        let path = dir.join(format!("{}.json", plan.id));
        let mut other = plan.clone();
        other.id = UuidString(Uuid::new_v4());
        let blocked = dir.join(format!("{}.json", other.id));
        fs::create_dir(&blocked).unwrap();
        assert!(save(home.path(), &other).is_err());
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 2);
        fs::remove_dir(blocked).unwrap();

        std::thread::scope(|scope| {
            let earlier = load_new(home.path(), |_| false).unwrap().pop().unwrap();
            let home = home.path();
            let plan = &plan;
            scope.spawn(move || {
                for _ in 0..20 {
                    let snapshot: Plan = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
                    assert!(snapshot == earlier || &snapshot == plan);
                }
            });
            update(home, &plan.id, |saved| {
                *saved = plan.clone();
                Ok(())
            })
            .unwrap();
        });
        assert_eq!(load_new(home.path(), |_| false).unwrap(), [plan]);
    }
}
