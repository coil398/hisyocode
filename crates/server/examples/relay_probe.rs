//! One-shot relay client. Prints `ok sessions=<n>` or `err <label>`.

use std::env;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::process::ExitCode;

use hisyocode_server::e2e::{FilePins, Identity, PairMode, Role};
use hisyocode_server::launch;
use hisyocode_server::link::{RelayClient, RelayLink, RelayToken};
use hisyocode_server::RpcRequest;

fn main() -> ExitCode {
    match probe() {
        Ok(count) => {
            println!("ok sessions={count}");
            ExitCode::SUCCESS
        }
        Err(label) => {
            println!("err {label}");
            ExitCode::from(1)
        }
    }
}

fn probe() -> Result<usize, &'static str> {
    let args = args()?;
    let mut relay = None;
    let mut room = None;
    let mut e2e_base = None;
    let mut index = 0;
    while index < args.len() {
        let flag = args[index].as_str();
        index += 1;
        let value = match args.get(index) {
            Some(value) => {
                index += 1;
                value
            }
            None => return Err("invalid config"),
        };
        match flag {
            "--relay" => relay = Some(value.clone()),
            "--room" => room = Some(value.clone()),
            "--e2e-base" => e2e_base = Some(value.clone()),
            _ => return Err("invalid config"),
        }
    }
    let relay = match relay {
        Some(text) => parse_addr(&text)?,
        None => return Err("invalid config"),
    };
    let room = match room {
        Some(text) => launch::room_id(&text)?,
        None => return Err("missing relay room"),
    };
    let e2e_base = match e2e_base {
        Some(text) if !text.is_empty() => PathBuf::from(text),
        _ => return Err("invalid config"),
    };
    let token = match env::var("HISYOCODE_PROBE_TOKEN") {
        Ok(value) => {
            let value = trim_one_newline(&value);
            if value.is_empty() {
                return Err("missing relay token");
            }
            RelayToken::from_bytes(value.as_bytes())
        }
        Err(env::VarError::NotPresent) => return Err("missing relay token"),
        Err(env::VarError::NotUnicode(_)) => return Err("invalid config"),
    };
    let code = match env::var("HISYOCODE_PROBE_CODE") {
        Ok(value) => {
            let value = trim_one_newline(&value);
            if value.is_empty() {
                return Err("invalid config");
            }
            Some(hisyocode_server::pairing::PairingCode::parse(&value).ok_or("invalid config")?)
        }
        Err(env::VarError::NotPresent) => None,
        Err(env::VarError::NotUnicode(_)) => return Err("invalid config"),
    };
    let identity = match Identity::load_or_create(&e2e_base) {
        Ok(identity) => identity,
        Err(_) => return Err("transport"),
    };
    let mut pins = FilePins::new(&e2e_base);
    let linked = match &code {
        Some(code) => RelayLink::connect(
            relay,
            &room,
            &token,
            Role::Client,
            &identity,
            &mut pins,
            PairMode::Pair(code),
        ),
        None => RelayLink::connect(
            relay,
            &room,
            &token,
            Role::Client,
            &identity,
            &mut pins,
            PairMode::Reconnect,
        ),
    };
    let link = match linked {
        Ok(link) => link,
        Err(err) => return Err(err.as_str()),
    };
    let mut client = RelayClient::new(link);
    let response = match client.call(RpcRequest {
        id: "list-1".to_string(),
        method: "sessions.list".to_string(),
        body: Default::default(),
    }) {
        Ok(response) => response,
        Err(err) => return Err(err.as_str()),
    };
    if response.error.is_some() {
        return Err("rejected");
    }
    match response.body.and_then(|body| body.as_array().map(|rows| rows.len())) {
        Some(count) => Ok(count),
        None => Err("malformed"),
    }
}

fn args() -> Result<Vec<String>, &'static str> {
    let mut out = Vec::new();
    for arg in env::args_os().skip(1) {
        match arg.to_str() {
            Some(arg) => out.push(arg.to_string()),
            None => return Err("invalid config"),
        }
    }
    Ok(out)
}

fn parse_addr(text: &str) -> Result<SocketAddr, &'static str> {
    match text.trim().parse() {
        Ok(addr) => Ok(addr),
        Err(_) => Err("invalid config"),
    }
}

fn trim_one_newline(value: &str) -> &str {
    let value = value.strip_suffix('\n').unwrap_or(value);
    value.strip_suffix('\r').unwrap_or(value)
}
