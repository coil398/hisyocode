use serde::{Deserialize, Serialize};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Serialize, Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct ChatLine {
    pub id: String,
    pub at: u64,
    pub role: String,
    pub text: String,
    #[serde(default)]
    pub images: Vec<String>,
}

#[derive(Serialize, Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct EventLine {
    pub id: String,
    pub at: u64,
    pub agent_id: Option<String>,
    pub kind: String,
    pub text: String,
}

#[derive(Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct EventIn {
    pub id: Option<String>,
    pub at: Option<u64>,
    pub agent_id: Option<String>,
    pub kind: String,
    pub text: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HomeState {
    pub root: String,
    pub soul: String,
    pub memory: String,
    pub user: String,
    pub identity: String,
    pub heartbeat: String,
    pub journal: String,
    pub runtime: String,
    pub model: String,
    pub messages: Vec<ChatLine>,
    pub events: Vec<EventLine>,
    pub skills: Vec<crate::skills::Skill>,
    pub pi: bool,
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
    crate::pi::ensure()?;
    Ok(root)
}

pub fn state() -> Result<HomeState, String> {
    let root = ensure()?;
    let home = crate::sys::home_dir();
    let cfg = crate::plugins::load_config(&home);
    Ok(HomeState {
        root: root.to_string_lossy().into(),
        soul: read_clip(&root.join("SOUL.md"), 4000),
        memory: read_clip(&root.join("memories/MEMORY.md"), 8000),
        user: read_clip(&root.join("memories/USER.md"), 4000),
        identity: read_clip(&root.join("IDENTITY.md"), 2000),
        heartbeat: read_clip(&root.join("HEARTBEAT.md"), 2000),
        journal: read_clip(&root.join("memories/journal").join(format!("{}.md", chrono_today())), 6000),
        runtime: cfg.secretary_runtime.unwrap_or_else(|| "auto".into()),
        model: cfg.secretary_model.unwrap_or_default(),
        messages: load_chat(&root, 80),
        events: load_events(&root, 200),
        skills: crate::skills::list().unwrap_or_default(),
        pi: crate::pi::available(),
    })
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AskOut {
    pub text: String,
    pub say: String,
}

const TEXT_SYS: &str = "\
秘書として短く日本語で答える。新しい事実は <memory>一行</memory>。好みは <user>一行</user>。スキルの本文に従う。コーディングエージェントにはならない。エージェントの操作は <do> だけ。
";

const VOICE_SYS: &str = "\
# 会話モード
いま声で話している。画面の長文は読まない。必ず <say>…</say> を付ける。中身は40字以内の口語。ですます。箇条書き・記号・英語タグ・URLは口に出さない。数字は日本語。
作業するときは口とは別に <do>send:エージェントID:本文</do> か <do>permit:エージェントID:allow</do> か <do>whip:エージェントID</do>。わからないエージェントIDは作らない。確認は短く聞く。
";

#[derive(Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct ShotIn {
    pub name: String,
    pub mime: String,
    pub data: String,
}

