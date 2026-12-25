use super::*;

pub(super) fn claude_status_dir(root: &ScanRoot) -> Option<PathBuf> {
    if root.runtime != "claude" {
        return None;
    }
    if root.path.ends_with("projects") {
        return root.path.parent().map(|path| path.join("sessions"));
    }
    root.path.ancestors()
        .find(|path| path.ends_with(".claude"))
        .map(|path| path.join("sessions"))
}

pub(crate) fn claude_status_roots(roots: &[ScanRoot]) -> Vec<ScanRoot> {
    let mut seen = HashSet::new();
    roots
        .iter()
        .filter_map(claude_status_dir)
        .filter(|path| seen.insert(path.clone()))
        .map(|path| ScanRoot {
            path,
            runtime: String::new(),
            kind: "claude-status".into(),
        })
        .collect()
}

#[derive(Clone, Copy, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "lowercase")]
pub(super) enum ClaudeStatus {
    Idle,
    Busy,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct ClaudeSessionRecord {
    pub(super) pid: u32,
    pub(super) session_id: String,
    pub(super) proc_start: Option<String>,
    pub(super) status: ClaudeStatus,
    pub(super) updated_at: Option<u64>,
    pub(super) status_updated_at: Option<u64>,
    #[serde(skip)]
    pub(super) stopped: bool,
}

impl ClaudeSessionRecord {
    pub(super) fn alive(&self, proc_root: Option<&Path>) -> bool {
        if let Some(proc_root) = proc_root {
            self.proc_start.as_deref().is_some_and(|start| {
                fs::read_to_string(proc_root.join(self.pid.to_string()).join("stat"))
                    .ok()
                    .and_then(|stat| {
                        // comm に空白や括弧が入る。最後の ')' の後は field 3 から。
                        let mut fields = stat.rsplit_once(')')?.1.split_whitespace();
                        let state = fields.next()?;
                        Some(!matches!(state, "Z" | "X") && fields.nth(18) == Some(start))
                    })
                    .unwrap_or(false)
            })
        } else {
            cfg!(any(windows, target_os = "macos")) && crate::sys::pid_alive(self.pid)
        }
    }
}

#[derive(Default)]
pub(super) struct ClaudeSessions {
    pub(super) proc_root: Option<PathBuf>,
    pub(super) records: HashMap<u32, ClaudeSessionRecord>,
    pub(super) statuses: HashMap<String, ClaudeStatus>,
}

pub(crate) struct ClaudeStatuses {
    pub(super) dirs: HashMap<PathBuf, ClaudeSessions>,
    pub(super) next_check: Instant,
}

impl ClaudeStatuses {
    pub(crate) fn new(now: Instant) -> Self {
        Self { dirs: HashMap::new(), next_check: now + CLAUDE_STATUS_REFRESH }
    }

    pub(crate) fn deadline(&self) -> Option<Instant> {
        (!self.dirs.is_empty()).then_some(self.next_check)
    }

    pub(super) fn status(&self, dir: &Path, id: &str) -> Option<ClaudeStatus> {
        self.dirs.get(dir)?.statuses.get(id).copied()
    }

    pub(crate) fn refresh(
        &mut self,
        roots: &[ScanRoot],
        changed: &HashSet<PathBuf>,
        fallback: &HashSet<PathBuf>,
        now: Instant,
        proc_root: impl Fn(&Path) -> Option<PathBuf>,
    ) -> bool {
        let previous = self.dirs.len();
        self.dirs.retain(|dir, _| roots.iter().any(|root| root.kind == "claude-status" && &root.path == dir));
        let mut updated = previous != self.dirs.len();
        let due = now >= self.next_check;
        if due {
            self.next_check = now + CLAUDE_STATUS_REFRESH;
        }
        for root in roots.iter().filter(|root| root.kind == "claude-status") {
            let first = !self.dirs.contains_key(&root.path);
            let sessions = self.dirs.entry(root.path.clone()).or_insert_with(|| ClaudeSessions {
                proc_root: proc_root(&root.path),
                ..ClaudeSessions::default()
            });
            let refresh_records = first || changed.contains(&root.path);
            if refresh_records || due && fallback.contains(&root.path) {
                sessions.reload(&root.path, refresh_records);
            } else if !due || !sessions.recheck_busy() {
                continue;
            }
            let statuses = sessions.effective_statuses();
            if statuses != sessions.statuses {
                sessions.statuses = statuses;
                updated = true;
            }
        }
        updated
    }
}

pub(crate) fn claude_proc_root(_dir: &Path) -> Option<PathBuf> {
    #[cfg(target_os = "linux")]
    return Some(PathBuf::from("/proc"));
    #[cfg(windows)]
    return wsl_linux_path(_dir).map(|(distro, _)| PathBuf::from(format!(r"\\wsl.localhost\{distro}\proc")));
    #[cfg(not(any(target_os = "linux", windows)))]
    None
}

impl ClaudeSessions {
    pub(super) fn reload(&mut self, dir: &Path, check_idle: bool) {
        let mut records = HashMap::new();
        for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
            let path = entry.path();
            if path.extension().is_none_or(|ext| ext != "json") {
                continue;
            }
            let Some(pid) = path.file_stem().and_then(|name| name.to_str()).and_then(|name| name.parse::<u32>().ok()) else {
                continue;
            };
            let Some(mut record) = fs::File::open(&path).ok().and_then(|file| {
                serde_json::from_reader::<_, ClaudeSessionRecord>(BufReader::new(file).take(16 * 1024)).ok()
            }) else {
                continue;
            };
            if pid == 0 || record.pid != pid {
                continue;
            }
            // 監視中に終わった busy は、ログが新しくても実行中に戻さない。
            if (record.status == ClaudeStatus::Busy || check_idle)
                && !record.alive(self.proc_root.as_deref())
            {
                if record.status != ClaudeStatus::Busy || !self.records.get(&pid).is_some_and(|old| {
                    old.status == ClaudeStatus::Busy
                        && old.session_id == record.session_id && old.proc_start == record.proc_start
                }) {
                    continue;
                }
                record.stopped = true;
            }
            records.insert(pid, record);
        }
        self.records = records;
    }

    fn recheck_busy(&mut self) -> bool {
        let mut stopped = false;
        for record in self.records.values_mut() {
            if record.status == ClaudeStatus::Busy
                && !record.stopped && !record.alive(self.proc_root.as_deref())
            {
                record.stopped = true;
                stopped = true;
            }
        }
        stopped
    }

    pub(super) fn effective_statuses(&self) -> HashMap<String, ClaudeStatus> {
        let mut statuses = HashMap::new();
        for record in self.records.values() {
            let at = record.status_updated_at.or(record.updated_at).unwrap_or_default();
            let status = if record.stopped { ClaudeStatus::Idle } else { record.status };
            let state = (!record.stopped, at, status);
            statuses.entry(record.session_id.clone()).and_modify(|current| {
                *current = state.max(*current);
            }).or_insert(state);
        }
        statuses.into_iter().map(|(id, (_, _, status))| (id, status)).collect()
    }
}

pub(super) fn apply_claude_status(agent: &mut Agent, status: ClaudeStatus) {
    agent.status = if !agent.permit.kind.is_empty() {
        "waiting"
    } else {
        match status {
            ClaudeStatus::Busy => "running",
            ClaudeStatus::Idle => "idle",
        }
    }.into();
}
