//! 通常のスレッドを起動して最初の依頼と設定を保存する。

use std::path::Path;

use super::{ProviderId, StartParams, Supervisor, ThreadId};
use crate::session::{PermissionMode, TurnItem};
use crate::threads::{MetaStore, ThreadKey};
use crate::{account_profiles, dlog, event_replay, events, storage};

pub fn start_thread(
    supervisor: &Supervisor,
    home: &Path,
    provider: &ProviderId,
    mut params: StartParams,
    prompt: String,
    title: Option<&str>,
    reserved: Option<ThreadId>,
) -> Result<ThreadId, String> {
    let location = params.location.clone();
    let account = params.account_profile.clone();
    let permission = params.permission_mode.clone();
    let supervised = permission == PermissionMode::Supervised;
    params.initial_prompt = (!supervised).then(|| prompt.clone());
    let id = match reserved {
        Some(id) => supervisor.start_reserved(provider, params, id),
        None => supervisor.start(provider, params),
    }
    .map_err(|error| error.to_string())?;

    if supervised {
        // Claude の SessionStart フックが終わるまでは、承認方法の制御要求に応答しない。
        if let Err(error) = supervisor.send(&id, &prompt) {
            if supervisor.stop(&id).is_err() {
                dlog::kv("thread.launch_cleanup", &[("status", "stop_failed")]);
            }
            hide_if_empty(supervisor, home, &id);
            return Err(error.to_string());
        }
    }
    if let Err(error) = crate::threads::remember_launch_permission(
        home,
        &id,
        provider.as_str(),
        permission,
        storage::now_ms(),
    ) {
        dlog::err("thread.permission", &format!("thread={} {error}", id.0));
    }
    if let Some(title) = title.map(str::trim).filter(|title| !title.is_empty()) {
        let key = ThreadKey::for_runtime(provider.as_str(), &id.0);
        if let Err(error) = MetaStore::edit_saved(home, |store| {
            let undo = store.set_title(key.clone(), title, storage::now_ms());
            let changed = store.threads.get(&key) != undo.previous.as_ref();
            ((), changed)
        }) {
            dlog::err("thread.title", &format!("thread={} {error}", id.0));
        }
    }
    account_profiles::remember_launch(home, provider.as_str(), &location, account.as_deref());
    Ok(id)
}

/// 本文が入った会話は残し、空の会話はイベントファイルとログを残して一覧から隠す。
pub fn hide_if_empty(supervisor: &Supervisor, home: &Path, id: &ThreadId) {
    let info = supervisor
        .list()
        .into_iter()
        .find(|info| info.thread_id == *id);
    let live = info
        .as_ref()
        .and_then(|info| event_replay::live_meta(supervisor, info));
    if live.is_none() && !event_replay::list_thread_ids(home).contains(&id.0) {
        return;
    }
    let saved = event_replay::load_meta(home, &id.0);
    let Ok(mut records) = events::load(home, &id.0) else {
        return;
    };
    if info.is_some() {
        let seq = records.last().map_or(0, |event| event.seq);
        let Ok(tail) = supervisor.events_since(id, seq) else {
            return;
        };
        records.extend(tail.events);
    }
    let session =
        event_replay::session_from_events(&id.0, live.as_ref().or(saved.as_ref()), &records);
    if session
        .turns
        .iter()
        .flat_map(|turn| &turn.items)
        .any(|item| {
            matches!(
                item,
                TurnItem::UserMessage { .. } | TurnItem::Attachment { .. }
            )
        })
    {
        return;
    }
    event_replay::hide_if_no_prompt(home, &id.0);
}
