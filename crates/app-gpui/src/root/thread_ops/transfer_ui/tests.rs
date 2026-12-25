use super::*;
use gpui::InputHandler;
use hisyocode_core::agent::FakeScript;

fn fixture(cwd: &Path, home: &Path) -> RootView {
    let mut session =
        super::super::tests::session("source-conversation", "元の会話", TurnStatus::Completed);
    session.cwd = Some(cwd.to_owned());
    let mut root = RootView::with_sessions(vec![session]);
    root.list.select(0);
    root.term_base = Some(home.to_owned());
    root
}

#[gpui::test]
fn transfer_dialog_accepts_platform_text_and_closes_on_selection(
    cx: &mut gpui::TestAppContext,
) {
    let temp = tempfile::tempdir().unwrap();
    let (view, cx) = cx.add_window_view(|_, _| fixture(temp.path(), temp.path()));
    view.update(cx, |root, cx| {
        root.dispatch("thread.transfer").unwrap();
        root.transfer_dialog.as_mut().unwrap().field = TransferField::Message;
        cx.notify();
    });
    cx.update(|window, cx| window.draw(cx).clear());
    let mut input = gpui::ElementInputHandler::new(gpui::Bounds::default(), view.clone());
    cx.update(|window, cx| {
        input.replace_and_mark_text_in_range(None, "つづき", Some(3..3), window, cx);
        assert_eq!(input.marked_text_range(window, cx), Some(0..3));
        input.replace_text_in_range(None, "続き", window, cx);
    });
    view.update(cx, |root, _| {
        assert_eq!(root.transfer_dialog.as_ref().unwrap().message, "続き");
        let other = super::super::tests::session(
            "other-conversation",
            "他の会話",
            TurnStatus::Completed,
        );
        let key = ThreadKey::of(&other);
        root.list.push(other);
        root.select_key(&key);
        assert!(root.transfer_dialog.is_none());
    });
}

#[test]
fn transfer_failure_keeps_submitted_fields_and_allows_retry() {
    let temp = tempfile::tempdir().unwrap();
    let mut root = fixture(temp.path(), temp.path());
    root.dispatch("thread.transfer").unwrap();
    let dialog = root.transfer_dialog.as_mut().unwrap();
    dialog.folder = temp.path().join("missing").to_string_lossy().into_owned();
    dialog.message = "続きを確認して".into();
    root.desktop_services = true;
    root.confirm_transfer().unwrap();
    assert!(root.transfer_dialog.is_none());
    assert!(!matches!(
        root.input_target(),
        Some(InputField::Transfer(_))
    ));
    root.close_transfer_dialog();
    root.confirm_transfer().unwrap();
    assert_eq!(root.local_jobs.len(), 1);

    let (_, job) = root.local_jobs.pop().unwrap();
    job().unwrap()(&mut root).unwrap();
    let dialog = root.transfer_dialog.as_ref().unwrap();
    assert!(dialog.ready());
    assert!(dialog.folder.ends_with("missing"));
    assert_eq!(dialog.message, "続きを確認して");
    assert!(dialog.error.is_some());
}

#[test]
fn transfer_ui_notifies_on_failure_without_interrupting_the_composer_or_terminal() {
    let temp = tempfile::tempdir().unwrap();
    for (fullscreen, draft) in [(false, "次のメッセージ"), (true, "")] {
        let mut root = fixture(temp.path(), temp.path());
        root.dispatch("thread.transfer").unwrap();
        root.transfer_dialog.as_mut().unwrap().folder =
            temp.path().join("missing").to_string_lossy().into_owned();
        root.desktop_services = true;
        root.confirm_transfer().unwrap();
        if fullscreen {
            root.toggle_fullscreen_terminal(true).unwrap();
        }
        root.composer.draft = draft.into();

        let (_, job) = root.local_jobs.pop().unwrap();
        job().unwrap()(&mut root).unwrap();
        assert!(root.transfer_dialog.is_none());
        assert_eq!(root.composer.draft, draft);
        assert_eq!(root.fullscreen_terminal(), fullscreen);
        assert!(root.last_error.unwrap().contains("移動先の作業フォルダ"));
    }
}

