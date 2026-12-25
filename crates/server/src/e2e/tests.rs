use super::*;
use crate::pairing::{Issuer, OsIssuer};

fn fresh_code() -> PairingCode {
    let mut issuer = OsIssuer;
    issuer.code()
}

fn pair(room: &[u8], code: &PairingCode) -> (Channel, Channel) {
    let env_id = Identity::new();
    let client_id = Identity::new();
    let env_hs = Handshake::new(Role::Environment, &env_id);
    let client_hs = Handshake::new(Role::Client, &client_id);
    let env_hello = env_hs.hello(PairMode::Pair(code));
    let client_hello = client_hs.hello(PairMode::Pair(code));
    let pins = MemoryPins::default();
    let env = match env_hs.accept(&env_id, &client_hello, room, PairMode::Pair(code), &pins) {
        Ok(opened) => opened.channel,
        Err(_) => panic!("mismatch"),
    };
    let client = match client_hs.accept(&client_id, &env_hello, room, PairMode::Pair(code), &pins)
    {
        Ok(opened) => opened.channel,
        Err(_) => panic!("mismatch"),
    };
    (env, client)
}

fn poke_hello(hello: &mut [u8], ephemeral: &PublicKey, identity: &PublicKey) {
    hello[2..34].copy_from_slice(ephemeral.as_bytes());
    hello[34..66].copy_from_slice(identity.as_bytes());
}

fn must_seal(channel: &mut Channel, plaintext: &[u8]) -> Frame {
    match channel.seal(plaintext) {
        Ok(frame) => frame,
        Err(_) => panic!("mismatch"),
    }
}

fn must_open(channel: &mut Channel, frame: &Frame) -> Vec<u8> {
    match channel.open(frame) {
        Ok(plain) => plain,
        Err(_) => panic!("mismatch"),
    }
}

fn same(got: &[u8], want: &[u8]) {
    if got != want {
        panic!("mismatch");
    }
}

fn expect_err(result: Result<Vec<u8>, E2eError>, label: &str) {
    match result {
        Err(err) => assert_eq!(err.as_str(), label),
        Ok(_) => panic!("mismatch"),
    }
}

fn hides(frame: &Frame, plaintext: &[u8]) {
    if frame.ciphertext.len() != plaintext.len().saturating_add(16) {
        panic!("mismatch");
    }
    if plaintext.is_empty()
        || frame.ciphertext.windows(plaintext.len()).any(|window| window == plaintext)
    {
        panic!("mismatch");
    }
}

fn hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push(HEX[(byte >> 4) as usize] as char);
        out.push(HEX[(byte & 0x0f) as usize] as char);
    }
    out
}

fn expect_label(rendered: &str, label: &str, banned: &[&str]) {
    if rendered != label {
        panic!("redaction");
    }
    for secret in banned {
        if !secret.is_empty() && rendered.contains(secret) {
            panic!("redaction");
        }
    }
}

#[test]
fn round_trip_both_directions() {
    let code = fresh_code();
    let (mut env, mut client) = pair(b"room-round", &code);
    let client_msgs: [&[u8]; 3] = [
        b"client-body-alpha",
        b"client-body-bravo",
        b"client-body-charlie",
    ];
    let mut previous: Option<Vec<u8>> = None;
    for (index, msg) in client_msgs.iter().enumerate() {
        let frame = must_seal(&mut client, msg);
        if frame.dir != Direction::C2s || frame.counter != index as u64 {
            panic!("mismatch");
        }
        hides(&frame, msg);
        if previous.as_ref().is_some_and(|prior| prior == &frame.ciphertext) {
            panic!("mismatch");
        }
        previous = Some(frame.ciphertext.clone());
        same(&must_open(&mut env, &frame), msg);
    }
    let env_msgs: [&[u8]; 3] = [
        b"env-body-alpha",
        b"env-body-bravo",
        b"env-body-charlie",
    ];
    previous = None;
    for (index, msg) in env_msgs.iter().enumerate() {
        let frame = must_seal(&mut env, msg);
        if frame.dir != Direction::S2c || frame.counter != index as u64 {
            panic!("mismatch");
        }
        hides(&frame, msg);
        if previous.as_ref().is_some_and(|prior| prior == &frame.ciphertext) {
            panic!("mismatch");
        }
        previous = Some(frame.ciphertext.clone());
        same(&must_open(&mut client, &frame), msg);
    }
}

