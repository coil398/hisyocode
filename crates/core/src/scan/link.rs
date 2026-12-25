use super::*;

pub(super) fn link_parents(mut agents: Vec<Agent>) -> Vec<Agent> {
    for agent in &mut agents {
        if !is_spawned_sub(agent) {
            agent.parent_id.clear();
        }
    }
    let mut by_sid: HashMap<String, usize> = HashMap::new();
    for (i, s) in agents.iter().enumerate() {
        if !s.session_id.is_empty() {
            if is_spawned_sub(s) {
                by_sid.entry(s.session_id.clone()).or_insert(i);
            } else {
                by_sid.insert(s.session_id.clone(), i);
            }
        }
        by_sid.entry(s.id.clone()).or_insert(i);
    }
    link_logged_parents(&mut agents);
    let mut occupied: HashMap<usize, usize> = HashMap::new();
    for i in 0..agents.len() {
        let pid = agents[i].parent_id.clone();
        if pid.is_empty() {
            continue;
        }
        if let Some(&j) = by_sid.get(&pid) {
            if j != i {
                *occupied.entry(j).or_default() += 1;
            }
        }
    }
    let mut pending: Vec<usize> = agents
        .iter()
        .enumerate()
        .filter(|(_, s)| {
            is_spawned_sub(s)
                && s.parent_id.is_empty()
        })
        .map(|(i, _)| i)
        .collect();
    pending.sort_by_key(|&i| agents[i].started_at);
    for i in pending {
        let key = link_key(&agents[i]);
        let t = agents[i].started_at;
        let mut best: Option<(usize, usize, u64)> = None;
        for (j, s) in agents.iter().enumerate() {
            if j == i || is_spawned_sub(s) || s.runtime != agents[i].runtime {
                continue;
            }
            if link_key(s) != key {
                continue;
            }
            if s.started_at > t {
                continue;
            }
            let occ = occupied.get(&j).copied().unwrap_or(0);
            let dt = t.saturating_sub(s.started_at);
            match best {
                Some((_, bocc, bdt)) if (occ, dt) >= (bocc, bdt) => {}
                _ => best = Some((j, occ, dt)),
            }
        }
        if let Some((j, _, _)) = best {
            let pid = if !agents[j].session_id.is_empty() {
                agents[j].session_id.clone()
            } else {
                agents[j].id.clone()
            };
            agents[i].parent_id = pid;
            *occupied.entry(j).or_default() += 1;
            if agents[i].agent_kind.is_empty() {
                agents[i].agent_kind = "サブ".into();
            }
        }
    }
    agents
}

pub(crate) fn scan_session_id(agent: &Agent) -> &str {
    if agent.session_id.is_empty() { &agent.id } else { &agent.session_id }
}

#[derive(PartialEq, Eq)]
pub(super) struct EvidenceSource {
    pub(super) path: String,
    pub(super) file: (SystemTime, u64),
    pub(super) wal: Option<(SystemTime, u64)>,
}

pub(super) struct ParentEvidence {
    pub(super) sources: Vec<EvidenceSource>,
    pub(super) candidates: Vec<String>,
    pub(super) found: HashMap<String, u64>,
}

pub(super) fn file_stamp(path: &Path) -> Option<(SystemTime, u64)> {
    let meta = fs::metadata(path).ok()?;
    Some((meta.modified().ok()?, meta.len()))
}

