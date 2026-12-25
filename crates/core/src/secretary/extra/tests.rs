use super::*;

#[test]
fn features_default_on() {
    let f = Features::default();
    assert!(f.secretary);
    assert!(f.whip);
    assert_eq!(f.whip_daily_cap, 12);
    assert!(!f.auto_worktree);
    assert!(f.auto_title);
    assert!(!f.auto_pr_link);
    assert!(!f.suggest_prompts);
    assert!(f.auto_settle);
    assert!(!f.auto_compact);
    assert_eq!(f.auto_compact_threshold, 80);
    assert!(!f.auto_archive);
    assert_eq!(f.auto_archive_hours, 14 * 24);
}

#[test]
fn archive_after_reads_days_and_hours() {
    assert_eq!(parse_archive_after("3"), Some(72));
    assert_eq!(parse_archive_after("3日"), Some(72));
    assert_eq!(parse_archive_after(" 2 d "), Some(48));
    assert_eq!(parse_archive_after("12時間"), Some(12));
    assert_eq!(parse_archive_after("36h"), Some(36));
    assert_eq!(parse_archive_after("0"), None);
    assert_eq!(parse_archive_after("abc"), None);
    assert_eq!(parse_archive_after("1000日"), None);
    assert_eq!(archive_after_label(12), "12 時間");
    assert_eq!(archive_after_label(72), "3 日");
    assert_eq!(archive_after_label(36), "1 日 12 時間");
}

#[test]
fn archive_after_steps_by_hour_then_day() {
    assert_eq!(step_archive_hours(23, true), 24);
    assert_eq!(step_archive_hours(24, true), 48);
    assert_eq!(step_archive_hours(24, false), 23);
    assert_eq!(step_archive_hours(1, false), 1);
    assert_eq!(step_archive_hours(36, false), 24);
    assert_eq!(step_archive_hours(36, true), 48);
    assert_eq!(step_archive_hours(48, false), 24);
}

#[test]
fn undelivered_assignments_leave_the_job_open() {
    let job = crate::secretary::work::add("引き継ぎの確認", "依頼の本文");
    let target = "missing-assignment-target";
    assert_eq!(
        crate::secretary::work::assign(&job.title, target).err().as_deref(),
        Some("エージェントがありません")
    );
    let saved = crate::secretary::work::find(&job.id).unwrap();
    assert_eq!(saved.status, "open");
    assert!(saved.agent_id.is_empty());

    let supervisor = Supervisor::new(vec![]);
    let result = run_owned_op(
        &supervisor,
        &ThreadId(target.into()),
        None,
        SecretaryOp {
            op: "assign",
            id: &job.id,
            text: target,
            action: "",
            op_id: "assign-test",
        },
    );
    assert!(result.is_err());
    let saved = crate::secretary::work::find(&job.id).unwrap();
    assert_eq!(saved.status, "open");
    assert!(saved.agent_id.is_empty());
}

#[test]
fn auto_compact_waits_for_threshold_and_known_max() {
    assert!(!should_auto_compact(false, 80, 90, Some(100), false));
    assert!(!should_auto_compact(true, 80, 90, None, false));
    assert!(!should_auto_compact(true, 80, 79, Some(100), false));
    assert!(should_auto_compact(true, 80, 80, Some(100), false));
    assert!(!should_auto_compact(true, 80, 90, Some(100), true));
}
