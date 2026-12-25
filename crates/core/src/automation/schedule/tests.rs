use super::*;

#[test]
fn add_due_advance() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path().to_path_buf();
    let job = add(&dir, &dir, "a1", 10, 1_000).unwrap();
    assert_eq!(job.next_ms, 1_000 + 10 * 60_000);
    assert_eq!(evaluate_due(&job, 1_000, GRACE_MS), None);
    let job = update_job(&dir, &dir, &job.id, |job| job.next_ms = 50).unwrap();
    assert!(evaluate_due(&job, 50, GRACE_MS).is_some());
    assert!(advance_due(&dir, &dir, &job, 50, true).unwrap().is_some());
    assert!(load(&dir, &dir).jobs[0].next_ms > 50);
    remove(&dir, &dir, &job.id).unwrap();
    assert!(load(&dir, &dir).jobs.is_empty());
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn schedule_calendar_uses_local_weekdays_and_dst() {
    let day = |date| crate::sys::civil_day(date).unwrap() as u64 * 86_400_000;
    let after = day("2026-12-07") + 7 * 60 * MINUTE_MS; // Monday 09:00 UTC+02.
    let utc_plus_two = |_| Some(7200);
    assert_eq!(
        next_calendar_ms(after - 1, &Weekday::ALL, 9, 0, utc_plus_two),
        Some(after)
    );
    assert_eq!(
        next_calendar_ms(after, &Weekday::ALL, 9, 0, utc_plus_two),
        Some(after + 86_400_000)
    );
    assert_eq!(
        next_calendar_ms(after, &[Weekday::Mon, Weekday::Wed], 9, 0, utc_plus_two),
        Some(after + 2 * 86_400_000)
    );
    let spring = day("2026-03-29") + 60 * MINUTE_MS;
    let spring_offset = |at| Some(if at < spring { 3600 } else { 7200 });
    assert_eq!(
        next_calendar_ms(spring - 1, &[Weekday::Sun], 2, 30, spring_offset),
        Some(day("2026-04-05") + 30 * MINUTE_MS)
    );
    let autumn = day("2026-10-25") + 60 * MINUTE_MS;
    let autumn_offset = |at| Some(if at < autumn { 7200 } else { 3600 });
    assert_eq!(
        next_calendar_ms(autumn - 60 * MINUTE_MS, &Weekday::ALL, 2, 30, autumn_offset),
        Some(autumn - 30 * MINUTE_MS)
    );
    assert_eq!(
        next_calendar_ms(autumn, &Weekday::ALL, 2, 30, autumn_offset),
        Some(day("2026-10-26") + 90 * MINUTE_MS)
    );
    assert!(parse_local_datetime("2026-02-29", 9, 0).is_none());
    let local = parse_local_datetime("2026-12-09", 9, 0).unwrap();
    assert_eq!(
        compute_next_ms(&ScheduleSpec::Daily { hour: 9, minute: 0 }, local - 1),
        Some(local)
    );
    assert_eq!(
        compute_next_ms(
            &ScheduleSpec::Weekly {
                weekdays: vec![Weekday::Wed],
                hour: 9,
                minute: 0
            },
            local - 1
        ),
        Some(local)
    );
    assert_eq!(
        compute_next_ms(&ScheduleSpec::Once { at_ms: local }, local - 1),
        Some(local)
    );
    assert_eq!(
        compute_next_ms(&ScheduleSpec::Once { at_ms: local }, local),
        None
    );
    assert_eq!(
        compute_next_ms(&ScheduleSpec::EveryMinutes { every_mins: 12 }, after),
        Some(after + 12 * MINUTE_MS)
    );
}

