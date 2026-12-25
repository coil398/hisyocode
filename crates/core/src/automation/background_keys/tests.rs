use super::*;
use crate::{
    agent::{
        location::Location, AgentEvent, ProviderId, RateLimitSnapshot, RateWindow, ThreadEvent,
        ThreadId, UsageState,
    },
    text::links::{Route, UrlRouteKind},
    providers::multimodel::{FanoutEntry, FanoutGroup},
    session::plan_doc::ThreadPlan,
    providers::provider_switch::{SwitchChain, SwitchSegment},
    session::PermissionMode,
    threads::Placement,
    ui_prefs::ThreadRead,
    project::workspaces::Workspace,
};
use std::{fs, path::PathBuf};

fn alias(id: &str) -> ThreadKey {
    ThreadKey(format!("{PREFIX}{id}"))
}

fn claude(id: &str) -> ThreadKey {
    ThreadKey::for_runtime("claude", id)
}

fn event_meta(home: &Path, id: &str, agent: &str) {
    let meta = event_replay::ThreadMeta {
        thread_id: id.into(),
        agent: agent.into(),
        cwd: None,
        location: None,
        title: None,
        native_session_id: None,
        model: None,
        parent: None,
        account_profile: None,
        side_session: false,
    };
    event_replay::save_meta(home, &meta).unwrap();
}

fn event(home: &Path, id: &str) {
    events::append(
        home,
        &ThreadEvent {
            thread_id: ThreadId(id.into()),
            seq: 1,
            at_ms: 1,
            event: AgentEvent::Started {
                native_session_id: id.into(),
                model: "model".into(),
            },
        },
    )
    .unwrap();
}

fn route() -> Route {
    Route::Url {
        kind: UrlRouteKind::Lan,
        origin: "http://localhost".into(),
    }
}

#[test]
fn merges_five_metadata_pairs_and_rekeys_workspaces_and_unread() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path();
    let mut meta = MetaStore::default();
    let mut spaces = Workspaces::default();
    let mut reads = ThreadReads::default();
    spaces.workspaces.push(Workspace {
        id: 1,
        remote: Some(BACKGROUND_REMOTE_ID.into()),
        ..Default::default()
    });
    for index in 0..5 {
        let id = format!("h-{index}");
        event_meta(home, &id, "claude");
        event(home, &id);
        let old = alias(&id);
        let local = claude(&id);
        let archived = Placement::Archived { at: 2 };
        meta.threads.insert(
            local.clone(),
            ThreadMeta {
                title: Some("local title".into()),
                changed_at: 2,
                placement: if index == 4 {
                    archived
                } else {
                    Placement::Active
                },
                ..Default::default()
            },
        );
        meta.threads.insert(
            old.clone(),
            ThreadMeta {
                effort: (index < 4).then(|| "high".into()),
                permission_mode: (index < 4).then_some(PermissionMode::FullAccess),
                title: Some("background title".into()),
                changed_at: 1,
                launch_route: Some(route()),
                placement: Placement::Deleted { at: 1 },
                ..Default::default()
            },
        );
        if index < 4 {
            spaces.threads.insert(old.clone(), 1);
            spaces.muted_threads.insert(old.clone());
        }
        if index == 0 {
            let mut read = ThreadRead::default();
            read.observed = Some((1, 1));
            read.mark(false);
            reads.0.insert(local, read);
        }
        let mut unread = ThreadRead::default();
        unread.observed = Some((2, 2));
        reads.0.insert(old, unread);
    }
    meta.save(home).unwrap();
    spaces.save(home).unwrap();
    reads.save(home).unwrap();

    migrate(home).unwrap();

    let meta = MetaStore::load(home).unwrap();
    assert_eq!(meta.threads.len(), 5);
    for index in 0..5 {
        let key = claude(&format!("h-{index}"));
        let item = &meta.threads[&key];
        assert_eq!(item.title.as_deref(), Some("local title"));
        assert_eq!(item.changed_at, 2);
        assert_eq!(item.launch_route, None);
        if index < 4 {
            assert_eq!(item.effort.as_deref(), Some("high"));
            assert_eq!(item.permission_mode, Some(PermissionMode::FullAccess));
            assert_eq!(item.placement, Placement::Active);
        } else {
            assert_eq!(item.placement, Placement::Archived { at: 2 });
        }
    }
    let spaces = Workspaces::load(home).unwrap();
    assert_eq!(spaces.workspaces[0].remote, None);
    assert_eq!(
        spaces.threads,
        (0..4)
            .map(|index| (claude(&format!("h-{index}")), 1))
            .collect()
    );
    assert_eq!(
        spaces.muted_threads,
        spaces.threads.keys().cloned().collect()
    );
    let reads = ThreadReads::load(home);
    assert_eq!(reads.0.len(), 5);
    assert_eq!(reads.0[&claude("h-0")].seen_marker(), Some((1, 1)));
    for index in 0..5 {
        let read = &reads.0[&claude(&format!("h-{index}"))];
        assert!(read.unread());
        assert_eq!(read.observed, Some((2, 2)));
    }
    meta.save(home).unwrap();
    spaces.save(home).unwrap();
    reads.save(home).unwrap();
    assert_no_old_keys(home);
    assert_no_write(home);
}

