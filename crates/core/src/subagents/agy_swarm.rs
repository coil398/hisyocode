//! Antigravity の Swarm 状態（`<appData>/brain/<convId>/.system_generated/swarm/`）を読む。

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader};
use std::path::{Component, Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::agy;
use crate::agent::location::{self, Location};

const BRAIN_ROOTS: &[&str] = &[
    ".gemini/antigravity-cli/brain",
    ".gemini/antigravity/brain",
];

const SWARM_REL: &str = ".system_generated/swarm";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SwarmMemberStatus {
    Working,
    Waiting,
    Killed,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SwarmMember {
    pub name: String,
    pub role: String,
    pub conversation_id: String,
    pub model: Option<String>,
    pub status: SwarmMemberStatus,
    pub workspace_mode: Option<String>,
    pub last_read_seq: Option<u64>,
    pub unread: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SwarmPlanThread {
    pub title: String,
    pub goal: Option<String>,
    pub tasks: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SwarmPlan {
    pub goal_title: Option<String>,
    pub goal_line: Option<String>,
    pub tasks: BTreeMap<String, String>,
    pub threads: Vec<SwarmPlanThread>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SwarmMessage {
    pub seq: u64,
    pub agent: String,
    pub text: String,
    pub time: Option<String>,
    pub kind: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SwarmState {
    pub title: Option<String>,
    pub swarm_id: Option<String>,
    pub created_at: Option<String>,
    pub coordinator_conversation_id: String,
    pub head_seq: u64,
    pub members: Vec<SwarmMember>,
    pub plan: Option<SwarmPlan>,
    pub messages: Vec<SwarmMessage>,
}

pub fn read_swarm(
    home: &Path,
    location: Location,
    thread: &str,
    native_id: Option<&str>,
) -> io::Result<Option<SwarmState>> {
    let Some(conv_id) = agy::conversation_id(home, thread, native_id.map(str::to_owned)) else {
        return Ok(None);
    };
    let brain_home = match location {
        Location::Native => home.to_owned(),
        Location::Wsl { distro } => {
            let wsl_home = location::wsl_home_cached(&distro)
                .map_err(|error| io::Error::new(io::ErrorKind::Other, error))?;
            PathBuf::from(
                location::wsl_unc(&wsl_home, &distro)
                    .map_err(|error| io::Error::new(io::ErrorKind::Other, error))?,
            )
        }
    };
    let brains: Vec<PathBuf> = BRAIN_ROOTS.iter().map(|rel| brain_home.join(rel)).collect();
    read_swarm_from_brains(&brains, &conv_id)
}

pub fn read_swarm_from_brains(brains: &[PathBuf], conv_id: &str) -> io::Result<Option<SwarmState>> {
    if !is_single_component(conv_id) {
        return Ok(None);
    }

    // 1. Direct lookup: coordinator conversation owns `.system_generated/swarm/`.
    for brain in brains {
        let swarm_dir = brain.join(conv_id).join(SWARM_REL);
        if swarm_dir.join("members.json").is_file() || swarm_dir.join("swarm.json").is_file() {
            let raw_members = read_members_file(&swarm_dir.join("members.json"))?;
            return Ok(Some(load_swarm_state(&swarm_dir, conv_id, raw_members)?));
        }
    }

    // 2. Reverse lookup: worker conversation appears inside another conversation's `members.json`.
    for brain in brains {
        let entries = match fs::read_dir(brain) {
            Ok(entries) => entries,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        };
        let mut candidates = Vec::new();
        for entry in entries {
            let entry = entry?;
            let Ok(name) = entry.file_name().into_string() else {
                continue;
            };
            let swarm_dir = entry.path().join(SWARM_REL);
            if swarm_dir.join("members.json").is_file() {
                candidates.push((name, swarm_dir));
            }
        }
        candidates.sort_by(|a, b| a.0.cmp(&b.0));

        for (coord_id, swarm_dir) in candidates {
            let Some(raw_members) = read_members_file(&swarm_dir.join("members.json"))? else {
                continue;
            };
            if raw_members
                .members
                .values()
                .any(|member| member.conversation_id == conv_id)
            {
                return Ok(Some(load_swarm_state(
                    &swarm_dir,
                    &coord_id,
                    Some(raw_members),
                )?));
            }
        }
    }

    Ok(None)
}

fn is_single_component(id: &str) -> bool {
    let mut parts = Path::new(id).components();
    matches!(parts.next(), Some(Component::Normal(_))) && parts.next().is_none()
}

fn non_empty(value: Option<String>) -> Option<String> {
    value.and_then(|s| {
        let trimmed = s.trim();
        (!trimmed.is_empty()).then(|| trimmed.to_owned())
    })
}

fn str_field(map: &serde_json::Map<String, Value>, key: &str) -> Option<String> {
    map.get(key)
        .and_then(Value::as_str)
        .and_then(|s| {
            let trimmed = s.trim();
            (!trimmed.is_empty()).then(|| trimmed.to_owned())
        })
}

fn load_swarm_state(
    swarm_dir: &Path,
    coord_id: &str,
    raw_members: Option<RawMembersFile>,
) -> io::Result<SwarmState> {
    let meta = read_json::<RawSwarmMeta>(&swarm_dir.join("swarm.json"))?;
    let messages = read_board(&swarm_dir.join("board.jsonl"))?;
    let head_seq = messages.iter().map(|msg| msg.seq).max().unwrap_or(0);
    let plan = read_plan(&swarm_dir.join("plan.json"))?;

    let (title, raw_map) = match raw_members {
        Some(file) => (non_empty(file.title), file.members),
        None => (None, BTreeMap::new()),
    };

    let mut members: Vec<SwarmMember> = raw_map
        .into_iter()
        .map(|(name, raw)| {
            let status = member_status(&raw);
            let model = non_empty(raw.applied_model)
                .or_else(|| non_empty(raw.model))
                .or_else(|| non_empty(raw.desired_model));
            let unread = head_seq.saturating_sub(raw.last_read_seq.unwrap_or(0));
            SwarmMember {
                name,
                role: raw.role,
                conversation_id: raw.conversation_id,
                model,
                status,
                workspace_mode: non_empty(raw.workspace_mode),
                last_read_seq: raw.last_read_seq,
                unread,
            }
        })
        .collect();
    members.sort_by(|a, b| {
        (a.name != "coordinator")
            .cmp(&(b.name != "coordinator"))
            .then_with(|| a.name.cmp(&b.name))
    });

    Ok(SwarmState {
        title,
        swarm_id: meta.as_ref().and_then(|m| non_empty(m.swarm_id.clone())),
        created_at: meta.and_then(|m| non_empty(m.created_at)),
        coordinator_conversation_id: coord_id.to_owned(),
        head_seq,
        members,
        plan,
        messages,
    })
}

fn member_status(raw: &RawMember) -> SwarmMemberStatus {
    if raw.killed
        || raw.desired_state.as_deref() == Some("KILLED")
        || raw.phase.as_deref() == Some("KILLED")
    {
        SwarmMemberStatus::Killed
    } else if matches!(raw.wake_mode.as_deref(), Some("mentions" | "anything")) {
        SwarmMemberStatus::Waiting
    } else {
        SwarmMemberStatus::Working
    }
}

fn read_json<T: for<'de> Deserialize<'de>>(path: &Path) -> io::Result<Option<T>> {
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    Ok(serde_json::from_slice(&bytes).ok())
}

fn read_members_file(path: &Path) -> io::Result<Option<RawMembersFile>> {
    read_json(path)
}

fn read_board(path: &Path) -> io::Result<Vec<SwarmMessage>> {
    let file = match File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error),
    };
    let mut reader = BufReader::new(file);
    let mut buf = Vec::new();
    let mut messages = Vec::new();
    while reader.read_until(b'\n', &mut buf)? != 0 {
        let trimmed = buf.trim_ascii();
        if !trimmed.is_empty() {
            if let Ok(raw) = serde_json::from_slice::<RawMessage>(trimmed) {
                messages.push(SwarmMessage {
                    seq: raw.seq,
                    agent: raw.agent,
                    text: raw.text,
                    time: non_empty(raw.time),
                    kind: non_empty(raw.kind),
                });
            }
        }
        buf.clear();
    }
    Ok(messages)
}

fn read_plan(path: &Path) -> io::Result<Option<SwarmPlan>> {
    let Some(value) = read_json::<Value>(path)? else {
        return Ok(None);
    };
    Ok(parse_plan(&value))
}

fn parse_plan(value: &Value) -> Option<SwarmPlan> {
    let root = value.as_object()?;
    let (goal_title, goal_line) = match root.get("goal") {
        Some(Value::String(s)) => (non_empty(Some(s.clone())), None),
        Some(Value::Object(map)) => (str_field(map, "title"), str_field(map, "line")),
        _ => (None, None),
    };

    let mut tasks = BTreeMap::new();
    if let Some(Value::Object(map)) = root.get("tasks") {
        for (key, val) in map {
            if let Some(desc) = val.as_str() {
                tasks.insert(key.clone(), desc.to_owned());
            }
        }
    }

    let threads = if let Some(Value::Array(items)) = root.get("threads") {
        items
            .iter()
            .filter_map(Value::as_object)
            .map(|item| SwarmPlanThread {
                title: str_field(item, "title")
                    .or_else(|| str_field(item, "id"))
                    .unwrap_or_default(),
                goal: str_field(item, "goal"),
                tasks: item
                    .get("tasks")
                    .and_then(Value::as_array)
                    .map(|arr| {
                        arr.iter()
                            .filter_map(Value::as_str)
                            .map(str::to_owned)
                            .collect()
                    })
                    .unwrap_or_default(),
            })
            .collect()
    } else if let Some(Value::Array(groups)) = root.get("groups") {
        groups
            .iter()
            .filter_map(Value::as_object)
            .map(|group| SwarmPlanThread {
                title: str_field(group, "title")
                    .or_else(|| str_field(group, "id"))
                    .unwrap_or_default(),
                goal: str_field(group, "status"),
                tasks: group
                    .get("tasks")
                    .and_then(Value::as_array)
                    .map(|arr| {
                        arr.iter()
                            .filter_map(|task| match task {
                                Value::String(s) => non_empty(Some(s.clone())),
                                Value::Object(map) => {
                                    let title = str_field(map, "title")?;
                                    match str_field(map, "status") {
                                        Some(status) => Some(format!("{title} ({status})")),
                                        None => Some(title),
                                    }
                                }
                                _ => None,
                            })
                            .collect()
                    })
                    .unwrap_or_default(),
            })
            .collect()
    } else {
        Vec::new()
    };

    Some(SwarmPlan {
        goal_title,
        goal_line,
        tasks,
        threads,
    })
}

#[derive(Deserialize)]
struct RawSwarmMeta {
    swarm_id: Option<String>,
    created_at: Option<String>,
}

#[derive(Deserialize)]
struct RawMembersFile {
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    members: BTreeMap<String, RawMember>,
}

#[derive(Deserialize)]
struct RawMember {
    #[serde(default)]
    conversation_id: String,
    #[serde(default)]
    role: String,
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    desired_model: Option<String>,
    #[serde(default)]
    applied_model: Option<String>,
    #[serde(default)]
    desired_state: Option<String>,
    #[serde(default)]
    phase: Option<String>,
    #[serde(default)]
    wake_mode: Option<String>,
    #[serde(default)]
    killed: bool,
    #[serde(default)]
    workspace_mode: Option<String>,
    #[serde(default)]
    last_read_seq: Option<u64>,
}

#[derive(Deserialize)]
struct RawMessage {
    seq: u64,
    #[serde(default)]
    agent: String,
    #[serde(default)]
    text: String,
    #[serde(default)]
    time: Option<String>,
    #[serde(default)]
    kind: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_dir(name: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "hisyocode-agy-swarm-{name}-{}-{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn write_file(path: &Path, content: &str) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, content).unwrap();
    }

    #[test]
    fn reads_coordinator_swarm_with_statuses_models_sort_and_unread() {
        let root = temp_dir("coord");
        let brain = root.join("brain");
        let coord = "11111111-1111-4111-8111-111111111111";
        let worker_a = "22222222-2222-4222-8222-222222222222";
        let worker_b = "33333333-3333-4333-8333-333333333333";
        let worker_c = "44444444-4444-4444-8444-444444444444";
        let worker_d = "55555555-5555-4555-8555-555555555555";
        let swarm_dir = brain.join(coord).join(SWARM_REL);

        write_file(
            &swarm_dir.join("swarm.json"),
            r#"{"version":1,"backend":"local","swarm_id":"sw-1","created_at":"2026-12-30T21:57:34Z"}"#,
        );
        write_file(
            &swarm_dir.join("members.json"),
            &format!(
                r#"{{
  "title": "Swarm panel",
  "members": {{
    "zeta": {{
      "conversation_id": "{worker_b}",
      "role": "worker",
      "desired_state": "RUNNING",
      "phase": "RUNNING",
      "wake_mode": "mentions",
      "model": "model-fallback",
      "desired_model": "model-desired",
      "applied_model": "  ",
      "workspace_mode": "share",
      "last_read_seq": 3,
      "killed": false
    }},
    "alpha": {{
      "conversation_id": "{worker_a}",
      "role": "worker",
      "desired_state": "RUNNING",
      "phase": "RUNNING",
      "wake_mode": "anything",
      "desired_model": "model-desired-only",
      "last_read_seq": 10,
      "killed": false
    }},
    "killed_by_flag": {{
      "conversation_id": "{worker_c}",
      "role": "worker",
      "desired_state": "RUNNING",
      "phase": "RUNNING",
      "wake_mode": "mentions",
      "applied_model": "model-applied",
      "killed": true
    }},
    "killed_by_phase": {{
      "conversation_id": "{worker_d}",
      "role": "worker",
      "desired_state": "RUNNING",
      "phase": "KILLED",
      "wake_mode": "working",
      "killed": false
    }},
    "coordinator": {{
      "conversation_id": "{coord}",
      "role": "coordinator",
      "desired_state": "RUNNING",
      "phase": "RUNNING",
      "wake_mode": "working",
      "applied_model": "neon",
      "model": "fallback",
      "workspace_mode": "inherit",
      "last_read_seq": 5,
      "killed": false
    }}
  }}
}}"#
            ),
        );
        write_file(
            &swarm_dir.join("board.jsonl"),
            concat!(
                "\n",
                r#"{"seq":1,"agent":"coordinator","text":"brief","time":"2026-12-31 06:57:49","kind":"brief"}"#,
                "\n",
                "not valid json\n",
                r#"{"seq":5,"agent":"alpha","text":"done","time":"","kind":""}"#,
                "\n",
                "   \n",
                r#"{"seq":2,"agent":"zeta","text":"update"}"#,
                "\n"
            ),
        );

        let state = read_swarm_from_brains(&[brain], coord)
            .unwrap()
            .expect("swarm should exist");
        assert_eq!(state.title.as_deref(), Some("Swarm panel"));
        assert_eq!(state.swarm_id.as_deref(), Some("sw-1"));
        assert_eq!(state.created_at.as_deref(), Some("2026-12-30T21:57:34Z"));
        assert_eq!(state.coordinator_conversation_id, coord);
        assert_eq!(state.head_seq, 5);
        assert_eq!(state.messages.len(), 3);
        assert_eq!(state.messages[0].seq, 1);
        assert_eq!(state.messages[0].kind.as_deref(), Some("brief"));
        assert_eq!(state.messages[1].seq, 5);
        assert_eq!(state.messages[1].time, None);
        assert_eq!(state.messages[1].kind, None);
        assert_eq!(state.messages[2].seq, 2);

        let names: Vec<&str> = state.members.iter().map(|m| m.name.as_str()).collect();
        assert_eq!(
            names,
            vec![
                "coordinator",
                "alpha",
                "killed_by_flag",
                "killed_by_phase",
                "zeta"
            ]
        );

        assert_eq!(state.members[0].status, SwarmMemberStatus::Working);
        assert_eq!(state.members[0].model.as_deref(), Some("neon"));
        assert_eq!(state.members[0].unread, 0);
        assert_eq!(state.members[0].workspace_mode.as_deref(), Some("inherit"));

        assert_eq!(state.members[1].status, SwarmMemberStatus::Waiting);
        assert_eq!(state.members[1].model.as_deref(), Some("model-desired-only"));
        assert_eq!(state.members[1].unread, 0);

        assert_eq!(state.members[2].status, SwarmMemberStatus::Killed);
        assert_eq!(state.members[2].model.as_deref(), Some("model-applied"));
        assert_eq!(state.members[2].unread, 5);

        assert_eq!(state.members[3].status, SwarmMemberStatus::Killed);
        assert_eq!(state.members[3].model, None);
        assert_eq!(state.members[3].unread, 5);

        assert_eq!(state.members[4].status, SwarmMemberStatus::Waiting);
        assert_eq!(state.members[4].model.as_deref(), Some("model-fallback"));
        assert_eq!(state.members[4].workspace_mode.as_deref(), Some("share"));
        assert_eq!(state.members[4].unread, 2);

        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn reverse_looks_up_swarm_from_worker_conversation_and_second_brain() {
        let root = temp_dir("reverse");
        let cli_brain = root.join(".gemini/antigravity-cli/brain");
        let app_brain = root.join(".gemini/antigravity/brain");
        let coord = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa";
        let worker = "bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb";
        let swarm_dir = app_brain.join(coord).join(SWARM_REL);

        write_file(
            &cli_brain.join("broken").join(SWARM_REL).join("members.json"),
            "{invalid",
        );
        write_file(
            &swarm_dir.join("members.json"),
            &format!(
                r#"{{
  "title": "App swarm",
  "members": {{
    "coordinator": {{ "conversation_id": "{coord}", "role": "coordinator" }},
    "worker": {{ "conversation_id": "{worker}", "role": "worker", "desired_state": "KILLED" }}
  }}
}}"#
            ),
        );

        let state = read_swarm(&root, Location::Native, "other", Some(worker))
            .unwrap()
            .expect("worker should resolve parent swarm");
        assert_eq!(state.coordinator_conversation_id, coord);
        assert_eq!(state.title.as_deref(), Some("App swarm"));
        assert_eq!(state.head_seq, 0);
        assert_eq!(state.members[1].status, SwarmMemberStatus::Killed);

        assert!(read_swarm_from_brains(&[cli_brain, app_brain], "../escape")
            .unwrap()
            .is_none());

        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn parses_both_plan_formats_and_ignores_invalid_plan() {
        let root = temp_dir("plan");
        let brain = root.join("brain");
        let coord1 = "11111111-1111-4111-8111-000000000001";
        let coord2 = "11111111-1111-4111-8111-000000000002";
        let coord3 = "11111111-1111-4111-8111-000000000003";

        // Format 1: {goal: {title, line}, tasks, threads}
        let dir1 = brain.join(coord1).join(SWARM_REL);
        write_file(&dir1.join("swarm.json"), r#"{"swarm_id":"s1"}"#);
        write_file(
            &dir1.join("plan.json"),
            r#"{
  "goal": {"title": "Goal 1", "line": "Add swarm board"},
  "tasks": {"core": "Implement reader", "ui": "Render panel"},
  "threads": [
    {"id": "t1", "title": "Core", "goal": "Parse files", "tasks": ["core"]}
  ]
}"#,
        );
        let plan1 = read_swarm_from_brains(std::slice::from_ref(&brain), coord1)
            .unwrap()
            .unwrap()
            .plan
            .expect("format 1 plan should parse");
        assert_eq!(plan1.goal_title.as_deref(), Some("Goal 1"));
        assert_eq!(plan1.goal_line.as_deref(), Some("Add swarm board"));
        assert_eq!(plan1.tasks.get("core").map(String::as_str), Some("Implement reader"));
        assert_eq!(plan1.threads.len(), 1);
        assert_eq!(plan1.threads[0].title, "Core");
        assert_eq!(plan1.threads[0].goal.as_deref(), Some("Parse files"));
        assert_eq!(plan1.threads[0].tasks, vec!["core"]);

        // Format 2: {goal: str, groups: [{title, status, tasks: [{title, status}]}]}
        let dir2 = brain.join(coord2).join(SWARM_REL);
        write_file(&dir2.join("swarm.json"), r#"{"swarm_id":"s2"}"#);
        write_file(
            &dir2.join("plan.json"),
            r#"{
  "goal": "Ship feature",
  "groups": [
    {
      "id": "g1",
      "title": "Backend",
      "status": "in_progress",
      "tasks": [
        {"title": "Reader", "status": "done"},
        {"title": "Tests"}
      ]
    }
  ]
}"#,
        );
        let plan2 = read_swarm_from_brains(std::slice::from_ref(&brain), coord2)
            .unwrap()
            .unwrap()
            .plan
            .expect("format 2 plan should parse");
        assert_eq!(plan2.goal_title.as_deref(), Some("Ship feature"));
        assert_eq!(plan2.goal_line, None);
        assert!(plan2.tasks.is_empty());
        assert_eq!(plan2.threads.len(), 1);
        assert_eq!(plan2.threads[0].title, "Backend");
        assert_eq!(plan2.threads[0].goal.as_deref(), Some("in_progress"));
        assert_eq!(plan2.threads[0].tasks, vec!["Reader (done)", "Tests"]);

        // Malformed plan.json does not break swarm state loading
        let dir3 = brain.join(coord3).join(SWARM_REL);
        write_file(&dir3.join("swarm.json"), r#"{"swarm_id":"s3"}"#);
        write_file(&dir3.join("plan.json"), "{broken");
        let state3 = read_swarm_from_brains(&[brain], coord3)
            .unwrap()
            .expect("swarm should still load");
        assert_eq!(state3.plan, None);

        let _ = fs::remove_dir_all(root);
    }
}
