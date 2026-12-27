//! 通常のスレッドを起動して最初の依頼と設定を保存する。

use std::path::Path;

use super::{
    AgentError, AgentEvent, ItemKind, PromptPart, ProviderId, StartParams, Supervisor, ThreadId,
    TurnOptions,
};
use crate::session::{PermissionMode, TurnItem};
use crate::threads::{MetaStore, ThreadKey};
use crate::{dlog, event_replay, events};

/// `launcher` はこのスレッドを始めさせたスレッド。一覧で親の下に並べるために保存する。
#[allow(clippy::too_many_arguments)]
pub fn start_thread(
    supervisor: &Supervisor,
    home: &Path,
    provider: &ProviderId,
    mut params: StartParams,
    prompt: String,
    title: Option<&str>,
    reserved: Option<ThreadId>,
    launcher: Option<ThreadKey>,
) -> Result<ThreadId, AgentError> {
    let permission = params.permission_mode.clone();
    let supervised = permission == PermissionMode::Supervised;
    params.initial_prompt = (!supervised).then(|| prompt.clone());
    let id = match reserved {
        Some(id) => id,
        None => supervisor.reserve_thread_id()?,
    };
    let key = ThreadKey::for_runtime(provider.as_str(), &id.0);
    // 開始の知らせで一覧に出る前に、親と Codex の選択を一緒に保存する。
    let selected = provider.as_str() == "codex" && (params.model.is_some() || params.effort.is_some());
    let mut rollback = None;
    if launcher.is_some() || selected {
        match MetaStore::edit_saved(home, |store| {
            let before = store.threads.get(&key).cloned();
            let meta = store.threads.entry(key.clone()).or_default();
            if meta.launched_by.is_none() {
                meta.launched_by = launcher;
            }
            if selected && meta.model_override.is_none() && meta.effort.is_none() {
                meta.model_override.clone_from(&params.model);
                meta.effort.clone_from(&params.effort);
            }
            if before.as_ref() == Some(meta) {
                return (None, false);
            }
            meta.changed_at = crate::sys::now_ms();
            let undo = crate::threads::Undo { key: key.clone(), previous: Some(meta.clone()) };
            (Some((undo, before)), true)
        }) {
            Ok(edit) => rollback = edit,
            Err(error) => dlog::err("thread.launch_settings", &format!("thread={} {error}", id.0)),
        }
    }
    if let Err(error) = supervisor.start_reserved(provider, params, id.clone()) {
        let unknown = matches!(error, AgentError::SupervisorOutcomeUnknown { .. });
        if !unknown || !confirmed_start(supervisor, home, provider, &id) {
            if let Some(edit) = rollback.filter(|_| !unknown) {
                if let Err(error) = MetaStore::save_edits(home, &[edit], true) {
                    dlog::err("thread.launch_rollback", &format!("thread={} {error}", id.0));
                }
            }
            return Err(error);
        }
    }

    if supervised {
        // Claude の SessionStart フックが終わるまでは、承認方法の制御要求に応答しない。
        let sent = if supervisor.is_resident() {
            let send_id = crate::project::work_split::UuidString::new_v4().to_string();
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
        crate::sys::now_ms(),
    ) {
        dlog::err("thread.permission", &format!("thread={} {error}", id.0));
    }
    if let Some(title) = title.map(str::trim).filter(|title| !title.is_empty()) {
        if let Err(error) = MetaStore::edit_saved(home, |store| {
            let undo = store.set_title(key.clone(), title, crate::sys::now_ms());
            let changed = store.threads.get(&key) != undo.previous.as_ref();
            ((), changed)
        }) {
            dlog::err("thread.title", &format!("thread={} {error}", id.0));
        }
    }
    Ok(id)
}

/// `launcher` の会話に残る `hisyocode_thread_launch` の結果から始めたスレッドを集め、
/// 始めた側の記録がないものに `launcher` を保存する。`threads` は会話の履歴を持つスレッドの ID。
pub fn restore_launched(home: &Path, threads: &[String], launcher: &ThreadKey) -> Result<Vec<ThreadKey>, String> {
    let mut launched = Vec::new();
    for thread in threads {
        launched.extend(launched_threads(&events::load(home, thread)?).into_iter().filter_map(|id| {
            let meta = event_replay::load_meta(home, &id)?;
            Some(ThreadKey::for_runtime(&meta.agent, &id))
        }));
    }
    launched.retain(|key| key != launcher && !threads.iter().any(|id| key.0.ends_with(&format!("/{id}"))));
    let restored = MetaStore::edit_saved(home, |store| {
        launched.retain(|key| store.threads.get(key).is_none_or(|meta| meta.launched_by.is_none()));
        for key in &launched {
            store.set_launched_by(key.clone(), Some(launcher.clone()), crate::sys::now_ms());
        }
        let changed = !launched.is_empty();
        (launched, changed)
    })?;
    dlog::kv("thread.launched_by_restored", &[("thread", &launcher.0), ("count", &restored.len().to_string())]);
    Ok(restored)
}

fn launched_threads(records: &[super::ThreadEvent]) -> std::collections::BTreeSet<String> {
    let mut calls = std::collections::HashSet::new();
    let mut threads = std::collections::BTreeSet::new();
    for record in records {
        let AgentEvent::Item { item_id, kind, text, .. } = &record.event else { continue };
        match kind {
            ItemKind::ToolCall => {
                let name = text.split_whitespace().next().unwrap_or("");
                if name.strip_prefix("mcp__hisyocode__").unwrap_or(name) == "hisyocode_thread_launch" {
                    calls.insert(item_id);
                }
            }
            ItemKind::Other { name } if name == "tool_result" && calls.contains(item_id) => {
                let result = serde_json::from_str::<serde_json::Value>(text).unwrap_or_default();
                if let Some(id) = result["thread_id"].as_str().filter(|id| !id.starts_with('@')) {
                    threads.insert(id.to_owned());
                }
            }
            _ => {}
        }
    }
    threads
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
                        crate::project::workspaces::same_folder(folder, &cwd, location)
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
                    .or_else(|| running.then(crate::sys::now_ms))?;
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

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::super::{FakeAdapter, FakeScript, ItemPhase, ThreadEvent};
    use super::*;

    fn params(home: &Path) -> StartParams {
        StartParams {
            project: None,
            side_session: false,
            account_profile: None,
            cwd: home.to_owned(),
            additional_folders: vec![],
            model: None,
            permission_mode: PermissionMode::Auto,
            initial_prompt: None,
            resume_native_id: None,
            fork_from_native_id: None,
            effort: None,
            service_tier: None,
            location: super::super::location::Location::Native,
        }
    }

    #[test]
    fn the_launcher_is_saved_before_the_thread_appears_without_linking_the_processes() {
        let home = tempfile::tempdir().unwrap();
        let home = home.path();
        let supervisor = Supervisor::new(vec![Arc::new(FakeAdapter::new(FakeScript::new("native")))]);
        let provider = ProviderId("fake".into());
        let parent = supervisor.start(&provider, params(home)).unwrap();
        let launcher = ThreadKey::for_runtime("fake", parent.as_str());
        let (send, receive) = std::sync::mpsc::channel();
        let observed_home = home.to_owned();
        supervisor.subscribe(Arc::new(move |event| {
            if matches!(event.event, AgentEvent::Started { .. }) {
                let key = ThreadKey::for_runtime("fake", event.thread_id.as_str());
                let _ = send.send(MetaStore::load(&observed_home).unwrap().threads.get(&key).and_then(|meta| meta.launched_by.clone()));
            }
        }));

        let child = start_thread(
            &supervisor, home, &provider, params(home), "依頼".into(), None, None, Some(launcher.clone()),
        ).unwrap();

        assert_eq!(receive.recv_timeout(std::time::Duration::from_secs(5)).unwrap(), Some(launcher.clone()));
        let saved = MetaStore::load(home).unwrap();
        let meta = &saved.threads[&ThreadKey::for_runtime("fake", child.as_str())];
        assert_eq!(meta.launched_by.as_ref(), Some(&launcher));
        assert_eq!(meta.parent, None);
        let info = supervisor.list().into_iter().find(|info| info.thread_id == child).unwrap();
        assert!(info.parent.is_none() && !info.delegated);
        supervisor.stop(&parent).unwrap();
        assert!(!supervisor.status(&child).unwrap().is_exited());

        let missing = ProviderId("missing".into());
        let reserved = supervisor.reserve_thread_id().unwrap();
        assert!(start_thread(
            &supervisor, home, &missing, params(home), "依頼".into(), None, Some(reserved.clone()), Some(launcher),
        ).is_err());
        assert!(!MetaStore::load(home).unwrap().threads.contains_key(&ThreadKey::for_runtime("missing", reserved.as_str())));
    }

    #[test]
    fn codex_launch_selection_is_visible_at_start_and_removed_on_failure() {
        let home = tempfile::tempdir().unwrap();
        let home = home.path();
        let mut script = FakeScript::new("native");
        script.provider_id = Some("codex".into());
        let supervisor = Supervisor::new(vec![Arc::new(FakeAdapter::new(script))]);
        let provider = ProviderId("codex".into());
        let mut start = params(home);
        start.permission_mode = PermissionMode::Supervised;
        start.model = Some("chosen".into());
        start.effort = Some("persistent".into());
        let (send, receive) = std::sync::mpsc::channel();
        let observed = home.to_owned();
        supervisor.subscribe(Arc::new(move |event| {
            if matches!(event.event, AgentEvent::Started { .. }) {
                let key = ThreadKey::for_runtime("codex", event.thread_id.as_str());
                send.send(MetaStore::load(&observed).unwrap().threads.get(&key).cloned()).unwrap();
            }
        }));
        start_thread(&supervisor, home, &provider, start.clone(), "first".into(), None, None, None).unwrap();
        let saved = receive.recv_timeout(std::time::Duration::from_secs(5)).unwrap().expect("selection at Started");
        assert_eq!(saved.model_override, start.model);
        assert_eq!(saved.effort, start.effort);
        let reserved = supervisor.reserve_thread_id().unwrap();
        supervisor.shutdown();

        let missing = Supervisor::new(vec![]);
        let failed = start_thread(&missing, home, &provider, start, "failed".into(), None, Some(reserved.clone()), None);
        assert!(matches!(failed, Err(AgentError::Launch { .. })));
        assert!(!MetaStore::load(home).unwrap().threads.contains_key(&ThreadKey::for_runtime("codex", reserved.as_str())));
    }

    #[test]
    fn past_launches_are_restored_only_from_matching_tool_results() {
        let home = tempfile::tempdir().unwrap();
        let home = home.path();
        for (id, agent) in [("h-main", "claude"), ("h-claude", "claude"), ("h-codex", "codex"), ("h-owned", "codex"), ("h-read", "codex")] {
            event_replay::save_meta(home, &event_replay::ThreadMeta {
                thread_id: id.into(), agent: agent.into(), cwd: None, location: None, title: None,
                native_session_id: None, model: None, parent: None, account_profile: None, side_session: false,
            }).unwrap();
        }
        let result = |id: &str| format!(r#"{{"thread_id":"{id}","after_seq":0,"account":null}}"#);
        let calls = [
            ("mcp__hisyocode__hisyocode_thread_launch {}", result("h-claude")),
            ("hisyocode_thread_launch {}", result("h-codex")),
            ("mcp__hisyocode__hisyocode_thread_launch {}", result("h-owned")),
            ("mcp__hisyocode__hisyocode_thread_launch {}", result("h-missing")),
            ("mcp__hisyocode__hisyocode_thread_launch {}", result("h-main")),
            ("mcp__hisyocode__hisyocode_thread_launch {}", result("@pc:h-read")),
            ("mcp__hisyocode__hisyocode_thread_launch {}", "この承認方法には全権が必要".into()),
            ("mcp__hisyocode__hisyocode_thread_read {}", result("h-read")),
        ];
        let mut seq = 0;
        for (index, (call, result)) in calls.into_iter().enumerate() {
            for (phase, kind, text) in [
                (ItemPhase::Started, ItemKind::ToolCall, call.to_owned()),
                (ItemPhase::Completed, ItemKind::Other { name: "tool_result".into() }, result),
            ] {
                seq += 1;
                events::append(home, &ThreadEvent {
                    thread_id: ThreadId("h-main".into()), seq, at_ms: seq,
                    event: AgentEvent::Item {
                        turn_id: "turn".into(), item_id: format!("call-{index}"), phase, kind, text,
                        exit_code: None, outcome: None,
                    },
                }).unwrap();
            }
        }
        let main = ThreadKey::for_runtime("claude", "h-main");
        let owned = ThreadKey::for_runtime("codex", "h-owned");
        let other = ThreadKey::for_runtime("claude", "h-other");
        MetaStore::edit_saved(home, |store| {
            store.set_launched_by(owned.clone(), Some(other.clone()), 1);
            ((), true)
        }).unwrap();

        let restored = restore_launched(home, &["h-main".into()], &main).unwrap();

        let expected = [ThreadKey::for_runtime("claude", "h-claude"), ThreadKey::for_runtime("codex", "h-codex")];
        assert_eq!(restored, expected);
        let store = MetaStore::load(home).unwrap();
        assert!(expected.iter().all(|key| store.threads[key].launched_by.as_ref() == Some(&main)));
        assert_eq!(store.threads[&owned].launched_by.as_ref(), Some(&other));
        assert_eq!(store.threads.len(), 3);
        assert!(restore_launched(home, &["h-main".into()], &main).unwrap().is_empty());
    }
}
