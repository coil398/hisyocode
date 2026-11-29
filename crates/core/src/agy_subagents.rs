//! Antigravity の親に紐づいた子の記録を読む。

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Instant, SystemTime};

use serde::Deserialize;
use uuid::Uuid;

use super::Status;
use crate::agent::location::{self, Location};
use crate::session::{Timestamp, TokenUsage, TurnItem};

#[derive(Debug, PartialEq, Eq)]
pub struct Child {
    pub id: String,
    pub role: String,
    pub type_name: String,
    pub state: String,
    pub transcript: Arc<Transcript>,
}

/// agy は終わった子も ALIVE のまま残すので、これより動きが無ければ終わったとみなす。
pub const IDLE_AFTER_MS: Timestamp = 5 * 60 * 1000;

impl Child {
    /// 親が動いていて、子の記録が最近更新されているときだけ実行中とする。
    pub fn status(&self, now_ms: Timestamp, parent_running: bool) -> Status {
        let recent = self.transcript.updated_at
            .is_some_and(|at| now_ms.saturating_sub(at) < IDLE_AFTER_MS);
        if self.state == "SUBAGENT_STATE_ALIVE" && parent_running && recent {
            Status::Running
        } else {
            Status::Completed
        }
    }
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Transcript {
    pub model: Option<String>,
    pub task: String,
    pub started_at: Option<Timestamp>,
    pub updated_at: Option<Timestamp>,
    pub steps: u64,
    pub items: Vec<TurnItem>,
    usage: Vec<UsageStep>,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct UsageStep {
    pub at_ms: Timestamp,
    pub model: Option<String>,
    pub tokens: TokenUsage,
}

pub struct Reader {
    brain: PathBuf,
    parent_id: Uuid,
    transcripts: BTreeMap<Uuid, CachedTranscript>,
    usage_only: bool,
}

#[derive(Clone)]
struct CachedTranscript {
    modified: SystemTime,
    size: u64,
    transcript: Arc<Transcript>,
}

impl Reader {
    pub fn open(home: &Path, location: &Location, parent_id: &str) -> Result<Self, String> {
        let _span = crate::dlog::slow("agy.subagents.open");
        let parent_id = Uuid::parse_str(parent_id).map_err(|error| error.to_string())?;
        let home = match location {
            Location::Native => home.to_owned(),
            Location::Wsl { distro } => {
                let home = location::wsl_home(distro).map_err(|error| error.to_string())?;
                PathBuf::from(location::wsl_unc(&home, distro).map_err(|error| error.to_string())?)
            }
        };
        Ok(Self {
            brain: home.join(".gemini/antigravity-cli/brain"),
            parent_id,
            transcripts: BTreeMap::new(),
            usage_only: false,
        })
    }

    pub(crate) fn open_usage(home: &Path, location: &Location, parent_id: &str) -> Result<Self, String> {
        let mut reader = Self::open(home, location, parent_id)?;
        reader.usage_only = true;
        Ok(reader)
    }

    pub fn read(&mut self) -> io::Result<Vec<Child>> {
        let _span = crate::dlog::slow("agy.subagents.read");
        let started = Instant::now();
        let mut children = Vec::new();
        let mut cached = BTreeMap::new();
        let (descriptors, skipped) = self.descriptors(self.parent_id)?;
        for (id, descriptor) in descriptors {
            let transcript = match self.read_cached(id, &mut cached) {
                Ok(transcript) => transcript,
                Err(error) => {
                    crate::dlog::err("agy.subagents.transcript", &format!("child={id} {error}"));
                    Arc::default()
                }
            };
            children.push(Child {
                id: descriptor.conversation_id,
                role: descriptor.subagent_descriptor.role,
                type_name: descriptor.subagent_descriptor.type_name,
                state: descriptor.state,
                transcript,
            });
        }
        let reread = cached
            .iter()
            .filter(|(id, current)| {
                self.transcripts
                    .get(id)
                    .is_none_or(|previous| !Arc::ptr_eq(&current.transcript, &previous.transcript))
            })
            .count();
        self.transcripts = cached;
        children.sort_by(|a, b| {
            b.transcript
                .updated_at
                .cmp(&a.transcript.updated_at)
                .then(a.id.cmp(&b.id))
        });
        if reread > 0 || skipped > 0 {
            crate::dlog::kv(
                "agy.subagents.read",
                &[
                    ("parent", &self.parent_id.to_string()),
                    ("children", &children.len().to_string()),
                    ("transcripts_read", &reread.to_string()),
                    ("descriptors_skipped", &skipped.to_string()),
                    ("ms", &started.elapsed().as_millis().to_string()),
                ],
            );
        }
        Ok(children)
    }

    pub(crate) fn read_usage(&mut self, mut record: impl FnMut(&UsageStep)) {
        let mut pending = vec![self.parent_id];
        let mut visited = std::collections::BTreeSet::new();
        let mut cached = BTreeMap::new();
        while let Some(id) = pending.pop() {
            if !visited.insert(id) {
                continue;
            }
            match self.read_cached(id, &mut cached) {
                Ok(transcript) => transcript.usage.iter().for_each(&mut record),
                Err(error) => crate::dlog::err("agy.usage.transcript", &format!("conversation={id} {error}")),
            }
            match self.descriptors(id) {
                Ok((children, skipped)) => {
                    pending.extend(children.into_iter().map(|(child, _)| child));
                    if skipped > 0 {
                        crate::dlog::kv("agy.usage.descriptors_skipped", &[
                            ("conversation", &id.to_string()),
                            ("count", &skipped.to_string()),
                        ]);
                    }
                }
                Err(error) => crate::dlog::err("agy.usage.subagents", &format!("conversation={id} {error}")),
            }
        }
        self.transcripts = cached;
    }

    fn descriptors(&self, id: Uuid) -> io::Result<(Vec<(Uuid, Descriptor)>, usize)> {
        let directory = self.brain.join(id.to_string()).join(".system_generated/subagents");
        let entries = match fs::read_dir(directory) {
            Ok(entries) => entries,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok((Vec::new(), 0)),
            Err(error) => return Err(error),
        };
        let mut children = Vec::new();
        let mut skipped = 0;
        for entry in entries {
            let entry = entry?;
            let path = entry.path();
            if path.extension().and_then(|ext| ext.to_str()) != Some("json")
                || !path.is_file()
            {
                continue;
            }
            let Some(id) = path.file_stem().and_then(|stem| stem.to_str())
                .and_then(|stem| Uuid::parse_str(stem).ok())
            else {
                continue;
            };
            let descriptor = fs::read(&path)
                .and_then(|bytes| serde_json::from_slice::<Descriptor>(&bytes).map_err(io::Error::from));
            match descriptor {
                Ok(descriptor) if descriptor.conversation_id == id.to_string() => {
                    children.push((id, descriptor));
                }
                _ => skipped += 1,
            }
        }
        Ok((children, skipped))
    }

    fn read_cached(
        &self,
        id: Uuid,
        cache: &mut BTreeMap<Uuid, CachedTranscript>,
    ) -> io::Result<Arc<Transcript>> {
        let path = self.brain.join(id.to_string()).join(".system_generated/logs/transcript.jsonl");
        let meta = match fs::metadata(&path) {
            Ok(meta) if meta.is_file() => meta,
            Ok(_) => return Ok(Arc::default()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Arc::default()),
            Err(error) => return Err(error),
        };
        let size = meta.len();
        let modified = meta.modified().ok();
        if let Some(previous) = self
            .transcripts
            .get(&id)
            .filter(|previous| Some(previous.modified) == modified && previous.size == size)
        {
            cache.insert(id, previous.clone());
            return Ok(previous.transcript.clone());
        }
        let started = Instant::now();
        let transcript = Arc::new(read_transcript(File::open(path)?, self.usage_only)?);
        if self.usage_only {
            crate::dlog::kv("agy.usage.read", &[
                ("conversation", &id.to_string()),
                ("bytes", &size.to_string()),
                ("steps", &transcript.usage.len().to_string()),
                ("ms", &started.elapsed().as_millis().to_string()),
            ]);
        }
        if let Some(modified) = modified {
            cache.insert(
                id,
                CachedTranscript {
                    modified,
                    size,
                    transcript: transcript.clone(),
                },
            );
        }
        Ok(transcript)
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Descriptor {
    conversation_id: String,
    subagent_descriptor: Role,
    state: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Role {
    #[serde(default)]
    type_name: String,
    #[serde(default)]
    role: String,
}

#[derive(Deserialize)]
struct Step {
    step_index: u64,
    #[serde(rename = "type")]
    kind: String,
    created_at: Option<String>,
    content: Option<String>,
    model: Option<String>,
    tool_calls: Option<Vec<ToolCall>>,
}

#[derive(Deserialize)]
struct UsageFields {
    #[serde(rename = "type")]
    kind: String,
    created_at: Option<String>,
    model: Option<String>,
    input_tokens: Option<u64>,
    output_tokens: Option<u64>,
    cache_read_tokens: Option<u64>,
}

#[derive(Deserialize)]
struct ToolCall {
    name: String,
}

fn read_transcript(file: File, usage_only: bool) -> io::Result<Transcript> {
    let mut out = Transcript::default();
    let mut saw_system = false;
    let mut saw_planner = false;
    let mut reader = BufReader::new(file);
    let mut line = Vec::new();
    while reader.read_until(b'\n', &mut line)? != 0 {
        // agy が追記中の行は次の読み込みで拾う。
        if usage_only {
            if let Some(usage) = parse_usage(&line) {
                out.usage.push(usage);
            }
            line.clear();
            continue;
        }
        let parsed = serde_json::from_slice::<Step>(&line);
        line.clear();
        let Ok(step) = parsed else { continue };
        let at = step
            .created_at
            .as_deref()
            .and_then(crate::scan::datetime_ms);
        out.started_at = out.started_at.or(at);
        out.updated_at = out.updated_at.max(at);
        out.steps = out.steps.max(step.step_index.saturating_add(1));
        let content = step.content.as_deref().unwrap_or_default().trim();
        match step.kind.as_str() {
            "SYSTEM_MESSAGE" if !saw_system => {
                out.task = content.to_owned();
                saw_system = true;
            }
            "PLANNER_RESPONSE" => {
                if !saw_planner {
                    out.model = step.model;
                    saw_planner = true;
                }
                if !content.is_empty() {
                    out.items.push(TurnItem::AssistantMessage {
                        text: content.to_owned(),
                    });
                }
                out.items.extend(
                    step.tool_calls
                        .into_iter()
                        .flatten()
                        .map(|call| TurnItem::OtherTool { name: call.name }),
                );
            }
            _ => {}
        }
    }
    Ok(out)
}

fn parse_usage(line: &[u8]) -> Option<UsageStep> {
    let fields: UsageFields = serde_json::from_slice(line).ok()?;
    if fields.kind != "PLANNER_RESPONSE" {
        return None;
    }
    let at_ms = crate::scan::datetime_ms(fields.created_at.as_deref()?)?;
    let tokens = TokenUsage {
        input: fields.input_tokens.unwrap_or_default(),
        cached_input: fields.cache_read_tokens.unwrap_or_default(),
        output: fields.output_tokens.unwrap_or_default(),
        ..TokenUsage::default()
    };
    (tokens != TokenUsage::default()).then_some(UsageStep {
        at_ms,
        model: fields.model.filter(|model| !model.trim().is_empty()),
        tokens,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    const PARENT: &str = "11111111-1111-4111-8111-111111111111";
    const CHILD: &str = "22222222-2222-4222-8222-222222222222";
    const NEW_CHILD: &str = "33333333-3333-4333-8333-333333333333";

    fn descriptor(id: &str, state: &str) -> serde_json::Value {
        serde_json::json!({
            "conversationId": id,
            "subagentDescriptor": {"role": "Auditor", "typeName": "research"},
            "state": state,
            "spawnStepIndex": 12,
            "workspaceUris": ["file:///example"],
        })
    }

    #[cfg(unix)]
    #[test]
    fn reads_linked_descriptor_and_transcript() {
        use std::os::unix::fs::symlink;

        let home = tempfile::tempdir().unwrap();
        let mut reader = Reader::open(home.path(), &Location::Native, PARENT).unwrap();
        let descriptors = reader.brain.join(PARENT).join(".system_generated/subagents");
        let logs = reader.brain.join(CHILD).join(".system_generated/logs");
        let descriptor_path = reader.brain.join("linked-descriptor.json");
        let transcript_path = reader.brain.join("linked-transcript.jsonl");
        fs::create_dir_all(&descriptors).unwrap();
        fs::create_dir_all(&logs).unwrap();
        fs::write(&descriptor_path, descriptor(CHILD, "SUBAGENT_STATE_ALIVE").to_string()).unwrap();
        fs::write(&transcript_path, r#"{"step_index":1,"type":"PLANNER_RESPONSE","model":"linked-model","content":"Done"}"#).unwrap();
        symlink(&descriptor_path, descriptors.join(format!("{CHILD}.json"))).unwrap();
        symlink(&transcript_path, logs.join("transcript.jsonl")).unwrap();

        let children = reader.read().unwrap();
        assert_eq!(children.len(), 1);
        assert_eq!(children[0].id, CHILD);
        assert_eq!(children[0].transcript.model.as_deref(), Some("linked-model"));
        assert_eq!(children[0].transcript.items, [TurnItem::AssistantMessage { text: "Done".into() }]);
    }

    #[test]
    fn reads_and_refreshes_descriptors_and_transcripts() {
        let home = tempfile::tempdir().unwrap();
        let mut reader = Reader::open(home.path(), &Location::Native, PARENT).unwrap();
        assert!(reader.read().unwrap().is_empty());
        let dir = reader
            .brain
            .join(PARENT)
            .join(".system_generated/subagents");
        fs::create_dir_all(&dir).unwrap();
        let child_descriptor = dir.join(format!("{CHILD}.json"));
        fs::write(
            &child_descriptor,
            descriptor(CHILD, "SUBAGENT_STATE_ALIVE").to_string(),
        )
        .unwrap();
        fs::write(
            dir.join(format!("{NEW_CHILD}.json")),
            descriptor(NEW_CHILD, "SUBAGENT_STATE_ALIVE").to_string(),
        )
        .unwrap();
        let path = reader
            .brain
            .join(CHILD)
            .join(".system_generated/logs/transcript.jsonl");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, concat!(
            "{\"step_index\":0,\"type\":\"SYSTEM_MESSAGE\",\"created_at\":\"2026-11-28T00:00:01.234Z\",\"content\":\"  Review the fixtures.\\n\"}\n",
            "{\"step_index\":1,\"type\":\"PLANNER_RESPONSE\",\"created_at\":\"2026-11-28T00:00:02Z\",\"model\":\"example-model\",\"tool_calls\":[{\"name\":\"read_file\",\"args\":{\"path\":\"fixture\"}}]}\n",
            "{\"step_index\":2,\"type\":\"GENERIC\",\"created_at\":\"2026-11-28T00:00:03Z\",\"content\":\"tool output\"}\n",
            "{\"step_index\":3,\"type\":\"SYSTEM_MESSAGE\",\"content\":\"later message\"}\n",
            "{\"step_index\":4,\"type\":\"PLANNER_RESPONSE\",\"created_at\":\"2026-11-28T00:00:04Z\",\"model\":\"other-model\",\"content\":\"  Done.  \"}\n",
            "{\"step_index\":5",
        )).unwrap();

        let children = reader.read().unwrap();
        assert_eq!(children.len(), 2);
        let child = &children[0];
        assert_eq!(child.id, CHILD);
        assert_eq!(child.role, "Auditor");
        assert_eq!(child.type_name, "research");
        let fresh = 1_795_824_004_000 + 60_000;
        assert_eq!(child.status(fresh, true), Status::Running);
        // agy は終わった子も ALIVE のまま残す。親が止まっているか、しばらく動きが無ければ終わったとみなす。
        assert_eq!(child.status(fresh, false), Status::Completed);
        assert_eq!(child.status(1_795_824_004_000 + IDLE_AFTER_MS, true), Status::Completed);
        assert_eq!(child.transcript.model.as_deref(), Some("example-model"));
        assert_eq!(child.transcript.task, "Review the fixtures.");
        assert_eq!(child.transcript.started_at, Some(1_795_824_001_234));
        assert_eq!(child.transcript.updated_at, Some(1_795_824_004_000));
        assert_eq!(child.transcript.steps, 5);
        assert_eq!(
            child.transcript.items,
            [
                TurnItem::OtherTool {
                    name: "read_file".into()
                },
                TurnItem::AssistantMessage {
                    text: "Done.".into()
                },
            ]
        );
        assert_eq!(*children[1].transcript, Transcript::default());
        assert!(Arc::ptr_eq(
            &child.transcript,
            &reader.read().unwrap()[0].transcript
        ));

        fs::write(
            child_descriptor,
            descriptor(CHILD, "SUBAGENT_STATE_DEAD").to_string(),
        )
        .unwrap();
        writeln!(
            fs::OpenOptions::new().append(true).open(path).unwrap(),
            r#", "type":"PLANNER_RESPONSE","content":"Follow-up"}}"#
        )
        .unwrap();
        let updated = reader.read().unwrap();
        assert_eq!(updated[0].status(fresh, true), Status::Completed);
        assert_eq!(updated[0].transcript.steps, 6);
        assert_eq!(
            updated[0].transcript.items.last(),
            Some(&TurnItem::AssistantMessage {
                text: "Follow-up".into()
            })
        );
    }

    #[test]
    fn ignores_malformed_descriptors_and_paths_outside_the_parent() {
        let home = tempfile::tempdir().unwrap();
        assert!(Reader::open(home.path(), &Location::Native, "../other").is_err());
        let mut reader = Reader::open(home.path(), &Location::Native, PARENT).unwrap();
        let dir = reader
            .brain
            .join(PARENT)
            .join(".system_generated/subagents");
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join(format!("{CHILD}.json")),
            descriptor("../../../outside", "SUBAGENT_STATE_ALIVE").to_string(),
        )
        .unwrap();
        fs::write(dir.join(format!("{NEW_CHILD}.json")), "{").unwrap();
        let other = reader
            .brain
            .join(NEW_CHILD)
            .join(".system_generated/subagents");
        fs::create_dir_all(&other).unwrap();
        fs::write(
            other.join(format!("{CHILD}.json")),
            descriptor(CHILD, "SUBAGENT_STATE_ALIVE").to_string(),
        )
        .unwrap();
        assert!(reader.read().unwrap().is_empty());
    }
}
