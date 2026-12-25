use super::*;

pub(crate) fn skip_dir(name: &str) -> bool {
    matches!(
        name,
        "node_modules"
            | ".git"
            | ".svn"
            | ".hg"
            | "dist"
            | "build"
            | "target"
            | ".next"
            | ".turbo"
            | ".cache"
            | "Cache"
            | "logs"
            | "log"
            | "vendor"
            | "__pycache__"
            | ".venv"
            | "venv"
            | "coverage"
            | "DerivedData"
            | ".gradle"
            | ".yarn"
            | "tmp"
            | "temp"
            | ".idea"
            | "Pods"
            | "bower_components"
            | "workspaceStorage"
            | "globalStorage"
            | "CachedData"
            | "GPUCache"
            | "Code Cache"
            | "Service Worker"
            | "blob_storage"
            | "CacheStorage"
            | "DawnCache"
            | "GrShaderCache"
            | ".pnpm"
            | ".output"
    )
}

// Windows: WSL distro のホーム UNC (\\wsl.localhost\<distro>\home\<user>) を列挙
#[cfg(windows)]
pub(super) fn wsl_homes() -> (Vec<String>, Vec<PathBuf>) {
    type Homes = (Vec<String>, Vec<PathBuf>);
    static CACHE: Mutex<Option<(Instant, Homes)>> = Mutex::new(None);
    let mut cached = CACHE.lock().unwrap();
    if let Some((_, homes)) = cached.as_ref().filter(|(at, _)| at.elapsed() < Duration::from_secs(120)) {
        return homes.clone();
    }
    let mut distros = Vec::new();
    for base in [r"\\wsl.localhost", r"\\wsl$"] {
        if let Ok(rd) = fs::read_dir(base) {
            for d in rd.flatten() {
                let name = d.file_name().to_string_lossy().into_owned();
                if crate::agent::location::is_user_distro(&name) {
                    distros.push(name);
                }
            }
        }
        if !distros.is_empty() {
            break;
        }
    }
    // 9P サーバによってはルート列挙が空を返すので wsl.exe -l -q にフォールバック
    if distros.is_empty() {
        use crate::agent::location::{capture_wsl, is_user_distro, parse_quiet_distros, quiet_distro_query};
        if let Ok(out) = capture_wsl(&quiet_distro_query().args) {
            for name in parse_quiet_distros(&out) {
                if is_user_distro(&name) {
                    distros.push(name);
                }
            }
        }
    }
    let mut out = Vec::new();
    for d in &distros {
        let before = out.len();
        for base in [r"\\wsl.localhost", r"\\wsl$"] {
            if let Ok(users) = fs::read_dir(format!(r"{base}\{d}\home")) {
                for u in users.flatten() {
                    out.push(u.path());
                }
            }
            if out.len() > before {
                break;
            }
        }
    }
    distros.sort_unstable();
    distros.dedup();
    out.sort_unstable();
    out.dedup();
    crate::dlog::kv(
        "wsl.homes",
        &[
            ("distros", &distros.join(",")),
            ("homes", &out.len().to_string()),
        ],
    );
    let homes = (distros, out);
    *cached = Some((Instant::now(), homes.clone()));
    homes
}

#[derive(Clone, Copy)]
pub(super) enum FileKind {
    Jsonl,
    Json,
    Db,
    SaiRun,
}

pub(crate) fn visit_session_dir(
    path: &Path,
    depth: usize,
    visited: &mut HashMap<PathBuf, usize>,
) -> bool {
    let canonical = fs::canonicalize(path).unwrap_or_else(|_| path.to_owned());
    let shortest = visited.entry(canonical).or_insert(usize::MAX);
    if depth >= *shortest {
        return false;
    }
    *shortest = depth;
    true
}