#[test]
fn second_open_is_replay() {
    let code = fresh_code();
    let (mut env, mut client) = pair(b"room-replay", &code);
    let frame = must_seal(&mut client, b"once-only-body");
    same(&must_open(&mut env, &frame), b"once-only-body");
    expect_err(env.open(&frame), "replay");
    let next = must_seal(&mut client, b"after-replay-body");
    same(&must_open(&mut env, &next), b"after-replay-body");
}

#[test]
fn out_of_order_is_rejected_and_zero_still_opens() {
    let code = fresh_code();
    let (mut env, mut client) = pair(b"room-order", &code);
    let first = must_seal(&mut client, b"order-body-zero");
    let second = must_seal(&mut client, b"order-body-one");
    expect_err(env.open(&second), "out of order");
    same(&must_open(&mut env, &first), b"order-body-zero");
    same(&must_open(&mut env, &second), b"order-body-one");
}

#[test]
fn tampered_fields_are_rejected_and_genuine_still_opens() {
    let code = fresh_code();
    let (mut env, mut client) = pair(b"room-tamper", &code);
    let frame = must_seal(&mut client, b"genuine-body-aa");
    let mut bad_ct = frame.clone();
    bad_ct.ciphertext[0] ^= 0xff;
    expect_err(env.open(&bad_ct), "tampered");
    let mut bad_counter = frame.clone();
    bad_counter.counter = frame.counter.wrapping_add(1);
    expect_err(env.open(&bad_counter), "out of order");
    let mut bad_dir = frame.clone();
    bad_dir.dir = Direction::S2c;
    expect_err(env.open(&bad_dir), "wrong direction");
    same(&must_open(&mut env, &frame), b"genuine-body-aa");
}

#[test]
fn client_rejects_its_own_direction() {
    let code = fresh_code();
    let (_env, mut client) = pair(b"room-dir", &code);
    let frame = must_seal(&mut client, b"client-own-body");
    expect_err(client.open(&frame), "wrong direction");
}

#[test]
fn different_room_or_code_fails() {
    let code = fresh_code();
    let other = fresh_code();
    if code == other {
        panic!("mismatch");
    }
    let (mut env, mut client) = {
        let env_id = Identity::new();
        let client_id = Identity::new();
        let env_hs = Handshake::new(Role::Environment, &env_id);
        let client_hs = Handshake::new(Role::Client, &client_id);
        let env_hello = env_hs.hello(PairMode::Pair(&code));
        let client_hello = client_hs.hello(PairMode::Pair(&code));
        let pins = MemoryPins::default();
        let env = match env_hs.accept(
            &env_id,
            &client_hello,
            b"room-left",
            PairMode::Pair(&code),
            &pins,
        ) {
            Ok(opened) => opened.channel,
            Err(_) => panic!("mismatch"),
        };
        let client = match client_hs.accept(
            &client_id,
            &env_hello,
            b"room-right",
            PairMode::Pair(&code),
            &pins,
        ) {
            Ok(opened) => opened.channel,
            Err(_) => panic!("mismatch"),
        };
        (env, client)
    };
    let frame = must_seal(&mut client, b"room-split-body");
    expect_err(env.open(&frame), "tampered");

    let (mut env, mut client) = {
        let env_id = Identity::new();
        let client_id = Identity::new();
        let env_hs = Handshake::new(Role::Environment, &env_id);
        let client_hs = Handshake::new(Role::Client, &client_id);
        let env_hello = env_hs.hello(PairMode::Pair(&code));
        let client_hello = client_hs.hello(PairMode::Pair(&other));
        let pins = MemoryPins::default();
        let env = match env_hs.accept(
            &env_id,
            &client_hello,
            b"room-same",
            PairMode::Pair(&code),
            &pins,
        ) {
            Ok(opened) => opened.channel,
            Err(_) => panic!("mismatch"),
        };
        let client = match client_hs.accept(
            &client_id,
            &env_hello,
            b"room-same",
            PairMode::Pair(&other),
            &pins,
        ) {
            Ok(opened) => opened.channel,
            Err(_) => panic!("mismatch"),
        };
        (env, client)
    };
    let frame = must_seal(&mut client, b"code-split-body");
    expect_err(env.open(&frame), "tampered");
}

