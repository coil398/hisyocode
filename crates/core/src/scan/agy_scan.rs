//! Antigravity CLI の会話 DB から一覧と親子照合に必要な tool の記録を読む。

use super::{datetime_ms, walk_ms, Agent, RUNNING_MS};
#[cfg(any(windows, test))]
use super::{db::ScanDbStamp, Arc, HashMap, Mutex, PathBuf};
#[cfg(test)]
use rusqlite::Connection;
use std::path::Path;

const SUMMARIES: &str = "SELECT conversation_id,title,preview,last_modified_time,workspace_uris,\
                        parent_conversation_id,not_fully_idle,killed FROM conversation_summaries";

#[derive(serde::Deserialize)]
struct Summary {
    conversation_id: String,
    title: String,
    preview: String,
    last_modified_time: String,
    workspace_uris: String,
    parent_conversation_id: String,
    not_fully_idle: i64,
    killed: i64,
}

pub(super) fn collect(root: &Path, now: u128) -> Vec<Agent> {
    let db = root.join("conversation_summaries.db");
    if !db.is_file() {
        return Vec::new();
    }
    match read_summaries(root, &db, now, None) {
        Ok(agents) => agents,
        Err(error) => {
            crate::dlog::err("scan.agy", &error.to_string());
            Vec::new()
        }
    }
}

pub(super) fn transcript_agent(path: &Path) -> Option<Agent> {
    let root = path.parent()?.parent()?;
    let id = path.file_stem()?.to_str()?;
    read_summaries(root, &root.join("conversation_summaries.db"), crate::scan::now_ms(), Some(id))
        .ok()?.into_iter().next()
}

fn read_summaries(root: &Path, db: &Path, now: u128, id: Option<&str>) -> rusqlite::Result<Vec<Agent>> {
    let max_age = id.is_none().then(walk_ms);
    #[cfg(windows)]
    let wsl = super::wsl_linux_path(root);
    #[cfg(not(windows))]
    let wsl: Option<(String, String)> = None;
    let remote = wsl.as_ref().and_then(|(distro, dir)| wsl_summaries(distro, dir, id));
    let (rows, wsl) = match remote {
        Some(rows) => (rows, wsl),
        None => (local_summaries(db, id)?, None),
    };
    let mut agents = Vec::new();
    for row in rows {
        let id = row.conversation_id;
        if id.len() != 36 || !id.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-') {
            continue;
        }
        let Some(updated_at) = datetime_ms(&row.last_modified_time) else {
            continue;
        };
        let age = now.saturating_sub(u128::from(updated_at));
        if max_age.is_some_and(|limit| age > limit) {
            continue;
        }
        let cwd = serde_json::from_str::<Vec<String>>(&row.workspace_uris)
            .ok()
            .and_then(|uris| {
                uris.first()
                    .and_then(|uri| uri.strip_prefix("file://"))
                    .map(super::urlencoding_decode)
            })
            .unwrap_or_default();
        let parent_id = row.parent_conversation_id;
        let status = if row.killed != 0 {
            "interrupted"
        } else if age < RUNNING_MS && row.not_fully_idle != 0 {
            "running"
        } else {
            "idle"
        };
        let task = row.preview;
        let title = row.title;
        agents.push(Agent {
            id: format!("agy:{id}"),
            session_id: id,
            runtime: "agy".into(),
            title_from_provider: crate::providers::provider_titles::usable(&title).is_some(),
            name: title,
            slug: super::basename(&cwd).unwrap_or_default(),
            status: status.into(),
            last_beat_at: updated_at,
            task: super::clip(&task, 100),
            last_event: super::clip(&task, 100),
            cwd,
            agent_kind: if parent_id.is_empty() {
                String::new()
            } else {
                "サブ".into()
            },
            parent_id,
            ..Agent::default()
        });
    }
    if let Some((distro, dir)) = wsl {
        read_wsl_starts(&distro, &dir, &mut agents);
    }
    let conversations = root.join("conversations");
    agents.retain_mut(|agent| {
        let path = conversations.join(format!("{}.db", agent.session_id));
        // ローカル、WSL に sqlite3 がない場合、バッチで読めなかった会話。
        if agent.started_at == 0 {
            let Some(started) = first_step_at(&path) else { return false };
            agent.started_at = started;
        }
        agent.path = path.to_string_lossy().into_owned();
        true
    });
    Ok(agents)
}

