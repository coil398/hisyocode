use serde::Serialize;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const DEFAULT_POLL: u64 = 60_000;
const DEFAULT_UPDATE: u64 = 300_000;
const DEFAULT_WHIP_STALL: u64 = 120_000;
const DEFAULT_WHIP_CHECK: u64 = 30_000;

#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct WhipHit {
    id: String,
    name: String,
    text: String,
}

pub enum WorkerEvent {
    Agents(Vec<crate::scan::Agent>),
    Sends,
    Whip(WhipHit),
    Update(crate::update::UpdateResult),
    Ingest(Vec<crate::scan::Agent>),
    Push {
        kind: String,
        id: String,
        name: String,
        title: String,
        body: String,
    },
}

type Sink = Arc<dyn Fn(WorkerEvent) + Send + Sync>;

pub fn start(sink: std::sync::Arc<dyn Fn(WorkerEvent) + Send + Sync>) {
    let s = sink.clone();
    let _ = std::thread::Builder::new()
        .name("hisyocode-scan".into())
        .spawn(move || scan_loop(s));
    let s = sink.clone();
    let _ = std::thread::Builder::new()
        .name("hisyocode-whip".into())
        .spawn(move || whip_loop(s));
    let s = sink.clone();
    let _ = std::thread::Builder::new()
        .name("hisyocode-git".into())
        .spawn(move || git_loop(s));
    let _ = std::thread::Builder::new()
        .name("hisyocode-widgets".into())
        .spawn(widget_loop);
    let _ = std::thread::Builder::new()
        .name("hisyocode-dispatch".into())
        .spawn(move || dispatch_loop(sink));
}

pub fn start_secretary_queue(supervisor: crate::agent::Supervisor) -> std::io::Result<()> {
    std::thread::Builder::new()
        .name("hisyocode-secretary".into())
        .spawn(move || {
            crate::dlog::kv("secretary.queue.start", &[]);
            loop {
                secretary_queue_tick(&supervisor);
                sleep_ms(2_000);
            }
        })?;
    Ok(())
}

fn secretary_queue_tick(supervisor: &crate::agent::Supervisor) {
    if !crate::extra::get().secretary {
        return;
    }
    if let Err(error) = crate::pi::write_owned_fleet(&supervisor.list()) {
        crate::dlog::err("secretary.fleet", &error);
    }
    let pending = !crate::send::list().is_empty();
    if pending {
        crate::scan::collect();
        crate::send::flush();
    }
    crate::extra::drain_secretary_queue(Some(supervisor));
}

fn scan_loop(sink: Sink) {
    let (tx, rx) = std::sync::mpsc::channel::<()>();
    let _watcher = crate::watch::start_events(tx);
    let mut fp = String::new();
    let mut send_fp = String::new();
    // イベント駆動モードで連続書き込みが続くとスキャンが回り続けるので畳む
    let mut last_event_scan = Instant::now() - Duration::from_secs(60);
    loop {
        let cfg = loop_cfg();
        if cfg.poll_ms == 0 {
            // イベント駆動: ファイル変化でスキャン→emit。無ければ2秒ごとに
            // キューと送信結果だけ見る(ここが flush の唯一の出口)
            if rx.recv_timeout(Duration::from_millis(2_000)).is_ok() {
                let burst = Instant::now();
                while burst.elapsed() < Duration::from_secs(2)
                    && rx.recv_timeout(Duration::from_millis(400)).is_ok()
                {
                }
                // 直前のスキャンからの経過だけ待って必ず一回は回す。
                // 畳んだ分の変更はこのスキャンが拾うので取りこぼさない
                let wait = 5_000u64.saturating_sub(last_event_scan.elapsed().as_millis() as u64);
                if wait > 0 {
                    while rx.try_recv().is_ok() {}
                    sleep_ms(wait);
                }
                last_event_scan = Instant::now();
                let agents = crate::scan::collect();
                let next = fingerprint(&agents);
                if next != fp {
                    fp = next;
                    sink(WorkerEvent::Agents(agents.clone()));
                }
                sink(WorkerEvent::Ingest(agents.clone()));
                crate::pi::write_fleet(&agents);
                crate::extra::drain_inbox();
            }
            crate::send::flush();
            watch_send_results(&sink, &mut send_fp);
            continue;
        }
        let start = Instant::now();
        let agents = crate::scan::collect();
        let next = fingerprint(&agents);
        if next != fp {
            fp = next;
            sink(WorkerEvent::Agents(agents.clone()));
        }
        sink(WorkerEvent::Ingest(agents.clone()));
        crate::pi::write_fleet(&agents);
        crate::extra::drain_inbox();
        crate::send::flush();
        watch_send_results(&sink, &mut send_fp);
        wait_change(&rx, start, cfg.poll_ms);
    }
}