#[test]
fn schedule_due_respects_pause_grace_catch_up_and_once() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    let project = dir.path().join("project");
    fs::create_dir(&project).unwrap();
    let folder = project.as_path();
    let draft = |spec, catch_up| JobDraft {
        name: None,
        spec,
        task: TaskKind::Action {
            action_id: "check".into(),
        },
        catch_up,
    };
    let once = put(
        &home, folder,
        None,
        draft(ScheduleSpec::Once { at_ms: 1000 }, false),
        0,
    )
    .unwrap();
    assert_eq!(evaluate_due(&once, 999, 100), None);
    assert_eq!(evaluate_due(&once, 1099, 100), Some(Due::Run));
    assert_eq!(evaluate_due(&once, 1100, 100), Some(Due::Skip));
    let paused = set_paused(&home, folder, &once.id, true, 999).unwrap();
    assert_eq!(evaluate_due(&paused, 1200, 100), None);
    let resumed = set_paused(&home, folder, &once.id, false, 1200).unwrap();
    assert_eq!(evaluate_due(&resumed, 1200, 100), None);
    assert!(advance_due(&home, folder, &resumed, 1200, false).unwrap().is_none());
    let recorded = history(&home, folder).unwrap().runs;
    assert_eq!(recorded.len(), 1);
    assert_eq!(recorded[0].outcome, RunOutcome::Skipped);
    let completed = &load(&home, folder).jobs[0];
    assert_eq!(completed.next_ms, 0);
    assert_eq!(evaluate_due(completed, 1300, 100), None);
    let interval = put(
        &home, folder,
        None,
        draft(ScheduleSpec::EveryMinutes { every_mins: 1 }, true),
        0,
    )
    .unwrap();
    let now = 10 * MINUTE_MS;
    assert_eq!(evaluate_due(&interval, now, GRACE_MS), Some(Due::Run));
    set_paused(&home, folder, &interval.id, true, 0).unwrap();
    let next = set_paused(&home, folder, &interval.id, false, now).unwrap();
    assert_eq!(next.next_ms, now + MINUTE_MS);
    assert_eq!(evaluate_due(&next, now, GRACE_MS), None);
}

#[test]
fn schedule_loads_legacy_jobs_and_keeps_last_200_records() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    let project = dir.path().join("project");
    fs::create_dir(&project).unwrap();
    let folder = project.as_path();
    fs::create_dir(folder.join(".hisyocode")).unwrap();
    fs::write(
        path(folder),
        r#"{"jobs":[{"id":"s1","actionId":"a1","everyMins":10,"nextMs":600000}]}"#,
    )
    .unwrap();
    let job = load(&home, folder).jobs.remove(0);
    assert_eq!(
        job.task(),
        TaskKind::Action {
            action_id: "a1".into()
        }
    );
    assert_eq!(job.spec(), ScheduleSpec::EveryMinutes { every_mins: 10 });
    assert_eq!(evaluate_due(&job, 4_000_000, GRACE_MS), Some(Due::Run));
    assert!(!job.paused);
    let record = start_manual(&home, folder, &job, 205).unwrap();
    let lease = lock_for_update(&home, folder, LOCK_WAIT).unwrap();
    for n in 0..205 {
        let skipped = new_record(&job, n, RunOutcome::Skipped, Some("late".into()));
        append_record(folder, &skipped, None).unwrap();
    }
    drop(lease);
    let before = history(&home, folder).unwrap();
    assert_eq!(before.runs.len(), HISTORY_LIMIT + 1);
    assert_eq!(before.runs.first(), Some(&record));
    let record = finish_run(
        &home, folder,
        record,
        RunOutcome::Ran,
        None,
        Some("thread".into()),
        None,
        None,
    )
    .unwrap();
    let history = history(&home, folder).unwrap();
    assert_eq!(history.runs.len(), HISTORY_LIMIT);
    assert_eq!(history.runs[0].at_ms, 5);
    assert_eq!(record.outcome, RunOutcome::Ran);
    assert_eq!(load(&home, folder).jobs[0].last_run_ms, Some(205));
    assert_eq!(load(&home, folder).jobs[0].next_ms, 600000);
}

