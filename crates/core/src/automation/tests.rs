use super::*;
use crate::agent::location::Location;

fn fixture(steps: Vec<Step>) -> (tempfile::TempDir, Store, Rule) {
    let home = tempfile::tempdir().unwrap();
    let project = ProjectDirectory::new(home.path(), Location::Native).unwrap();
    let store = Store::new(home.path());
    let mut rule = Rule::new(&project);
    rule.name = "Workflow".into();
    rule.trigger = Trigger::Webhook;
    rule.steps = steps;
    store.create_rule(rule.clone()).unwrap();
    (home, store, rule)
}

fn event() -> Event {
    Event {
        trigger: Trigger::Webhook,
        at_ms: 1,
        context: serde_json::json!({"summary": "request"}),
        manual: false,
    }
}

fn command() -> Step {
    Step::Command {
        action: project_actions::ProjectAction {
            id: "a1".into(),
            label: "Read stdin".into(),
            program: "cat".into(),
            args: Vec::new(),
            when: None,
        },
    }
}

#[test]
fn gate_approval_and_failed_step_retry_keep_the_previous_output() {
    let (_home, store, rule) = fixture(vec![command(), Step::Gate, command()]);
    store
        .enqueue_rule(&rule.id, event(), None, |_| true)
        .unwrap();
    let first = store.claim(2).unwrap().remove(0);
    store
        .finish(&first.id, 3, Some("first output".into()), None)
        .unwrap();
    assert!(store.claim(4).unwrap().is_empty());
    let gate = store.snapshot().unwrap().runs.remove(0);
    assert_eq!((gate.current, gate.status), (1, Status::Approval));
    store
        .decide(&gate.id, 1, None, Decision::Continue, 5)
        .unwrap();
    let final_step = store.claim(6).unwrap().remove(0);
    assert_eq!(final_step.current, 2);
    assert!(final_step.context().contains("first output"));
    assert!(final_step.context().contains("request"));
    store
        .finish(&gate.id, 7, Some("stdout".into()), Some("failed".into()))
        .unwrap();
    let failed = store.snapshot().unwrap().runs.remove(0);
    assert_eq!(failed.progress[2].output.as_deref(), Some("stdout"));
    assert_eq!(failed.progress[2].error.as_deref(), Some("failed"));
    store.decide(&gate.id, 2, None, Decision::Retry, 8).unwrap();
    let retry = store.claim(9).unwrap().remove(0);
    assert_eq!(retry.current, 2);
    assert_eq!(&retry.progress[..2], &final_step.progress[..2]);
    store.finish(&retry.id, 10, None, None).unwrap();
    assert_eq!(store.snapshot().unwrap().runs[0].status, Status::Completed);
}

#[test]
fn ai_approval_records_conversation_and_requires_matching_approval() {
    let ai = Step::Ai {
        provider: ProviderId("codex".into()),
        model: None,
        prompt: "Check".into(),
        permission: PermissionMode::Supervised,
    };
    let (_home, store, rule) = fixture(vec![ai, command()]);
    store
        .enqueue_rule(&rule.id, event(), None, |_| true)
        .unwrap();
    let run = store.claim(2).unwrap().remove(0);
    let conversation = Conversation {
        id: "thread".into(),
        key: ThreadKey("codex/thread".into()),
    };
    store
        .record_conversation(&run.id, conversation.clone())
        .unwrap();
    store
        .record_approval(
            &run.id,
            Some(Approval {
                id: "call".into(),
                detail: "Review this command".into(),
                can_approve: true,
            }),
        )
        .unwrap();
    assert!(
        store
            .decide(&run.id, 0, Some("stale"), Decision::Continue, 3)
            .is_err()
    );
    store
        .decide(&run.id, 0, Some("call"), Decision::Continue, 3)
        .unwrap();
    assert_eq!(
        store.snapshot().unwrap().runs[0].decision,
        Some(Decision::Continue)
    );
    store
        .decision_result(&run.id, Decision::Continue, 4, None)
        .unwrap();
    store
        .finish(&run.id, 5, Some("response".into()), None)
        .unwrap();
    let next = store.claim(6).unwrap().remove(0);
    assert_eq!(next.current, 1);
    assert_eq!(next.progress[0].conversation, Some(conversation));
    assert!(next.context().contains("response"));
}