fn local_summaries(db: &Path, id: Option<&str>) -> rusqlite::Result<Vec<Summary>> {
    let conn = crate::scan::open_scan_db(db)?;
    let mut stmt = if id.is_some() {
        conn.prepare(&format!("{SUMMARIES} WHERE conversation_id=?1"))?
    } else {
        conn.prepare(SUMMARIES)?
    };
    let rows = stmt.query_map(rusqlite::params_from_iter(id), |row| {
        Ok(Summary {
            conversation_id: row.get(0)?,
            title: row.get(1)?,
            preview: row.get(2)?,
            last_modified_time: row.get(3)?,
            workspace_uris: row.get(4)?,
            parent_conversation_id: row.get(5)?,
            not_fully_idle: row.get(6)?,
            killed: row.get(7)?,
        })
    })?;
    rows.collect()
}

fn wsl_sqlite(distro: &str, dir: &str) -> Vec<String> {
    ["-d", distro, "--cd", dir, "--exec", "sqlite3", "-batch", "-readonly", "-init", "/dev/null"]
        .map(str::to_owned).into()
}

fn wsl_summaries(distro: &str, dir: &str, id: Option<&str>) -> Option<Vec<Summary>> {
    wsl_rows(distro, dir, match id {
        Some(id) if crate::subagents::agy::is_conversation_id(id) => {
            format!("{SUMMARIES} WHERE conversation_id='{id}'")
        }
        Some(_) => return None,
        None => SUMMARIES.to_owned(),
    })
}

fn wsl_rows<T: serde::de::DeserializeOwned>(distro: &str, dir: &str, sql: String) -> Option<Vec<T>> {
    let mut args = wsl_sqlite(distro, dir);
    args.extend(["-json".into(), "conversation_summaries.db".into(), sql]);
    let out = crate::agent::location::capture_wsl(&args).ok()?;
    if out.is_empty() {
        return Some(Vec::new());
    }
    serde_json::from_slice(&out).ok()
}

#[cfg(any(windows, test))]
const TITLES: &str = "SELECT conversation_id,title FROM conversation_summaries WHERE title IS NOT NULL";

#[cfg(windows)]
pub(crate) fn wsl_titles(root: &Path) -> Option<Arc<HashMap<String, String>>> {
    #[derive(serde::Deserialize)]
    struct Title {
        conversation_id: String,
        title: String,
    }
    let (distro, dir) = super::wsl_linux_path(root)?;
    cached_titles(&root.join("conversation_summaries.db"), || {
        let rows = wsl_rows::<Title>(&distro, &dir, TITLES.into())?;
        Some(rows.into_iter().map(|row| (row.conversation_id, row.title)).collect())
    })
}

// 一覧の並列読み込みでも、同じ DB のタイトルは WAL を含む更新ごとに 1 回だけ取得する。
#[cfg(any(windows, test))]
fn cached_titles(
    db: &Path, read: impl FnOnce() -> Option<HashMap<String, String>>,
) -> Option<Arc<HashMap<String, String>>> {
    use std::sync::LazyLock;
    struct Index {
        stamp: ScanDbStamp,
        titles: Arc<HashMap<String, String>>,
    }
    type Entry = Arc<Mutex<Option<Index>>>;
    static INDEXES: LazyLock<Mutex<HashMap<PathBuf, Entry>>> =
        LazyLock::new(|| Mutex::new(HashMap::new()));
    let entry = INDEXES.lock().ok()?.entry(db.to_owned()).or_default().clone();
    let mut index = entry.lock().ok()?;
    let stamp = ScanDbStamp::read(db).ok()?;
    if let Some(current) = index.as_ref().filter(|current| current.stamp == stamp) {
        return Some(current.titles.clone());
    }
    let titles = Arc::new(read()?);
    *index = Some(Index { stamp, titles: titles.clone() });
    Some(titles)
}

// UNC 越しに全会話の DB と WAL をコピーせず、WSL 側で先頭の metadata だけ読む。
fn read_wsl_starts(distro: &str, dir: &str, agents: &mut [Agent]) {
    // Windows のコマンド行の上限に収める。-cmd は途中の DB がなくても次へ進む。
    for batch in agents.chunks_mut(128) {
        let mut args = wsl_sqlite(distro, &format!("{dir}/conversations"));
        for (i, agent) in batch.iter().enumerate() {
            args.extend([
                "-cmd".into(),
                format!(".open --readonly ./{}.db", agent.session_id),
                "-cmd".into(),
                format!("SELECT {i},hex(metadata) FROM steps ORDER BY idx LIMIT 1"),
            ]);
        }
        args.push(":memory:".into());
        let Ok(out) = crate::agent::location::capture_wsl(&args) else { break };
        apply_wsl_starts(batch, &out);
    }
}

