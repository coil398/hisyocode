use super::*;
use std::net::{TcpListener, TcpStream};
use tungstenite::handshake::server::{Request, Response};
use tungstenite::http::header::SEC_WEBSOCKET_PROTOCOL;
use tungstenite::{Message, WebSocket};

fn wire(socket: &mut WebSocket<TcpStream>, frame: Value) {
    socket
        .send(Message::Text(frame.to_string().into()))
        .unwrap();
}

fn read(socket: &mut WebSocket<TcpStream>) -> Value {
    serde_json::from_str(socket.read().unwrap().into_text().unwrap().as_str()).unwrap()
}

fn rpc(socket: &mut WebSocket<TcpStream>, method: &str, result: Value) -> Value {
    let request = read(socket);
    assert_eq!(request["method"], method);
    wire(
        socket,
        json!({"jsonrpc":"2.0","id":request["id"],"result":result}),
    );
    request["params"].clone()
}

fn reject(socket: &mut WebSocket<TcpStream>, method: &str, code: i64) -> Value {
    let request = read(socket);
    assert_eq!(request["method"], method);
    wire(socket, json!({"jsonrpc":"2.0","id":request["id"],"error":{"code":code}}));
    request["params"].clone()
}

fn event(socket: &mut WebSocket<TcpStream>, event: &str, payload: Value) {
    wire(
        socket,
        json!({"jsonrpc":"2.0","method":"event","params":{
            "type":event,"session_id":"active","payload":payload,
        }}),
    );
}