fn link_logged_parents(agents: &mut [Agent]) {
    let mut matches = vec![Vec::new(); agents.len()];
    let mut evidence = cache().lock().map(|mut c| std::mem::take(&mut c.parent_evidence))
        .unwrap_or_default();
    let mut next_evidence = HashMap::new();
    for (parent_index, parent) in agents.iter().enumerate() {
        let mut candidates: Vec<_> = agents.iter().enumerate().filter(|(_, child)| {
            parent.runtime != child.runtime
                && child.parent_id.is_empty()
                && !child.session_id.is_empty()
                && parent.started_at > 0
                && parent.started_at < child.started_at
                && child.started_at <= parent.last_beat_at
        }).map(|(i, child)| (child.session_id.as_str(), i)).collect();
        if candidates.is_empty() {
            continue;
        }

        let sources: Vec<_> = if parent.chain.len() > 1 {
            parent.chain.iter().collect()
        } else {
            vec![&parent.path]
        }.into_iter().filter_map(|path| {
            let p = Path::new(path);
            let wal = match p.extension().and_then(|ext| ext.to_str()) {
                Some("jsonl") => None,
                _ if parent.runtime == "opencode" => file_stamp(&wal_path(p)),
                Some("db") if parent.runtime == "agy" => file_stamp(&wal_path(p)),
                _ => return None,
            };
            Some(EvidenceSource { path: path.clone(), file: file_stamp(p)?, wal })
        }).collect();
        if sources.is_empty() {
            continue;
        }

        candidates.sort_unstable();
        let names: Vec<_> = candidates.iter().map(|(id, _)| *id).collect();
        let proof = match evidence.remove(&parent.id) {
            Some(hit) if hit.sources == sources && hit.candidates == names => hit,
            _ => {
                let mut found = HashMap::<String, u64>::new();
                for source in &sources {
                    let mut mentioned = HashSet::new();
                    let active_until = visit_logged_tools(parent, Path::new(&source.path), &mut |text| {
                        for token in text.split(|c: char| !c.is_ascii_alphanumeric() && c != '-' && c != '_') {
                            if names.binary_search(&token).is_ok() {
                                mentioned.insert(token.to_owned());
                            }
                        }
                    });
                    for id in mentioned {
                        let until = found.entry(id).or_default();
                        *until = (*until).max(active_until);
                    }
                }
                ParentEvidence {
                    sources,
                    candidates: names.into_iter().map(str::to_owned).collect(),
                    found,
                }
            }
        };
        for (id, child) in candidates {
            if proof.found.get(id).is_some_and(|&until| agents[child].started_at <= until) {
                matches[child].push(parent_index);
            }
        }
        next_evidence.insert(parent.id.clone(), proof);
    }
    if let Ok(mut c) = cache().lock() {
        c.parent_evidence = next_evidence;
    }

    let mut linked = 0;
    for (child, sources) in matches.into_iter().enumerate() {
        if let [parent] = sources.as_slice() {
            agents[child].parent_id = scan_session_id(&agents[*parent]).to_owned();
            agents[child].agent_kind = "サブ".into();
            linked += 1;
        }
    }
    if linked > 0 {
        crate::dlog::kv("scan.parents", &[("linked", &linked.to_string())]);
    }
}

fn visit_logged_tools(parent: &Agent, path: &Path, observe: &mut impl FnMut(&str)) -> u64 {
    if path.extension().is_some_and(|ext| ext == "jsonl") {
        let Ok(file) = fs::File::open(path) else { return 0 };
        let mut last_timestamped_row = String::new();
        let mut last_tool_at = 0;
        for line in BufReader::new(file).lines().map_while(Result::ok) {
            if line.contains(r#""timestamp""#) {
                last_timestamped_row.clone_from(&line);
            }
            // 一覧の head/tail に入らないツール応答も照合する。
            if !["tool_use", "tool_result", "function_call", "custom_tool_call"]
                .iter().any(|kind| line.contains(kind))
            {
                continue;
            }
            let Ok(row) = serde_json::from_str::<Value>(&line) else { continue };
            let Some(at) = parse_time(row.get("timestamp")) else { continue };
            if at < parent.started_at || at > parent.last_beat_at {
                continue;
            }
            last_tool_at = last_tool_at.max(at);
            if let Some(blocks) = row.pointer("/message/content").and_then(Value::as_array) {
                for block in blocks {
                    let field = match block.get("type").and_then(Value::as_str) {
                        Some("tool_use") => "input",
                        Some("tool_result") => "content",
                        _ => continue,
                    };
                    if let Some(tool) = block.get(field) {
                        visit_tool_text(tool, observe);
                    }
                }
            }
            if row.get("type").and_then(Value::as_str) == Some("response_item") {
                let payload = &row["payload"];
                let field = match payload.get("type").and_then(Value::as_str) {
                    Some("function_call") => "arguments",
                    Some("custom_tool_call") => "input",
                    Some("function_call_output" | "custom_tool_call_output") => "output",
                    _ => continue,
                };
                if let Some(tool) = payload.get(field) {
                    visit_tool_text(tool, observe);
                }
            }
        }
        return serde_json::from_str::<Value>(&last_timestamped_row).ok()
            .and_then(|row| parse_time(row.get("timestamp")))
            .unwrap_or(last_tool_at);
    }
    if parent.runtime == "agy" {
        agy_scan::tools(path, observe);
    } else if parent.runtime == "opencode" {
        let Ok(conn) = open_scan_db(path) else { return 0 };
        let Ok(mut stmt) = conn.prepare("SELECT data FROM part WHERE session_id=?1 AND json_extract(data,'$.type')='tool'") else { return 0 };
        let Ok(rows) = stmt.query_map([&parent.session_id], |row| row.get::<_, String>(0)) else { return 0 };
        for row in rows.flatten() {
            let Ok(part) = serde_json::from_str::<Value>(&row) else { continue };
            for field in ["/state/input", "/state/output"] {
                if let Some(tool) = part.pointer(field) {
                    visit_tool_text(tool, observe);
                }
            }
        }
    }
    parent.last_beat_at
}