fn apply_wsl_starts(batch: &mut [Agent], out: &[u8]) {
    // 途中の会話が読めないと行が抜けるので、出力の順序ではなく SELECT の番号で照合する。
    for (index, at) in String::from_utf8_lossy(out).lines().filter_map(start_row) {
        if let Some(agent) = batch.get_mut(index) {
            agent.started_at = at;
        }
    }
}

fn start_row(line: &str) -> Option<(usize, u64)> {
    let (index, hex) = line.split_once('|')?;
    let (pairs, rest) = hex.as_bytes().as_chunks::<2>();
    if !rest.is_empty() {
        return None;
    }
    let bytes = pairs.iter().map(|pair| {
        u8::from_str_radix(std::str::from_utf8(pair).ok()?, 16).ok()
    }).collect::<Option<Vec<_>>>()?;
    Some((index.parse().ok()?, step_time(&bytes)?))
}

fn first_step_at(path: &Path) -> Option<u64> {
    let conn = crate::scan::open_scan_db(path).ok()?;
    let metadata: Vec<u8> = conn
        .query_row(
            "SELECT metadata FROM steps ORDER BY idx LIMIT 1",
            [],
            |row| row.get(0),
        )
        .ok()?;
    step_time(&metadata)
}

fn step_time(metadata: &[u8]) -> Option<u64> {
    // steps.metadata の created_at は google.protobuf.Timestamp。
    let timestamp = fields(metadata).find_map(|(n, _, bytes)| (n == 1).then_some(bytes))?;
    let mut seconds = None;
    let mut nanos = 0;
    for (field, value, _) in fields(timestamp) {
        match field {
            1 => seconds = Some(value),
            2 => nanos = value,
            _ => {}
        }
    }
    seconds?.checked_mul(1000)?.checked_add(nanos / 1_000_000)
}

pub(super) fn tools(path: &Path, mut observe: impl FnMut(&str)) {
    let Ok(conn) = crate::scan::open_scan_db(path) else {
        return;
    };
    let Ok(mut stmt) =
        conn.prepare("SELECT step_payload FROM steps WHERE step_type=132 AND step_format=0")
    else {
        return;
    };
    let Ok(rows) = stmt.query_map([], |row| row.get::<_, Vec<u8>>(0)) else {
        return;
    };
    for row in rows.flatten() {
        // ツールステップの入力と出力は payload の tool call に格納される。
        for (_, _, tool) in fields(&row).filter(|(field, _, _)| *field == 140) {
            for (_, _, text) in fields(tool).filter(|(field, _, _)| matches!(field, 1 | 2)) {
                if let Ok(text) = std::str::from_utf8(text) {
                    observe(text);
                }
            }
        }
    }
}

fn varint(input: &mut &[u8]) -> Option<u64> {
    let mut value = 0;
    for shift in (0..64).step_by(7) {
        let (&byte, rest) = input.split_first()?;
        *input = rest;
        value |= u64::from(byte & 0x7f) << shift;
        if byte & 0x80 == 0 {
            return Some(value);
        }
    }
    None
}

