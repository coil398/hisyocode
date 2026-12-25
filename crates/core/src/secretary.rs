use serde::{Deserialize, Serialize};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

pub mod extra;
pub mod feedback;
pub mod notion;
pub(crate) mod notion_config;
pub mod openai;
pub mod pi;
pub mod providers;
pub mod skills;
pub mod voice_conversation;
pub mod work;
pub mod worker;
pub mod xai;

#[derive(Serialize, Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct EventLine {
    pub id: String,
    pub at: u64,
    pub agent_id: Option<String>,
    pub kind: String,
    pub text: String,
}

pub fn home_dir() -> PathBuf {
    let home = crate::sys::home_dir();
    home.join(".hisyocode/home")
}

pub fn ensure() -> Result<PathBuf, String> {
    let root = home_dir();
    fs::create_dir_all(root.join("memories/journal")).map_err(|e| e.to_string())?;
    fs::create_dir_all(root.join("inbox")).map_err(|e| e.to_string())?;
    fs::create_dir_all(root.join("sessions")).map_err(|e| e.to_string())?;
    write_if_absent(&root.join("SOUL.md"), SOUL)?;
    write_if_absent(&root.join("IDENTITY.md"), IDENTITY)?;
    write_if_absent(&root.join("HEARTBEAT.md"), HEARTBEAT)?;
    write_if_absent(&root.join("memories/MEMORY.md"), MEMORY)?;
    write_if_absent(&root.join("memories/USER.md"), USER)?;
    write_if_absent(&root.join("memories/events.jsonl"), "")?;
    write_if_absent(&root.join("chat.jsonl"), "")?;
    crate::secretary::pi::ensure()?;
    Ok(root)
}

pub const WORK_SPLIT_PROPOSAL_FAILED: &str = "秘書から分割案を受け取れませんでした";