#[test]
fn gateway_dialogue_handles_paging_prompt_events_and_approvals() {
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let addr = listener.local_addr().unwrap();
    let gateway = thread::spawn(move || {
        let (stream, _) = listener.accept().unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let mut socket =
            tungstenite::accept_hdr(stream, |request: &Request, mut response: Response| {
                assert_eq!(request.uri().path(), "/api/ws");
                assert!(request.headers().get("origin").is_none());
                assert_eq!(
                    request.headers()[SEC_WEBSOCKET_PROTOCOL],
                    "hermes-gateway-v1, hermes-gateway-ticket.fake"
                );
                response
                    .headers_mut()
                    .insert(SEC_WEBSOCKET_PROTOCOL, "hermes-gateway-v1".parse().unwrap());
                Ok(response)
            })
            .unwrap();

        event(&mut socket, "gateway.ready", json!({}));
        assert_eq!(
            rpc(
                &mut socket,
                "client.capabilities",
                json!({"server_requests":true})
            ),
            json!({"server_requests":true})
        );
        assert_eq!(
            rpc(
                &mut socket,
                "runtime.describe",
                json!({
                    "profile_id":"study",
                    "capabilities":["durable-admission-v1","session-transcript-v1","session-list-picker-v1",
                                    "session-list-cursor-v1","client-identity-v1"],
                    "session_create":{"sources":["gui"],"parameters":["client","request_id"]},
                })
            ),
            json!({"profile":"study"})
        );
        assert_eq!(
            rpc(&mut socket, "client.capabilities", json!({}))["client"]["kind"],
            "desktop"
        );
        let stored = rpc(
            &mut socket,
            "session.list",
            json!({
                "sessions":[{"session_id":"latest","title":"Latest","started_at":31,"source":"discord"}],
                "next_cursor":"next",
            }),
        );
        assert_eq!(stored["scope"], "stored");
        assert_eq!(stored["picker"], true);
        assert_eq!(
            rpc(
                &mut socket,
                "session.list",
                json!({
                    "sessions":[{"session_id":"idle","started_at":10,"source":"cli"}],"next_cursor":null,
                })
            )["cursor"],
            "next"
        );
        assert_eq!(
            rpc(
                &mut socket,
                "session.list",
                json!({
                    "sessions":[{"session_id":"active","started_at":20,"source":"telegram","running":true}],
                })
            )["scope"],
            "live"
        );
        rpc(
            &mut socket,
            "session.active_list",
            json!({
                "sessions":[{"id":"active","status":"waiting","source":"telegram"}],
            }),
        );
        assert_eq!(reject(&mut socket, "commands.catalog", -32601), json!({"profile":"study"}));

        assert_eq!(
            rpc(
                &mut socket,
                "session.transcript",
                json!({
                    "rows":[{"row_id":2,"role":"assistant","text":"saved second"}],"next_cursor":"older",
                })
            )["order"],
            "latest"
        );
        let resume = rpc(
            &mut socket,
            "session.resume",
            json!({"session_id":"active","execution_generation":6,"subscription_id":"sub"}),
        );
        assert_eq!(resume["session_id"], "active");
        assert_eq!(resume["omit_messages"], true);
        assert_eq!(
            rpc(
                &mut socket,
                "session.transcript",
                json!({
                    "rows":[{"row_id":1,"role":"user","text":"saved first"}],"next_cursor":null,
                })
            )["cursor"],
            "older"
        );

        let submit = rpc(
            &mut socket,
            "prompt.submit",
            json!({"status":"started","execution_generation":7}),
        );
        assert_eq!(submit["text"], "hello");
        assert!(uuid::Uuid::parse_str(submit["submission_id"].as_str().unwrap()).is_ok());
        event(
            &mut socket,
            "message.start",
            json!({"execution_generation":7}),
        );
        event(
            &mut socket,
            "message.delta",
            json!({"text":"stream","offset":0}),
        );
        event(
            &mut socket,
            "tool.start",
            json!({"name":"test tool","tool_id":"tool-1"}),
        );
        event(
            &mut socket,
            "tool.complete",
            json!({"name":"test tool","tool_id":"tool-1","result_text":"done"}),
        );

        event(
            &mut socket,
            "approval.request",
            json!({
                "prompt_id":"approve","execution_generation":7,"command":"test command","choices":["once","deny"],
            }),
        );
        assert_eq!(
            rpc(
                &mut socket,
                "approval.respond",
                json!({"status":"resolved"})
            ),
            json!({
                "profile":"study","session_id":"active","execution_generation":7,"prompt_id":"approve","choice":"once",
            })
        );
        event(
            &mut socket,
            "clarify.request",
            json!({
                "prompt_id":"clarify","execution_generation":7,"question":"Question?",
            }),
        );
        assert_eq!(
            rpc(&mut socket, "clarify.respond", json!({"status":"resolved"}))["answer"],
            "answer"
        );
        wire(
            &mut socket,
            json!({"jsonrpc":"2.0","id":"request-1","method":"approval","params":{
                "session_id":"active","request_id":"legacy","command":"test command",
            }}),
        );
        assert_eq!(
            read(&mut socket),
            json!({"jsonrpc":"2.0","id":"request-1","result":{"choice":"deny"}})
        );
        wire(
            &mut socket,
            json!({"jsonrpc":"2.0","id":"request-2","method":"clarify","params":{
                "session_id":"active","questions":[{"qid":"q1","question":"First?"},{"qid":"q2","question":"Second?"}],
            }}),
        );
        assert_eq!(
            read(&mut socket),
            json!({
                "jsonrpc":"2.0","id":"request-2","result":{"answers":{"q1":"first","q2":null},"outcome":"submitted"},
            })
        );
        assert_eq!(
            rpc(
                &mut socket,
                "session.interrupt",
                json!({"interrupted":true})
            )["execution_generation"],
            7
        );
        event(
            &mut socket,
            "message.complete",
            json!({"text":"final","status":"completed"}),
        );
        let creation = rpc(
            &mut socket,
            "session.create",
            json!({"session_id":"new","subscription_id":"new-sub"}),
        );
        assert_eq!(creation["client"]["name"], "hisyocode");
        assert_eq!(creation["source"], "gui");
        assert_eq!(
            rpc(&mut socket, "session.detach", json!({"detached":true}))["subscription_id"],
            "sub"
        );
        rpc(
            &mut socket,
            "session.transcript",
            json!({"rows":[],"next_cursor":null}),
        );
    });

    let mut wire = Rpc::connect(
        TcpStream::connect(addr).unwrap(),
        addr.port(),
        "fake",
        "study".into(),
    )
    .unwrap();
    let (sender, receiver) = mpsc::channel();
    let stop = AtomicBool::new(false);
    let mut peer = Peer::new(&mut wire, &stop, &sender, std::convert::identity);
    peer.initialize().unwrap();
    assert!(peer.caps.transcript && peer.caps.create && peer.caps.submit && peer.caps.interrupt);
    assert!(!peer.caps.commands_catalog);
    let rows = receiver
        .try_iter()
        .find_map(|update| match update {
            Update::Sessions(rows) => Some(rows),
            _ => None,
        })
        .unwrap();
    assert!(rows.iter().find(|row| row.id == "active").unwrap().waiting);
    assert_eq!(
        sidebar_rows_slice(&rows.iter().collect::<Vec<_>>())
            .0
            .iter()
            .map(|row| row.id.as_str())
            .collect::<Vec<_>>(),
        ["latest", "active"]
    );
    let mut selected = None;
    peer.action(Action::Open { id: "active".into(), generation: 1 }, &mut selected)
        .unwrap();
    peer.action(Action::Older("active".into()), &mut selected)
        .unwrap();
    let details: Vec<_> = receiver.try_iter().filter_map(|update| match update {
        Update::Detail(detail) => Some(detail),
        _ => None,
    }).collect();
    assert_eq!(details.len(), 3);
    assert!(details.iter().all(|detail| detail.generation == 1));
    assert!(details[0].has_older);
    let latest = details.last().unwrap();
    assert!(!latest.has_older);
    let session = &latest.session;
    assert!(matches!(
        &session.turns[0].items[..],
        [
            crate::session::TurnItem::UserMessage { text },
            crate::session::TurnItem::AssistantMessage { .. }
        ] if text == "saved first"
    ));

    peer.action(
        Action::Submit {
            session: "active".into(),
            text: "hello".into(),
            voice: Some(42),
        },
        &mut selected,
    )
    .unwrap();
    for (id, answer) in [
        ("approve", "once"),
        ("clarify", "answer"),
        ("legacy", "deny"),
    ] {
        let until = Instant::now() + Duration::from_secs(3);
        while !peer
            .detail
            .as_ref()
            .unwrap()
            .prompts
            .iter()
            .any(|prompt| prompt.id == id)
        {
            if let Some(reply) = peer.receive(until).unwrap() {
                peer.frame(reply).unwrap();
            }
        }
        peer.action(
            Action::Respond {
                session: "active".into(),
                id: id.into(),
                answers: vec![answer.into()],
            },
            &mut selected,
        )
        .unwrap();
    }
    let until = Instant::now() + Duration::from_secs(3);
    while !peer
        .detail
        .as_ref()
        .unwrap()
        .prompts
        .iter()
        .any(|prompt| prompt.id == "request-2")
    {
        peer.receive(until).unwrap();
    }
    peer.action(
        Action::Respond {
            session: "active".into(),
            id: "request-2".into(),
            answers: vec!["first".into(), String::new()],
        },
        &mut selected,
    )
    .unwrap();
    peer.action(Action::Interrupt("active".into()), &mut selected)
        .unwrap();

    let until = Instant::now() + Duration::from_secs(3);
    while !peer.detail.as_ref().unwrap().refresh_history {
        peer.receive(until).unwrap();
    }
    let transcript = peer.detail.as_ref().unwrap().session(None);
    let live = &transcript.turns.last().unwrap().items;
    assert!(live.iter().any(|item| matches!(item, crate::session::TurnItem::AssistantMessage { text } if text == "stream")));
    assert!(live.iter().any(|item| matches!(item, crate::session::TurnItem::Command { output:Some(output), .. } if output == "done")));
    assert!(live.iter().any(|item| matches!(item, crate::session::TurnItem::AssistantMessage { text } if text == "final")));

    let updates: Vec<_> = receiver.try_iter().collect();
    assert!(updates.iter().any(|update| matches!(update,
        Update::Accepted { session, text, voice: Some(42) } if session == "active" && text == "hello")));
    let request_kinds: Vec<_> = updates.into_iter().filter_map(|update| match update {
        Update::Activity { activity, .. } => Some(activity.kind),
        _ => None,
    }).collect();
    assert!(request_kinds.iter().filter(|kind| **kind == crate::desktop::notify::Kind::Approval).count() >= 2);
    assert!(request_kinds.iter().filter(|kind| **kind == crate::desktop::notify::Kind::Question).count() >= 2);

    peer.action(Action::Create { generation: 2 }, &mut selected).unwrap();
    assert_eq!(selected, Some(("new".into(), 2)));
    let mut created = false;
    let mut saw_created_detail = false;
    for update in receiver.try_iter() {
        match update {
            Update::Created { id, generation: 2 } if id == "new" => created = true,
            Update::Detail(detail) if detail.session.id.0 == "new" => {
                assert!(created);
                assert_eq!(detail.generation, 2);
                saw_created_detail = true;
            }
            _ => {}
        }
    }
    assert!(saw_created_detail);
    gateway.join().unwrap();
}