#[test]
fn transfer_ui_leaves_a_new_conversation_and_dialog_open_after_a_failure() {
    let temp = tempfile::tempdir().unwrap();
    let mut root = fixture(temp.path(), temp.path());
    root.dispatch("thread.transfer").unwrap();
    root.transfer_dialog.as_mut().unwrap().folder =
        temp.path().join("missing").to_string_lossy().into_owned();
    root.desktop_services = true;
    root.confirm_transfer().unwrap();

    let mut other =
        super::super::tests::session("other-conversation", "他の会話", TurnStatus::Completed);
    other.cwd = Some(temp.path().to_owned());
    let key = ThreadKey::of(&other);
    root.list.push(other);
    root.select_key(&key);
    root.dispatch("thread.transfer").unwrap();
    let (_, job) = root.local_jobs.remove(0);
    job().unwrap()(&mut root).unwrap();
    assert_eq!(root.displayed_key(), Some(key.clone()));
    let dialog = root.transfer_dialog.as_ref().unwrap();
    assert_eq!(dialog.key, key);
    assert!(dialog.error.is_none());
    assert!(root
        .last_error
        .as_deref()
        .unwrap()
        .contains("移動先の作業フォルダ"));
}

#[test]
fn switched_conversation_uses_all_segments_even_without_the_composed_cache() {
    use hisyocode_core::providers::provider_switch::SwitchSegment;

    let temp = tempfile::tempdir().unwrap();
    let mut root = fixture(temp.path(), temp.path());
    let mut anchor = (*root.list.selected_snapshot().unwrap()).clone();
    anchor.turns[0].items.push(TurnItem::UserMessage {
        text: "最初のAIへの依頼".into(),
    });
    let mut active = super::super::tests::session("active", "後の会話", TurnStatus::Completed);
    active.cwd = Some(temp.path().to_owned());
    active.turns[0].items.push(TurnItem::UserMessage {
        text: "次のAIへの依頼".into(),
    });
    let segments = [&anchor, &active].map(|session| SwitchSegment {
        key: ThreadKey::of(session),
        provider: "codex".into(),
        model: None,
        started_at: None,
    });
    let mut script = FakeScript::new("target");
    script.provider_id = Some("codex".into());
    root.live = LivePanel::fake(script);
    root.dispatch("thread.transfer").unwrap();
    let mut dialog = root.transfer_dialog.take().unwrap();
    assert!(dialog.native_fork(dialog.native_hint(), Some(SessionStatus::Idle)));
    root.provider_switch.store.chains.insert(
        dialog.key.clone(),
        SwitchChain {
            anchor: dialog.key.clone(),
            segments: segments.to_vec(),
            pending: None,
        },
    );
    let mut history = root.transfer_switch_history(&dialog.key).unwrap();
    history.anchor = Arc::new(anchor);
    history.snapshots = vec![Some(active)];
    dialog.switch_history = Some(history);
    assert!(!dialog.native_fork(dialog.native_hint(), Some(SessionStatus::Idle)));
    let (started, _, _) = start_transfer(
        dialog,
        temp.path(),
        root.live.client(),
        PermissionMode::Supervised,
    )
    .unwrap();
    let StartedTransfer::Local(meta, _) = started else {
        panic!("local transfer expected")
    };
    let supervisor = root.live.supervisor_handle().unwrap();
    let thread = ThreadId(meta.thread_id);
    let params = supervisor.start_meta(&thread).unwrap().1;
    assert!(params.fork_from_native_id.is_none());
    let prompt = params.initial_prompt.unwrap();
    assert!(
        prompt.contains("最初のAIへの依頼") && prompt.contains("次のAIへの依頼"),
        "{prompt}"
    );
    assert_eq!(
        supervisor
            .list()
            .into_iter()
            .find(|info| info.thread_id == thread)
            .unwrap()
            .prompt_title
            .as_deref(),
        Some("元の会話")
    );
}