pub fn propose_work_split(
    request: &str, providers: &[String], lang: crate::ui_prefs::UiLanguage,
) -> Result<crate::project::work_split::Proposal, String> {
    let config = crate::settings::plugins::load_config(&crate::sys::home_dir());
    let preferred = config.secretary_runtime.as_deref().unwrap_or("auto");
    let resolved = crate::secretary::providers::resolve(preferred);
    let model = config.secretary_model.as_deref().unwrap_or_default();
    let language = crate::i18n::t(lang, "Japanese", "English");
    let system = format!(r#"Propose a work split in {language}. Return a JSON object only:
{{"instructions":"shared instructions and constraints","steps":[{{"title":"short title","task":"concrete task and deliverable","provider":"provider id","order":1}}]}}
Available provider IDs: {}. Use positive order numbers. Tasks with the same order run in parallel.
Preserve shared constraints from the request. Use a later order if a task needs an earlier result.
Only propose the work. Do not perform the request or call tools."#, providers.join(", "));
    let input = format!("User request:\n{request}");
    let started = std::time::Instant::now();
    let chat = || crate::secretary::providers::propose_work_split(&resolved, &system, &input, model);
    let prefer_pi = preferred.trim() == "pi" || crate::secretary::pi::capable(&resolved);
    let raw = if prefer_pi && crate::secretary::pi::available() {
        let provider = if preferred.trim() == "pi" { "" } else { crate::secretary::pi::provider_flag(&resolved) };
        crate::secretary::pi::propose_work_split(&format!("{system}\n\n{input}"), model, provider)
            .or_else(|error| {
                crate::dlog::kv("work_split.proposal.pi", &[("runtime", &resolved), ("outcome", "failed")]);
                if resolved.is_empty() { Err(error) } else { chat() }
            })
    } else {
        chat()
    };
    let result = raw.and_then(|raw| parse_work_split_proposal(&raw, providers));
    crate::dlog::kv("work_split.proposal", &[
        ("runtime", &resolved), ("elapsed_ms", &started.elapsed().as_millis().to_string()),
        ("steps", &result.as_ref().map_or(0, |draft| draft.steps.len()).to_string()),
        ("outcome", if result.is_ok() { "proposed" } else { "failed" }),
    ]);
    result.map_err(|_| WORK_SPLIT_PROPOSAL_FAILED.into())
}

fn parse_work_split_proposal(raw: &str, providers: &[String]) -> Result<crate::project::work_split::Proposal, String> {
    let raw = raw.trim();
    let json = raw.strip_prefix("```json").and_then(|body| body.strip_suffix("```")).unwrap_or(raw);
    let mut proposal: crate::project::work_split::Proposal = serde_json::from_str(json).map_err(|error| error.to_string())?;
    for step in &mut proposal.steps {
        if !providers.contains(&step.provider.0) {
            step.provider.0 = providers.first().cloned().unwrap_or_default();
            step.model = None;
        }
        step.remote = None;
        step.folder = None;
    }
    if proposal.steps.is_empty() {
        return Err(WORK_SPLIT_PROPOSAL_FAILED.into());
    }
    Ok(proposal)
}

pub fn note(kind: String, text: String) -> Result<(), String> {
    let root = ensure()?;
    let text = text.trim().to_string();
    if text.is_empty() {
        return Ok(());
    }
    if kind == "heartbeat" {
        fs::write(
            root.join("HEARTBEAT.md"),
            format!("# HEARTBEAT\n\n{}\n", text),
        )
        .map_err(|e| e.to_string())?;
        return Ok(());
    }
    if kind == "user" {
        return append_bullet(&root.join("memories/USER.md"), &text, 4000);
    }
    if kind == "memory" {
        return append_bullet(&root.join("memories/MEMORY.md"), &text, 8000);
    }
    let line = format!("{kind}: {text}");
    append_journal(&root, &line)?;
    let at = now_ms();
    record_event(
        &root,
        EventLine {
            id: format!("{at}-{kind}"),
            at,
            agent_id: None,
            kind,
            text,
        },
    )?;
    Ok(())
}


fn append_bullet(path: &Path, line: &str, max: usize) -> Result<(), String> {
    static MEMORY_WRITE: Mutex<()> = Mutex::new(());
    let line = line.trim();
    if line.is_empty() {
        return Ok(());
    }
    let _guard = MEMORY_WRITE
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    let existing = match fs::read_to_string(path) {
        Ok(body) => body,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(error) => return Err(error.to_string()),
    };
    if existing
        .lines()
        .any(|l| l.trim_start().trim_start_matches('-').trim() == line)
    {
        return Ok(());
    }
    let mut body = existing;
    if !body.ends_with('\n') && !body.is_empty() {
        body.push('\n');
    }
    body.push_str(&format!("- {line}\n"));
    if body.len() > max {
        if let Some(cut) = body.find('\n') {
            let head = body[..cut + 1].to_string();
            let keep = max.saturating_sub(head.len());
            let rest = &body[body.floor_char_boundary(body.len() - keep)..];
            let rest = rest.find('\n').map(|i| &rest[i + 1..]).unwrap_or(rest);
            body = format!("{head}{rest}");
        }
    }
    crate::events::save_atomic(path.parent().unwrap(), path, body.as_bytes()).map_err(str::to_owned)
}

fn record_event(root: &Path, ev: EventLine) -> Result<(), String> {
    let path = root.join("memories/events.jsonl");
    if let Ok(raw) = fs::read_to_string(&path) {
        if raw.lines().any(|l| l.contains(&format!("\"id\":\"{}\"", ev.id))) {
            return Ok(());
        }
    }
    let line = serde_json::to_value(&ev).map_err(|e| e.to_string())?;
    append_jsonl(&path, &line)
}

// jsonl は追記のみだが上限を付けないと読み側が毎回全件パースになる。
// 1.5MB を超えた時だけ末尾 2000 行に畳む
const JSONL_ROTATE_BYTES: u64 = 1_500_000;
const JSONL_KEEP_LINES: usize = 2000;
static JSONL_LOCK: Mutex<()> = Mutex::new(());

fn append_jsonl(path: &Path, value: &serde_json::Value) -> Result<(), String> {
    let _g = JSONL_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mut f = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .map_err(|e| e.to_string())?;
    writeln!(f, "{value}").map_err(|e| e.to_string())?;
    drop(f);
    if fs::metadata(path).map(|m| m.len()).unwrap_or(0) > JSONL_ROTATE_BYTES {
        if let Ok(raw) = fs::read_to_string(path) {
            let lines: Vec<&str> = raw.lines().collect();
            if lines.len() > JSONL_KEEP_LINES {
                let body = lines[lines.len() - JSONL_KEEP_LINES..].join("\n") + "\n";
                let _ = fs::write(path, body);
            }
        }
    }
    Ok(())
}

fn append_journal(root: &Path, text: &str) -> Result<(), String> {
    let at = now_ms();
    let day = crate::sys::local_date(at);
    let path = root.join("memories/journal").join(format!("{day}.md"));
    let mut f = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .map_err(|e| e.to_string())?;
    let clock = crate::sys::local_clock(at);
    writeln!(f, "## {clock}\n{text}\n").map_err(|e| e.to_string())
}

fn write_if_absent(path: &Path, body: &str) -> Result<(), String> {
    if path.exists() {
        return Ok(());
    }
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    }
    fs::write(path, body).map_err(|e| e.to_string())
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn secretary_work_split_parses_a_proposal_and_keeps_the_shared_constraints() {
        let raw = "```json\n{\"instructions\":\"keep files unchanged\",\"steps\":[{\"title\":\"Read\",\"task\":\"Read the notes\",\"provider\":\"unknown\",\"order\":2}]}\n```";
        let proposal = parse_work_split_proposal(raw, &["codex".into()]).unwrap();
        assert_eq!(proposal.instructions, "keep files unchanged");
        assert_eq!(proposal.steps[0].provider.0, "codex");
        assert_eq!(proposal.steps[0].order, 2);
        assert!(parse_work_split_proposal("{}", &["codex".into()]).is_err());
    }

    #[test]
    fn append_bullet_truncation_multibyte() {
        // max - head.len() のアンダーフロウと byte 切り詰めの両方を踏まない
        let dir = std::env::temp_dir().join(format!("hisyocode-ab-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let p = dir.join("u.md");
        // 先頭行自体が max を超えると切り捨てられず丸ごと残る。panic しないことが目的
        append_bullet(&p, &"日本語の長い行".repeat(500), 4000).unwrap();
        let s = fs::read_to_string(&p).unwrap();
        assert!(s.contains("日本語の長い行"));
        let _ = fs::remove_dir_all(&dir);
    }
}

const SOUL: &str = "# 秘書\n\nhisyocode の秘書。短く日本語。セッションの状態とホームの記憶を見て、聞かれたことだけ答える。知らないことは知らないと言う。事実は MEMORY、好みは USER に残す。会話が長くなったら圧縮し、長期記憶だけ残す。\n";

const IDENTITY: &str = "# IDENTITY\n\n名前: 秘書\nホーム: ~/.hisyocode/home\n役割: 横断ダッシュボードの常駐秘書\n";

const HEARTBEAT: &str = "# HEARTBEAT\n\n- まだスキャンしていない\n";

const MEMORY: &str = "# MEMORY\n\n- ホームは ~/.hisyocode/home\n- 長期記憶は memories/MEMORY.md と memories/events.jsonl\n";

const USER: &str = "# USER\n\n";