#[test]
fn reconnect_deadlines_use_the_injected_clock_and_reset_after_stability() {
    let sec = Duration::from_secs;
    let mut retry = Retry::default();
    assert_eq!(retry.remaining(sec(0)), sec(0));
    assert_eq!(retry.failed(sec(5), None), sec(1));
    assert_eq!(retry.remaining(sec(5)), sec(1));
    assert_eq!(retry.remaining(sec(6)), sec(0));
    assert_eq!(retry.failed(sec(7), None), sec(2));
    assert_eq!(retry.failed(sec(10), Some(sec(9))), sec(4));
    assert_eq!(retry.failed(sec(45), Some(sec(14))), sec(1));
}

#[test]
fn config_source_filter_defaults_to_desktop_and_filters_rows() {
    let loaded: Config = serde_json::from_str(r#"{"enabled":true,"host":"hermes"}"#).unwrap();
    assert_eq!(loaded.source_filter, "desktop");
    assert!(loaded.validate().is_ok());

    let bad = Config {
        source_filter: "desktop;rm".into(),
        ..Config::default()
    };
    assert!(bad.validate().is_err());

    let read = |id: &str, source: &str| {
        SessionRow::read(&json!({"session_id": id, "source": source, "started_at": 10})).unwrap()
    };
    let rows = vec![
        read("t1", "telegram"),
        read("g1", "gui"),
        read("d1", "desktop"),
        read("t2", "telegram"),
        read("c1", "cli"),
        read("empty", ""),
    ];
    fn ids(items: Vec<&SessionRow>) -> Vec<&str> {
        items.into_iter().map(|r| r.id.as_str()).collect()
    }
    assert_eq!(ids(filter_rows(&rows, "desktop")), ["g1", "d1"]);
    assert_eq!(ids(filter_rows(&rows, "telegram")), ["t1", "t2"]);
    assert_eq!(
        ids(filter_rows(&rows, "all")),
        ["t1", "g1", "d1", "t2", "c1", "empty"]
    );
    assert_eq!(
        ids(filter_rows(&rows, "")),
        ["t1", "g1", "d1", "t2", "c1", "empty"]
    );
    assert_eq!(
        source_counts(&rows),
        vec![
            ("desktop".into(), "Desktop".into(), 2),
            ("telegram".into(), "Telegram".into(), 2),
            ("cli".into(), "CLI".into(), 1),
        ]
    );
}

#[test]
fn refresh_action_reloads_sessions_and_open_transcript() {
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let addr = listener.local_addr().unwrap();
    let gateway = thread::spawn(move || {
        let (stream, _) = listener.accept().unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let mut socket = tungstenite::accept_hdr(stream, |_: &Request, mut response: Response| {
            response
                .headers_mut()
                .insert(SEC_WEBSOCKET_PROTOCOL, "hermes-gateway-v1".parse().unwrap());
            Ok(response)
        })
        .unwrap();

        event(&mut socket, "gateway.ready", json!({}));
        rpc(&mut socket, "client.capabilities", json!({"server_requests":true}));
        rpc(
            &mut socket,
            "runtime.describe",
            json!({"capabilities":["session-transcript-v1"]}),
        );
        rpc(&mut socket, "session.list", json!({"sessions":[{"session_id":"s1","source":"gui"}],"next_cursor":null}));
        rpc(&mut socket, "session.list", json!({"sessions":[]}));
        let catalog = json!({
            "pairs":[["/help","ヘルプ"],["/terminal",""],["/model","モデル"],["/voice",""],["/about",""],
                ["/config",""],["/model-alias",""],["/MODEL","重複"],["/my-skill","スキル"],["/send",""]],
            "commands":{"/terminal":{"desktop":"terminal"},"/voice":{"desktop":"composer-voice"},
                "/config":{"desktop":"settings"},"/send":{"desktop":"messaging"},
                "/help":{"desktop":null},"/model":{"desktop":"hidden"},"/model-alias":{"desktop":"advanced"}},
        });
        assert_eq!(rpc(&mut socket, "commands.catalog", catalog.clone()), json!({}));
        rpc(&mut socket, "session.transcript", json!({"rows":[{"role":"user","text":"hi"}],"next_cursor":null}));
        assert_eq!(rpc(&mut socket, "commands.catalog", catalog), json!({"session_id":"s1"}));

        // Action::Refresh: stored + live + transcript
        rpc(&mut socket, "session.list", json!({"sessions":[{"session_id":"s1","source":"gui"},{"session_id":"s2","source":"telegram"}],"next_cursor":null}));
        rpc(&mut socket, "session.list", json!({"sessions":[]}));
        rpc(&mut socket, "session.transcript", json!({"rows":[{"role":"user","text":"hi"},{"role":"assistant","text":"updated"}],"next_cursor":null}));
        assert_eq!(reject(&mut socket, "commands.catalog", 4000), json!({"session_id":"s1"}));
        event(&mut socket, "skills.changed", json!({}));
        assert_eq!(rpc(&mut socket, "commands.catalog", json!({"pairs":[["/fresh-skill","新しいスキル"]]})),
            json!({"session_id":"s1"}));
    });

    let mut wire = Rpc::connect(
        TcpStream::connect(addr).unwrap(),
        addr.port(),
        "fake",
        String::new(),
    )
    .unwrap();
    let (sender, receiver) = mpsc::channel();
    let stop = AtomicBool::new(false);
    let mut peer = Peer::new(&mut wire, &stop, &sender, std::convert::identity);
    peer.initialize().unwrap();
    let mut selected = None;
    peer.action(Action::Open { id: "s1".into(), generation: 1 }, &mut selected).unwrap();
    let catalogs: Vec<_> = receiver.try_iter().filter_map(|update| match update {
        Update::Commands { selection, commands } => {
            Some((selection, commands.into_iter().map(|command| command.name).collect::<Vec<_>>()))
        }
        _ => None,
    }).collect();
    let expected = ["help", "model", "about", "model-alias", "my-skill"].map(String::from).to_vec();
    assert_eq!(catalogs, [(None, expected.clone()), (Some(("s1".into(), 1)), expected)]);

    peer.action(Action::Refresh, &mut selected).unwrap();
    let mut saw_rows = false;
    let mut saw_detail = false;
    let mut cleared_commands = false;
    for update in receiver.try_iter() {
        match update {
            Update::Sessions(rows) if rows.len() == 2 => saw_rows = true,
            Update::Detail(detail) if detail.session.turns[0].items.len() == 2 => saw_detail = true,
            Update::Commands { selection: Some((id, 1)), commands }
                if id == "s1" && commands.is_empty() => cleared_commands = true,
            _ => {}
        }
    }
    assert!(saw_rows && saw_detail && cleared_commands);
    assert!(peer.caps.commands_catalog);
    let (_actions, incoming) = mpsc::channel();
    // The mock closes the socket after the skills.changed refresh.
    assert!(matches!(peer.run(&incoming, &mut selected), Err(Error::Connection(_))));
    assert!(receiver.try_iter().any(|update| matches!(update,
        Update::Commands { selection: Some((id, 1)), commands }
            if id == "s1" && commands.len() == 1 && commands[0].name == "fresh-skill"
    )));
    gateway.join().unwrap();
}

#[test]
fn slash_reply_waits_for_its_session_and_catalog_errors_clear_the_new_selection() {
    use crate::session::TurnItem;

    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let addr = listener.local_addr().unwrap();
    let gateway = thread::spawn(move || {
        let (stream, _) = listener.accept().unwrap();
        stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let mut socket = tungstenite::accept_hdr(stream, |_: &Request, mut response: Response| {
            response.headers_mut().insert(SEC_WEBSOCKET_PROTOCOL, "hermes-gateway-v1".parse().unwrap());
            Ok(response)
        }).unwrap();
        let history = json!({"rows":[{"row_id":1,"role":"user","text":"existing message"}]});
        let a = json!("a");
        let b = json!("b");
        assert_eq!(rpc(&mut socket, "session.transcript", history.clone())["session_id"], a);
        assert_eq!(rpc(&mut socket, "session.resume", json!({"subscription_id":"sub-a"}))["session_id"], a);
        assert_eq!(rpc(&mut socket, "commands.catalog", json!({"pairs":[["/help","Help"]]}))["session_id"], a);
        let slash = read(&mut socket);
        assert_eq!(slash["method"], "slash.exec");
        assert_eq!(slash["params"]["session_id"], a);
        assert_eq!(rpc(&mut socket, "session.detach", json!({}))["subscription_id"], "sub-a");
        assert_eq!(rpc(&mut socket, "session.transcript", json!({"rows":[]}))["session_id"], b);
        assert_eq!(rpc(&mut socket, "session.resume", json!({"subscription_id":"sub-b"}))["session_id"], b);
        let catalog = read(&mut socket);
        assert_eq!(catalog["method"], "commands.catalog");
        assert_eq!(catalog["params"]["session_id"], b);
        wire(&mut socket, json!({"jsonrpc":"2.0","id":slash["id"],"result":{"output":"Local help"}}));
        wire(&mut socket, json!({"jsonrpc":"2.0","id":catalog["id"],"error":{"code":4000}}));
        assert_eq!(rpc(&mut socket, "session.detach", json!({}))["subscription_id"], "sub-b");
        assert_eq!(rpc(&mut socket, "session.transcript", history.clone())["session_id"], a);
        assert_eq!(rpc(&mut socket, "session.resume", json!({}))["session_id"], a);
        assert_eq!(rpc(&mut socket, "commands.catalog", json!({"pairs":[]}))["session_id"], a);
        assert_eq!(rpc(&mut socket, "session.transcript", history)["session_id"], a);
    });

    let mut rpc = Rpc::connect(TcpStream::connect(addr).unwrap(), addr.port(), "fake", String::new()).unwrap();
    let (sender, receiver) = mpsc::channel();
    let stop = AtomicBool::new(false);
    let mut peer = Peer::new(&mut rpc, &stop, &sender, std::convert::identity);
    peer.caps = Capabilities::read(&json!({"capabilities":["session-transcript-v1", "durable-admission-v1"]}));
    let mut selected = None;
    let open = |id: &str, generation| Action::Open { id: id.to_owned(), generation };
    peer.action(open("a", 1), &mut selected).unwrap();
    peer.action(Action::Submit { session: "a".into(), text: "/help".into(), voice: None }, &mut selected).unwrap();
    peer.action(open("b", 2), &mut selected).unwrap();
    assert!(peer.detail.as_ref().unwrap().session(None).turns.is_empty());
    let updates: Vec<_> = receiver.try_iter().collect();
    assert!(updates.iter().any(|update| matches!(update, Update::Accepted { session, text, .. }
        if session == "a" && text == "/help")));
    assert!(updates.iter().any(|update| matches!(update, Update::Commands { selection: Some((id, 2)), commands }
        if id == "b" && commands.is_empty())));

    peer.action(open("a", 3), &mut selected).unwrap();
    let displayed = peer.detail.as_ref().unwrap().session(None);
    assert!(matches!(displayed.turns.as_slice(), [existing, local]
        if matches!(existing.items.as_slice(), [TurnItem::UserMessage { text }] if text == "existing message")
            && matches!(local.items.as_slice(), [TurnItem::UserMessage { text }, TurnItem::AssistantMessage { text: output }]
                if text == "/help" && output == "Local help")));
    peer.history(false).unwrap();
    assert_eq!(peer.detail.as_ref().unwrap().session(None).turns, displayed.turns);
    gateway.join().unwrap();
}

#[test]
fn slash_submissions_follow_gateway_replies_and_keep_the_original_draft() {
    use crate::session::{TurnItem, TurnStatus};

    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let addr = listener.local_addr().unwrap();
    let gateway = thread::spawn(move || {
        let (stream, _) = listener.accept().unwrap();
        stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let mut socket = tungstenite::accept_hdr(stream, |_: &Request, mut response: Response| {
            response.headers_mut().insert(SEC_WEBSOCKET_PROTOCOL, "hermes-gateway-v1".parse().unwrap());
            Ok(response)
        }).unwrap();
        assert_eq!(rpc(&mut socket, "session.resume", json!({"execution_generation":1}))["session_id"], "active");

        assert_eq!(rpc(&mut socket, "slash.exec", json!({"type":"skill"}))["command"], "empty");
        assert_eq!(
            rpc(&mut socket, "slash.exec", json!({
                "warning":"\x1b[33m警告\x1b[0m",
                "output":"\x1b]0;title\x07\x1b]8;;https://example.test\x1b\\出力\x1b]8;;\x1b\\",
            }))["command"], "help"
        );
        assert_eq!(rpc(&mut socket, "session.transcript", json!({
            "rows":[{"row_id":1,"role":"user","text":"first"},{"row_id":2,"role":"assistant","text":"second"}],
        }))["session_id"], "active");
        assert_eq!(rpc(&mut socket, "slash.exec", json!({
            "type":"exec","confirm_required":true,"confirm_message":"確認が必要です",
        }))["command"], "danger");

        assert_eq!(reject(&mut socket, "slash.exec", 4018)["command"], "MySkill  one two");
        assert_eq!(rpc(&mut socket, "command.dispatch", json!({"type":"alias","target":"/bundle"})),
            json!({"session_id":"active","profile":"study","name":"myskill","arg":"one two"}));
        assert_eq!(reject(&mut socket, "slash.exec", 4018)["command"], "bundle one two");
        assert_eq!(rpc(&mut socket, "command.dispatch", json!({
            "type":"skill","message":"Expanded prompt","display":"/bundle one two","notice":"\x1b[32m準備\x1b[0m",
        }))["name"], "bundle");
        let prompt = read(&mut socket);
        assert_eq!(prompt["method"], "prompt.submit");
        assert_eq!(prompt["params"]["text"], "Expanded prompt");
        event(&mut socket, "message.start", json!({"text":"Expanded prompt"}));
        wire(&mut socket, json!({"jsonrpc":"2.0","id":prompt["id"],"result":{"status":"started"}}));

        assert_eq!(reject(&mut socket, "slash.exec", 4018)["command"], "draft");
        assert_eq!(rpc(&mut socket, "command.dispatch", json!({
            "type":"prefill","message":"Edit me","notice":"下書き",
        }))["name"], "draft");
        assert_eq!(rpc(&mut socket, "prompt.submit", json!({"status":"queued"}))["text"], "/usr/local");
        assert_eq!(reject(&mut socket, "slash.exec", -32601)["command"], "legacy");
        assert_eq!(rpc(&mut socket, "prompt.submit", json!({"status":"queued"}))["text"], " /legacy ");
        assert_eq!(rpc(&mut socket, "prompt.submit", json!({"status":"queued"}))["text"], "/next");
    });

    let mut rpc = Rpc::connect(TcpStream::connect(addr).unwrap(), addr.port(), "fake", "study".into()).unwrap();
    let (sender, receiver) = mpsc::channel();
    let stop = AtomicBool::new(false);
    let mut peer = Peer::new(&mut rpc, &stop, &sender, std::convert::identity);
    peer.caps = Capabilities::read(&json!({"capabilities":["durable-admission-v1"]}));
    let session = "active".to_string();
    let mut selected = Some((session.clone(), 1));
    peer.detail = Some(Detail::new(session.clone()));
    peer.detail.as_mut().unwrap().history(
        &json!({"rows":[{"row_id":1,"role":"user","text":"first"}]}), false);
    let submit = |peer: &mut Peer<'_, DetailDisplay>, selected: &mut _, text: &str, replies| {
        peer.action(Action::Submit { session: session.clone(), text: text.into(), voice: None }, selected).unwrap();
        assert_eq!(peer.submissions.len(), 1);
        for _ in 0..replies {
            let deadline = Instant::now() + Duration::from_secs(3);
            let reply = loop {
                if let Some(reply) = peer.receive(deadline).unwrap() {
                    break reply;
                }
            };
            peer.frame(reply).unwrap();
        }
        assert!(peer.submissions.is_empty());
    };

    submit(&mut peer, &mut selected, "/empty", 1);
    submit(&mut peer, &mut selected, " /help ", 1);
    peer.history(false).unwrap();
    let displayed = peer.detail.as_ref().unwrap().session(None);
    assert_eq!(displayed.turns[1].status, TurnStatus::Completed);
    assert!(matches!(displayed.turns[1].items.as_slice(),
        [TurnItem::UserMessage { text }, TurnItem::AssistantMessage { text: output }]
            if text == " /help " && output == "警告\n出力"));
    assert!(matches!(&displayed.turns[2].items[0], TurnItem::AssistantMessage { text } if text == "second"));

    submit(&mut peer, &mut selected, "/danger", 1);
    submit(&mut peer, &mut selected, "/MySkill  one two ", 5);
    submit(&mut peer, &mut selected, "/draft", 2);
    submit(&mut peer, &mut selected, "/usr/local", 1);
    submit(&mut peer, &mut selected, " /legacy ", 2);
    assert!(!peer.caps.slash_exec);
    assert!(peer.caps.submit);
    submit(&mut peer, &mut selected, "/next", 1);

    let displayed = peer.detail.as_ref().unwrap().session(None);
    let items: Vec<_> = displayed.turns.iter().flat_map(|turn| &turn.items).collect();
    for output in ["確認が必要です", "準備", "下書き"] {
        assert!(items.iter().any(|item| matches!(item, TurnItem::AssistantMessage { text } if text == output)));
    }
    assert!(items.iter().any(|item| matches!(item, TurnItem::UserMessage { text } if text == "/bundle one two")));
    let updates: Vec<_> = receiver.try_iter().collect();
    assert!(updates.iter().any(|update| matches!(update, Update::SubmitFailed { voice: None, reason }
        if reason == "Hermes のコマンドから入力文を受け取れませんでした")));
    assert!(!updates.iter().any(|update| matches!(update, Update::Accepted { text, .. } if text == "/empty")));
    assert!(updates.iter().any(|update| matches!(update, Update::Prefill { session, original, text }
        if session == "active" && original == "/draft" && text == "Edit me")));
    assert_eq!(updates.iter().filter_map(|update| match update {
        Update::Accepted { session, text, .. } if session == "active" => Some(text.as_str()),
        _ => None,
    }).collect::<Vec<_>>(), [" /help ", "/danger", "/MySkill  one two ", "/usr/local", " /legacy ", "/next"]);
    gateway.join().unwrap();
}
