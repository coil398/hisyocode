//! Antigravity CLI の会話 DB から一覧と親子照合に必要な tool の記録を読む。

use super::{datetime_ms, walk_ms, Agent, RUNNING_MS};
#[cfg(test)]
use rusqlite::Connection;
use std::path::Path;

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
    let conn = crate::scan::open_scan_db(db)?;
    let query = "SELECT conversation_id,title,preview,last_modified_time,workspace_uris,\
                 parent_conversation_id,not_fully_idle,killed FROM conversation_summaries";
    let mut stmt = if id.is_some() {
        conn.prepare(&format!("{query} WHERE conversation_id=?1"))?
    } else {
        conn.prepare(query)?
    };
    let mut rows = stmt.query(rusqlite::params_from_iter(id))?;
    let specific = id.is_some();
    let mut agents = Vec::new();
    while let Some(row) = rows.next()? {
        let id: String = row.get(0)?;
        if id.len() != 36 || !id.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-') {
            continue;
        }
        let Some(updated_at) = datetime_ms(row.get_ref(3)?.as_str()?) else {
            continue;
        };
        let age = now.saturating_sub(u128::from(updated_at));
        if !specific && age > walk_ms() {
            continue;
        }
        let path = root.join("conversations").join(format!("{id}.db"));
        let Some(started_at) = first_step_at(&path) else {
            continue;
        };
        let workspace: String = row.get(4)?;
        let cwd = serde_json::from_str::<Vec<String>>(&workspace)
            .ok()
            .and_then(|uris| {
                uris.first()
                    .and_then(|uri| uri.strip_prefix("file://"))
                    .map(super::urlencoding_decode)
            })
            .unwrap_or_default();
        let parent_id: String = row.get(5)?;
        let status = if row.get::<_, bool>(7)? {
            "interrupted"
        } else if age < RUNNING_MS && row.get::<_, bool>(6)? {
            "running"
        } else {
            "idle"
        };
        let task: String = row.get(2)?;
        let title: String = row.get(1)?;
        agents.push(Agent {
            id: format!("agy:{id}"),
            session_id: id,
            runtime: "agy".into(),
            title_from_provider: crate::providers::provider_titles::usable(&title).is_some(),
            name: title,
            slug: super::basename(&cwd).unwrap_or_default(),
            status: status.into(),
            started_at,
            last_beat_at: updated_at,
            task: super::clip(&task, 100),
            last_event: super::clip(&task, 100),
            cwd,
            path: path.to_string_lossy().into_owned(),
            agent_kind: if parent_id.is_empty() {
                String::new()
            } else {
                "サブ".into()
            },
            parent_id,
            ..Agent::default()
        });
    }
    Ok(agents)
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
    // steps.metadata の created_at は google.protobuf.Timestamp。
    let timestamp = fields(&metadata).find_map(|(n, _, bytes)| (n == 1).then_some(bytes))?;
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
