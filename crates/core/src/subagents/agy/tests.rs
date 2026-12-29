use super::*;
use std::io::Write;

const PARENT: &str = "11111111-1111-4111-8111-111111111111";
const CHILD: &str = "22222222-2222-4222-8222-222222222222";
const NEW_CHILD: &str = "33333333-3333-4333-8333-333333333333";

#[test]
fn replacing_shell_items_clears_old_item_times() {
    let mut turn = crate::session::Turn {
        index: 0,
        status: crate::session::TurnStatus::Completed,
        started_at: None,
        completed_at: None,
        items: vec![TurnItem::Reasoning { text: "old".into() }],
        user_message_sends: Default::default(), user_message_texts: Default::default(),
        tool_updates: Default::default(),
        event_ids: Default::default(),
        item_times: [(0, crate::session::ItemTime { started_at: 1, updated_at: 2 })].into(),
        usage: None,
        reported_usage: Vec::new(),
        checkpoint: None,
    };
    replace_turn_items(&mut turn, vec![TurnItem::AssistantMessage { text: "new".into() }]);
    assert_eq!(turn.items, [TurnItem::AssistantMessage { text: "new".into() }]);
    assert!(turn.item_times.is_empty());
}

fn descriptor(id: &str, state: &str) -> serde_json::Value {
    serde_json::json!({
        "conversationId": id,
        "subagentDescriptor": {"role": "Auditor", "typeName": "research"},
        "state": state,
        "spawnStepIndex": 12,
        "workspaceUris": ["file:///example"],
    })
}

fn worker_fixture() -> (tempfile::TempDir, Reader, PathBuf) {
    let home = tempfile::tempdir().unwrap();
    let reader = Reader::open(home.path(), &Location::Native, PARENT).unwrap();
    let log = reader.brain.join(PARENT).join(".system_generated/logs/transcript.jsonl");
    fs::create_dir_all(log.parent().unwrap()).unwrap();
    (home, reader, log)
}

fn usage_row(tokens: u64) -> String {
    format!("{{\"type\":\"PLANNER_RESPONSE\",\"created_at\":\"2026-01-01T00:00:00Z\",\"model\":\"test\",\"input_tokens\":{tokens}}}\n")
}

fn usage_inputs(reader: &mut Reader) -> Vec<u64> {
    let mut inputs = Vec::new();
    reader.read_usage(|step| inputs.push(step.tokens.input));
    inputs
}

#[test]
fn usage_append_retains_the_previous_steps() {
    let (_home, mut reader, log) = worker_fixture();
    fs::write(&log, usage_row(10)).unwrap();
    assert_eq!(usage_inputs(&mut reader), [10]);
    reader.usage_transcripts.get_mut(&reader.parent_id).unwrap().usage.reserve(128);

    let mut file = fs::OpenOptions::new().append(true).open(&log).unwrap();
    file.write_all(usage_row(20).as_bytes()).unwrap();
    assert_eq!(usage_inputs(&mut reader), [10, 20]);
    assert!(reader.usage_transcripts[&reader.parent_id].usage.capacity() >= 129);
    assert_eq!(usage_inputs(&mut reader), [10, 20]);
}

#[test]
fn usage_waits_for_a_partial_line_to_finish() {
    let (_home, mut reader, log) = worker_fixture();
    let row = usage_row(20);
    let (first, rest) = row.split_at(row.len() / 2);
    fs::write(&log, usage_row(10) + first).unwrap();
    assert_eq!(usage_inputs(&mut reader), [10]);

    let mut file = fs::OpenOptions::new().append(true).open(&log).unwrap();
    file.write_all(rest.trim_end().as_bytes()).unwrap();
    assert_eq!(usage_inputs(&mut reader), [10]);
    file.write_all(b"\n").unwrap();
    assert_eq!(usage_inputs(&mut reader), [10, 20]);
    assert_eq!(usage_inputs(&mut reader), [10, 20]);
}

