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
    let rows = receiver
        .try_iter()
        .find_map(|update| match update {
            Update::Sessions(rows) => Some(rows),
            _ => None,
        })
        .unwrap();
    assert!(rows.iter().find(|row| row.id == "active").unwrap().waiting);
    assert_eq!(
        sidebar_rows(&rows)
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
    assert!(request_kinds.iter().filter(|kind| **kind == crate::notify::Kind::Approval).count() >= 2);
    assert!(request_kinds.iter().filter(|kind| **kind == crate::notify::Kind::Question).count() >= 2);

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
        rpc(&mut socket, "session.transcript", json!({"rows":[{"role":"user","text":"hi"}],"next_cursor":null}));

        // Action::Refresh: stored + live + transcript
        rpc(&mut socket, "session.list", json!({"sessions":[{"session_id":"s1","source":"gui"},{"session_id":"s2","source":"telegram"}],"next_cursor":null}));
        rpc(&mut socket, "session.list", json!({"sessions":[]}));
        rpc(&mut socket, "session.transcript", json!({"rows":[{"role":"user","text":"hi"},{"role":"assistant","text":"updated"}],"next_cursor":null}));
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
    let _ = receiver.try_iter().count();

    peer.action(Action::Refresh, &mut selected).unwrap();
    let mut saw_rows = false;
    let mut saw_detail = false;
    for update in receiver.try_iter() {
        match update {
            Update::Sessions(rows) if rows.len() == 2 => saw_rows = true,
            Update::Detail(detail) if detail.session.turns[0].items.len() == 2 => saw_detail = true,
            _ => {}
        }
    }
    assert!(saw_rows && saw_detail);
    gateway.join().unwrap();
}