#[test]
fn substituted_public_keys_do_not_interoperate() {
    let code = fresh_code();
    let room = b"room-mitm";
    let env_id = Identity::new();
    let client_id = Identity::new();
    let mitm_ephemeral = Identity::new();
    let mitm_identity = Identity::new();
    let env_hs = Handshake::new(Role::Environment, &env_id);
    let client_hs = Handshake::new(Role::Client, &client_id);
    let mut env_hello = env_hs.hello(PairMode::Pair(&code));
    let mut client_hello = client_hs.hello(PairMode::Pair(&code));
    poke_hello(&mut env_hello, &mitm_ephemeral.public(), &mitm_identity.public());
    poke_hello(
        &mut client_hello,
        &mitm_ephemeral.public(),
        &mitm_identity.public(),
    );
    let pins = MemoryPins::default();
    let mut env = match env_hs.accept(&env_id, &client_hello, room, PairMode::Pair(&code), &pins)
    {
        Ok(opened) => opened.channel,
        Err(_) => panic!("mismatch"),
    };
    let mut client =
        match client_hs.accept(&client_id, &env_hello, room, PairMode::Pair(&code), &pins) {
            Ok(opened) => opened.channel,
            Err(_) => panic!("mismatch"),
        };
    let from_env = must_seal(&mut env, b"env-forward-body");
    expect_err(client.open(&from_env), "tampered");
    let from_client = must_seal(&mut client, b"client-forward-body");
    expect_err(env.open(&from_client), "tampered");
}

#[test]
fn encode_round_trip_and_short_input_is_malformed() {
    let code = fresh_code();
    let (_env, mut client) = pair(b"room-frame", &code);
    let frame = must_seal(&mut client, b"frame-body-text");
    let decoded = match Frame::decode(&frame.encode()) {
        Ok(decoded) => decoded,
        Err(_) => panic!("mismatch"),
    };
    if decoded != frame {
        panic!("mismatch");
    }
    match Frame::decode(&[]) {
        Err(err) => assert_eq!(err.as_str(), "malformed"),
        Ok(_) => panic!("mismatch"),
    }
    match Frame::decode(&[1, 0, 0, 0, 0, 0, 0, 0]) {
        Err(err) => assert_eq!(err.as_str(), "malformed"),
        Ok(_) => panic!("mismatch"),
    }
    match Frame::decode(&[0, 0, 0, 0, 0, 0, 0, 0, 0]) {
        Err(err) => assert_eq!(err.as_str(), "malformed"),
        Ok(_) => panic!("mismatch"),
    }
}

#[test]
fn debug_is_a_fixed_label() {
    let code = fresh_code();
    let client_id = Identity::new();
    let env_id = Identity::new();
    let client_hs = Handshake::new(Role::Client, &client_id);
    let env_hs = Handshake::new(Role::Environment, &env_id);
    let client_hello = client_hs.hello(PairMode::Pair(&code));
    let env_hello = env_hs.hello(PairMode::Pair(&code));
    let client_hex = hex(&client_hello[2..66]);
    let env_hex = hex(&env_hello[2..66]);
    let id_hex = hex(client_id.public().as_bytes());
    let code_text = match std::str::from_utf8(code.as_bytes()) {
        Ok(text) => text.to_string(),
        Err(_) => String::new(),
    };
    let banned = [
        client_hex.as_str(),
        env_hex.as_str(),
        id_hex.as_str(),
        code_text.as_str(),
    ];
    expect_label(&format!("{client_id:?}"), "Identity", &banned);
    expect_label(&format!("{env_id:?}"), "Identity", &banned);
    expect_label(&format!("{client_hs:?}"), "Handshake(role=Client)", &banned);
    expect_label(
        &format!("{env_hs:?}"),
        "Handshake(role=Environment)",
        &banned,
    );
    let pins = MemoryPins::default();
    expect_label(&format!("{pins:?}"), "MemoryPins(len=0)", &banned);
    let client = match client_hs.accept(
        &client_id,
        &env_hello,
        b"room-debug",
        PairMode::Pair(&code),
        &pins,
    ) {
        Ok(opened) => opened.channel,
        Err(_) => panic!("mismatch"),
    };
    let env = match env_hs.accept(
        &env_id,
        &client_hello,
        b"room-debug",
        PairMode::Pair(&code),
        &pins,
    ) {
        Ok(opened) => opened.channel,
        Err(_) => panic!("mismatch"),
    };
    expect_label(&format!("{client:?}"), "Channel(role=Client)", &banned);
    expect_label(&format!("{env:?}"), "Channel(role=Environment)", &banned);
}