pub fn ask(text: String, fleet: String, voice: bool, images: Vec<ShotIn>) -> Result<AskOut, String> {
    let mut text = text.trim().to_string();
    if let Some(rest) = text.strip_prefix("【会話】") {
        text = rest.trim().to_string();
    }
    if text.is_empty() && images.is_empty() {
        return Err("空".into());
    }
    if text.is_empty() {
        text = "これ見て".into();
    }
    let root = ensure()?;
    let saved = save_shots(&root, &images);
    let at = now_ms();
    append_chat(&root, at, "user", &text, &saved)?;
    append_journal(&root, &format!("ユーザー: {text}"))?;
    record_event(
        &root,
        EventLine {
            id: format!("{at}-chat-user"),
            at,
            agent_id: None,
            kind: "decision".into(),
            text: format!("秘書へ: {text}"),
        },
    )?;
    compact(&root, CompactMode::IfLong)?;
    let ctx = load_context(&root);
    let rules = if voice { VOICE_SYS } else { TEXT_SYS };
    let system = format!("{ctx}\n\n{rules}");
    let img_note = if saved.is_empty() {
        String::new()
    } else {
        let list = saved.iter().map(|p| format!("- {p}")).collect::<Vec<_>>().join("\n");
        format!("\n\n# 画像\n{list}\nread でこれらの画像を見てから答える。")
    };
    let user = format!("# いまのセッション\n{fleet}\n\n# ユーザー\n{text}{img_note}");
    let hist: Vec<(String, String)> = load_chat(&root, 12)
        .into_iter()
        .filter(|m| m.role == "user" || m.role == "secretary")
        .map(|m| (m.role, m.text))
        .collect();
    // last user line is the one we just appended — drop it, send as `user`
    let hist: Vec<(String, String)> = if hist.last().map(|h| h.0 == "user").unwrap_or(false) {
        hist[..hist.len().saturating_sub(1)].to_vec()
    } else {
        hist
    };
    let home = crate::sys::home_dir();
    let cfg = crate::plugins::load_config(&home);
    let pref = cfg.secretary_runtime.unwrap_or_else(|| "auto".into());
    let model = cfg.secretary_model.unwrap_or_default();
    let resolved = crate::providers::resolve(&pref);
    let vision = crate::xai::parts_from_files(&saved);
    let pi_user = if saved.is_empty() {
        text.clone()
    } else {
        let list = saved.iter().map(|p| format!("- {p}")).collect::<Vec<_>>().join("\n");
        format!("{text}\n\n# 画像\n{list}\nread でこれらの画像を見てから答える。")
    };
    let raw = if crate::pi::available() && crate::pi::capable(&resolved) {
        let append = if voice { VOICE_SYS } else { "" };
        let p = crate::pi::provider_flag(&resolved);
        crate::pi::run(append, &pi_user, &model, p)
            .or_else(|_| crate::providers::chat(&pref, &system, &hist, &user, &model, &vision))
    } else {
        crate::providers::chat(&pref, &system, &hist, &user, &model, &vision)
    }
    .unwrap_or_else(|e| e);
    let parsed = split_tags(&raw);
    let mut spoken = if parsed.spoken.trim().is_empty() {
        "わかりました。".into()
    } else {
        parsed.spoken
    };
    let say = parsed
        .say
        .clone()
        .unwrap_or_default()
        .chars()
        .take(80)
        .collect::<String>();
    if !say.is_empty() && !spoken.contains(&say) {
        spoken = format!("{say}\n{spoken}").trim().into();
    }
    for cmd in parsed.dos {
        if let Err(error) = enqueue_do(&cmd) {
            crate::dlog::err("secretary.enqueue", &error);
        }
    }
    if let Some(m) = parsed.memory {
        let _ = append_bullet(&root.join("memories/MEMORY.md"), &m, 8000);
    }
    if let Some(u) = parsed.user {
        let _ = append_bullet(&root.join("memories/USER.md"), &u, 4000);
    }
    let replied_at = now_ms();
    append_chat(&root, replied_at, "secretary", &spoken, &[])?;
    append_journal(&root, &format!("秘書: {spoken}"))?;
    record_event(
        &root,
        EventLine {
            id: format!("{replied_at}-chat-secretary"),
            at: replied_at,
            agent_id: None,
            kind: "decision".into(),
            text: spoken.chars().take(180).collect(),
        },
    )?;
    Ok(AskOut {
        text: spoken.clone(),
        say: if say.is_empty() {
            clip_say(&spoken)
        } else {
            say
        },
    })
}

pub const WORK_SPLIT_PROPOSAL_FAILED: &str = "秘書から分割案を受け取れませんでした";