#[test]
fn resolves_events_only_and_meta_only_and_removes_orphans() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path();
    event(home, "h-known");
    event(home, "h-unknown");
    event(home, "h-ambiguous");
    event_meta(home, "h-agy", "agy");
    event_meta(home, "h-plan-only", "claude");

    let mut meta = MetaStore::default();
    for id in ["h-known", "h-ambiguous"] {
        meta.threads.insert(
            claude(id),
            ThreadMeta {
                title: Some(id.into()),
                ..Default::default()
            },
        );
    }
    meta.threads.insert(
        ThreadKey::for_runtime("codex", "h-ambiguous"),
        ThreadMeta {
            title: Some("codex".into()),
            ..Default::default()
        },
    );
    meta.threads.insert(
        alias("h-agy"),
        ThreadMeta {
            title: Some("agy".into()),
            launch_route: Some(route()),
            ..Default::default()
        },
    );
    meta.threads.insert(
        alias("h-orphan"),
        ThreadMeta {
            title: Some("orphan".into()),
            ..Default::default()
        },
    );
    meta.save(home).unwrap();
    let mut reads = ThreadReads::default();
    for id in ["h-known", "h-unknown", "h-ambiguous", "h-agy", "h-orphan"] {
        reads.0.insert(alias(id), ThreadRead::default());
    }
    reads.0.get_mut(&alias("h-unknown")).unwrap().mark(true);
    reads.save(home).unwrap();
    let plan = ThreadPlan {
        content: "plan".into(),
        ..Default::default()
    };
    for id in ["h-unknown", "h-orphan", "h-plan-only"] {
        plan_doc::save(home, &alias(id), &plan).unwrap();
    }

    migrate(home).unwrap();

    let reads = ThreadReads::load(home);
    let agy = ThreadKey("other:agy/h-agy".into());
    assert_eq!(
        reads.0.keys().cloned().collect::<BTreeSet<_>>(),
        [
            alias("h-unknown"),
            alias("h-ambiguous"),
            claude("h-known"),
            agy.clone()
        ]
        .into()
    );
    assert!(reads.0[&alias("h-unknown")].unread());
    let meta = MetaStore::load(home).unwrap();
    assert!(!meta.threads.contains_key(&alias("h-orphan")));
    assert_eq!(meta.threads[&agy].title.as_deref(), Some("agy"));
    assert_eq!(meta.threads[&agy].launch_route, None);
    assert_eq!(
        plan_doc::load(home, &alias("h-unknown")).unwrap(),
        Some(plan.clone())
    );
    assert_eq!(plan_doc::load(home, &alias("h-orphan")).unwrap(), None);
    assert_eq!(plan_doc::load(home, &alias("h-plan-only")).unwrap(), None);
    assert_eq!(
        plan_doc::load(home, &claude("h-plan-only")).unwrap(),
        Some(plan)
    );
    assert_no_write(home);
}