fn visit_tool_text(value: &Value, observe: &mut impl FnMut(&str)) {
    match value {
        Value::String(text) => observe(text),
        Value::Object(object) => {
            for value in object.values() {
                visit_tool_text(value, observe);
            }
        }
        Value::Array(array) => {
            for value in array {
                visit_tool_text(value, observe);
            }
        }
        _ => {}
    }
}

fn link_key(s: &Agent) -> String {
    let cwd = s.cwd.trim();
    if !cwd.is_empty() {
        if let Some(b) = Path::new(cwd).file_name().and_then(|x| x.to_str()) {
            if !looks_like_year(b) {
                return format!("cwd:{cwd}");
            }
        } else {
            return format!("cwd:{cwd}");
        }
    }
    Path::new(&s.path)
        .parent()
        .map(|p| format!("dir:{}", p.to_string_lossy()))
        .unwrap_or_else(|| s.runtime.clone())
}

pub(crate) fn is_spawned_sub(s: &Agent) -> bool {
    spawned_sub(&s.agent_kind, &s.model, &s.runtime)
}

pub(super) fn spawned_sub(kind: &str, model: &str, runtime: &str) -> bool {
    let k = kind.to_ascii_lowercase();
    let md = model.to_ascii_lowercase();
    let rt = runtime.to_ascii_lowercase();
    rt.contains("auto-review")
        || rt.contains("subagent")
        || md.contains("auto-review")
        || md.contains("subagent")
        || k.contains("auto-review")
        || k.contains("subagent")
        || k.contains("sub_agent")
        || k.contains("sidechain")
        || k == "サブ"
}

pub(super) fn looks_like_sub_kind(s: &str) -> bool {
    let s = s.to_ascii_lowercase();
    s.contains("auto-review")
        || s.contains("subagent")
        || s.contains("sub_agent")
        || s.contains("sidechain")
        || s == "sub"
        || s == "worker"
}

// resume/fork で会話が別ファイルに裂けたとき、後続ファイルを元のエージェントに畳み込む。
// 手がかりは2つ: hisyocode が送った記録(~/.hisyocode/sends.jsonl)と、
// claude 系のファイルが持つ fork 元を指す leafUuid/parentUuid。
pub(super) fn link_continuations(agents: &mut Vec<Agent>) {
    link_continuations_inner(agents, &crate::send::marks());
}

pub(super) fn link_continuations_inner(agents: &mut Vec<Agent>, marks: &[crate::send::SentMark]) {
    for a in agents.iter_mut() {
        if is_spawned_sub(a) || a.session_id.is_empty() || a.first_text.is_empty() {
            continue;
        }
        if let Some(m) = marks.iter().rev().find(|m| {
            !m.session_id.is_empty()
                && m.runtime == a.runtime
                && m.session_id != a.session_id
                && same_cwd(&m.cwd, &a.cwd)
                && a.started_at + 60_000 >= m.at
                && text_match(&a.first_text, &m.text)
        }) {
            a.continues = m.session_id.clone();
        }
    }
    let mut tail_map: HashMap<String, String> = HashMap::new();
    for a in agents.iter() {
        if !is_spawned_sub(a) && !a.tail_uuid.is_empty() && !a.session_id.is_empty() {
            tail_map.insert(a.tail_uuid.clone(), a.session_id.clone());
        }
    }
    for a in agents.iter_mut() {
        if !is_spawned_sub(a) && a.continues.is_empty() && !a.head_uuid.is_empty() {
            if let Some(sid) = tail_map.get(&a.head_uuid) {
                if *sid != a.session_id {
                    a.continues = sid.clone();
                }
            }
        }
    }
}

fn same_cwd(a: &str, b: &str) -> bool {
    let a = a.trim().trim_end_matches('/');
    let b = b.trim().trim_end_matches('/');
    !a.is_empty() && a == b
}

fn norm_head(s: &str) -> String {
    s.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(120)
        .collect()
}

fn text_match(first: &str, sent: &str) -> bool {
    let a = norm_head(first);
    let b = norm_head(sent);
    a.chars().count() >= 8 && b.chars().count() >= 8 && (a.starts_with(&b) || b.starts_with(&a))
}