pub(super) fn walk_files(root: &Path, kind: FileKind, now: u128, history: bool) -> Vec<Cand> {
    if !root.exists() {
        return vec![];
    }
    let mut out = Vec::new();
    // sai の run は <repo>/.sai/runs/<id>/run.json。ghq 配下なら root から深い
    let depth = if matches!(kind, FileKind::SaiRun) {
        MAX_DEPTH + 4
    } else {
        MAX_DEPTH
    };
    let mut visited = HashMap::new();
    let walker = WalkDir::new(root)
        .max_depth(depth)
        .follow_links(true)
        .sort_by(|a, b| a.path_is_symlink().cmp(&b.path_is_symlink()).then_with(|| a.file_name().cmp(b.file_name())))
        .into_iter()
        .filter_entry(|e| {
            if e.file_type().is_dir() {
                if e.depth() == 0 {
                    return visit_session_dir(e.path(), e.depth(), &mut visited);
                }
                let name = e.file_name().to_str().unwrap_or("");
                // sai 探索では .sai 以外の隠し dir は入らない(9P/ネットワーク経由でも軽くする)
                if matches!(kind, FileKind::SaiRun) && name.starts_with('.') && name != ".sai" {
                    return false;
                }
                !skip_dir(name) && visit_session_dir(e.path(), e.depth(), &mut visited)
            } else {
                true
            }
        });
    let mut logged_err = false;
    let mut seen_files = HashSet::new();
    for entry in walker {
        let entry = match entry {
            Ok(e) => e,
            Err(e) => {
                if !logged_err && e.loop_ancestor().is_none() {
                    logged_err = true;
                    crate::dlog::kv(
                        "walk.err",
                        &[("r", &root.to_string_lossy()), ("e", &e.to_string())],
                    );
                }
                continue;
            }
        };
        let path = entry.path();
        if !entry.file_type().is_file() {
            continue;
        }
        let name = path.file_name().and_then(|s| s.to_str()).unwrap_or("");
        let ok = match kind {
            FileKind::Jsonl => path.extension().and_then(|s| s.to_str()) == Some("jsonl"),
            FileKind::Json => {
                path.extension().and_then(|s| s.to_str()) == Some("json") && name != "auth.json"
            }
            FileKind::Db => name == "store.db" || name == "opencode.db",
            FileKind::SaiRun => {
                name == "run.json" && {
                    // <root>/.sai/runs/<runId>/run.json — 親から順に <runId>, runs, .sai
                    let mut a = path.ancestors();
                    a.next();
                    a.next();
                    a.next().and_then(|p| p.file_name()).and_then(|n| n.to_str()) == Some("runs")
                        && a.next().and_then(|p| p.file_name()).and_then(|n| n.to_str())
                            == Some(".sai")
                }
            }
        };
        if !ok {
            continue;
        }
        let meta = match fs::metadata(path) {
            Ok(m) => m,
            Err(_) => continue,
        };
        let len = meta.len();
        if len == 0 {
            continue;
        }
        if matches!(kind, FileKind::Json) && len > MAX_JSON {
            continue;
        }
        // Db は store.db / opencode.db の2名だけで、読むのはインデックス済みテーブル。
        // サイズで弾くと大きい DB の runtime が丸ごと見えなくなる(opencode.db は GB 級になりうる)
        let modified = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_millis())
            .unwrap_or(0);
        if (!history && now.saturating_sub(modified) > walk_ms())
            || !seen_files.insert(fs::canonicalize(path).unwrap_or_else(|_| path.to_owned()))
        {
            continue;
        }
        out.push(Cand {
            path: path.to_path_buf(),
            mtime: modified,
            len,
        });
    }
    // 新しい順に400件まで。走査順で打ち切ると、大量ファイルのある
    // root(codex等)では新しいセッションが番外に落ちて見えなくなる
    out.sort_by(|a, b| b.mtime.cmp(&a.mtime));
    if !history { out.truncate(400); }
    out
}