#[test]
fn schedule_calendar_recomputes_after_offset_change_and_pause() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    let project = dir.path().join("project");
    fs::create_dir(&project).unwrap();
    let folder = project.as_path();
    let now = 1_800_000_000_000;
    let offset = crate::sys::local_utc_offset(now).unwrap();
    for spec in [
        ScheduleSpec::Daily {
            hour: 9,
            minute: 15,
        },
        ScheduleSpec::Weekly {
            weekdays: vec![Weekday::Mon],
            hour: 9,
            minute: 15,
        },
    ] {
        let job = put(
            &home, folder,
            None,
            JobDraft {
                name: None,
                spec: spec.clone(),
                task: TaskKind::Action {
                    action_id: "check".into(),
                },
                catch_up: true,
            },
            now,
        )
        .unwrap();
        update_job(&home, folder, &job.id, |job| {
            job.utc_offset = Some(offset + 3600);
            job.next_ms -= 3_600_000;
        })
        .unwrap();
        let refreshed = refresh_calendar(&home, folder, now).unwrap();
        let job = refreshed
            .jobs
            .iter()
            .find(|current| current.id == job.id)
            .unwrap();
        assert_eq!(job.utc_offset, Some(offset));
        assert_eq!(job.next_ms, compute_next_ms(&spec, now).unwrap());

        set_paused(&home, folder, &job.id, true, now).unwrap();
        let late = job.next_ms + MINUTE_MS;
        let resumed = set_paused(&home, folder, &job.id, false, late).unwrap();
        assert_eq!(resumed.next_ms, compute_next_ms(&spec, late).unwrap());
    }
}

#[test]
fn schedule_reservation_recovers_history_written_before_schedule() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    let project = dir.path().join("project");
    fs::create_dir(&project).unwrap();
    let folder = project.as_path();
    let job = put(
        &home, folder,
        None,
        JobDraft {
            name: None,
            spec: ScheduleSpec::Once { at_ms: 1 },
            task: TaskKind::Action {
                action_id: "check".into(),
            },
            catch_up: true,
        },
        0,
    )
    .unwrap();
    let mut record = new_record(&job, 2, RunOutcome::Running, None);
    record.pid = None;
    write_json(
        &history_path(folder),
        &HistoryList {
            runs: vec![record],
            pending: Some(PendingAdvance {
                job_id: job.id.clone(),
                previous_ms: 1,
                next_ms: 0,
                last_run_ms: Some(2),
                utc_offset: None,
                paused: false,
            }),
        },
    )
    .unwrap();

    assert_eq!(
        history(&home, folder).unwrap().runs[0].outcome,
        RunOutcome::Unknown
    );
    assert!(advance_due(&home, folder, &job, 3, false).unwrap().is_none());
    assert_eq!(load(&home, folder).jobs[0].next_ms, 0);
    assert_eq!(history(&home, folder).unwrap().runs.len(), 1);
}

#[test]
fn schedule_concurrent_processes_create_one_run() {
    const CHILD_PROJECT: &str = "HISYOCODE_SCHEDULE_TEST_CHILD_PROJECT";
    if let Some(folder) = std::env::var_os(CHILD_PROJECT) {
        let folder = Path::new(&folder);
        let home = folder.with_file_name("home");
        let job = load_checked(&home, folder).unwrap().jobs.remove(0);
        advance_due(&home, folder, &job, MINUTE_MS, false).unwrap();
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    let project = dir.path().join("project");
    fs::create_dir(&project).unwrap();
    let folder = project.as_path();
    let job = add(&home, folder, "check", 1, 0).unwrap();
    let child = crate::sys::cmd(std::env::current_exe().unwrap())
        .args([
            "--exact",
            concat!(module_path!(), "::schedule_concurrent_processes_create_one_run").trim_start_matches(concat!(env!("CARGO_CRATE_NAME"), "::")),
        ])
        .env(CHILD_PROJECT, folder)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let result = advance_due(&home, folder, &job, MINUTE_MS, false);
    let output = child.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stdout)
    );
    let history = history(&home, folder).unwrap();
    assert_eq!(history.runs.len(), 1);
    assert_eq!(
        history.runs[0].outcome,
        if result.unwrap().is_some() {
            RunOutcome::Running
        } else {
            RunOutcome::Unknown
        }
    );
}