#[test]
fn remote_start_result_controls_cleanup_and_title_setting() {
    use serde_json::{json, Value};
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::thread;
    use std::time::Duration;

    fn read_request(stream: &mut TcpStream) -> hisyocode_server::RpcRequest {
        let mut reader = BufReader::new(stream);
        let mut length = None;
        loop {
            let mut header = String::new();
            assert_ne!(reader.read_line(&mut header).unwrap(), 0);
            if header == "\r\n" {
                break;
            }
            if let Some(value) = header.strip_prefix("Content-Length: ") {
                length = Some(value.trim().parse::<usize>().unwrap());
            }
        }
        let mut body = vec![0; length.unwrap()];
        reader.read_exact(&mut body).unwrap();
        serde_json::from_slice(&body).unwrap()
    }

    let temp = tempfile::tempdir().unwrap();
    for case in ["disconnect", "rejected", "started"] {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        listener.set_nonblocking(true).unwrap();
        let address = listener.local_addr().unwrap();
        let done = AtomicBool::new(false);
        let mut root = fixture(temp.path(), temp.path());
        root.dispatch("thread.transfer").unwrap();
        let mut dialog = root.transfer_dialog.take().unwrap();
        dialog.computers.push(Computer {
            id: Some("remote".into()),
            name: "接続先".into(),
            remote: Some(RemoteAgent::new(format!("http://{address}"), "test")),
            locations: vec![Location::Native],
            providers: vec![ProviderInfo {
                id: dialog.target_provider.clone(),
                capabilities: hisyocode_core::agent::Capabilities::none(),
                availability: Availability::Ready {
                    version: "test".into(),
                },
            }],
        });
        dialog.destination = Destination::Computer;
        dialog.remote_worktree = true;
        root.transfer_dialog = Some(dialog);
        let (result, requests) = thread::scope(|scope| {
            let worker = scope.spawn(|| {
                let mut requests = Vec::new();
                while !done.load(Ordering::Acquire) {
                    let mut stream = match listener.accept() {
                        Ok((stream, _)) => {
                            stream.set_nonblocking(false).unwrap();
                            stream
                        }
                        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                            thread::sleep(Duration::from_millis(1));
                            continue;
                        }
                        Err(error) => panic!("{error}"),
                    };
                    stream.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
                    let request = read_request(&mut stream);
                    let answer: Option<Value> = match (request.method.as_str(), request.body["op"].as_str()) {
                        ("agent.projectGit", Some("createWorktree")) => Some(json!({
                            "id": request.id, "body": {
                                "worktree_root": "/remote/worktree",
                                "cwd": "/remote/worktree/sub", "branch": "task", "created": true, "branch_created": true,
                            },
                        })),
                        ("agent.start", _) if case == "disconnect" => None,
                        ("agent.start", _) if case == "rejected" => Some(json!({"id": request.id, "error": "拒否"})),
                        ("agent.start", _) => Some(json!({"id": request.id, "body": {"threadId": "remote-thread"}})),
                        _ => Some(json!({"id": request.id, "body": null})),
                    };
                    requests.push(request);
                    if let Some(answer) = answer {
                        let body = answer.to_string();
                        write!(stream, "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{body}", body.len()).unwrap();
                    }
                }
                requests
            });
            let result = root.confirm_transfer();
            done.store(true, Ordering::Release);
            (result, worker.join().unwrap())
        });

        assert!(result.is_ok());
        assert_eq!(requests[0].body["op"], "createWorktree");
        assert_eq!(requests[1].method, "agent.start");
        assert_eq!(requests[1].body["cwd"], "/remote/worktree/sub");
        match case {
            "disconnect" => {
                assert!(root.transfer_dialog.is_none());
                let error = root.last_error.as_deref().unwrap();
                assert!(
                    error.contains("起動結果を確認できませんでした")
                        && error.contains("/remote/worktree")
                );
                assert_eq!(requests.len(), 2);
            }
            "rejected" => {
                assert_eq!(
                    root.transfer_dialog.as_ref().unwrap().error.as_deref(),
                    Some("拒否")
                );
                assert_eq!(requests[2].body["op"], "cleanupWorktree");
                assert_eq!(requests[2].body["deleteBranch"], "task");
                assert_eq!(requests[2].body["path"], "/remote/worktree");
            }
            _ => {
                assert!(root.transfer_dialog.is_none());
                assert_eq!(requests[2].method, "agent.setName");
                assert_eq!(requests[2].body["name"], "元の会話");
            }
        }
    }
}