#[test]
fn seal_refuses_when_counter_is_exhausted() {
    let code = fresh_code();
    let (mut env, _client) = pair(b"room-exhaust", &code);
    env.force_send_counter(u64::MAX);
    match env.seal(b"refused-body") {
        Err(err) => assert_eq!(err.as_str(), "exhausted"),
        Ok(_) => panic!("mismatch"),
    }
    env.force_send_counter(u64::MAX - 1);
    let frame = must_seal(&mut env, b"last-counter-body");
    if frame.counter != u64::MAX - 1 {
        panic!("mismatch");
    }
    match env.seal(b"past-counter-body") {
        Err(err) => assert_eq!(err.as_str(), "exhausted"),
        Ok(_) => panic!("mismatch"),
    }
}

#[test]
fn open_refuses_when_recv_counter_is_exhausted() {
    let code = fresh_code();
    let (mut env, _client) = pair(b"room-recv-exhaust", &code);
    env.force_recv_counter(u64::MAX);
    let frame = Frame {
        dir: Direction::C2s,
        counter: u64::MAX,
        ciphertext: vec![1, 2, 3, 4],
    };
    match env.open(&frame) {
        Err(err) => assert_eq!(err, E2eError::Exhausted),
        Ok(_) => panic!("mismatch"),
    }
}

#[test]
fn malformed_hello_is_rejected() {
    let code = fresh_code();
    let env_id = Identity::new();
    let client_id = Identity::new();
    let env_hs = Handshake::new(Role::Environment, &env_id);
    let client_hs = Handshake::new(Role::Client, &client_id);
    let hello = client_hs.hello(PairMode::Pair(&code));
    let pins = MemoryPins::default();
    let short = &hello[..65];
    match env_hs.accept(&env_id, short, b"room-hello", PairMode::Pair(&code), &pins) {
        Err(err) => assert_eq!(err.as_str(), "malformed"),
        Ok(_) => panic!("mismatch"),
    }
    let env_hs = Handshake::new(Role::Environment, &env_id);
    let mut bad_mode = hello;
    bad_mode[1] = 9;
    match env_hs.accept(&env_id, &bad_mode, b"room-hello", PairMode::Pair(&code), &pins) {
        Err(err) => assert_eq!(err.as_str(), "malformed"),
        Ok(_) => panic!("mismatch"),
    }
    let _ = client_id;
}

#[test]
fn reconnect_requires_the_pinned_identity() {
    let room = b"room-pin";
    let env_id = Identity::new();
    let client_id = Identity::new();
    let env_hs = Handshake::new(Role::Environment, &env_id);
    let client_hs = Handshake::new(Role::Client, &client_id);
    let client_hello = client_hs.hello(PairMode::Reconnect);
    let mut env_pins = MemoryPins::default();
    let mut client_pins = MemoryPins::default();
    match env_hs.accept(
        &env_id,
        &client_hello,
        room,
        PairMode::Reconnect,
        &env_pins,
    ) {
        Err(err) => assert_eq!(err.as_str(), "pin mismatch"),
        Ok(_) => panic!("mismatch"),
    }
    let env_hs = Handshake::new(Role::Environment, &env_id);
    let stranger = Identity::new();
    env_pins.put(room, stranger.public()).unwrap();
    client_pins.put(room, env_id.public()).unwrap();
    match env_hs.accept(
        &env_id,
        &client_hello,
        room,
        PairMode::Reconnect,
        &env_pins,
    ) {
        Err(err) => assert_eq!(err.as_str(), "pin mismatch"),
        Ok(_) => panic!("mismatch"),
    }
    let env_hs = Handshake::new(Role::Environment, &env_id);
    let client_hs = Handshake::new(Role::Client, &client_id);
    let env_hello = env_hs.hello(PairMode::Reconnect);
    let client_hello = client_hs.hello(PairMode::Reconnect);
    env_pins.put(room, client_id.public()).unwrap();
    let mut env = match env_hs.accept(
        &env_id,
        &client_hello,
        room,
        PairMode::Reconnect,
        &env_pins,
    ) {
        Ok(opened) => opened.channel,
        Err(_) => panic!("mismatch"),
    };
    let mut client = match client_hs.accept(
        &client_id,
        &env_hello,
        room,
        PairMode::Reconnect,
        &client_pins,
    ) {
        Ok(opened) => opened.channel,
        Err(_) => panic!("mismatch"),
    };
    let frame = must_seal(&mut client, b"reconnect-body");
    same(&must_open(&mut env, &frame), b"reconnect-body");
}