// 送信結果(fired→ok/err)の変化をイベントにする。
// spawn の wait スレッドはスキャン周期と関係なく記録するので、
// ここでしか UI に確定を届ける道が無い
fn watch_send_results(sink: &Sink, fp: &mut String) {
    let results = crate::send::results();
    let mut s = String::with_capacity(results.len() * 16);
    for r in &results {
        s.push_str(&r.id);
        s.push('\t');
        s.push_str(&r.state);
        s.push('\n');
    }
    if s != *fp {
        *fp = s;
        sink(WorkerEvent::Sends);
    }
}

// ファイルイベントが来たら即座に戻って再スキャン。書き込みが続く間は
// 400ms の静寂を待つが、2秒で打ち切る。イベントが無ければ poll_ms まで待つ。
fn wait_change(rx: &std::sync::mpsc::Receiver<()>, start: Instant, poll_ms: u64) {
    let elapsed = start.elapsed().as_millis() as u64;
    if elapsed >= poll_ms {
        return;
    }
    if rx
        .recv_timeout(Duration::from_millis(poll_ms - elapsed))
        .is_err()
    {
        return;
    }
    let burst = Instant::now();
    while burst.elapsed() < Duration::from_secs(2)
        && rx.recv_timeout(Duration::from_millis(400)).is_ok()
    {
    }
}

fn whip_loop(sink: Sink) {
    let mut beat: HashMap<String, u64> = HashMap::new();
    loop {
        let cfg = loop_cfg();
        if !cfg.whip_on || cfg.poll_ms == 0 {
            sleep_ms(2_000);
            continue;
        }
        let feat = crate::extra::get();
        if !feat.whip {
            sleep_ms(2_000);
            continue;
        }
        let cap = feat.whip_daily_cap;
        if cap > 0 && crate::extra::whip_today() >= cap {
            sleep_ms(5_000);
            continue;
        }
        let start = Instant::now();
        let now = now_ms();
        let stall = if cfg.whip_stall_ms == 0 {
            DEFAULT_WHIP_STALL
        } else {
            cfg.whip_stall_ms
        };
        let keys = if cfg.whip_keywords.iter().any(|k| !k.trim().is_empty()) {
            cfg.whip_keywords.clone()
        } else {
            default_keywords()
        };
        let msg = if cfg.whip_message.trim().is_empty() {
            "やれ。止まらず続けて。".to_string()
        } else {
            cfg.whip_message.clone()
        };
        let mut sent = 0u32;
        for s in crate::scan::last_list() {
            if sent >= 2 {
                break;
            }
            if !should_whip(&s, now, stall, &keys, beat.get(&s.id).copied()) {
                continue;
            }
            beat.insert(s.id.clone(), s.last_beat_at);
            sink(WorkerEvent::Whip(WhipHit {
                id: s.id.clone(),
                name: s.name.clone(),
                text: msg.clone(),
            }));
            let _ = crate::send::send(crate::send::SendReq {
                runtime: s.runtime,
                session_id: s.session_id,
                cwd: s.cwd,
                text: msg.clone(),
                mode: "now".into(),
                client_id: String::new(),
            });
            crate::extra::whip_bump();
            crate::extra::audit("whip", &s.name);
            sink(WorkerEvent::Push {
                kind: "whip".into(),
                id: s.id,
                name: s.name,
                title: "鞭".into(),
                body: msg.clone(),
            });
            sent += 1;
        }
        rest(start, if cfg.whip_check_ms == 0 { DEFAULT_WHIP_CHECK } else { cfg.whip_check_ms });
    }
}

