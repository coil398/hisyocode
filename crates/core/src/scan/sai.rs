use super::*;

/// sai の run.json 探索。<dir>/.sai/runs/<id>/run.json を探す。
/// .sai はプロジェクトルート直下にしか置かれないので、.git/.sai を持つ
/// ディレクトリ(=プロジェクトルート)より深くは降りない。9P 越しの
/// WSL ファイルシステムでも全ファイル列挙せずに済む。
pub(super) fn walk_sai_runs(root: &Path, now: u128) -> Vec<Cand> {
    let mut out = Vec::new();
    let mut stack = vec![(root.to_path_buf(), 0usize)];
    let mut visited = HashMap::new();
    while let Some((dir, depth)) = stack.pop() {
        if depth > MAX_DEPTH + 4 || !visit_session_dir(&dir, depth, &mut visited) {
            continue;
        }
        if dir.file_name().and_then(|n| n.to_str()) == Some(".sai") {
            collect_sai_run_jsons(&dir, now, &mut out);
        }
        let Ok(rd) = fs::read_dir(&dir) else {
            continue;
        };
        let mut boundary = false;
        let mut subs = Vec::new();
        for e in rd.flatten() {
            let name = e.file_name();
            let name = name.to_str().unwrap_or("");
            let path = e.path();
            let ft = e.file_type().and_then(|kind| {
                if kind.is_symlink() { fs::metadata(&path).map(|meta| meta.file_type()) } else { Ok(kind) }
            }).map(|kind| (kind.is_dir(), kind.is_file())).unwrap_or_default();
            if name == ".git" && ft.0 || name == ".sai" && ft.0 {
                boundary = true;
                if name == ".sai" {
                    collect_sai_run_jsons(&path, now, &mut out);
                }
            } else if name == ".git" && ft.1 {
                boundary = true;
            } else if ft.0 && !name.starts_with('.') && !skip_dir(name) {
                subs.push(path);
            }
        }
        if boundary {
            continue;
        }
        for s in subs {
            stack.push((s, depth + 1));
        }
    }
    // 新しい順に400件まで(走査順打ち切りだと新しい run が番外に落ちる)
    out.sort_by(|a, b| b.mtime.cmp(&a.mtime));
    out.truncate(400);
    out
}

fn collect_sai_run_jsons(sai_dir: &Path, now: u128, out: &mut Vec<Cand>) {
    let Ok(runs) = fs::read_dir(sai_dir.join("runs")) else {
        return;
    };
    for r in runs.flatten() {
        let p = r.path().join("run.json");
        let Ok(meta) = fs::metadata(&p) else {
            continue;
        };
        if meta.len() == 0 {
            continue;
        }
        let modified = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_millis())
            .unwrap_or(0);
        if now.saturating_sub(modified) > walk_ms() {
            continue;
        }
        out.push(Cand {
            path: p,
            mtime: modified,
            len: meta.len(),
        });
    }
}

// sai(SuperAIAgent)の run.json — RunRecord { id,status,task,cwd,pid,model,createdAt,updatedAt,result,error }
pub(super) fn parse_sai_run(path: &Path, modified: u128, now: u128) -> Option<Agent> {
    let raw = fs::read_to_string(path).ok()?;
    let v: Value = serde_json::from_str(&raw).ok()?;
    let rid = v.get("id").and_then(|x| x.as_str())?.to_string();
    let cwd = v.get("cwd").and_then(|x| x.as_str()).unwrap_or("").to_string();
    let task = v.get("task").and_then(|x| x.as_str()).unwrap_or("");
    let model = v
        .get("model")
        .and_then(|x| x.as_str())
        .unwrap_or_default()
        .to_string();
    let created = v
        .get("createdAt")
        .and_then(|x| x.as_str())
        .and_then(datetime_ms)
        .unwrap_or(modified as u64);
    let beat = v
        .get("updatedAt")
        .and_then(|x| x.as_str())
        .and_then(datetime_ms)
        .unwrap_or(modified as u64)
        .max(created);
    let raw_status = v.get("status").and_then(|x| x.as_str()).unwrap_or("");
    let pid = v
        .get("pid")
        .and_then(|x| x.as_u64())
        .map(|p| p as u32)
        .filter(|p| *p > 0);
    // run.json が running のまま残ってもプロセスが死んでいれば放置された残骸
    let alive = pid.map(pid_alive).unwrap_or(false);
    let fresh = now.saturating_sub(beat as u128) < RUNNING_MS;
    let status = match raw_status {
        "running" => {
            if alive && fresh {
                "running"
            } else if alive {
                "waiting"
            } else {
                "idle"
            }
        }
        "waiting_approval" => {
            if alive {
                "waiting"
            } else {
                "idle"
            }
        }
        "failed" => "error",
        // cancelled を done にすると session 側が Completed になる。
        "cancelled" => "interrupted",
        "completed" => "done",
        _ => "idle",
    };
    let result_text = v.get("result").and_then(|x| x.as_str());
    let error_text = v
        .get("error")
        .and_then(|x| x.as_str())
        .filter(|s| !s.is_empty());
    let last = error_text.or(result_text).unwrap_or("—");
    let mut turns = Vec::new();
    if !task.is_empty() {
        turns.push(Turn {
            id: format!("{rid}:user"),
            at: created,
            role: "user".into(),
            text: task.to_string(),
            reasoning: String::new(),
            images: vec![],
        });
    }
    if let Some(text) = result_text.filter(|s| !s.is_empty()) {
        turns.push(Turn {
            id: format!("{rid}:assistant"),
            at: beat,
            role: "assistant".into(),
            text: text.to_string(),
            reasoning: String::new(),
            images: vec![],
        });
    }
    if raw_status == "failed" {
        if let Some(text) = error_text {
            turns.push(Turn {
                id: format!("{rid}:error"),
                at: beat,
                role: "error".into(),
                text: text.to_string(),
                reasoning: String::new(),
                images: vec![],
            });
        }
    }
    let slug = Path::new(&cwd)
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| rid.clone());
    let name = if task.is_empty() {
        slug.clone()
    } else {
        clip(task, 60)
    };
    Some(Agent {
        id: format!("sai:{rid}"),
        name,
        title_from_provider: false,
        slug,
        status: status.into(),
        runtime: "sai".into(),
        model,
        provider: String::new(),
        task: clip(task, 80),
        last_event: clip(last, 100),
        started_at: created,
        last_beat_at: beat,
        tokens_in: 0,
        tokens_out: 0,
        token_stats: TokenUse::default(),
        files: vec![],
        logs: vec![],
        heartbeat: heartbeat_from(&[created, beat], now),
        waiting_notified: false,
        session_id: format!("{cwd}:{rid}"),
        cwd,
        path: path.to_string_lossy().into(),
        turns,
        goal: String::new(),
        thread_goal: None,
        permit: Permit::default(),
        parent_id: String::new(),
        agent_kind: String::new(),
        touching: String::new(),
        host: String::new(),
        host_ip: String::new(),
        host_url: String::new(),
            continues: String::new(),
            chain: vec![],
            head_uuid: String::new(),
            tail_uuid: String::new(),
            first_text: String::new(),
            recorded_branch: None,
            codex: CodexTrace::default(),
            claude: ClaudeTrace::default(),
            grok: GrokTrace::default(),
            opencode: OpenCodeTrace::default(),
    })
}