fn scratch() -> Scratch {
    use std::sync::atomic::{AtomicU64, Ordering};
    static N: AtomicU64 = AtomicU64::new(0);
    let n = N.fetch_add(1, Ordering::Relaxed);
    let path = std::env::temp_dir().join(format!("hisyocode-e2e-id-{}-{n}", std::process::id()));
    std::fs::create_dir_all(&path).unwrap();
    Scratch(path)
}

struct Scratch(std::path::PathBuf);

impl Scratch {
    fn path(&self) -> &std::path::Path {
        &self.0
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
fn load_or_create_reloads_the_same_public_key() {
    let dir = scratch();
    let first = Identity::load_or_create(dir.path()).unwrap();
    let second = Identity::load_or_create(dir.path()).unwrap();
    if first.public().as_bytes() != second.public().as_bytes() {
        panic!("reloaded public key differs");
    }
    let len = std::fs::metadata(dir.path().join(".hisyocode/e2e/identity"))
        .unwrap()
        .len();
    assert_eq!(len, 32);
}

#[cfg(unix)]
#[test]
fn identity_file_and_dirs_are_owner_only() {
    use std::os::unix::fs::PermissionsExt;
    let dir = scratch();
    Identity::load_or_create(dir.path()).unwrap();
    let mode = |rel: &str| {
        std::fs::metadata(dir.path().join(rel))
            .unwrap()
            .permissions()
            .mode()
            & 0o777
    };
    assert_eq!(mode(".hisyocode"), 0o700);
    assert_eq!(mode(".hisyocode/e2e"), 0o700);
    assert_eq!(mode(".hisyocode/e2e/identity"), 0o600);
}

#[test]
fn wrong_length_identity_is_left_unchanged() {
    for len in [0usize, 31, 33] {
        let dir = scratch();
        let path = dir.path().join(".hisyocode/e2e/identity");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let original = vec![0x5Au8; len];
        std::fs::write(&path, &original).unwrap();
        let err = Identity::load_or_create(dir.path()).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
        let got = std::fs::read(&path).unwrap();
        if got != original {
            panic!("corrupt identity file was modified");
        }
    }
}

#[cfg(unix)]
#[test]
fn pin_file_is_owner_only() {
    use std::os::unix::fs::PermissionsExt;
    let dir = scratch();
    let room = b"room-mode";
    let mut pins = FilePins::new(dir.path());
    pins.put(room, Identity::new().public()).unwrap();
    let path = dir.path().join(".hisyocode/e2e/pins").join(hex(room));
    let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600);
    let dir_mode = std::fs::metadata(dir.path().join(".hisyocode/e2e/pins"))
        .unwrap()
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(dir_mode, 0o700);
}

#[test]
fn file_pins_round_trip_survives_a_new_store() {
    let dir = scratch();
    let room = b"room-file-pin";
    let first = Identity::new().public();
    let second = Identity::new().public();
    let mut pins = FilePins::new(dir.path());
    pins.put(room, first).unwrap();
    if pins.get(room) != Some(first) {
        panic!("mismatch");
    }
    pins.put(room, second).unwrap();
    let path = dir.path().join(".hisyocode/e2e/pins").join(hex(room));
    let stored = std::fs::read(&path).unwrap();
    if stored.as_slice() != second.as_bytes() {
        panic!("mismatch");
    }
    let mut reloaded = FilePins::new(dir.path());
    if reloaded.get(room) != Some(second) {
        panic!("mismatch");
    }
    let rendered = format!("{reloaded:?}");
    let secret = hex(second.as_bytes());
    expect_label(&rendered, "FilePins", &[secret.as_str()]);
    reloaded.remove(room).unwrap();
    if reloaded.get(room).is_some() || FilePins::new(dir.path()).get(room).is_some() {
        panic!("mismatch");
    }
    reloaded.remove(room).unwrap();
    pins.remove(room).unwrap();
    pins.put(room, first).unwrap();
    pins.remove(room).unwrap();
    if FilePins::new(dir.path()).get(room).is_some() {
        panic!("mismatch");
    }
}