#[test]
fn schedule_lease_stays_in_home_and_finish_waits_for_writer() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    let project = dir.path().join("project");
    fs::create_dir(&project).unwrap();
    let job = add(&home, &project, "check", 1, 0).unwrap();
    let record = start_manual(&home, &project, &job, 1).unwrap();
    let lease = project_lease(&home, &project, LOCK_WAIT).unwrap();
    let store = path(&project);
    assert!(!store.with_extension("lease").exists());
    let leases = fs::read_dir(home.join(".hisyocode/schedule-leases"))
        .unwrap().collect::<Result<Vec<_>, _>>().unwrap();
    assert_eq!(leases.len(), 1);
    assert_eq!(leases[0].path().extension().unwrap(), "lease");
    assert_eq!(leases[0].path().file_stem().unwrap().len(), 64);
    std::thread::scope(|scope| {
        let (started, ready) = std::sync::mpsc::channel();
        let home = &home;
        let project = &project;
        let finish = scope.spawn(move || {
            started.send(()).unwrap();
            finish_run(home, project, record, RunOutcome::Ran, None, None, None, None)
        });
        ready.recv().unwrap();
        std::thread::sleep(Duration::from_millis(180));
        drop(lease);
        assert_eq!(finish.join().unwrap().unwrap().outcome, RunOutcome::Ran);
    });
}

#[test]
fn schedule_history_recognizes_live_owner_in_another_process() {
    use std::io::BufRead;
    use std::process::Stdio;
    const CHILD_PROJECT: &str = "HISYOCODE_SCHEDULE_OWNER_TEST_PROJECT";
    if let Some(folder) = std::env::var_os(CHILD_PROJECT) {
        let project = Path::new(&folder);
        let home = project.with_file_name("home");
        let job = load_checked(&home, project).unwrap().jobs.remove(0);
        start_manual(&home, project, &job, 1).unwrap();
        println!("schedule-owner-ready");
        std::io::stdin().lock().read_line(&mut String::new()).unwrap();
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    let project = dir.path().join("project");
    fs::create_dir(&project).unwrap();
    add(&home, &project, "check", 1, 0).unwrap();
    let mut child = crate::sys::cmd(std::env::current_exe().unwrap())
        .args(["--exact", concat!(module_path!(), "::schedule_history_recognizes_live_owner_in_another_process").trim_start_matches(concat!(env!("CARGO_CRATE_NAME"), "::")), "--nocapture"])
        .env(CHILD_PROJECT, &project)
        .stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().unwrap();
    let mut stdout = std::io::BufReader::new(child.stdout.take().unwrap());
    assert!((&mut stdout).lines().any(|line| line.unwrap() == "schedule-owner-ready"));
    let running = history(&home, &project);
    drop(child.stdin.take());
    assert!(child.wait().unwrap().success());
    let record = running.unwrap().runs.remove(0);
    assert_eq!(record.pid, Some(child.id()));
    assert_eq!(record.outcome, RunOutcome::Running);
    assert_eq!(history(&home, &project).unwrap().runs[0].outcome, RunOutcome::Unknown);
}

#[test]
fn schedule_registry_loads_legacy_paths_and_preserves_wsl() {
    use crate::agent::location::Location;
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    fs::create_dir(home.join(".hisyocode")).unwrap();
    fs::write(
        home.join(".hisyocode/schedule-projects.json"),
        r#"["/native"]"#,
    )
    .unwrap();
    let wsl = RegisteredProject {
        cwd: "/work".into(),
        location: Location::Wsl {
            distro: "Ubuntu".into(),
        },
    };
    register_project(home, wsl.clone()).unwrap();
    assert_eq!(
        registered_projects(home).unwrap(),
        [
            RegisteredProject {
                cwd: "/native".into(),
                location: Location::Native
            },
            wsl,
        ]
    );
}

#[test]
fn rejects_bad_input() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path().to_path_buf();
    assert_eq!(
        add(&dir, &dir, "", 10, 0).unwrap_err(),
        "アクションを入力してください"
    );
    assert_eq!(add(&dir, &dir, "a1", 0, 0).unwrap_err(), "間隔が不正");
    let _ = fs::remove_dir_all(&dir);
}