#[cfg(unix)]
#[test]
fn usage_reloads_replacement_with_same_size_and_mtime() {
    use std::os::unix::fs::MetadataExt;

    let (_home, mut reader, log) = worker_fixture();
    fs::write(&log, usage_row(10)).unwrap();
    let original = log.metadata().unwrap();
    assert_eq!(usage_inputs(&mut reader), [10]);

    let mut replacement = tempfile::NamedTempFile::new_in(log.parent().unwrap()).unwrap();
    replacement.write_all(usage_row(20).as_bytes()).unwrap();
    replacement.as_file().set_modified(original.modified().unwrap()).unwrap();
    replacement.persist(&log).unwrap();
    let replaced = log.metadata().unwrap();
    assert_ne!(replaced.ino(), original.ino());
    assert_eq!(replaced.len(), original.len());
    assert_eq!(replaced.modified().unwrap(), original.modified().unwrap());
    assert_eq!(usage_inputs(&mut reader), [20]);
}

#[test]
fn usage_rebuilds_after_truncate_or_same_size_rewrite() {
    let (_home, mut reader, log) = worker_fixture();
    fs::write(&log, usage_row(10) + &usage_row(20)).unwrap();
    assert_eq!(usage_inputs(&mut reader), [10, 20]);
    fs::write(&log, usage_row(30)).unwrap();
    assert_eq!(usage_inputs(&mut reader), [30]);

    fs::write(&log, usage_row(40)).unwrap();
    File::options().write(true).open(&log).unwrap()
        .set_modified(SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1)).unwrap();
    assert_eq!(usage_inputs(&mut reader), [40]);
}

#[cfg(unix)]
#[test]
fn worker_log_links_distinguish_outside_and_missing_targets() {
    use std::os::unix::fs::symlink;

    let (home, mut reader, log) = worker_fixture();
    assert!(reader.read_worker().unwrap().is_none());
    let row = "{\"step_index\":0,\"type\":\"PLANNER_RESPONSE\",\"model\":\"linked-model\"}\n";
    let local = reader.brain.join("linked.jsonl");
    fs::write(&local, row).unwrap();
    symlink("../../../linked.jsonl", &log).unwrap();
    assert_eq!(reader.read_worker().unwrap().unwrap().current_model.as_deref(), Some("linked-model"));

    fs::remove_file(&local).unwrap();
    let error = reader.read_worker().unwrap_err();
    assert_eq!(error.get_ref().unwrap().downcast_ref::<WorkerLogLinkError>(), Some(&WorkerLogLinkError::Broken));

    let outside = home.path().join("outside.jsonl");
    fs::write(&outside, row).unwrap();
    symlink(&outside, &local).unwrap();
    let error = reader.read_worker().unwrap_err();
    assert_eq!(error.get_ref().unwrap().downcast_ref::<WorkerLogLinkError>(), Some(&WorkerLogLinkError::OutsideBrain));

    fs::remove_file(&local).unwrap();
    fs::write(&local, row).unwrap();
    assert_eq!(reader.read_worker().unwrap().unwrap().total_steps, 1);
}