#[test]
fn resumes_after_plans_move_and_round_trips_other_stores() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path();
    let old = alias("h-anchor");
    let anchor = claude("h-anchor");
    let old_child = alias("h-child");
    let child = ThreadKey::for_runtime("codex", "h-child");
    event_meta(home, "h-anchor", "claude");
    event_meta(home, "h-child", "codex");
    let mut meta = MetaStore::default();
    meta.set_parent(child.clone(), Some(old.clone()), 1);
    meta.set_launched_by(child.clone(), Some(old.clone()), 1);
    meta.save(home).unwrap();
    let mut switches = provider_switch::ProviderSwitchStore::default();
    switches.chains.insert(
        old.clone(),
        SwitchChain {
            anchor: old.clone(),
            segments: vec![
                SwitchSegment {
                    key: old.clone(),
                    provider: "claude".into(),
                    model: None,
                    started_at: None,
                },
                SwitchSegment {
                    key: old_child.clone(),
                    provider: "codex".into(),
                    model: None,
                    started_at: Some(2),
                },
            ],
            pending: None,
        },
    );
    provider_switch::save(home, &switches).unwrap();
    let mut queue = QueueStore::default();
    queue.enqueue(anchor.clone(), "local prompt", 1).unwrap();
    queue.enqueue(old.clone(), "background prompt", 2).unwrap();
    queue.hold(&old);
    queue.save(home).unwrap();
    let mut pending = PendingQueue::default();
    pending.enqueue(
        PendingOp::MovePin {
            key: old.clone(),
            target: old_child.clone(),
            after: true,
        },
        1,
    );
    pending.save(home).unwrap();
    let draft = drafts::SavedDraft {
        text: "draft".into(),
        attachments: vec![],
    };
    drafts::save_drafts(home, &[(format!("thread:{}", old.0), draft.clone())].into()).unwrap();

    let project =
        agent_projects::create(home, "project".into(), "".into(), "".into(), vec![]).unwrap();
    agent_projects::set_project(home, &old, Some(project.id.clone())).unwrap();
    agent_projects::tasks::set_coordinator(home, &project.id, old.clone()).unwrap();
    agent_projects::memory::save(
        home,
        &project.id,
        None,
        "note".into(),
        "body".into(),
        Some(old_child.clone()),
    )
    .unwrap();

    let mut fanout = FanoutStore::default();
    fanout.insert(FanoutGroup {
        id: "fanout".into(),
        prompt: "do work".into(),
        created_at: 1,
        base_rev: None,
        source_cwd: home.into(),
        entries: vec![FanoutEntry {
            launch_computer: None,
            launch_route: Some(route()),
            key: Some(old_child.clone()),
            provider: "codex".into(),
            model: None,
            location: Location::Native,
            remote: Some(BACKGROUND_REMOTE_ID.into()),
            cwd: home.into(),
            branch: None,
            error: None,
        }],
    });
    fanout.save_atomic(&FanoutStore::path(home)).unwrap();

    let mut split = work_split::Plan::new(
        old.clone(),
        "request".into(),
        work_split::Proposal {
            steps: vec![work_split::Assignment {
                title: "step".into(),
                task: "work".into(),
                provider: ProviderId("codex".into()),
                model: None,
                remote: Some(BACKGROUND_REMOTE_ID.into()),
                folder: None,
                order: 1,
            }],
            ..Default::default()
        },
    );
    split.steps[0].child = Some(old_child.clone());
    let mut waiting = split.steps[0].assignment.clone();
    waiting.order = 2;
    split.steps.push(work_split::Step::new(waiting));
    work_split::save(home, &split).unwrap();
    delegate::save_remote_delegation(
        home,
        delegate::RemoteDelegation {
            parent_key: old.clone(),
            parent_remote: Some(BACKGROUND_REMOTE_ID.into()),
            parent_thread: ThreadId("h-anchor".into()),
            child_key: old_child.clone(),
            child_remote: Some(BACKGROUND_REMOTE_ID.into()),
            child_thread: ThreadId("h-child".into()),
            target_label: "codex".into(),
            launch_route: Some(route()),
            provider: ProviderId("codex".into()),
            model: None,
            cwd: home.into(),
            branch: None,
            created_at: 1,
            delivered: false,
            work_split_attempt: None,
        },
        &BTreeSet::new(),
    )
    .unwrap();

    let location = Location::Native;
    let mut limits = LimitCache::default();
    limits.merge(
        Some(BACKGROUND_REMOTE_ID),
        &location,
        "codex",
        None,
        &UsageState::Known {
            snapshot: RateLimitSnapshot {
                windows: vec![RateWindow {
                    label: "5h".into(),
                    used_percent: 10.0,
                    window_minutes: Some(300),
                    resets_at_ms: Some(20),
                }],
                plan: None,
            },
            at_ms: 10,
        },
    );
    limits.save(home).unwrap();

    let cwd = home.join("project");
    fs::create_dir(&cwd).unwrap();
    schedule::register_project(
        home,
        schedule::RegisteredProject {
            cwd: cwd.clone(),
            location,
        },
    )
    .unwrap();
    let job = schedule::put(
        home,
        &cwd,
        None,
        schedule::JobDraft {
            name: Some("job".into()),
            spec: schedule::ScheduleSpec::EveryMinutes { every_mins: 5 },
            catch_up: true,
            task: schedule::TaskKind::Ai {
                prompt: "work".into(),
                provider: ProviderId("claude".into()),
                model: None,
                permission: PermissionMode::Supervised,
                target_thread: Some(old.clone()),
                worktree: false,
            },
        },
        123_456,
    )
    .unwrap();
    let run = schedule::start_manual(home, &cwd, &job, 123_457).unwrap();
    schedule::finish_run(
        home,
        &cwd,
        run,
        schedule::RunOutcome::Ran,
        None,
        Some("h-anchor".into()),
        Some(old.clone()),
        None,
    )
    .unwrap();

    let plan = ThreadPlan {
        content: "plan".into(),
        saved_at: Some(1),
        ..Default::default()
    };
    plan_doc::save(home, &old, &plan).unwrap();
    plan_doc::migrate_key(home, &old, Some(&anchor)).unwrap();
    assert!(provider_switch::load(home).chains.contains_key(&old));

    migrate(home).unwrap();

    assert_eq!(plan_doc::load(home, &old).unwrap(), None);
    assert_eq!(plan_doc::load(home, &anchor).unwrap(), Some(plan.clone()));
    plan_doc::save(home, &anchor, &plan).unwrap();
    let meta = MetaStore::load(home).unwrap();
    assert_eq!(meta.threads[&child].parent.as_ref(), Some(&anchor));
    assert_eq!(meta.threads[&child].launched_by.as_ref(), Some(&anchor));
    meta.save(home).unwrap();
    let switches = provider_switch::load(home);
    assert_eq!(switches.chains[&anchor].anchor, anchor);
    assert_eq!(switches.resolve_anchor(&child), anchor);
    assert_eq!(switches.active_segment(&anchor).unwrap().key, child);
    provider_switch::save(home, &switches).unwrap();
    let queue = QueueStore::load(home).unwrap();
    assert!(queue.threads[&anchor].held);
    assert_eq!(
        queue
            .list(&anchor)
            .iter()
            .map(|item| item.text.as_str())
            .collect::<Vec<_>>(),
        ["local prompt", "background prompt"]
    );
    assert!(queue.list(&anchor).iter().all(|item| item.thread == anchor));
    queue.save(home).unwrap();
    let pending = PendingQueue::load(home).unwrap();
    assert_eq!(
        pending.items[0].op,
        PendingOp::MovePin {
            key: anchor.clone(),
            target: child.clone(),
            after: true
        }
    );
    pending.save(home).unwrap();
    let drafts = drafts::load_drafts(home);
    assert_eq!(drafts[&format!("thread:{}", anchor.0)], draft);
    drafts::save_drafts(home, &drafts).unwrap();
    assert_eq!(
        agent_projects::project_of(home, &anchor).unwrap(),
        Some(project.id.clone())
    );
    agent_projects::set_project(home, &anchor, Some(project.id.clone())).unwrap();
    assert_eq!(
        agent_projects::tasks::load(home, &project.id)
            .unwrap()
            .coordinator,
        Some(anchor.clone())
    );
    assert_eq!(
        agent_projects::memory::load(home, &project.id)
            .unwrap()
            .notes[0]
            .source,
        Some(child.clone())
    );
    let fanout = FanoutStore::load(&FanoutStore::path(home)).unwrap();
    assert_eq!(fanout.groups[0].entries[0].key, Some(child.clone()));
    assert_eq!(fanout.groups[0].entries[0].remote, None);
    fanout.save_atomic(&FanoutStore::path(home)).unwrap();
    let split = work_split::load_new(home, |_| false)
        .unwrap()
        .pop()
        .unwrap();
    assert_eq!(split.parent, anchor);
    assert_eq!(split.steps[0].child, Some(child.clone()));
    assert_eq!(split.steps[0].assignment.remote, None);
    assert_eq!(split.steps[1].assignment.remote, None);
    work_split::update(home, &split.id, |_| Ok(())).unwrap();
    let link = delegate::remote_delegations(home).unwrap().pop().unwrap();
    assert_eq!(link.parent_key, anchor);
    assert_eq!(link.child_key, child);
    assert_eq!(link.parent_remote, None);
    assert_eq!(link.child_remote, None);
    delegate::mark_remote_delegation_delivered(home, &child).unwrap();
    let limits = LimitCache::load(home);
    assert_eq!(limits.local.len(), 1);
    assert!(!limits.remotes.contains_key(BACKGROUND_REMOTE_ID));
    limits.save(home).unwrap();
    let jobs = schedule::load_checked(home, &cwd).unwrap();
    assert!(
        matches!(jobs.jobs[0].task(), schedule::TaskKind::Ai { target_thread: Some(key), .. } if key == anchor)
    );
    assert_eq!(
        schedule::history(home, &cwd).unwrap().runs[0].thread_key,
        Some(anchor)
    );
    schedule::save(home, &cwd, &jobs).unwrap();
    assert_no_old_keys(home);
    assert_no_write(home);
}