pub(super) fn take_cached_or_parse(
    mut cands: Vec<Cand>,
    runtime: &str,
    now: u128,
    budget: &mut usize,
    seen: &mut HashSet<String>,
    kind: FileKind,
) -> Vec<Agent> {
    cands.sort_by(|a, b| b.mtime.cmp(&a.mtime));
    let mut out = Vec::new();
    let mut miss = Vec::new();
    {
        let cache = match cache().lock() {
            Ok(c) => c,
            Err(_) => return out,
        };
        for c in cands {
            let key = c.path.to_string_lossy().into_owned();
            seen.insert(key.clone());
            let sidecar = claude_subagent_parent(&c.path, runtime)
                .and_then(|_| file_stamp(&c.path.with_extension("meta.json")));
            if let Some(hit) = cache.files.get(&key) {
                if hit.mtime == c.mtime && hit.len == c.len && hit.sidecar == sidecar {
                    let mut s = hit.agent.clone();
                    touch_status(&mut s, now);
                    out.push(s);
                    continue;
                }
            }
            miss.push((key, c, sidecar));
        }
    }
    for (key, c, sidecar) in miss {
        if *budget == 0 {
            if let Ok(cache) = cache().lock() {
                if let Some(hit) = cache.files.get(&key) {
                    let mut s = hit.agent.clone();
                    touch_status(&mut s, now);
                    out.push(s);
                }
            }
            continue;
        }
        *budget = budget.saturating_sub(1);
        let parsed = match kind {
            FileKind::Jsonl => parse_jsonl(&c.path, runtime, c.mtime, now, false),
            FileKind::Json => parse_json_file(&c.path, runtime, c.mtime, now),
            FileKind::Db => None,
            FileKind::SaiRun => parse_sai_run(&c.path, c.mtime, now),
        };
        if let Some(mut agent) = parsed {
            agent.runtime = runtime.into();
            let slim = slim_agent(&agent);
            if let Ok(mut cache) = cache().lock() {
                cache.files.insert(
                    key,
                    CachedFile {
                        mtime: c.mtime,
                        len: c.len,
                        agent: slim.clone(),
                        sidecar,
                    },
                );
            }
            out.push(slim);
        }
    }
    out
}

fn parse_json_file(path: &Path, runtime: &str, modified: u128, now: u128) -> Option<Agent> {
    let raw = fs::read_to_string(path).ok()?;
    parse_hisyocode(&raw, path, now).or_else(|| parse_loose_json(&raw, path, runtime, modified, now))
}

pub(super) fn prune_idle(mut agents: Vec<Agent>, now: u128) -> Vec<Agent> {
    let keep = keep_ms();
    agents.sort_by(|a, b| {
        status_rank(&a.status)
            .cmp(&status_rank(&b.status))
            .then(b.last_beat_at.cmp(&a.last_beat_at))
    });
    let by_id: HashMap<_, _> = agents.iter().enumerate().map(|(i, agent)| {
        (scan_session_id(agent), i)
    }).collect();
    let roots: Vec<_> = agents.iter().enumerate().map(|(i, _)| {
        let mut root = i;
        // Native links are acyclic. Bound the walk even if a damaged log contains a cycle.
        for _ in 0..agents.len() {
            let Some(&parent) = by_id.get(agents[root].parent_id.as_str()) else { return root };
            root = parent;
        }
        i
    }).collect();
    let mut retained = HashSet::new();
    // idle 枠はランタイムごとに数える。子を含むツリーは親の枠を使う。
    let idle_cap = if keep == 0 { 40u32 } else { 8u32 };
    let mut idle_left: HashMap<_, u32> = HashMap::new();
    for (s, &root) in agents.iter().zip(&roots) {
        if matches!(s.status.as_str(), "running" | "waiting" | "error") {
            retained.insert(root);
            continue;
        }
        if retained.contains(&root) || (keep > 0 && now.saturating_sub(s.last_beat_at as u128) > keep) {
            continue;
        }
        let left = idle_left.entry(agents[root].runtime.as_str()).or_insert(idle_cap);
        if *left > 0 {
            *left -= 1;
            retained.insert(root);
        }
    }
    agents.into_iter().zip(roots).filter_map(|(agent, root)| {
        retained.contains(&root).then_some(agent)
    }).collect()
}

pub(super) fn scan_sqlite_walk(
    root: PathBuf,
    runtime: &str,
    now: u128,
    budget: &mut usize,
    seen: &mut HashSet<String>,
    history: bool,
) -> Vec<Agent> {
    scan_database_candidates(walk_files(&root, FileKind::Db, now, history), runtime, now, budget, seen, false, history)
}

pub(super) fn db_candidate(path: PathBuf) -> Option<Cand> {
    let meta = fs::metadata(&path).ok()?;
    if !meta.is_file() || meta.len() == 0 {
        return None;
    }
    let wal_mtime = fs::metadata(wal_path(&path)).ok().and_then(|meta| meta.modified().ok());
    let recent = meta.modified().ok().max(wal_mtime)?;
    let mtime = recent.duration_since(UNIX_EPOCH).ok()?.as_millis();
    Some(Cand { path, mtime, len: meta.len() })
}

