use std::time::Duration;

pub fn start_secretary_queue(supervisor: crate::agent::Supervisor) -> std::io::Result<()> {
    std::thread::Builder::new()
        .name("hisyocode-secretary".into())
        .spawn(move || {
            crate::dlog::kv("secretary.queue.start", &[]);
            loop {
                secretary_queue_tick(&supervisor);
                sleep_ms(2_000);
            }
        })?;
    Ok(())
}

fn secretary_queue_tick(supervisor: &crate::agent::Supervisor) {
    if !crate::secretary::extra::get().secretary {
        return;
    }
    if let Err(error) = crate::secretary::pi::write_owned_fleet(&supervisor.list()) {
        crate::dlog::err("secretary.fleet", &error);
    }
    let pending = !crate::send::list().is_empty();
    if pending {
        crate::scan::collect();
        crate::send::flush();
    }
    crate::secretary::extra::drain_secretary_queue(supervisor);
}

fn sleep_ms(ms: u64) {
    std::thread::sleep(Duration::from_millis(ms.min(3_600_000)));
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::time::Instant;
    use crate::agent::{
        location::Location, AgentEvent, ApprovalKind, ApprovalRequest, FakeAdapter, FakeRule,
        FakeScript, ProviderId, StartParams, Supervisor, TurnOutcome,
    };

    #[test]
    fn secretary_queue_runs_cli_notes_and_agent_tags_after_reenabled() {
        let home = crate::secretary::ensure().unwrap();
        assert!(crate::test_home::isolated(&home));
        let mut script = FakeScript::new("secretary-native");
        script.rules.push(FakeRule {
            text: "要確認: 本文".into(),
            events: vec![
                AgentEvent::Approval {
                    request: ApprovalRequest {
                        id: "secretary-approval".into(),
                        turn_id: "turn-1".into(),
                        item_id: None,
                        kind: ApprovalKind::Other {
                            summary: "fixture".into(),
                        },
                        detail: None, reason: None, diff: None,
                    },
                },
                AgentEvent::ApprovalResolved {
                    approval_id: "secretary-approval".into(),
                    decision: None,
                },
            ],
        });
        script.rules.push(FakeRule {
            text: "やれ。止まらず続けて。".into(),
            events: vec![AgentEvent::TurnCompleted {
                turn_id: "whip".into(),
                outcome: TurnOutcome::Completed,
            }],
        });
        let supervisor = Supervisor::new(vec![Arc::new(FakeAdapter::new(script))]);
        let (events, observed) = std::sync::mpsc::channel();
        supervisor.subscribe(Arc::new(move |event| {
            let _ = events.send(event.clone());
        }));
        let thread = supervisor
            .start(
                &ProviderId("fake".into()),
                StartParams {
                    project: None,
                    side_session: false,
                    account_profile: None,
                    cwd: home.clone(),
                    additional_folders: Vec::new(),
                    model: None,
                    permission_mode: crate::session::PermissionMode::Supervised,
                    initial_prompt: None,
                    resume_native_id: None,
                    service_tier: None,
                    fork_from_native_id: None,
                    effort: None,
                    location: Location::Native,
                },
            )
            .unwrap();
        let original = crate::secretary::extra::get();
        let user_home = crate::sys::home_dir();
        let features = crate::secretary::extra::Features {
            secretary: false,
            ..original.clone()
        };
        crate::secretary::extra::save_in(&user_home, features).unwrap();

        // 秘書ホームの CLI と同じ形で受付箱に書く。
        let enqueue = |ops: &[serde_json::Value]| {
            let body: String = ops.iter().map(|op| format!("{op}\n")).collect();
            std::fs::write(home.join("inbox.jsonl"), body).unwrap();
        };
        enqueue(&[
            serde_json::json!({"op": "note", "id": "memory", "text": "キューの確認用メモ"}),
            serde_json::json!({"op": "send", "id": thread.0, "text": "要確認: 本文"}),
        ]);
        secretary_queue_tick(&supervisor);
        assert!(supervisor.pending_requests(&thread).is_empty());
        assert!(home.join("inbox.jsonl").is_file());

        crate::secretary::extra::save_in(&user_home, original).unwrap();
        secretary_queue_tick(&supervisor);
        let deadline = Instant::now() + Duration::from_secs(3);
        while !matches!(
            observed
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .unwrap()
                .event,
            AgentEvent::Approval { .. }
        ) {}
        assert!(!home.join("inbox.jsonl").exists());
        assert!(std::fs::read_to_string(home.join("memories/MEMORY.md"))
            .unwrap()
            .contains("キューの確認用メモ"));

        enqueue(&[
            serde_json::json!({"op": "permit", "id": thread.0, "action": "allow"}),
            serde_json::json!({"op": "whip", "id": thread.0}),
        ]);
        secretary_queue_tick(&supervisor);
        let deadline = Instant::now() + Duration::from_secs(3);
        let mut approved = false;
        loop {
            let event = observed
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .unwrap();
            match event.event {
                AgentEvent::ApprovalResolved { approval_id, .. } => {
                    approved = approval_id == "secretary-approval";
                }
                AgentEvent::TurnCompleted { turn_id, .. } if turn_id == "whip" => break,
                _ => {}
            }
        }
        assert!(approved);
        let fleet = std::fs::read_to_string(home.join("state/fleet.json")).unwrap();
        assert!(fleet.contains(&thread.0));
        let log = crate::dlog::tail_where(100, |_| true);
        assert!(log
            .lines()
            .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
            .any(|event| event["kind"] == "secretary.op"
                && event["op"] == "permit"
                && event["status"] == "sent"));
        assert!(!log.contains("キューの確認用メモ"));
    }
}