fn dispatch_loop(sink: Sink) {
    sleep_ms(20_000);
    loop {
        if !crate::extra::get().secretary || !crate::pi::available() {
            sleep_ms(15_000);
            continue;
        }
        if crate::work::open_count() == 0 {
            sleep_ms(60_000);
            continue;
        }
        let home = crate::sys::home_dir();
        let cfg = crate::plugins::load_config(&home);
        let pref = crate::providers::resolve(&cfg.secretary_runtime.unwrap_or_else(|| "auto".into()));
        let model = cfg.secretary_model.unwrap_or_default();
        let prompt = "同じ秘書として。open の仕事は、空きエージェントへ hisyocode assign。空きがなければ仕事を open のままにする。秘書は増やさない。";
        if let Ok(text) = crate::pi::run("", prompt, &model, crate::pi::provider_flag(&pref)) {
            if text.trim() != "なし" && !text.trim().is_empty() {
                let _ = crate::secretary::note("decision".into(), text.chars().take(200).collect());
                sink(WorkerEvent::Push {
                    kind: "wait".into(),
                    id: "dispatch".into(),
                    name: "秘書".into(),
                    title: "割り振り".into(),
                    body: text.trim().to_string(),
                });
            }
        }
        sleep_ms(180_000);
    }
}

fn git_loop(sink: Sink) {
    sleep_ms(2_500);
    loop {
        let cfg = loop_cfg();
        if cfg.update_ms == 0 {
            sleep_ms(5_000);
            continue;
        }
        let start = Instant::now();
        if let Ok(r) = crate::update::check() {
            if r.available {
                sink(WorkerEvent::Update(r));
            }
        }
        if let Ok(rows) = crate::feedback::list() {
            crate::pi::write_issues(&rows);
        }
        rest(start, cfg.update_ms);
    }
}

fn widget_loop() {
    loop {
        let start = Instant::now();
        crate::dlog::maybe_sweep();
        crate::widgets::prefetch();
        rest(start, 90_000);
    }
}

struct LoopCfg {
    poll_ms: u64,
    update_ms: u64,
    whip_on: bool,
    whip_keywords: Vec<String>,
    whip_message: String,
    whip_stall_ms: u64,
    whip_check_ms: u64,
}

fn loop_cfg() -> LoopCfg {
    let home = crate::sys::home_dir();
    let c = crate::plugins::load_config(&home);
    LoopCfg {
        poll_ms: if !c.loop_saved && c.poll_ms == 0 {
            DEFAULT_POLL
        } else {
            c.poll_ms
        },
        update_ms: if c.update_ms == 0 && !c.loop_saved {
            DEFAULT_UPDATE
        } else {
            c.update_ms
        },
        whip_on: c.whip_on,
        whip_keywords: c.whip_keywords,
        whip_message: c.whip_message,
        whip_stall_ms: nz(c.whip_stall_ms, DEFAULT_WHIP_STALL),
        whip_check_ms: nz(c.whip_check_ms, DEFAULT_WHIP_CHECK),
    }
}

fn nz(v: u64, d: u64) -> u64 {
    if v == 0 { d } else { v }
}

fn should_whip(
    s: &crate::scan::Agent,
    now: u128,
    stall: u64,
    keys: &[String],
    last: Option<u64>,
) -> bool {
    if s.slug == "クラウド" || s.path.starts_with("https://") {
        return false;
    }
    if s.session_id.is_empty() {
        return false;
    }
    if !matches!(s.runtime.as_str(), "claude" | "codex" | "opencode") {
        return false;
    }
    if s.status == "running" || s.status == "waiting" || s.status == "error" {
        return false;
    }
    if last == Some(s.last_beat_at) {
        return false;
    }
    if s.last_beat_at == 0 || now.saturating_sub(s.last_beat_at as u128) < stall as u128 {
        return false;
    }
    let text = format!("{} {}", s.last_event, s.task).to_lowercase();
    keys.iter().any(|k| {
        let k = k.trim().to_lowercase();
        !k.is_empty() && text.contains(&k)
    })
}

fn default_keywords() -> Vec<String> {
    [
        "実装します",
        "実装する",
        "実装していく",
        "やります",
        "進めます",
        "対応します",
        "直します",
        "修正します",
        "作ります",
        "追加します",
        "これから実装",
        "i'll implement",
        "i will implement",
        "let me implement",
        "i'll fix",
        "i'll add",
    ]
    .into_iter()
    .map(str::to_string)
    .collect()
}

fn fingerprint(agents: &[crate::scan::Agent]) -> String {
    let mut s = String::with_capacity(agents.len() * 24);
    for x in agents {
        s.push_str(&x.id);
        s.push('\t');
        s.push_str(&x.status);
        s.push('\t');
        s.push_str(&x.last_beat_at.to_string());
        s.push('\t');
        s.push_str(&x.last_event);
        s.push('\n');
    }
    s
}

fn rest(start: Instant, interval: u64) {
    let used = start.elapsed().as_millis() as u64;
    let wait = interval.saturating_sub(used).max(400);
    sleep_ms(wait);
}