fn ai_step() -> Step {
    Step::Ai {
        provider: ProviderId("codex".into()),
        model: None,
        prompt: "Check".into(),
        permission: PermissionMode::Supervised,
    }
}

fn approval_event() -> AgentEvent {
    use crate::agent::{ApprovalKind, ApprovalRequest};
    AgentEvent::Approval {
        request: ApprovalRequest {
            id: "approve".into(),
            turn_id: "turn".into(),
            item_id: None,
            kind: ApprovalKind::Permissions { summary: "Review permissions".into() },
            detail: None,
            reason: None,
            diff: None,
        },
    }
}

#[test]
fn automation_stop_wins_against_approval_updates_and_successful_ai_completion() {
    let (_home, store, rule) = fixture(vec![ai_step(), command(), ai_step()]);
    store.enqueue_rule(&rule.id, event(), None, |_| true).unwrap();
    let run = store.claim(2).unwrap().remove(0);
    store.record_approval(&run.id, Some(Approval {
        id: "call".into(), detail: "Review".into(), can_approve: true,
    })).unwrap();
    store.decide(&run.id, 0, None, Decision::Stop, 3).unwrap();
    store.record_approval(&run.id, None).unwrap();
    store.finish(&run.id, 4, Some("late response".into()), None).unwrap();
    assert!(store.claim(5).unwrap().is_empty());
    let stopped = store.snapshot().unwrap().runs.remove(0);
    assert_eq!((stopped.status, stopped.current, stopped.decision), (Status::Stopped, 0, None));
    assert!(stopped.progress.iter().all(|step| step.status == Status::Stopped));
    assert!(stopped.progress[0].output.is_none());
}

#[test]
fn automation_worker_recovers_saved_ai_completion_approval_and_interruption() {
    use crate::agent::{ItemKind, ItemPhase, ThreadId};
    let (home, store, mut rule) = fixture(vec![ai_step(), Step::Gate]);
    rule.max_concurrency = 4;
    store.update_rule(rule.clone(), false).unwrap();
    store.set_limit(4).unwrap();
    let worker = store.worker_lease(1, |_| true).unwrap().unwrap();
    let turn_started = AgentEvent::TurnStarted { turn_id: "turn".into() };
    let completed = vec![
        turn_started.clone(),
        AgentEvent::Item {
            turn_id: "turn".into(),
            item_id: "answer".into(),
            kind: ItemKind::AgentMessage,
            phase: ItemPhase::Completed,
            text: "saved response".into(),
            exit_code: None,
            outcome: None,
        },
        AgentEvent::TurnCompleted { turn_id: "turn".into(), outcome: TurnOutcome::Completed },
        AgentEvent::Exited { code: Some(0) },
    ];
    let interrupted = vec![turn_started.clone()];
    let exited = vec![turn_started.clone(), approval_event(), AgentEvent::Exited { code: Some(1) }];
    for (id, events) in [
        ("completed", completed),
        ("waiting", vec![turn_started, approval_event()]),
        ("interrupted", interrupted),
        ("exited", exited),
    ] {
        store.enqueue_rule(&rule.id, event(), None, |_| true).unwrap();
        let run = store.claim(2).unwrap().remove(0);
        store.record_conversation(&run.id, Conversation {
            id: id.into(), key: ThreadKey(id.into()),
        }).unwrap();
        for (offset, event) in events.into_iter().enumerate() {
            crate::events::append(home.path(), &ThreadEvent {
                thread_id: ThreadId(id.into()), seq: offset as u64 + 1, at_ms: 3, event,
            }).unwrap();
        }
    }

    drop(worker);
    let _worker = store.worker_lease(4, |_| true).unwrap().unwrap();
    let runs = store.snapshot().unwrap().runs;
    assert_eq!((runs[0].status, runs[0].current), (Status::Queued, 1));
    assert!(runs[0].context().contains("saved response"));
    assert_eq!(runs[1].status, Status::Approval);
    assert_eq!(runs[1].progress[0].approval.as_ref().unwrap().id, "approve");
    assert_eq!(runs[2].status, Status::Failed);
    assert_eq!(runs[3].status, Status::Failed);
    store.claim(5).unwrap();
    assert_eq!(store.snapshot().unwrap().runs[0].status, Status::Approval);
}