#[cfg(unix)]
#[test]
fn reads_linked_descriptor_and_transcript() {
    use std::os::unix::fs::symlink;

    let home = tempfile::tempdir().unwrap();
    let mut reader = Reader::open(home.path(), &Location::Native, PARENT).unwrap();
    let descriptors = reader.brain.join(PARENT).join(".system_generated/subagents");
    let logs = reader.brain.join(CHILD).join(".system_generated/logs");
    let descriptor_path = reader.brain.join("linked-descriptor.json");
    let transcript_path = reader.brain.join("linked-transcript.jsonl");
    fs::create_dir_all(&descriptors).unwrap();
    fs::create_dir_all(&logs).unwrap();
    fs::write(&descriptor_path, descriptor(CHILD, "SUBAGENT_STATE_ALIVE").to_string()).unwrap();
    fs::write(&transcript_path, r#"{"step_index":1,"type":"PLANNER_RESPONSE","model":"linked-model","content":"Done"}"#).unwrap();
    symlink(&descriptor_path, descriptors.join(format!("{CHILD}.json"))).unwrap();
    symlink(&transcript_path, logs.join("transcript.jsonl")).unwrap();

    let children = reader.read().unwrap();
    assert_eq!(children.len(), 1);
    assert_eq!(children[0].id, CHILD);
    assert_eq!(children[0].transcript.model.as_deref(), Some("linked-model"));
    assert_eq!(children[0].transcript.items, [TurnItem::AssistantMessage { text: "Done".into() }]);
}

#[test]
fn reads_and_refreshes_descriptors_and_transcripts() {
    let home = tempfile::tempdir().unwrap();
    let mut reader = Reader::open(home.path(), &Location::Native, PARENT).unwrap();
    assert!(reader.read().unwrap().is_empty());
    let dir = reader
        .brain
        .join(PARENT)
        .join(".system_generated/subagents");
    fs::create_dir_all(&dir).unwrap();
    let child_descriptor = dir.join(format!("{CHILD}.json"));
    fs::write(
        &child_descriptor,
        descriptor(CHILD, "SUBAGENT_STATE_ALIVE").to_string(),
    )
    .unwrap();
    fs::write(
        dir.join(format!("{NEW_CHILD}.json")),
        descriptor(NEW_CHILD, "SUBAGENT_STATE_ALIVE").to_string(),
    )
    .unwrap();
    let path = reader
        .brain
        .join(CHILD)
        .join(".system_generated/logs/transcript.jsonl");
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(&path, concat!(
        "{\"step_index\":0,\"type\":\"SYSTEM_MESSAGE\",\"created_at\":\"2026-11-28T00:00:01.234Z\",\"content\":\"  Review the fixtures.\\n\"}\n",
        "{\"step_index\":1,\"type\":\"PLANNER_RESPONSE\",\"created_at\":\"2026-11-28T00:00:02Z\",\"model\":\"example-model\",\"tool_calls\":[{\"name\":\"read_file\",\"args\":{\"path\":\"fixture\"}}]}\n",
        "{\"step_index\":2,\"type\":\"GENERIC\",\"created_at\":\"2026-11-28T00:00:03Z\",\"content\":\"tool output\"}\n",
        "{\"step_index\":3,\"type\":\"SYSTEM_MESSAGE\",\"content\":\"later message\"}\n",
        "{\"step_index\":4,\"type\":\"PLANNER_RESPONSE\",\"created_at\":\"2026-11-28T00:00:04Z\",\"model\":\"other-model\",\"content\":\"  Done.  \"}\n",
        "{\"step_index\":5",
    )).unwrap();

    let children = reader.read().unwrap();
    assert_eq!(children.len(), 2);
    let child = &children[0];
    assert_eq!(child.id, CHILD);
    assert_eq!(child.role, "Auditor");
    assert_eq!(child.type_name, "research");
    let fresh = 1_795_824_004_000 + 60_000;
    assert_eq!(child.status(fresh, true), Status::Running);
    // agy は終わった子も ALIVE のまま残す。親が止まっているか、しばらく動きが無ければ終わったとみなす。
    assert_eq!(child.status(fresh, false), Status::Completed);
    assert_eq!(child.status(1_795_824_004_000 + IDLE_AFTER_MS, true), Status::Completed);
    assert_eq!(child.transcript.model.as_deref(), Some("example-model"));
    assert_eq!(child.transcript.task, "Review the fixtures.");
    assert_eq!(child.transcript.started_at, Some(1_795_824_001_234));
    assert_eq!(child.transcript.updated_at, Some(1_795_824_004_000));
    assert_eq!(child.transcript.steps, 5);
    assert_eq!(
        child.transcript.items,
        [
            TurnItem::OtherTool {
                name: "read_file".into()
            },
            TurnItem::AssistantMessage {
                text: "Done.".into()
            },
        ]
    );
    assert_eq!(*children[1].transcript, Transcript::default());
    assert!(Arc::ptr_eq(
        &child.transcript,
        &reader.read().unwrap()[0].transcript
    ));

    fs::write(
        child_descriptor,
        descriptor(CHILD, "SUBAGENT_STATE_DEAD").to_string(),
    )
    .unwrap();
    writeln!(
        fs::OpenOptions::new().append(true).open(path).unwrap(),
        r#", "type":"PLANNER_RESPONSE","content":"Follow-up"}}"#
    )
    .unwrap();
    let updated = reader.read().unwrap();
    assert_eq!(updated[0].status(fresh, true), Status::Completed);
    assert_eq!(updated[0].transcript.steps, 6);
    assert_eq!(
        updated[0].transcript.items.last(),
        Some(&TurnItem::AssistantMessage {
            text: "Follow-up".into()
        })
    );
}

#[test]
fn ignores_malformed_descriptors_and_paths_outside_the_parent() {
    let home = tempfile::tempdir().unwrap();
    assert!(Reader::open(home.path(), &Location::Native, "../other").is_err());
    let mut reader = Reader::open(home.path(), &Location::Native, PARENT).unwrap();
    let dir = reader
        .brain
        .join(PARENT)
        .join(".system_generated/subagents");
    fs::create_dir_all(&dir).unwrap();
    fs::write(
        dir.join(format!("{CHILD}.json")),
        descriptor("../../../outside", "SUBAGENT_STATE_ALIVE").to_string(),
    )
    .unwrap();
    fs::write(dir.join(format!("{NEW_CHILD}.json")), "{").unwrap();
    let other = reader
        .brain
        .join(NEW_CHILD)
        .join(".system_generated/subagents");
    fs::create_dir_all(&other).unwrap();
    fs::write(
        other.join(format!("{CHILD}.json")),
        descriptor(CHILD, "SUBAGENT_STATE_ALIVE").to_string(),
    )
    .unwrap();
    assert!(reader.read().unwrap().is_empty());
}

#[test]
fn reads_parent_orchestrator_and_worker_state_with_cache() {
    let home = tempfile::tempdir().unwrap();
    assert!(is_conversation_id(PARENT));
    assert!(!is_conversation_id("not-a-uuid"));

    let mut reader = Reader::open(home.path(), &Location::Native, PARENT).unwrap();
    assert!(reader.read_worker().unwrap().is_none());

    let log = reader
        .brain
        .join(PARENT)
        .join(".system_generated/logs/transcript.jsonl");
    fs::create_dir_all(log.parent().unwrap()).unwrap();
    let initial = concat!(
        "{\"step_index\":0,\"type\":\"USER_INPUT\",\"created_at\":\"2026-11-29T10:00:00Z\",\"content\":\"修正して\"}\n",
        "{\"step_index\":1,\"type\":\"PLANNER_RESPONSE\",\"created_at\":\"2026-11-29T10:00:02Z\",\"model\":\"gemini-pro-orchestrator-neon\",\"input_tokens\":1000,\"cache_read_tokens\":200,\"output_tokens\":150,\"tool_calls\":[{\"name\":\"read_file\",\"args\":{\"Path\":\"\\\"src/main.rs\\\"\"}}]}\n",
        "{\"step_index\":2,\"type\":\"PLANNER_RESPONSE\",\"created_at\":\"2026-11-29T10:00:05Z\",\"model\":\"gemini-pro-orchestrator-neon\",\"input_tokens\":500,\"cache_read_tokens\":800,\"output_tokens\":100,\"tool_calls\":[{\"name\":\"exit_plan_mode\",\"args\":{\"plan\":\"\\\"手順1を実行\\\"\"}}]}\n",
        "{\"step_index\":3,\"type\":\"PLANNER_RESPONSE\",\"created_at\":\"2026-11-29T10:00:10Z\",\"model\":\"gemini-flash-worker-agy\",\"input_tokens\":2000,\"cache_read_tokens\":3000,\"output_tokens\":300,\"content\":\"編集した\",\"tool_calls\":[{\"name\":\"update_steps\",\"args\":{\"steps\":\"[{\\\"status\\\":\\\"done\\\",\\\"title\\\":\\\"調査する\\\"},{\\\"status\\\":\\\"in_progress\\\",\\\"title\\\":\\\"テストする\\\"}]\"}},{\"name\":\"edit_file\",\"args\":{\"Path\":\"crates/app/src/lib.rs\"}},{\"name\":\"run_command\",\"args\":{\"toolSummary\":\"\\\"Run unit tests\\\"\"}}]}\n",
        "{\"step_index\":4,\"type\":\"PLANNER_RESPONSE\",\"created_at\":\"2026-11-29T10:00:12Z\",\"model\":\"gemini-flash-worker-agy\",\"input_tokens\":400,\"cache_read_tokens\":600,\"output_tokens\":50,\"tool_calls\":[{\"name\":\"enter_plan_mode\",\"args\":{\"reason\":\"\\\"仕様確認が必要\\\"\"}}]}\n",
        "{\"step_index\":5"
    );
    fs::write(&log, initial).unwrap();

    let state = reader.read_worker().unwrap().expect("worker state");
    assert!(state.orchestrator);
    assert_eq!(state.current_role, Some(WorkerRole::Planner));
    assert_eq!(state.current_model, None);
    assert_eq!(state.total_steps, 5);
    assert_eq!(state.handoffs, 1);
    assert_eq!(state.handbacks, 1);
    assert_eq!(
        state.checklist,
        vec![
            WorkStep {
                title: "調査する".into(),
                status: StepStatus::Done
            },
            WorkStep {
                title: "テストする".into(),
                status: StepStatus::InProgress
            },
        ]
    );
    assert_eq!(
        state.latest_plan.as_ref().map(|h| h.text.as_str()),
        Some("手順1を実行")
    );
    assert_eq!(
        state.latest_handback.as_ref().map(|h| h.text.as_str()),
        Some("仕様確認が必要")
    );
    assert_eq!(state.models.len(), 2);
    assert_eq!(state.models[0].role, WorkerRole::Planner);
    assert_eq!(state.models[0].steps, 2);
    assert_eq!(state.models[0].input_tokens, 1500);
    assert_eq!(state.models[0].cache_read_tokens, 1000);
    assert_eq!(state.models[0].output_tokens, 250);
    assert_eq!(state.models[1].role, WorkerRole::Worker);
    assert_eq!(state.models[1].steps, 2);
    assert_eq!(state.models[1].input_tokens, 2400);

    assert_eq!(state.runs.len(), 2);
    assert_eq!(state.runs[0].role, WorkerRole::Worker);
    assert_eq!(state.runs[0].steps, 2);
    assert_eq!(state.runs[0].note.as_deref(), Some("編集した"));
    assert_eq!(state.runs[0].handoff.as_deref(), Some("仕様確認が必要"));
    assert_eq!(
        state.runs[0].actions,
        vec![
            "手順を更新".to_owned(),
            "編集 · lib.rs".to_owned(),
            "コマンド · Run unit tests".to_owned(),
        ]
    );
    assert_eq!(state.runs[1].role, WorkerRole::Planner);
    assert_eq!(state.runs[1].handoff.as_deref(), Some("手順1を実行"));
    assert_eq!(state.runs[1].actions, vec!["閲覧 · main.rs".to_owned()]);

    let cached = reader.read_worker().unwrap().expect("cached");
    assert!(Arc::ptr_eq(&state, &cached));

    let mut file = fs::OpenOptions::new().append(true).open(&log).unwrap();
    file.write_all(
        ",\"type\":\"PLANNER_RESPONSE\",\"created_at\":\"2026-11-29T10:00:15Z\",\"model\":\"gemini-pro-orchestrator-neon\",\"tool_calls\":[{\"name\":\"exit_plan_mode\",\"args\":{\"plan\":\"完了\"}}]}\n".as_bytes(),
    ).unwrap();
    let updated = reader.read_worker().unwrap().expect("updated");
    assert!(!Arc::ptr_eq(&state, &updated));
    assert_eq!(updated.current_role, Some(WorkerRole::Worker));
    assert_eq!(updated.current_model, None);
    assert_eq!(updated.handoffs, 2);
}

#[test]
fn worker_phase_model_follows_transcript_at_each_handoff() {
    let (_home, mut reader, log) = worker_fixture();
    let records = [
        (
            r#"{"step_index":0,"type":"PLANNER_RESPONSE","model":"gemini-pro-orchestrator"}"#,
            WorkerRole::Planner,
            Some("gemini-pro-orchestrator"),
        ),
        (
            r#"{"step_index":1,"type":"PLANNER_RESPONSE","model":"gemini-pro-orchestrator","tool_calls":[{"name":"exit_plan_mode"}]}"#,
            WorkerRole::Worker,
            None,
        ),
        (
            r#"{"step_index":2,"type":"PLANNER_RESPONSE","model":"gemini-flash-worker"}"#,
            WorkerRole::Worker,
            Some("gemini-flash-worker"),
        ),
        (
            r#"{"step_index":3,"type":"PLANNER_RESPONSE","model":"gemini-flash-worker","tool_calls":[{"name":"enter_plan_mode"}]}"#,
            WorkerRole::Planner,
            None,
        ),
        (
            r#"{"step_index":4,"type":"PLANNER_RESPONSE","model":"gemini-pro-orchestrator"}"#,
            WorkerRole::Planner,
            Some("gemini-pro-orchestrator"),
        ),
    ];
    let mut file = fs::OpenOptions::new().create(true).append(true).open(log).unwrap();
    for (record, role, model) in records {
        writeln!(file, "{record}").unwrap();
        let state = reader.read_worker().unwrap().unwrap();
        assert_eq!(
            (state.current_role, state.current_model.as_deref()),
            (Some(role), model)
        );
    }
}

#[test]
fn full_worker_log_preserves_plan_and_refreshes_when_removed() {
    let home = tempfile::tempdir().unwrap();
    let mut reader = Reader::open(home.path(), &Location::Native, PARENT).unwrap();
    let logs = reader.brain.join(PARENT).join(".system_generated/logs");
    fs::create_dir_all(&logs).unwrap();
    let write = |file: &str, plan: &str| {
        let row = serde_json::json!({
            "step_index": 4,
            "type": "PLANNER_RESPONSE",
            "model": "gemini-pro-orchestrator",
            "tool_calls": [{"name": "exit_plan_mode", "args": {"plan": plan}}],
        });
        fs::write(logs.join(file), format!("{row}\n")).unwrap();
    };
    write("transcript.jsonl", "短縮した計画");
    assert_eq!(reader.read_worker().unwrap().unwrap().latest_plan.as_ref().unwrap().text, "短縮した計画");
    write("transcript_full.jsonl", "詳細な計画\n2. 検証する");
    assert_eq!(reader.read_worker().unwrap().unwrap().latest_plan.as_ref().unwrap().text, "詳細な計画\n2. 検証する");
    fs::remove_file(logs.join("transcript_full.jsonl")).unwrap();
    assert_eq!(reader.read_worker().unwrap().unwrap().latest_plan.as_ref().unwrap().text, "短縮した計画");
}

#[test]
fn a_new_turn_clears_the_previous_model_until_a_response() {
    let (_home, mut reader, log) = worker_fixture();
    fs::write(&log, concat!(
        "{\"step_index\":0,\"type\":\"PLANNER_RESPONSE\",\"model\":\"gemini-flash-worker\"}\n",
        "{\"step_index\":1,\"type\":\"USER_INPUT\"}\n"
    )).unwrap();
    let state = reader.read_worker().unwrap().unwrap();
    assert_eq!(state.current_model, None);
    assert_eq!(state.current_role, None);
    assert_eq!(state.models[0].role, WorkerRole::Worker);
}

#[test]
fn worker_append_matches_full_read_after_split_records_and_handoff() {
    let (home, mut reader, log) = worker_fixture();
    fs::write(&log, concat!(
        "{\"step_index\":0,\"type\":\"PLANNER_RESPONSE\",\"model\":\"pro\",\"input_tokens\":11,\"cache_read_tokens\":4,\"output_tokens\":5}\n",
        "{\"step_index\":1,\"type\":\"PLANNER_RESPONSE\",\"model\":\"pro\",\"input_tokens\":23,\"cache_read_tokens\":9,\"output_tokens\":7}"
    )).unwrap();
    let cold_read = || Reader::open(home.path(), &Location::Native, PARENT).unwrap().read_worker().unwrap();
    let initial = reader.read_worker().unwrap().unwrap();
    assert_eq!(initial.total_steps, 1);
    assert_eq!(initial.models[0].input_tokens, 11);
    assert_eq!(Some(initial), cold_read());

    let mut file = fs::OpenOptions::new().append(true).open(&log).unwrap();
    file.write_all(b"\n{\"step_index\":2,\"type\":\"PLANNER_RESPONSE\",").unwrap();
    let partial = reader.read_worker().unwrap().unwrap();
    assert_eq!(partial.total_steps, 2);
    assert_eq!(partial.models[0].input_tokens, 34);
    assert_eq!(Some(partial.clone()), cold_read());

    file.write_all(b"\"model\":\"pro\",\"tool_calls\":[{\"name\":\"exit_plan_mode\"}]}").unwrap();
    assert!(Arc::ptr_eq(&reader.read_worker().unwrap().unwrap(), &partial));
    file.write_all(concat!(
        "\n{\"step_index\":3,\"type\":\"PLANNER_RESPONSE\",\"model\":\"flash\",\"input_tokens\":17,\"cache_read_tokens\":19,\"output_tokens\":3}\n",
        "{\"step_index\":4,\"type\":\"PLANNER_RESPONSE\",\"model\":\"flash\",\"input_tokens\":41,\"cache_read_tokens\":31,\"output_tokens\":2}\n"
    ).as_bytes()).unwrap();
    let finished = reader.read_worker().unwrap().unwrap();
    assert_eq!(finished.total_steps, 5);
    assert_eq!(finished.models[0].role, WorkerRole::Planner);
    assert_eq!(finished.models[0].steps, 3);
    assert_eq!((finished.models[0].input_tokens, finished.models[0].cache_read_tokens, finished.models[0].output_tokens), (34, 13, 12));
    assert_eq!(finished.models[1].role, WorkerRole::Worker);
    assert_eq!(finished.models[1].steps, 2);
    assert_eq!((finished.models[1].input_tokens, finished.models[1].cache_read_tokens, finished.models[1].output_tokens), (58, 50, 5));
    assert_eq!(Some(finished), cold_read());
}

#[test]
fn worker_log_restarts_after_truncation_regrowth_and_replacement() {
    let (home, mut reader, log) = worker_fixture();
    let cold_read = || Reader::open(home.path(), &Location::Native, PARENT).unwrap().read_worker().unwrap();
    let row = |index, model, tokens| format!(
        "{{\"step_index\":{index},\"type\":\"PLANNER_RESPONSE\",\"model\":\"{model}\",\"input_tokens\":{tokens}}}\n"
    );
    let pro = row(0, "pro", 21) + &row(1, "pro", 21);
    let new = row(0, "new", 43);
    fs::write(&log, &pro).unwrap();
    assert_eq!(reader.read_worker().unwrap().unwrap().total_steps, 2);

    fs::write(&log, &new).unwrap();
    let shrunk = reader.read_worker().unwrap().unwrap();
    assert_eq!(shrunk.total_steps, 1);
    assert_eq!(shrunk.models[0].input_tokens, 43);
    assert_eq!(Some(shrunk), cold_read());

    fs::write(&log, &pro).unwrap();
    let regrown = reader.read_worker().unwrap().unwrap();
    assert_eq!(regrown.total_steps, 2);
    assert_eq!(regrown.models[0].input_tokens, 42);
    assert_eq!(Some(regrown), cold_read());

    let mut replacement = tempfile::NamedTempFile::new_in(log.parent().unwrap()).unwrap();
    replacement.write_all((new + &row(1, "new", 43)).as_bytes()).unwrap();
    replacement.as_file().set_modified(log.metadata().unwrap().modified().unwrap()).unwrap();
    replacement.persist(&log).unwrap();
    let replaced = reader.read_worker().unwrap().unwrap();
    assert_eq!(replaced.models[0].input_tokens, 86);
    assert_eq!(Some(replaced), cold_read());
}

#[test]
fn reads_single_model_agy_transcript() {
    let home = tempfile::tempdir().unwrap();
    let mut reader = Reader::open(home.path(), &Location::Native, CHILD).unwrap();
    let log = reader
        .brain
        .join(CHILD)
        .join(".system_generated/logs/transcript.jsonl");
    fs::create_dir_all(log.parent().unwrap()).unwrap();
    fs::write(
        &log,
        concat!(
            "{\"step_index\":0,\"type\":\"PLANNER_RESPONSE\",\"created_at\":\"2026-11-29T10:00:02Z\",\"model\":\"gemini-2.5-pro\",\"input_tokens\":100,\"tool_calls\":[{\"name\":\"search_web\",\"args\":{\"query\":\"rust gpui\"}}]}\n",
            "{\"step_index\":1,\"type\":\"PLANNER_RESPONSE\",\"created_at\":\"2026-11-29T10:00:04Z\",\"model\":\"gemini-2.5-pro\",\"content\":\"調べた\"}\n",
        ),
    )
    .unwrap();

    let state = reader.read_worker().unwrap().expect("single state");
    assert!(!state.orchestrator);
    assert_eq!(state.current_role, Some(WorkerRole::Single));
    assert_eq!(state.models.len(), 1);
    assert_eq!(state.models[0].role, WorkerRole::Single);
    assert_eq!(state.runs.len(), 1);
    assert_eq!(state.runs[0].actions, vec!["検索 · rust gpui".to_owned()]);
    assert_eq!(state.runs[0].note.as_deref(), Some("調べた"));
}