pub(super) fn scan_database_candidates(
    candidates: impl IntoIterator<Item = Cand>,
    runtime: &str,
    now: u128,
    budget: &mut usize,
    seen: &mut HashSet<String>,
    opencode_file: bool,
    history: bool,
) -> Vec<Agent> {
    let mut out = Vec::new();
    for c in candidates {
        if history {
            let key = fs::canonicalize(&c.path).unwrap_or_else(|_| c.path.clone());
            if seen.insert(key.to_string_lossy().into_owned()) {
                match scan_opencode_db(&c.path, now, true) {
                    Ok(agents) => out.extend(agents),
                    Err(error) => crate::dlog::kv("terminal_history.opencode", &[
                        ("path", &c.path.to_string_lossy()), ("error", &error.to_string()),
                    ]),
                }
            }
            continue;
        }
        let key = c.path.to_string_lossy().into_owned();
        seen.insert(key.clone());
        // WAL モードでは書き込みは -wal に行き本体の mtime は checkpoint まで動かない
        let wal_mtime = fs::metadata(wal_path(&c.path))
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_millis())
            .unwrap_or(0);
        let mtime = c.mtime.max(wal_mtime);
        let mut stale_hit: Option<Vec<Agent>> = None;
        if let Ok(cache) = cache().lock() {
            if let Some(hit) = cache.dbs.get(&key) {
                if hit.mtime == mtime && hit.len == c.len {
                    for mut s in hit.agents.clone() {
                        touch_status(&mut s, now);
                        out.push(s);
                    }
                    continue;
                }
                stale_hit = Some(hit.agents.clone());
            }
        }
        if *budget == 0 {
            if let Some(agents) = stale_hit {
                for mut s in agents {
                    touch_status(&mut s, now);
                    out.push(s);
                }
            }
            continue;
        }
        *budget = budget.saturating_sub(1);
        let name = c.path.file_name().and_then(|s| s.to_str()).unwrap_or("");
        let mut agents = if opencode_file || name == "opencode.db" {
            scan_opencode_db(&c.path, now, false).unwrap_or_default()
        } else if runtime == "cursor" && name == "state.vscdb" {
            match scan_cursor_desktop(&c.path, now) {
                Ok(agents) => agents,
                Err(error) => {
                    crate::dlog::kv("scan.cursor.list", &[("path", &key), ("err", &error.to_string())]);
                    out.extend(stale_hit.into_iter().flatten());
                    continue;
                }
            }
        } else if let Some(mut agent) = scan_cursor_store(&c.path, runtime, c.mtime, now) {
            agent.runtime = runtime.into();
            vec![agent]
        } else {
            vec![]
        };
        for s in &mut agents {
            s.logs.clear();
            s.turns.clear();
        }
        if let Ok(mut cache) = cache().lock() {
            cache.dbs.insert(
                key,
                CachedDb {
                    mtime,
                    len: c.len,
                    agents: agents.clone(),
                },
            );
        }
        out.extend(agents);
    }
    out
}

pub(super) fn scan_jsonl(
    root: PathBuf,
    runtime: &str,
    now: u128,
    budget: &mut usize,
    seen: &mut HashSet<String>,
    history: bool,
) -> Vec<Agent> {
    let candidates = walk_files(&root, FileKind::Jsonl, now, history);
    if history {
        return candidates.into_iter().filter_map(|candidate| {
            parse_jsonl_mode(&candidate.path, runtime, candidate.mtime, now, JsonlMode::TerminalList)
        }).collect();
    }
    take_cached_or_parse(
        candidates,
        runtime,
        now,
        budget,
        seen,
        FileKind::Jsonl,
    )
}

pub(super) fn scan_json_dir(
    root: PathBuf,
    runtime: &str,
    now: u128,
    budget: &mut usize,
    seen: &mut HashSet<String>,
    history: bool,
) -> Vec<Agent> {
    if history {
        return Vec::new();
    }
    take_cached_or_parse(
        walk_files(&root, FileKind::Json, now, false),
        runtime,
        now,
        budget,
        seen,
        FileKind::Json,
    )
}