fn fields(mut input: &[u8]) -> impl Iterator<Item = (u64, u64, &[u8])> {
    std::iter::from_fn(move || {
        let tag = varint(&mut input)?;
        if tag & 7 == 0 {
            return Some((tag >> 3, varint(&mut input)?, &[][..]));
        }
        let len = match tag & 7 {
            1 => 8,
            2 => usize::try_from(varint(&mut input)?).ok()?,
            5 => 4,
            _ => return None,
        };
        let (bytes, rest) = input.split_at_checked(len)?;
        input = rest;
        Some((tag >> 3, 0, bytes))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shared_titles_follow_changes_in_the_wal_without_copying_the_database() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("conversation_summaries.db");
        let writer = Connection::open(&db).unwrap();
        writer.execute_batch(
            "PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0;
             CREATE TABLE conversation_summaries(conversation_id, title);
             INSERT INTO conversation_summaries VALUES ('a','最初'),('b','別の会話'),('c',NULL);",
        ).unwrap();
        let read = || {
            let mut stmt = writer.prepare(TITLES).unwrap();
            let rows = stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?))).unwrap();
            Some(rows.collect::<rusqlite::Result<HashMap<String, String>>>().unwrap())
        };
        let first = cached_titles(&db, read).unwrap();
        assert_eq!(first["a"], "最初");
        assert!(!first.contains_key("c"));
        assert_eq!(cached_titles(&db, || panic!("余分な読み込み")).unwrap()["b"], "別の会話");
        writer.execute("UPDATE conversation_summaries SET title='更新後' WHERE conversation_id='a'", []).unwrap();
        assert!(cached_titles(&db, || None).is_none());
        assert_eq!(cached_titles(&db, read).unwrap()["a"], "更新後");
    }

    #[test]
    fn missing_or_incomplete_steps_do_not_shift_other_conversations() {
        let mut agents = vec![Agent::default(); 5];
        apply_wsl_starts(&mut agents, b"0|0A020801\n2|0A02080\n3|\n4|0A0C08B4C691D80610D0CBD8F701\n");
        let last = datetime_ms("2026-11-23T16:00:52.519Z").unwrap();
        assert_eq!(agents.iter().map(|row| row.started_at).collect::<Vec<_>>(), [1000, 0, 0, 0, last]);
    }

    #[test]
    fn agy_conversation_ids_link_in_both_directions() {
        const AGY: &str = "7af15c4b-31de-46b0-8300-e79abf6b4561";
        const CODEX: &str = "019d9ae1-9afe-7d92-8d3d-9d372536083a";
        let root = std::env::temp_dir().join(format!("hisyocode-agy-db-{}", std::process::id()));
        std::fs::create_dir_all(root.join("conversations")).unwrap();
        let summaries = Connection::open(root.join("conversation_summaries.db")).unwrap();
        summaries.execute_batch(
            "CREATE TABLE conversation_summaries(conversation_id,title,preview,last_modified_time,
             workspace_uris,parent_conversation_id,not_fully_idle,killed);",
        ).unwrap();
        summaries
            .execute(
                "INSERT INTO conversation_summaries VALUES (?1,'Antigravity の子','概要',
             '2026-11-23 16:05:46.332633273+00:00','[\"file:///test/work\"]','',0,0)",
                [AGY],
            )
            .unwrap();

        let db = Connection::open(root.join("conversations").join(format!("{AGY}.db"))).unwrap();
        db.execute_batch("CREATE TABLE steps(idx,step_type,step_format,metadata,step_payload);")
            .unwrap();
        // 実際の created_at フィールドの形式。2026-11-23T16:00:52.519...Z。
        let metadata = [
            0x0a_u8, 0x0c, 0x08, 0xb4, 0xc6, 0x91, 0xd8, 0x06, 0x10, 0xd0, 0xcb, 0xd8, 0xf7, 0x01,
        ];
        let tool_result = format!("thread id: {CODEX}");
        // step_payload の field 140 内の field 2 がツール出力。
        let mut payload = vec![
            0xe2,
            0x08,
            (tool_result.len() + 2) as u8,
            0x12,
            tool_result.len() as u8,
        ];
        payload.extend(tool_result.as_bytes());
        db.execute(
            "INSERT INTO steps VALUES (0,132,0,?1,?2)",
            (&metadata[..], &payload),
        )
        .unwrap();

        let end = datetime_ms("2026-11-23T16:05:46.332Z").unwrap();
        let mut sessions = collect(&root, end.into());
        assert_eq!(sessions.len(), 1);
        assert_eq!(
            sessions[0].started_at,
            datetime_ms("2026-11-23T16:00:52.519Z").unwrap()
        );
        assert_eq!(sessions[0].session_id, AGY);
        sessions.push(Agent {
            id: "codex".into(),
            runtime: "codex".into(),
            session_id: CODEX.into(),
            started_at: sessions[0].started_at + 1,
            ..Agent::default()
        });
        let claude = root.join("claude.jsonl");
        std::fs::write(&claude, format!(
            r#"{{"type":"user","timestamp":"2026-11-23T16:01:00Z","message":{{"role":"user","content":[{{"type":"tool_result","content":"Conversation ID: {AGY}"}}]}}}}"#
        )).unwrap();
        sessions.push(Agent {
            id: "claude".into(),
            runtime: "claude".into(),
            session_id: "claude-parent".into(),
            path: claude.to_string_lossy().into_owned(),
            started_at: sessions[0].started_at - 1,
            last_beat_at: end,
            ..Agent::default()
        });

        let sessions = super::super::link_parents(sessions);
        assert_eq!(sessions[0].parent_id, "claude-parent");
        assert_eq!(sessions[1].parent_id, AGY);
        drop(db);
        drop(summaries);
        std::fs::remove_dir_all(root).unwrap();
    }
}
