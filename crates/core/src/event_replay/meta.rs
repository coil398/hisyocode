use super::*;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ThreadMeta {
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub side_session: bool,
    #[serde(default, alias = "codexProfile", skip_serializing_if = "Option::is_none")]
    pub account_profile: Option<String>,
    pub thread_id: String,
    pub agent: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub location: Option<Location>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub native_session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent: Option<String>,
}

pub fn meta_path(base: &Path, thread_id: &str) -> Result<PathBuf, &'static str> {
    let log = log_path(base, thread_id)?;
    Ok(log.with_extension("meta.json"))
}

pub fn save_meta(base: &Path, meta: &ThreadMeta) -> Result<(), String> {
    let path = meta_path(base, &meta.thread_id).map_err(|e| e.to_string())?;
    let mut touched = TOUCHED_META.lock().unwrap_or_else(|err| err.into_inner());
    write_meta(&path, meta)?;
    touched.remove(&path);
    Ok(())
}

fn write_meta(path: &Path, meta: &ThreadMeta) -> Result<(), String> {
    let dir = path.parent().ok_or_else(|| "meta dir missing".to_string())?;
    events::ensure_dir(dir).map_err(|e| e.to_string())?;
    let bytes = serde_json::to_vec_pretty(meta).map_err(|e| e.to_string())?;
    events::save_atomic(dir, path, &bytes).map_err(|e| e.to_string())
}