pub(super) fn dedupe(agents: Vec<Agent>) -> Vec<Agent> {
    let mut by_sid: HashMap<(String, String), usize> = HashMap::new();
    for (i, a) in agents.iter().enumerate() {
        if !a.session_id.is_empty() {
            by_sid
                .entry((a.runtime.clone(), a.session_id.clone()))
                .or_insert(i);
        }
    }
    // continues を辿って根の session_id を取る。根が今回の一覧に居なくても
    // 辿れた最後の id を使う(畳み込みキーとしては十分)
    let roots: Vec<String> = agents
        .iter()
        .map(|a| {
            let mut cur = a.session_id.clone();
            let mut next = a.continues.clone();
            let mut seen = HashSet::new();
            while !next.is_empty() && seen.insert(next.clone()) {
                cur = next.clone();
                next = by_sid
                    .get(&(a.runtime.clone(), cur.clone()))
                    .map(|&i| agents[i].continues.clone())
                    .unwrap_or_default();
            }
            cur
        })
        .collect();
    let mut map: std::collections::BTreeMap<String, Agent> = std::collections::BTreeMap::new();
    for (mut a, root) in agents.into_iter().zip(roots) {
        let key = if a.agent_kind == "サブ" && a.runtime == "claude" {
            format!("{}:{}", a.runtime, a.path)
        } else if !root.is_empty() && root != "store" && root != "updates" {
            format!("{}:{}", a.runtime, root)
        } else {
            format!("{}:{}:{}", a.runtime, a.slug, a.name)
        };
        if a.chain.is_empty() {
            a.chain = vec![a.path.clone()];
        }
        match map.get_mut(&key) {
            // 同じ会話のファイル版があれば、既存の詳細表示を使う。
            Some(prev) if is_cursor_desktop(prev) || is_cursor_desktop(&a) => {
                if !is_cursor_desktop(&a) || (is_cursor_desktop(prev) && a.last_beat_at > prev.last_beat_at) {
                    *prev = a;
                }
            }
            Some(prev) => merge_agent(prev, a, &root),
            None => {
                map.insert(key, a);
            }
        }
    }
    map.into_values().collect()
}

// 畳み込み。状態は新しい方、名札(id/name/session_id/cwd)は根のエージェントのまま。
fn merge_agent(prev: &mut Agent, next: Agent, root_sid: &str) {
    let (mut head, tail) = if next.last_beat_at >= prev.last_beat_at {
        (next, std::mem::take(prev))
    } else {
        (std::mem::take(prev), next)
    };
    // 連鎖は各側が既に時系列順なので、古い側→新しい側で繋ぐだけでよい。
    // started_at の比較は head が根の値に上書きされる前の値で行う
    let (old, new) = if head.started_at <= tail.started_at {
        (&head.chain, &tail.chain)
    } else {
        (&tail.chain, &head.chain)
    };
    let mut chain: Vec<String> = Vec::with_capacity(old.len() + new.len());
    let mut seen = HashSet::new();
    for p in old.iter().chain(new.iter()) {
        if seen.insert(p.clone()) {
            chain.push(p.clone());
        }
    }
    let root = [&head, &tail]
        .into_iter()
        .find(|a| a.session_id == root_sid && a.continues.is_empty());
    if let Some(r) = root {
        let r = (
            r.id.clone(),
            r.name.clone(),
            r.session_id.clone(),
            r.slug.clone(),
            r.cwd.clone(),
            r.started_at,
            r.parent_id.clone(),
            r.agent_kind.clone(),
            r.goal.clone(),
        );
        head.id = r.0;
        if usable_name(&r.1) {
            head.name = r.1;
        }
        head.session_id = r.2;
        head.slug = r.3;
        if !r.4.is_empty() {
            head.cwd = r.4;
        }
        head.started_at = r.5;
        head.parent_id = r.6;
        head.agent_kind = r.7;
        if head.goal.is_empty() {
            head.goal = r.8;
        }
    }
    head.token_stats.add(&tail.token_stats);
    head.tokens_in = head.token_stats.input;
    head.tokens_out = head.token_stats.output + head.token_stats.reason;
    for f in tail.files {
        match head.files.iter_mut().find(|x| x.path == f.path) {
            Some(x) => {
                x.additions += f.additions;
                x.deletions += f.deletions;
            }
            None => head.files.push(f),
        }
    }
    head.chain = chain;
    *prev = head;
}

pub(super) fn status_rank(status: &str) -> u8 {
    match status {
        "running" => 0,
        "waiting" => 1,
        "error" => 2,
        "watching" => 3,
        "idle" => 4,
        "done" | "interrupted" => 5,
        _ => 6,
    }
}