#[test]
fn starts_worktree_with_handoff_and_preserves_the_source() {
    let temp = tempfile::tempdir().unwrap();
    let source = temp.path().join("source");
    std::fs::create_dir(&source).unwrap();
    let git = |args: &[&str]| {
        let output = hisyocode_core::sys::cmd("git")
            .current_dir(&source)
            .args(args)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{args:?} {}",
            String::from_utf8_lossy(&output.stderr)
        );
    };
    git(&["init", "-b", "main"]);
    git(&["config", "core.autocrlf", "false"]);
    git(&["config", "core.hooksPath", ".git/hooks"]);
    git(&["config", "commit.gpgsign", "false"]);
    std::fs::write(source.join("tracked"), "base\n").unwrap();
    git(&["add", "tracked"]);
    git(&[
        "-c",
        "user.name=Test",
        "-c",
        "user.email=test@example.invalid",
        "commit",
        "-m",
        "initial",
    ]);
    std::fs::write(source.join("tracked"), "source change\n").unwrap();
    std::fs::write(source.join("untracked"), "new file").unwrap();

    let mut root = fixture(&source, temp.path());
    let mut script = FakeScript::new("native-target");
    script.provider_id = Some("codex".into());
    script.capabilities.fork = false;
    root.live = LivePanel::fake(script);
    root.dispatch("thread.transfer").unwrap();
    let dialog = root.transfer_dialog.as_mut().unwrap();
    assert!(dialog.carry_changes);
    assert!(dialog.same_folder());
    dialog.select_destination(Destination::Worktree);
    dialog.branch = "transfer-test".into();
    dialog.base = "main".into();
    dialog.message = "続きを確認して".into();
    root.handle_key("enter").unwrap();

    let dest = root.list.selected_snapshot().unwrap();
    let cwd = dest.cwd.as_deref().unwrap();
    assert_ne!(cwd, source);
    let title = root
        .sidebar
        .store
        .threads
        .get(&ThreadKey::of(&dest))
        .unwrap()
        .title
        .as_deref();
    assert_eq!(title, Some("元の会話"));
    assert_eq!(
        std::fs::read_to_string(cwd.join("tracked")).unwrap(),
        "source change\n"
    );
    assert_eq!(
        std::fs::read_to_string(cwd.join("untracked")).unwrap(),
        "new file"
    );
    assert_eq!(
        std::fs::read_to_string(source.join("tracked")).unwrap(),
        "source change\n"
    );
    assert_eq!(
        std::fs::read_to_string(source.join("untracked")).unwrap(),
        "new file"
    );
    let supervisor = root.live.supervisor_handle().unwrap();
    let params = supervisor
        .start_meta(&ThreadId(dest.id.0.clone()))
        .unwrap()
        .1;
    let prompt = params.initial_prompt.unwrap();
    assert_eq!(
        hisyocode_core::providers::provider_switch::strip_handoff_prompt(&prompt),
        "続きを確認して"
    );
    assert!(prompt.contains("引き継いだ変更: 2 件"));
}