fn files(root: &Path) -> Vec<PathBuf> {
    let mut files = Vec::new();
    for entry in fs::read_dir(root).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            files.extend(self::files(&path));
        } else {
            files.push(path);
        }
    }
    files.sort();
    files
}

fn assert_no_old_keys(home: &Path) {
    for path in files(home) {
        let data = fs::read(&path).unwrap();
        assert!(
            !data
                .windows(PREFIX.len())
                .any(|part| part == PREFIX.as_bytes()),
            "{path:?}"
        );
    }
}

fn assert_no_write(home: &Path) {
    // Set a distinct mtime so a rewrite with identical bytes also fails.
    let time = std::time::UNIX_EPOCH + std::time::Duration::from_secs(86_400);
    let before = files(home)
        .into_iter()
        .map(|path| {
            fs::File::options()
                .write(true)
                .open(&path)
                .unwrap()
                .set_modified(time)
                .unwrap();
            let bytes = fs::read(&path).unwrap();
            (path, bytes)
        })
        .collect::<Vec<_>>();
    migrate(home).unwrap();
    assert_eq!(
        files(home),
        before
            .iter()
            .map(|(path, _)| path.clone())
            .collect::<Vec<_>>()
    );
    for (path, bytes) in before {
        assert_eq!(
            fs::metadata(&path).unwrap().modified().unwrap(),
            time,
            "{path:?}"
        );
        assert_eq!(fs::read(path).unwrap(), bytes);
    }
}

#[test]
fn empty_home_stays_empty() {
    let temp = tempfile::tempdir().unwrap();
    migrate(temp.path()).unwrap();
    assert_eq!(fs::read_dir(temp.path()).unwrap().count(), 0);
}