#[test]
fn missing_approval_session_releases_slot_and_can_be_retried() {
    let (home, store, rule) = fixture(vec![ai_step()]);
    store.set_limit(1).unwrap();
    let worker = store.worker_lease(1, |_| false).unwrap().unwrap();
    for _ in 0..2 {
        store.enqueue_rule(&rule.id, event(), None, |_| true).unwrap();
    }
    let run = store.claim(2).unwrap().remove(0);
    let thread_id = crate::agent::ThreadId("gone".into());
    store.record_conversation(&run.id, Conversation {
        id: thread_id.0.clone(), key: ThreadKey(thread_id.0.clone()),
    }).unwrap();
    for (seq, event) in [
        AgentEvent::TurnStarted { turn_id: "turn".into() },
        approval_event(),
    ].into_iter().enumerate() {
        crate::events::append(home.path(), &ThreadEvent {
            thread_id: thread_id.clone(), seq: seq as u64 + 1, at_ms: 3, event,
        }).unwrap();
    }
    let events = crate::events::load(home.path(), &thread_id.0).unwrap();
    let AiProgress::Waiting(approval) = ai_progress(&thread_id.0, &events) else { panic!("expected saved approval") };
    store.record_approval(&run.id, Some(approval)).unwrap();
    assert!(store.claim(4).unwrap().is_empty());

    drop(worker);
    let _worker = store.worker_lease(5, |_| false).unwrap().unwrap();
    let failed = &store.snapshot().unwrap().runs[0];
    assert_eq!(failed.status, Status::Failed);
    assert_eq!(failed.progress[0].status, Status::Failed);
    assert!(failed.progress[0].approval.is_none());
    let next = store.claim(6).unwrap().remove(0);
    assert_ne!(next.id, run.id);
    store.decide(&run.id, 0, None, Decision::Retry, 7).unwrap();
    assert_eq!(store.snapshot().unwrap().runs[0].status, Status::Queued);
}

#[test]
fn ai_output_is_the_answer_without_the_notes_on_the_way() {
    use crate::agent::{ItemKind, ItemPhase};
    let item = |id: &str, kind, text: &str| AgentEvent::Item {
        turn_id: "turn".into(), item_id: id.into(), phase: ItemPhase::Completed, kind, text: text.into(),
        exit_code: None, outcome: None,
    };
    let events: Vec<_> = [
        AgentEvent::TurnStarted { turn_id: "turn".into() },
        item("msg_1-thinking", ItemKind::Reasoning, "設定を確認します。"),
        item("msg_2", ItemKind::AgentMessage, "問題はありません。"),
        AgentEvent::TurnCompleted { turn_id: "turn".into(), outcome: TurnOutcome::Completed },
    ].into_iter().enumerate().map(|(index, event)| ThreadEvent {
        thread_id: crate::agent::ThreadId("h-1".into()), seq: index as u64 + 1, at_ms: 1, event,
    }).collect();
    let AiProgress::Finished { output, error: None } = ai_progress("h-1", &events) else { panic!("expected an answer") };
    assert_eq!(output, "問題はありません。");
}

#[test]
fn worker_defers_restoration_after_transient_log_io_error() {
    let (home, store, rule) = fixture(vec![ai_step()]);
    store.enqueue_rule(&rule.id, event(), None, |_| true).unwrap();
    let run = store.claim(2).unwrap().remove(0);
    let id = "transient";
    store.record_conversation(&run.id, Conversation { id: id.into(), key: ThreadKey(id.into()) }).unwrap();
    let approval = Approval { id: "approve".into(), detail: String::new(), can_approve: true };
    store.record_approval(&run.id, Some(approval.clone())).unwrap();
    let path = crate::events::log_path(home.path(), id).unwrap();
    std::fs::create_dir_all(&path).unwrap();
    assert!(crate::events::load(home.path(), id).is_err());
    let worker = store.worker_lease(3, |_| false).unwrap().unwrap();
    let runs = store.snapshot().unwrap().runs;
    assert_eq!(runs[0].status, Status::Approval);
    assert_eq!(runs[0].progress[0].approval, Some(approval));
    assert!(runs[0].progress[0].finished_ms.is_none());

    drop(worker);
    std::fs::remove_dir(path).unwrap();
    let _worker = store.worker_lease(4, |_| false).unwrap().unwrap();
    assert_eq!(store.snapshot().unwrap().runs[0].status, Status::Failed);
}