#[cfg(test)]
thread_local! {
    pub(super) static META_READS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

pub fn load_meta(base: &Path, thread_id: &str) -> Option<ThreadMeta> {
    let path = meta_path(base, thread_id).ok()?;
    #[cfg(test)]
    META_READS.set(META_READS.get() + 1);
    let raw = fs::read_to_string(path).ok()?;
    serde_json::from_str(&raw).ok()
}

pub fn live_meta(supervisor: &crate::agent::Supervisor, info: &crate::agent::ThreadInfo) -> Option<ThreadMeta> {
    let (provider, params, _) = supervisor.start_meta(&info.thread_id)?;
    Some(ThreadMeta {
        side_session: params.side_session,
        account_profile: params.account_profile,
        thread_id: info.thread_id.0.clone(),
        agent: provider.0,
        cwd: Some(params.cwd.to_string_lossy().into_owned()),
        location: Some(params.location),
        title: info.prompt_title.clone(),
        native_session_id: info.native_session_id.clone(),
        model: params.model,
        parent: None,
    })
}

/// スレッドが最後に使ったモデル。まだ記録がなければ起動時の指定を返す。
pub fn current_model(base: &Path, meta: &ThreadMeta) -> Option<String> {
    let native = (meta.agent == "codex").then_some(meta.native_session_id.as_deref()).flatten().and_then(|id| {
        // Codex の会話 ID は UUIDv7 で、先頭 48 ビットが作成時刻。
        let started_at = uuid::Uuid::parse_str(id).ok().filter(|id| id.get_version_num() == 7)
            .map(|id| (id.as_u128() >> 80) as u64);
        crate::agent::codex::native_transcript(
            base, meta.location.as_ref().unwrap_or(&Location::Native), id,
            meta.account_profile.as_deref(), started_at,
        ).and_then(|path| crate::agent::codex::native_model(&path))
    });
    native.or_else(|| load_meta(base, &meta.thread_id).and_then(|saved| saved.model))
        .or_else(|| meta.model.clone())
}

/// 本文が届かなかったスレッドを一覧から隠す。履歴と入力待ちの内容は保持する。
pub fn hide_if_no_prompt(base: &Path, thread_id: &str) -> bool {
    let Ok(records) = events::load(base, thread_id) else { return false };
    if records.iter().any(|record| matches!(
        &record.event,
        AgentEvent::Item { kind: ItemKind::UserMessage, .. } | AgentEvent::Attachment { .. }
    )) {
        return false;
    }
    let Some(meta) = load_meta(base, thread_id) else { return false };
    let session = session_from_events(thread_id, Some(&meta), &records);
    let key = crate::threads::ThreadKey::of(&session);

    #[derive(Deserialize)]
    struct Draft { #[serde(default)] pub(super) text: String }
    let drafts_path = base.join(".hisyocode").join("drafts.json");
    let drafts: BTreeMap<String, Draft> = match fs::read_to_string(drafts_path) {
        Ok(raw) => match serde_json::from_str(&raw) { Ok(drafts) => drafts, Err(_) => return false },
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => BTreeMap::new(),
        Err(_) => return false,
    };
    if drafts.get(&format!("thread:{}", key.0)).is_some_and(|draft| !draft.text.trim().is_empty()) {
        return false;
    }
    let Ok(queue) = crate::queue::QueueStore::load(base) else { return false };
    if queue.threads.get(&key).is_some_and(|thread| !thread.items.is_empty()) {
        return false;
    }
    let Ok(mut store) = crate::threads::MetaStore::load(base) else { return false };
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_millis() as u64);
    let undo = store.delete(key.clone(), now);
    let meta = store.threads.get(&key).cloned();
    if crate::threads::MetaStore::save_edits(base, &[(undo, meta)], false).is_err() {
        return false;
    }
    crate::dlog::kv("events.hide_empty", &[("thread", thread_id)]);
    true
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MetaHint {
    pub side_session: bool,
    pub account_profile: Option<String>,
    pub agent: String,
    pub cwd: Option<String>,
    pub model: Option<String>,
    pub native_session_id: Option<String>,
    pub location: Option<Location>,
    pub parent: Option<String>,
    pub title: Option<String>,
}

const TOUCHED_META_LIMIT: usize = 512;

static TOUCHED_META: LazyLock<Mutex<HashMap<PathBuf, Option<MetaHint>>>> =
    LazyLock::new(Mutex::default);

pub fn persist(base: &Path, event: &ThreadEvent, hint: Option<&MetaHint>) -> Result<(), String> {
    let meta = touch_meta(base, event, hint);
    append(base, event)?;
    meta
}

pub fn touch_meta(base: &Path, event: &ThreadEvent, hint: Option<&MetaHint>) -> Result<(), String> {
    let path = meta_path(base, &event.thread_id.0).map_err(|e| e.to_string())?;
    let updates_meta = matches!(
        &event.event,
        AgentEvent::Started { .. } | AgentEvent::Title { .. } | AgentEvent::TurnReverted { .. }
    );
    // Keep the cache in step with the disk write and with explicit save_meta calls.
    let mut touched = TOUCHED_META.lock().unwrap_or_else(|err| err.into_inner());
    if !updates_meta && touched.get(&path).is_some_and(|saved| saved.as_ref() == hint) {
        let check_exists = matches!(
            &event.event,
            AgentEvent::TurnStarted { .. } | AgentEvent::TurnCompleted { .. }
                | AgentEvent::Error { .. } | AgentEvent::Exited { .. }
        );
        if !check_exists || path.exists() {
            return Ok(());
        }
        touched.remove(&path);
    }
    let previous = load_meta(base, &event.thread_id.0);
    let mut meta = previous.clone().unwrap_or_else(|| ThreadMeta {
        side_session: false,
        account_profile: hint.and_then(|item| item.account_profile.clone()),
        thread_id: event.thread_id.0.clone(),
        agent: hint
            .map(|item| item.agent.clone())
            .filter(|item| !item.is_empty())
            .unwrap_or_else(|| "unknown".into()),
        cwd: hint.and_then(|item| item.cwd.clone()),
        title: hint.and_then(|item| item.title.clone()),
        native_session_id: hint.and_then(|item| item.native_session_id.clone()),
        model: hint.and_then(|item| item.model.clone()),
        location: None,
        parent: None,
    });
    if let Some(hint) = hint {
        meta.side_session |= hint.side_session;
        if !hint.agent.is_empty() {
            meta.agent = hint.agent.clone();
        }
        if hint.cwd.is_some() {
            meta.cwd = hint.cwd.clone();
        }
        // An account switch writes the record itself. Events the old process is still saving carry the
        // previous account, so only a new process may change it here.
        if hint.account_profile.is_some() && matches!(event.event, AgentEvent::Started { .. }) {
            meta.account_profile.clone_from(&hint.account_profile);
        }
        if meta.model.is_none() {
            meta.model.clone_from(&hint.model);
        }
        if meta.title.is_none() {
            meta.title.clone_from(&hint.title);
        }
        if hint.location.is_some() {
            meta.location.clone_from(&hint.location);
        }
        if hint.parent.is_some() {
            meta.parent.clone_from(&hint.parent);
        }
        if hint.native_session_id.is_some() {
            meta.native_session_id = hint.native_session_id.clone();
        }
    }
    match &event.event {
        AgentEvent::Started {
            native_session_id,
            model,
        } => {
            if !native_session_id.is_empty() {
                meta.native_session_id = Some(native_session_id.clone());
            }
            if !model.is_empty() {
                meta.model = Some(model.clone());
            }
        }
        AgentEvent::Title { title } if !title.trim().is_empty() => {
            meta.title = Some(title.clone());
        }
        AgentEvent::TurnReverted { native_session_id: Some(id), .. } => {
            meta.native_session_id = Some(id.clone());
        }
        _ => {}
    }
    if previous.as_ref() != Some(&meta) {
        write_meta(&path, &meta)?;
    }
    if touched.len() >= TOUCHED_META_LIMIT && !touched.contains_key(&path) {
        touched.clear();
    }
    touched.insert(path, hint.cloned());
    Ok(())
}
