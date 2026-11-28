//! 同じ待ち受けでの素の HTTP（MCP と HTTP ペアリング）。WebSocket には生バイトを戻す。

use std::io::{Read, Write};
use std::net::TcpStream;

pub const MAX_HEAD: usize = 64 * 1024;
pub const MAX_BODY: usize = 1024 * 1024;
const MAX_RPC_BODY: usize = 32 * 1024 * 1024;

pub struct HttpRequest {
    pub method: String,
    pub path: String,
    pub has_query: bool,
    pub query: Option<String>,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
    pub raw: Vec<u8>,
}

impl HttpRequest {
    pub fn header(&self, name: &str) -> Option<&str> {
        let want = name.to_ascii_lowercase();
        self.headers
            .iter()
            .find(|(key, _)| *key == want)
            .map(|(_, value)| value.as_str())
    }

    pub fn is_websocket_upgrade(&self) -> bool {
        let upgrade = self
            .header("upgrade")
            .map(|value| value.eq_ignore_ascii_case("websocket"))
            .unwrap_or(false);
        let connection = self
            .header("connection")
            .map(|value| {
                value
                    .split(',')
                    .any(|part| part.trim().eq_ignore_ascii_case("upgrade"))
            })
            .unwrap_or(false);
        upgrade && connection
    }
}

pub fn read_request(stream: &mut TcpStream) -> Result<HttpRequest, &'static str> {
    let mut raw = Vec::new();
    let mut buf = [0u8; 512];
    loop {
        if raw.windows(4).any(|window| window == b"\r\n\r\n") {
            break;
        }
        if raw.len() >= MAX_HEAD {
            return Err("bad request");
        }
        let n = stream.read(&mut buf).map_err(|_| "bad request")?;
        if n == 0 {
            return Err("bad request");
        }
        raw.extend_from_slice(&buf[..n]);
        if raw.len() > MAX_HEAD + 4 {
            return Err("bad request");
        }
    }
    let split = raw
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .ok_or("bad request")?;
    let head = raw[..split].to_vec();
    let mut rest = raw[split + 4..].to_vec();
    let (method, path, query, headers) = parse_head(&head)?;
    let length = content_length(&headers)?;
    let max_body = if method == "POST" && path == "/rpc" {
        MAX_RPC_BODY
    } else {
        MAX_BODY
    };
    if length > max_body {
        return Err("bad request");
    }
    while rest.len() < length {
        let n = stream.read(&mut buf).map_err(|_| "bad request")?;
        if n == 0 {
            return Err("bad request");
        }
        rest.extend_from_slice(&buf[..n]);
        if rest.len() > max_body {
            return Err("bad request");
        }
    }
    let body = rest[..length].to_vec();
    // 余分に読んだ分は raw に含めず、Replay では Content-Length どおりにする。
    // 余剰バイトはほぼ無い想定（WS は body なし）。あったら raw の後ろに残す。
    let mut raw_out = raw[..split + 4].to_vec();
    raw_out.extend_from_slice(&rest);
    Ok(HttpRequest {
        method,
        path,
        has_query: query.is_some(),
        query,
        headers,
        body,
        raw: raw_out,
    })
}

pub fn write_response(
    stream: &mut TcpStream,
    status: u16,
    reason: &str,
    content_type: &str,
    body: &[u8],
) -> Result<(), &'static str> {
    write_response_headers(stream, status, reason, content_type, &[], body)
}

pub fn write_response_headers(
    stream: &mut TcpStream, status: u16, reason: &str, content_type: &str,
    headers: &[(&str, &str)], body: &[u8],
) -> Result<(), &'static str> {
    let mut head = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n",
        body.len()
    );
    for (key, value) in headers {
        if value.bytes().any(|b| b == b'\r' || b == b'\n') { return Err("bad response header"); }
        head.push_str(&format!("{key}: {value}\r\n"));
    }
    head.push_str("\r\n");
    stream.write_all(head.as_bytes()).map_err(|_| "io")?;
    stream.write_all(body).map_err(|_| "io")?;
    stream.flush().map_err(|_| "io")
}

fn parse_head(head: &[u8]) -> Result<(String, String, Option<String>, Vec<(String, String)>), &'static str> {
    let text = std::str::from_utf8(head).map_err(|_| "bad request")?;
    let mut lines = text.split("\r\n");
    let request_line = lines.next().ok_or("bad request")?;
    let mut parts = request_line.split(' ');
    let method = parts.next().ok_or("bad request")?.to_string();
    let target = parts.next().ok_or("bad request")?;
    if parts.next().is_none() {
        return Err("bad request");
    }
    if method.is_empty() || target.is_empty() {
        return Err("bad request");
    }
    let (path, query) = match target.split_once('?') {
        Some((path, query)) => (path.to_string(), Some(query.to_string())),
        None => (target.to_string(), None),
    };
    if path.is_empty() {
        return Err("bad request");
    }
    let mut headers = Vec::new();
    for line in lines {
        if line.is_empty() {
            continue;
        }
        let (name, value) = line.split_once(':').ok_or("bad request")?;
        headers.push((name.trim().to_ascii_lowercase(), value.trim().to_string()));
    }
    Ok((method, path, query, headers))
}

fn content_length(headers: &[(String, String)]) -> Result<usize, &'static str> {
    let Some((_, value)) = headers.iter().find(|(name, _)| name == "content-length") else {
        return Ok(0);
    };
    value.parse().map_err(|_| "bad request")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_get_and_query_flag() {
        let (method, path, has_query, headers) =
            parse_head(b"GET /pair HTTP/1.1\r\nX-Hisyocode-Token-Scope: read\r\n").unwrap();
        assert_eq!(method, "GET");
        assert_eq!(path, "/pair");
        assert!(has_query.is_none());
        assert_eq!(headers[0], ("x-hisyocode-token-scope".into(), "read".into()));
        let (_, _, has_query, _) = parse_head(b"GET /mcp?k=1 HTTP/1.1\r\n").unwrap();
        assert_eq!(has_query.as_deref(), Some("k=1"));
    }
}