#[test]
fn reading_legacy_rules_migrates_settings_without_rewriting_history() {
    let (home, store, rule) = fixture(vec![Step::Gate]);
    let legacy = serde_json::json!({
        "rules": [rule],
        "runs": [],
        "receipts": [],
        "max_concurrency": 5,
    });
    std::fs::remove_file(store.rules_path()).unwrap();
    schedule::write_json(&store.0, &legacy).unwrap();

    let reopened = Store::new(home.path());
    assert_eq!(reopened.rules().unwrap()[0].id, rule.id);
    let history: serde_json::Value = schedule::read_json(&store.0).unwrap();
    assert_eq!(history, legacy);
    reopened.remove_rule(&rule.id, 1).unwrap();
    assert!(Store::new(home.path()).rules().unwrap().is_empty());
    assert_eq!(reopened.snapshot().unwrap().max_concurrency, 5);
}

#[test]
fn deleted_rule_cannot_be_recreated_by_a_stale_update() {
    let (_home, store, mut draft) = fixture(vec![Step::Gate]);
    store.remove_rule(&draft.id, 1).unwrap();
    draft.trigger = Trigger::Webhook;
    for replace_secret in [false, true] {
        assert_eq!(store.update_rule(draft.clone(), replace_secret).unwrap_err(),
            "自動化ルールが見つかりませんでした");
    }
    assert!(store.rules().unwrap().is_empty());
}

#[test]
fn rejects_control_characters_in_model_ids_on_create_and_update() {
    let (_home, store, mut draft) = fixture(vec![ai_step()]);
    let mut new_rule = Rule::new(&draft.project_directory());
    new_rule.name = draft.name.clone();
    for model_id in ["model\n", "model\u{7f}", "provider\0model"] {
        let Step::Ai { model, .. } = &mut draft.steps[0] else { unreachable!() };
        *model = Some(model_id.into());
        new_rule.steps = draft.steps.clone();
        assert_eq!(store.create_rule(new_rule.clone()).unwrap_err(), "モデル ID に制御文字は使えません");
        assert_eq!(store.update_rule(draft.clone(), false).unwrap_err(), "モデル ID に制御文字は使えません");
    }
    assert_eq!(store.rules().unwrap()[0].steps, vec![ai_step()]);
}

#[test]
fn automation_saving_stale_settings_preserves_a_rotated_secret() {
    let (home, store, mut draft) = fixture(vec![Step::Gate]);
    draft.trigger = Trigger::Webhook;
    store.update_rule(draft.clone(), false).unwrap();

    let mut other = draft.clone();
    other.rotate_secret();
    let other_store = Store::new(home.path());
    other_store.update_rule(other.clone(), true).unwrap();

    draft.name = "Updated settings".into();
    draft.steps.push(Step::Gate);
    store.update_rule(draft.clone(), false).unwrap();
    let saved = store.snapshot().unwrap().rules.remove(0);
    assert_eq!(saved.name, draft.name);
    assert_eq!(saved.steps, draft.steps);
    assert!(saved.verify_secret(other.secret()));
    assert!(!saved.verify_secret(draft.secret()));
}

