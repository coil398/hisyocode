//! 通常のスレッドを起動して最初の依頼と設定を保存する。

use std::path::Path;

use super::{
    AgentError, AgentEvent, ItemKind, PromptPart, ProviderId, StartParams, Supervisor, ThreadId,
    TurnOptions,
};
use crate::session::{PermissionMode, TurnItem};
use crate::threads::{MetaStore, ThreadKey};
use crate::{dlog, event_replay, events, storage};

pub fn start_thread(
    supervisor: &Supervisor,
    home: &Path,
    provider: &ProviderId,
    mut params: StartParams,
    prompt: String,
    title: Option<&str>,
    reserved: Option<ThreadId>,
) -> Result<ThreadId, AgentError> {
    let permission = params.permission_mode.clone();
    let supervised = permission == PermissionMode::Supervised;
    params.initial_prompt = (!supervised).then(|| prompt.clone());
    let id = match reserved {
        Some(id) => id,
        None => supervisor.reserve_thread_id()?,
    };
    if let Err(error) = supervisor.start_reserved(provider, params, id.clone()) {
        if !matches!(error, AgentError::SupervisorOutcomeUnknown { .. })
            || !confirmed_start(supervisor, home, provider, &id)
        {
            return Err(error);
        }
    }

    if supervised {
        // Claude の SessionStart フックが終わるまでは、承認方法の制御要求に応答しない。
        let sent = if supervisor.is_resident() {
            let send_id = crate::work_split::UuidString::new_v4().to_string();
            let after = supervisor
                .last_event_seq(&id)
                .map_err(|error| AgentError::SupervisorOutcomeUnknown {
                    message: format!(
                        "スレッド {} の初回送信を開始できませんでした（{error}）",
                        id.as_str()
                    ),
                })?
                .unwrap_or(0);
            let result = supervisor.send_prompt_with_options(
                &id,
                &[PromptPart::Text(prompt.clone())],
                &TurnOptions {
                    send_id: Some(send_id.clone()),
                    ..Default::default()
                },
            );
            match result {
                Err(AgentError::SupervisorOutcomeUnknown { .. })
                    if supervisor.events_since(&id, after).is_ok_and(|window| {
                        window
                            .events
                            .iter()
                            .any(|event| observed_send(event, &send_id, &prompt))
                    }) =>
                {
                    Ok(())
                }
                result => result,
            }
        } else {
            supervisor.send(&id, &prompt)
        };
        if let Err(error) = sent {
            if !matches!(error, AgentError::SupervisorOutcomeUnknown { .. }) {
                if supervisor.stop(&id).is_err() {
                    dlog::kv("thread.launch_cleanup", &[("status", "stop_failed")]);
                }
                hide_if_empty(supervisor, home, &id);
            }
            return Err(error);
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
    Ok(id)
}

pub(super) fn confirmed_start(
    supervisor: &Supervisor,
    home: &Path,
    provider: &ProviderId,
    id: &ThreadId,
) -> bool {
    supervisor
        .start_meta_current(id)
        .is_ok_and(|meta| meta.is_some_and(|(actual, _, _)| &actual == provider))
        || event_replay::load_meta(home, id.as_str()).is_some_and(|meta| {
            meta.agent == provider.as_str()
                && events::load(home, id.as_str()).is_ok_and(|records| {
                    records
                        .iter()
                        .any(|record| matches!(record.event, AgentEvent::Started { .. }))
                })
        })
}

pub(crate) fn observed_send(event: &super::ThreadEvent, send_id: &str, prompt: &str) -> bool {
    let AgentEvent::Item {
        item_id,
        kind: ItemKind::UserMessage,
        text,
        ..
    } = &event.event
    else {
        return false;
    };
    if let Some(observed) = item_id.strip_prefix(super::SEND_ITEM_PREFIX) {
        return observed == send_id;
    }
    let prompt = super::bound(super::prompt::side_input(prompt), super::ITEM_TEXT_MAX_BYTES);
    super::prompt::side_input(crate::agent_projects::strip_prompt(text)) == prompt
}

/// 同じプロバイダー・フォルダ・場所・アカウントで最後に動いたスレッドの承認方法。
/// 一番新しい1件だけを見る。その1件の承認方法が保存されていなければ None。
pub fn previous_permission(
    supervisor: &Supervisor,
    home: &Path,
    provider: &str,
    cwd: &Path,
    location: &super::location::Location,
    account: Option<&str>,
) -> Option<PermissionMode> {
    let store = MetaStore::load(home).ok()?;
    let account = account.filter(|name| !name.trim().is_empty());
    let cwd = cwd.to_string_lossy();
    let live: std::collections::HashMap<String, event_replay::ThreadMeta> = supervisor
        .list()
        .iter()
        .filter_map(|info| event_replay::live_meta(supervisor, info))
        .map(|meta| (meta.thread_id.clone(), meta))
        .collect();
    let mut ids: std::collections::BTreeSet<String> =
        event_replay::list_thread_ids(home).into_iter().collect();
    ids.extend(live.keys().cloned());
    let (_, newest) =
        ids.into_iter()
            .filter_map(|id| {
                let meta = live
                    .get(&id)
                    .cloned()
                    .or_else(|| event_replay::load_meta(home, &id))?;
                let saved = store.threads.get(&ThreadKey::for_runtime(provider, &id));
                let same = meta.agent == provider
                    && !meta.side_session
                    && !saved.is_some_and(|saved| saved.side_session)
                    && !crate::threads::is_deleted(saved)
                    && meta.location.clone().unwrap_or_default() == *location
                    && meta
                        .account_profile
                        .as_deref()
                        .filter(|name| !name.trim().is_empty())
                        == account
                    && meta.cwd.as_deref().is_some_and(|folder| {
                        crate::workspaces::same_folder(folder, &cwd, location)
                    });
                if !same {
                    return None;
                }
                // 最後に会話が動いた時刻で比べる。実行中ならメモリ上の会話、なければログから取る。
                // 再開しただけのスレッドはメモリに会話がないので、ログの時刻になる。
                // 起動直後でログもまだなければ、いま動き始めたものとする。
                let running = live.contains_key(&id);
                let active = running
                    .then(|| {
                        supervisor
                            .events_since(&ThreadId(id.clone()), 0)
                            .ok()
                            .and_then(|window| events::last_conversation_at(&window.events))
                    })
                    .flatten()
                    .or_else(|| events::logged_activity_at(home, &id))
                    .or_else(|| running.then(storage::now_ms))?;
                Some((active, id))
            })
            .max()?;
    store
        .threads
        .get(&ThreadKey::for_runtime(provider, &newest))?
        .permission_mode
        .clone()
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