fn sleep_ms(ms: u64) {
    std::thread::sleep(Duration::from_millis(ms.min(3_600_000)));
}

fn now_ms() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0)
}


#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::{
        location::Location, AgentEvent, ApprovalKind, ApprovalRequest, FakeAdapter, FakeRule,
        FakeScript, ProviderId, StartParams, Supervisor, TurnOutcome,
    };

    #[test]
    fn secretary_queue_runs_cli_notes_and_agent_tags_after_reenabled() {
        let home = crate::secretary::ensure().unwrap();
        assert!(crate::test_home::isolated(&home));
        let mut script = FakeScript::new("secretary-native");
        script.rules.push(FakeRule {
            text: "要確認: 本文".into(),
            events: vec![
                AgentEvent::Approval {
                    request: ApprovalRequest {
                        id: "secretary-approval".into(),
                        turn_id: "turn-1".into(),
                        item_id: None,
                        kind: ApprovalKind::Other {
                            summary: "fixture".into(),
                        },
                        detail: None, reason: None, diff: None,
                    },
                },
                AgentEvent::ApprovalResolved {
                    approval_id: "secretary-approval".into(),
                    decision: None,
                },
            ],
        });
        script.rules.push(FakeRule {
            text: "やれ。止まらず続けて。".into(),
            events: vec![AgentEvent::TurnCompleted {
                turn_id: "whip".into(),
                outcome: TurnOutcome::Completed,
            }],
        });
        let supervisor = Supervisor::new(vec![Arc::new(FakeAdapter::new(script))]);
        let (events, observed) = std::sync::mpsc::channel();
        supervisor.subscribe(Arc::new(move |event| {
            let _ = events.send(event.clone());
        }));
        let thread = supervisor
            .start(
                &ProviderId("fake".into()),
                StartParams {
                    project: None,
                    side_session: false,
                    account_profile: None,
                    cwd: home.clone(),
                    additional_folders: Vec::new(),
                    model: None,
                    permission_mode: crate::session::PermissionMode::Supervised,
                    initial_prompt: None,
                    resume_native_id: None,
                    service_tier: None,
                    fork_from_native_id: None,
                    effort: None,
                    location: Location::Native,
                },
            )
            .unwrap();
        let original = crate::extra::get();
        crate::extra::save(crate::extra::Features {
            secretary: false,
            ..original.clone()
        })
        .unwrap();

        crate::extra::enqueue_secretary_op(serde_json::json!({
            "op": "note", "id": "memory", "text": "キューの確認用メモ",
        }))
        .unwrap();
        crate::secretary::enqueue_do(&format!("send:{}:要確認: 本文", thread.0)).unwrap();
        secretary_queue_tick(&supervisor);
        assert!(supervisor.pending_requests(&thread).is_empty());
        assert!(home.join("inbox.jsonl").is_file());

        crate::extra::save(original).unwrap();
        secretary_queue_tick(&supervisor);
        let deadline = Instant::now() + Duration::from_secs(3);
        while !matches!(
            observed
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .unwrap()
                .event,
            AgentEvent::Approval { .. }
        ) {}
        assert!(!home.join("inbox.jsonl").exists());
        assert!(std::fs::read_to_string(home.join("memories/MEMORY.md"))
            .unwrap()
            .contains("キューの確認用メモ"));

        crate::secretary::enqueue_do(&format!("permit:{}:allow", thread.0)).unwrap();
        crate::secretary::enqueue_do(&format!("whip:{}", thread.0)).unwrap();
        secretary_queue_tick(&supervisor);
        let deadline = Instant::now() + Duration::from_secs(3);
        let mut approved = false;
        loop {
            let event = observed
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .unwrap();
            match event.event {
                AgentEvent::ApprovalResolved { approval_id, .. } => {
                    approved = approval_id == "secretary-approval";
                }
                AgentEvent::TurnCompleted { turn_id, .. } if turn_id == "whip" => break,
                _ => {}
            }
        }
        assert!(approved);
        let fleet = std::fs::read_to_string(home.join("state/fleet.json")).unwrap();
        assert!(fleet.contains(&thread.0));
        let log = crate::dlog::tail(100);
        assert!(log
            .lines()
            .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
            .any(|event| event["kind"] == "secretary.op"
                && event["op"] == "permit"
                && event["status"] == "sent"));
        assert!(!log.contains("キューの確認用メモ"));
    }
}