#[test]
fn limits_pause_deduplication_and_worker_recovery() {
    let (home, store, rule) = fixture(vec![command()]);
    let mut other = Rule::new(&rule.project_directory());
    other.name = "Other workflow".into();
    other.trigger = Trigger::Webhook;
    other.steps = vec![command()];
    store.create_rule(other.clone()).unwrap();
    let worker = store.worker_lease(1, |_| true).unwrap().unwrap();
    assert!(Store::new(home.path()).worker_lease(1, |_| true).unwrap().is_none());
    assert!(
        store
            .enqueue_rule(&rule.id, event(), Some("delivery"), |_| true)
            .unwrap()
    );
    assert!(
        !Store::new(home.path())
            .enqueue_rule(&rule.id, event(), Some("delivery"), |_| true)
            .unwrap()
    );
    store
        .enqueue_rule(&rule.id, event(), Some("second"), |_| true)
        .unwrap();
    store
        .enqueue_rule(&other.id, event(), Some("delivery"), |_| true)
        .unwrap();
    store.set_limit(1).unwrap();
    let first = store.claim(2).unwrap().remove(0);
    assert!(store.claim(3).unwrap().is_empty());
    store.set_limit(2).unwrap();
    let second = store.claim(4).unwrap();
    assert_eq!(second.len(), 1);
    assert_eq!(second[0].rule_id, other.id);
    store.set_enabled(&rule.id, false).unwrap();
    assert!(
        !store
            .enqueue_rule(&rule.id, event(), Some("paused"), |_| true)
            .unwrap()
    );
    let mut manual = event();
    manual.manual = true;
    assert!(
        store
            .enqueue_rule(&rule.id, manual, None, |_| true)
            .unwrap()
    );
    store.finish(&first.id, 5, None, None).unwrap();
    assert!(store.claim(6).unwrap().remove(0).event.manual);
    drop(worker);
    let _recovered = store.worker_lease(7, |_| true).unwrap().unwrap();
    let runs = store.snapshot().unwrap().runs;
    assert_eq!(
        runs.iter().map(|run| run.status).collect::<Vec<_>>(),
        vec![
            Status::Completed,
            Status::Queued,
            Status::Failed,
            Status::Failed
        ]
    );
    assert!(home.path().join(".hisyocode/automation.lease").is_file());
    let path = home.path().join(".hisyocode/automation.lease");
    let lease = schedule::try_store_lease(&path).unwrap().unwrap();
    assert!(store.set_limit(3).is_err());
    lease.unlock().unwrap();
    drop(lease);
    assert_eq!(store.snapshot().unwrap().max_concurrency, 2);
    store.set_limit(3).unwrap();
}

#[test]
fn stopped_gate_does_not_start_remaining_steps() {
    let (_home, store, rule) = fixture(vec![Step::Gate, command()]);
    store
        .enqueue_rule(&rule.id, event(), None, |_| true)
        .unwrap();
    store.claim(2).unwrap();
    let run = store.snapshot().unwrap().runs.remove(0);
    assert!(!run.occupies_slot());
    store.decide(&run.id, 0, None, Decision::Stop, 3).unwrap();
    let run = store.snapshot().unwrap().runs.remove(0);
    assert!(
        run.progress
            .iter()
            .all(|step| step.status == Status::Stopped)
    );
    assert!(store.claim(4).unwrap().is_empty());
}

#[cfg(unix)]
#[test]
fn command_context_is_stdin_and_folder_permission_is_checked_at_execution() {
    let (home, store, rule) = fixture(vec![command()]);
    let project = rule.project_directory();
    // Commands in a rule keep their configured executable even if an action ID is reused.
    project_actions::add(&project.cwd, "Replacement", "false", Vec::new()).unwrap();
    store
        .enqueue_rule(&rule.id, event(), None, |_| true)
        .unwrap();
    let run = store.claim(2).unwrap().remove(0);
    let Step::Command { action } = &run.steps[0] else {
        panic!("command step");
    };
    assert_eq!(
        execute_command(home.path(), &run, action).unwrap_err(),
        "フォルダの実行許可がありません"
    );
    project_actions::set_permission(home.path(), &project, true).unwrap();
    let output = execute_command(home.path(), &run, action).unwrap();
    assert_eq!(output.status, 0);
    assert_eq!(output.stdout, run.context());
    project_actions::set_permission(home.path(), &project, false).unwrap();
    assert!(execute_command(home.path(), &run, action).is_err());
}