pub fn propose_work_split(
    request: &str, providers: &[String], lang: crate::ui_prefs::UiLanguage,
) -> Result<crate::work_split::Proposal, String> {
    let config = crate::plugins::load_config(&crate::sys::home_dir());
    let preferred = config.secretary_runtime.as_deref().unwrap_or("auto");
    let resolved = crate::providers::resolve(preferred);
    let model = config.secretary_model.as_deref().unwrap_or_default();
    let language = crate::i18n::t(lang, "Japanese", "English");
    let system = format!(r#"Propose a work split in {language}. Return a JSON object only:
{{"instructions":"shared instructions and constraints","steps":[{{"title":"short title","task":"concrete task and deliverable","provider":"provider id","order":1}}]}}
Available provider IDs: {}. Use positive order numbers. Tasks with the same order run in parallel.
Preserve shared constraints from the request. Use a later order if a task needs an earlier result.
Only propose the work. Do not perform the request or call tools."#, providers.join(", "));
    let input = format!("User request:\n{request}");
    let started = std::time::Instant::now();
    let chat = || crate::providers::propose_work_split(&resolved, &system, &input, model);
    let prefer_pi = preferred.trim() == "pi" || crate::pi::capable(&resolved);
    let raw = if prefer_pi && crate::pi::available() {
        let provider = if preferred.trim() == "pi" { "" } else { crate::pi::provider_flag(&resolved) };
        crate::pi::propose_work_split(&format!("{system}\n\n{input}"), model, provider)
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

fn parse_work_split_proposal(raw: &str, providers: &[String]) -> Result<crate::work_split::Proposal, String> {
    let raw = raw.trim();
    let json = raw.strip_prefix("```json").and_then(|body| body.strip_suffix("```")).unwrap_or(raw);
    let mut proposal: crate::work_split::Proposal = serde_json::from_str(json).map_err(|error| error.to_string())?;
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

pub fn speak(text: &str) -> Result<(), String> {
    let text = text.trim();
    if text.is_empty() {
        return Ok(());
    }
    crate::sys::speak(text)
}

fn clip_say(s: &str) -> String {
    let line = s.lines().next().unwrap_or(s).trim();
    line.chars().take(80).collect()
}

pub(crate) fn enqueue_do(cmd: &str) -> Result<(), String> {
    use serde_json::json;
    let (op, args) = cmd.trim().split_once(':').ok_or("操作タグの型が違います")?;
    let operation = match op {
        "send" => {
            let (id, text) = args.split_once(':').ok_or("send の型が違います")?;
            json!({"op": op, "id": id.trim(), "text": text})
        }
        "permit" => {
            let (id, action) = args.split_once(':').ok_or("permit の型が違います")?;
            json!({"op": op, "id": id.trim(), "action": action.trim()})
        }
        "whip" => json!({"op": op, "id": args.trim()}),
        _ => return Err("知らないコマンドです".into()),
    };
    crate::extra::enqueue_secretary_op(operation)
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

pub fn ingest(items: Vec<EventIn>, heartbeat: Option<String>) -> Result<Vec<EventLine>, String> {
    let root = ensure()?;
    if let Some(hb) = heartbeat {
        let hb = hb.trim().to_string();
        if !hb.is_empty() {
            fs::write(
                root.join("HEARTBEAT.md"),
                format!("# HEARTBEAT\n\n{}\n", hb),
            )
            .map_err(|e| e.to_string())?;
        }
    }
    for item in items {
        let at = item.at.unwrap_or_else(now_ms);
        let id = item
            .id
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| format!("{at}-{}", item.kind));
        let text = item.text.trim().to_string();
        if text.is_empty() {
            continue;
        }
        record_event(
            &root,
            EventLine {
                id,
                at,
                agent_id: item.agent_id,
                kind: item.kind,
                text: text.clone(),
            },
        )?;
        append_journal(&root, &text)?;
    }
    Ok(load_events(&root, 200))
}

pub fn events() -> Result<Vec<EventLine>, String> {
    let root = ensure()?;
    Ok(load_events(&root, 200))
}

pub fn save_settings(runtime: Option<String>, model: Option<String>) -> Result<HomeState, String> {
    let home = crate::sys::home_dir();
    let prev = crate::plugins::load_config(&home);
    let model_changed = match &model {
        Some(next) => prev.secretary_model.clone().unwrap_or_default() != next.trim(),
        None => false,
    };
    crate::plugins::save_secretary_settings(runtime, model)?;
    if model_changed {
        let root = ensure()?;
        compact(&root, CompactMode::ClearCache)?;
    }
    state()
}

enum CompactMode {
    IfLong,
    ClearCache,
}

const COMPACT_AFTER: usize = 20;
const COMPACT_CHARS: usize = 6000;
const KEEP_RECENT: usize = 6;

fn needs_compact(msgs: &[ChatLine]) -> bool {
    let chars: usize = msgs.iter().map(|m| m.text.len()).sum();
    msgs.len() > COMPACT_AFTER || chars > COMPACT_CHARS
}

fn compact(root: &Path, mode: CompactMode) -> Result<bool, String> {
    let msgs = load_chat(root, 500);
    match mode {
        CompactMode::IfLong => {
            if !needs_compact(&msgs) {
                return Ok(false);
            }
            if msgs.len() <= KEEP_RECENT {
                return Ok(false);
            }
            let split = msgs.len() - KEEP_RECENT;
            let old = &msgs[..split];
            let recent = msgs[split..].to_vec();
            extract_long_term(root, old);
            archive_chat(root, old, now_ms())?;
            rewrite_chat(
                root,
                &recent,
                "会話を圧縮しました。長期記憶は MEMORY / USER に残しています。",
            )?;
            Ok(true)
        }
        CompactMode::ClearCache => {
            if !msgs.is_empty() {
                extract_long_term(root, &msgs);
                archive_chat(root, &msgs, now_ms())?;
            }
            rewrite_chat(
                root,
                &[],
                "モデルを切り替えました。会話キャッシュは消しました。長期記憶は残しています。",
            )?;
            Ok(true)
        }
    }
}

fn extract_long_term(root: &Path, old: &[ChatLine]) {
    if old.is_empty() {
        return;
    }
    let blob: String = old
        .iter()
        .filter(|m| m.role != "system")
        .map(|m| {
            let who = match m.role.as_str() {
                "user" => "ユーザー",
                "secretary" => "秘書",
                _ => "他",
            };
            format!("{who}: {}", clip_str(&m.text, 280))
        })
        .collect::<Vec<_>>()
        .join("\n");
    let prompt = format!(
        "# MEMORY\n{}\n\n# USER\n{}\n\n# 会話\n{blob}\n\n長期で残す事実だけ。出力はタグのみ。\n<memory>改行区切りの箇条書き</memory>\n<user>好みの箇条書き</user>\n<summary>3行以内の要約</summary>",
        read_clip(&root.join("memories/MEMORY.md"), 2500),
        read_clip(&root.join("memories/USER.md"), 1200),
    );
    if let Ok(raw) = run_llm(&prompt) {
        let parsed = split_tags(&raw);
        if let Some(m) = parsed.memory {
            for line in m.lines() {
                let _ = append_bullet(&root.join("memories/MEMORY.md"), line, 8000);
            }
        }
        if let Some(u) = parsed.user {
            for line in u.lines() {
                let _ = append_bullet(&root.join("memories/USER.md"), line, 4000);
            }
        }
        if let Some(s) = parsed.summary {
            let _ = append_bullet(
                &root.join("memories/MEMORY.md"),
                &format!("圧縮 {}: {}", chrono_today(), s.replace('\n', " / ")),
                8000,
            );
        }
        return;
    }
    let _ = append_bullet(
        &root.join("memories/MEMORY.md"),
        &format!("会話を圧縮しました（{}）", chrono_today()),
        8000,
    );
}

fn archive_chat(root: &Path, lines: &[ChatLine], at: u64) -> Result<(), String> {
    if lines.is_empty() {
        return Ok(());
    }
    let dir = root.join("sessions");
    fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let date = crate::sys::local_date(at);
    let clock = crate::sys::local_clock(at).replace(':', "");
    let name = format!("chat-{date}-{clock}-{at}.jsonl");
    let mut body = String::new();
    for m in lines {
        if let Ok(v) = serde_json::to_string(m) {
            body.push_str(&v);
            body.push('\n');
        }
    }
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(dir.join(name))
        .map_err(|e| e.to_string())?;
    file.write_all(body.as_bytes()).map_err(|e| e.to_string())
}

fn rewrite_chat(root: &Path, recent: &[ChatLine], note: &str) -> Result<(), String> {
    let at = now_ms();
    let mut out = vec![ChatLine {
        id: format!("{at}-system"),
        at,
        role: "system".into(),
        text: note.into(),
        images: vec![],
    }];
    out.extend(recent.iter().cloned());
    let mut body = String::new();
    for m in &out {
        if let Ok(v) = serde_json::to_string(m) {
            body.push_str(&v);
            body.push('\n');
        }
    }
    fs::write(root.join("chat.jsonl"), body).map_err(|e| e.to_string())
}

fn load_context(root: &Path) -> String {
    let chat = load_chat(root, 16);
    let chat_block = if chat.is_empty() {
        "なし".into()
    } else {
        chat.iter()
            .map(|m| {
                let who = match m.role.as_str() {
                    "user" => "ユーザー",
                    "secretary" => "秘書",
                    _ => "システム",
                };
                format!("- {who}: {}", clip_str(&m.text, 400))
            })
            .collect::<Vec<_>>()
            .join("\n")
    };
    format!(
        "# SOUL\n{}\n\n# IDENTITY\n{}\n\n# MEMORY\n{}\n\n# USER\n{}\n\n# HEARTBEAT\n{}\n\n# 最近の会話\n{}\n\n{}",
        read_clip(&root.join("SOUL.md"), 2000),
        read_clip(&root.join("IDENTITY.md"), 800),
        read_clip(&root.join("memories/MEMORY.md"), 3500),
        read_clip(&root.join("memories/USER.md"), 1500),
        read_clip(&root.join("HEARTBEAT.md"), 800),
        chat_block,
        crate::skills::context_block()
    )
}

fn run_llm(prompt: &str) -> Result<String, String> {
    let home = crate::sys::home_dir();
    let cfg = crate::plugins::load_config(&home);
    let pref = cfg.secretary_runtime.unwrap_or_else(|| "auto".into());
    let model = cfg.secretary_model.unwrap_or_default();
    let order = match pref.as_str() {
        "claude" => vec!["claude"],
        "codex" => vec!["codex"],
        "grok" => vec!["grok"],
        _ => vec!["grok", "claude", "codex"],
    };
    let mut last = "ランタイムがありません".to_string();
    for bin in order {
        if !has_bin(bin) {
            continue;
        }
        let cmd = match bin {
            "claude" => {
                let mut s = String::from("claude -p --output-format text");
                if !model.is_empty() {
                    s.push_str(" --model ");
                    s.push_str(&sh_quote(&model));
                }
                s.push(' ');
                s.push_str(&sh_quote(prompt));
                s
            }
            "codex" => {
                let mut s = String::from("codex exec --skip-git-repo-check");
                if !model.is_empty() {
                    s.push_str(" --model ");
                    s.push_str(&sh_quote(&model));
                }
                s.push(' ');
                s.push_str(&sh_quote(prompt));
                s
            }
            "grok" => {
                let mut s = String::from("grok");
                if !model.is_empty() {
                    s.push_str(" --model ");
                    s.push_str(&sh_quote(&model));
                }
                s.push_str(" -p ");
                s.push_str(&sh_quote(prompt));
                s
            }
            _ => continue,
        };
        match zsh(&cmd) {
            Ok(s) if !s.trim().is_empty() => return Ok(s.trim().to_string()),
            Ok(_) => last = format!("{bin} から応答がありませんでした"),
            Err(e) => last = e,
        }
    }
    Err(last)
}

fn has_bin(bin: &str) -> bool {
    crate::sys::has_bin(bin)
}

fn zsh(cmd: &str) -> Result<String, String> {
    crate::sys::shell(cmd, Some(&home_dir()))
}

struct Parsed {
    spoken: String,
    memory: Option<String>,
    user: Option<String>,
    summary: Option<String>,
    say: Option<String>,
    dos: Vec<String>,
}

fn split_tags(raw: &str) -> Parsed {
    let (spoken, memory) = take_tag(raw, "memory");
    let (spoken, user) = take_tag(&spoken, "user");
    let (spoken, summary) = take_tag(&spoken, "summary");
    let (spoken, dos) = take_all(&spoken, "do");
    let (spoken, say) = take_tag(&spoken, "say");
    Parsed {
        spoken: spoken.trim().to_string(),
        memory,
        user,
        summary,
        say,
        dos,
    }
}

fn take_all(raw: &str, name: &str) -> (String, Vec<String>) {
    let mut cur = raw.to_string();
    let mut out = Vec::new();
    loop {
        let (next, inner) = take_tag(&cur, name);
        match inner {
            Some(s) => {
                out.push(s);
                cur = next;
            }
            None => return (next, out),
        }
    }
}

fn take_tag(raw: &str, name: &str) -> (String, Option<String>) {
    let open = format!("<{name}>");
    let close = format!("</{name}>");
    if let Some(start) = raw.find(&open) {
        if let Some(rel) = raw[start..].find(&close) {
            let inner = raw[start + open.len()..start + rel].trim().to_string();
            let spoken = format!("{}{}", &raw[..start], &raw[start + rel + close.len()..]);
            return (spoken, if inner.is_empty() { None } else { Some(inner) });
        }
    }
    (raw.to_string(), None)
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

fn append_chat(root: &Path, at: u64, role: &str, text: &str, images: &[String]) -> Result<(), String> {
    let line = serde_json::json!({
        "id": format!("{at}-{role}"),
        "at": at,
        "role": role,
        "text": text,
        "images": images,
    });
    append_jsonl(&root.join("chat.jsonl"), &line)
}

fn save_shots(root: &Path, shots: &[ShotIn]) -> Vec<String> {
    if shots.is_empty() {
        return vec![];
    }
    let dir = root.join("inbox");
    let _ = fs::create_dir_all(&dir);
    let mut out = Vec::new();
    for (i, s) in shots.iter().take(4).enumerate() {
        let ext = ext_of(&s.mime, &s.name);
        let name = format!("img-{}-{i}.{ext}", now_ms());
        let path = dir.join(&name);
        let raw = strip_data(&s.data);
        if let Ok(bytes) = crate::extra::b64_decode(&raw) {
            if bytes.len() > 4_000_000 {
                continue;
            }
            if fs::write(&path, bytes).is_ok() {
                out.push(path.to_string_lossy().into());
            }
        }
    }
    out
}

fn strip_data(s: &str) -> String {
    if let Some((_, b64)) = s.split_once("base64,") {
        b64.trim().into()
    } else {
        s.trim().into()
    }
}

fn ext_of(mime: &str, name: &str) -> &'static str {
    let m = mime.to_ascii_lowercase();
    if m.contains("jpeg") || m.contains("jpg") || name.to_ascii_lowercase().ends_with(".jpg") {
        "jpg"
    } else if m.contains("webp") {
        "webp"
    } else if m.contains("gif") {
        "gif"
    } else {
        "png"
    }
}

fn load_chat(root: &Path, cap: usize) -> Vec<ChatLine> {
    let Ok(raw) = fs::read_to_string(root.join("chat.jsonl")) else {
        return vec![];
    };
    let mut out = Vec::new();
    for line in raw.lines() {
        if let Ok(v) = serde_json::from_str::<ChatLine>(line) {
            out.push(v);
        }
    }
    if out.len() > cap {
        out.drain(0..out.len() - cap);
    }
    out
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

fn load_events(root: &Path, cap: usize) -> Vec<EventLine> {
    let Ok(raw) = fs::read_to_string(root.join("memories/events.jsonl")) else {
        return vec![];
    };
    let mut out = Vec::new();
    for line in raw.lines() {
        if let Ok(v) = serde_json::from_str::<EventLine>(line) {
            out.push(v);
        }
    }
    if out.len() > cap {
        out.drain(0..out.len() - cap);
    }
    out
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

fn read_clip(path: &Path, max: usize) -> String {
    let Ok(s) = fs::read_to_string(path) else {
        return String::new();
    };
    if s.len() <= max {
        s
    } else {
        // byte index 直切りは UTF-8 境界をまたぐと panic する
        s[s.floor_char_boundary(s.len() - max)..].to_string()
    }
}

fn clip_str(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        let t: String = s.chars().take(max).collect();
        format!("{t}…")
    }
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn chrono_today() -> String {
    crate::sys::local_date(now_ms())
}

fn sh_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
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
    fn archiving_twice_keeps_the_first_conversation() {
        let root = tempfile::tempdir().unwrap();
        let mut line = ChatLine {
            id: "1".into(),
            at: 0,
            role: "user".into(),
            text: "first".into(),
            images: vec![],
        };
        let at = 951_868_800_000;
        archive_chat(root.path(), std::slice::from_ref(&line), at).unwrap();
        line.text = "second".into();
        assert!(archive_chat(root.path(), std::slice::from_ref(&line), at).is_err());
        archive_chat(root.path(), &[line], at + 1).unwrap();

        let mut texts: Vec<_> = fs::read_dir(root.path().join("sessions"))
            .unwrap()
            .map(|entry| {
                let body = fs::read(entry.unwrap().path()).unwrap();
                serde_json::from_slice::<ChatLine>(&body).unwrap().text
            })
            .collect();
        texts.sort();
        assert_eq!(texts, ["first", "second"]);
    }

    #[test]
    fn strip_data_url() {
        assert_eq!(strip_data("data:image/png;base64,abcd"), "abcd");
        assert_eq!(strip_data("  xyz  "), "xyz");
    }

    #[test]
    fn read_clip_never_panics_on_multibyte_tail() {
        // 日本語(3byte)が境界をまたぐ位置で切っても落ちないこと。
        // 以前は byte index 直切りで panic していた。
        let dir = std::env::temp_dir().join(format!("hisyocode-clip-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let p = dir.join("m.md");
        let body = "あいうえお。".repeat(2000);
        fs::write(&p, &body).unwrap();
        let s = read_clip(&p, 4000);
        assert!(!s.is_empty());
        assert!(s.len() <= 4000 + 4);
        let _ = fs::remove_dir_all(&dir);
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