#[test]
fn pr_watch_restart_deduplicates_each_failure_and_groups_unseen_checks() {
    use crate::git::pr_open::{Check, CheckState, PrStatus};
    use crate::git::pr_watch::PrWatch;

    let (home, store, mut rule) = fixture(vec![Step::Gate]);
    rule.trigger = Trigger::PrCheckFailed;
    store.update_rule(rule.clone(), false).unwrap();
    let check = |name: &str, job: Option<u64>| Check {
        name: name.into(),
        state: CheckState::Failed,
        url: job.map(|id| format!("https://github.com/example/project/actions/runs/27/job/{id}")),
        run_id: job.map(|_| 27),
    };
    let (a, b, no_url) = (check("A", Some(42)), check("B", Some(43)), check("no URL", None));
    let mut status = PrStatus {
        number: 13, title: "Change".into(), url: "https://example.test/pull/13".into(),
        state: "OPEN".into(), head_sha: "head".into(), head_ref: "branch".into(),
        base_ref: "main".into(), review_decision: None, checks: vec![a.clone()],
    };
    let dispatch = |watch: &mut PrWatch, status: &PrStatus, now| {
        let store = Store::new(home.path());
        pr_events(status, &watch.step(status).unwrap(), now)
            .into_iter()
            .map(|(event, receipts)| store.enqueue_project(home.path(), event, &receipts).unwrap())
            .sum::<usize>()
    };
    let new_watch = || PrWatch::new(home.path().to_owned(), 13);
    let mut watch = new_watch();
    assert_eq!(dispatch(&mut watch, &status, 1), 1);
    status.checks.push(b);
    assert_eq!(dispatch(&mut watch, &status, 2), 1);
    assert_eq!(dispatch(&mut new_watch(), &status, RECEIPT_MS + 2), 0);

    status.checks.extend([no_url, check("C", Some(44))]);
    assert_eq!(dispatch(&mut new_watch(), &status, RECEIPT_MS + 3), 1);
    assert_eq!(dispatch(&mut new_watch(), &status, RECEIPT_MS + 4), 0);
    let mut status_check = check("status", None);
    status_check.url = Some("https://example.test/status".into());
    status.checks = vec![status_check];
    assert_eq!(dispatch(&mut new_watch(), &status, RECEIPT_MS + 5), 1);
    status.head_sha = "new-head".into();
    assert_eq!(dispatch(&mut new_watch(), &status, RECEIPT_MS + 6), 1);
    let runs = Store::new(home.path()).snapshot().unwrap().runs;
    assert_eq!(runs.len(), 5);
    assert!(runs.iter().all(|run| run.rule_id == rule.id));
    assert_eq!(runs[0].event.context["failed_checks"], serde_json::json!(["A"]));
    assert_eq!(runs[1].event.context["failed_checks"], serde_json::json!(["B"]));
    assert_eq!(runs[2].event.context["failed_checks"], serde_json::json!(["no URL", "C"]));
}

#[test]
fn pr_events_dispatch_to_matching_project_and_trigger() {
    use crate::{
        git::pr_open::{Check, CheckState, PrStatus},
        git::pr_watch::WatchEvent,
    };
    let (home, store, mut rule) = fixture(vec![Step::Gate]);
    rule.trigger = Trigger::CiFailed;
    store.update_rule(rule, false).unwrap();
    let status = PrStatus {
        number: 13,
        title: "Change".into(),
        url: "https://example.test/pull/13".into(),
        state: "OPEN".into(),
        head_sha: "test-sha".into(),
        head_ref: "branch".into(),
        base_ref: "main".into(),
        review_decision: None,
        checks: vec![Check {
            name: "build".into(),
            state: CheckState::Failed,
            url: Some("https://github.com/example/project/actions/runs/27/job/42".into()),
            run_id: Some(27),
        }],
    };
    let change = WatchEvent::ChecksDone {
        passed: 0,
        failed: vec!["build".into()],
        new_failures: status.checks.clone(),
    };
    let events = pr_events(&status, &change, 1);
    assert_eq!(
        events
            .iter()
            .map(|(event, _)| event.trigger)
            .collect::<Vec<_>>(),
        vec![Trigger::PrCheckFailed, Trigger::CiFailed]
    );
    for (event, receipt) in events.clone().into_iter().chain(events) {
        store
            .enqueue_project(home.path(), event, &receipt)
            .unwrap();
    }
    let run = store.snapshot().unwrap().runs.remove(0);
    assert_eq!(run.event.context["pr_number"], 13);
    assert_eq!(run.event.context["failed_checks"][0]["run_id"], 27);
    assert_eq!(store.snapshot().unwrap().runs.len(), 1);
    let review = pr_events(&status, &WatchEvent::ReviewChanged("APPROVED".into()), 2);
    assert_eq!(review[0].0.trigger, Trigger::PrReviewChanged);
}
