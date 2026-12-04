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
    let (length, chunked) = body_framing(&headers)?;
    let max_body = if method == "POST" && matches!(path.as_str(), "/rpc" | "/phone") {
        MAX_RPC_BODY
    } else {
        MAX_BODY
    };
    let (body, raw_rest) = if chunked {
        let (decoded, consumed) = read_chunked_body(stream, &rest, max_body)?;
        let raw_slice = &consumed[..];
        (decoded, raw_slice.to_vec())
    } else {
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
        (body, rest)
    };
    // 余分に読んだ分は raw に含めず、Replay では Content-Length どおりにする。
    // 余剰バイトはほぼ無い想定（WS は body なし）。あったら raw の後ろに残す。
    let mut raw_out = raw[..split + 4].to_vec();
    raw_out.extend_from_slice(&raw_rest);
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
    let mut response = head.into_bytes();
    response.extend_from_slice(body);
    stream.write_all(&response).map_err(|_| "io")?;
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

fn body_framing(headers: &[(String, String)]) -> Result<(usize, bool), &'static str> {
    let mut cl_values = headers
        .iter()
        .filter(|(name, _)| name == "content-length")
        .map(|(_, value)| value.as_str());
    let cl = match (cl_values.next(), cl_values.next()) {
        (None, _) => None,
        (Some(_), Some(_)) => return Err("bad request"),
        (Some(value), None) => {
            if !value.bytes().all(|b| b.is_ascii_digit()) || value.is_empty() {
                return Err("bad request");
            }
            Some(value.parse::<usize>().map_err(|_| "bad request")?)
        }
    };
    let mut te_values = headers
        .iter()
        .filter(|(name, _)| name == "transfer-encoding")
        .map(|(_, value)| value.as_str());
    let chunked = match (te_values.next(), te_values.next()) {
        (None, _) => false,
        (Some(_), Some(_)) => return Err("bad request"),
        (Some(value), None) => {
            if !value.eq_ignore_ascii_case("chunked") {
                return Err("bad request");
            }
            true
        }
    };
    if cl.is_some() && chunked {
        return Err("bad request");
    }
    Ok((cl.unwrap_or(0), chunked))
}

fn read_chunked_body<R: Read>(
    stream: &mut R,
    initial: &[u8],
    max_body: usize,
) -> Result<(Vec<u8>, Vec<u8>), &'static str> {
    let mut raw = initial.to_vec();
    let mut cursor = 0usize;
    let mut out = Vec::new();
    let mut buf = [0u8; 512];
    let ensure_line = |raw: &mut Vec<u8>, cursor: usize, stream: &mut R, buf: &mut [u8]| -> Result<usize, &'static str> {
        loop {
            if let Some(pos) = raw[cursor..].windows(2).position(|w| w == b"\r\n") {
                return Ok(cursor + pos);
            }
            if raw.len() - cursor > MAX_HEAD {
                return Err("bad request");
            }
            let n = stream.read(buf).map_err(|_| "bad request")?;
            if n == 0 {
                return Err("bad request");
            }
            raw.extend_from_slice(&buf[..n]);
        }
    };
    loop {
        let line_end = ensure_line(&mut raw, cursor, stream, &mut buf)?;
        let size_line = std::str::from_utf8(&raw[cursor..line_end]).map_err(|_| "bad request")?;
        let hex_part = size_line.split(';').next().unwrap_or("").trim();
        if hex_part.is_empty() || !hex_part.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err("bad request");
        }
        let size = usize::from_str_radix(hex_part, 16).map_err(|_| "bad request")?;
        cursor = line_end + 2;
        if size == 0 {
            let start = cursor;
            loop {
                let trailer_end = ensure_line(&mut raw, cursor, stream, &mut buf)?;
                if trailer_end + 2 - start > MAX_HEAD {
                    return Err("bad request");
                }
                if trailer_end == cursor {
                    cursor += 2;
                    break;
                }
                cursor = trailer_end + 2;
            }
            return Ok((out, raw[cursor..].to_vec()));
        }
        if out.len().saturating_add(size) > max_body {
            return Err("bad request");
        }
        let need = cursor + size + 2;
        while raw.len() < need {
            let n = stream.read(&mut buf).map_err(|_| "bad request")?;
            if n == 0 {
                return Err("bad request");
            }
            raw.extend_from_slice(&buf[..n]);
            if raw.len() > max_body + MAX_HEAD {
                return Err("bad request");
            }
        }
        if &raw[cursor + size..cursor + size + 2] != b"\r\n" {
            return Err("bad request");
        }
        out.extend_from_slice(&raw[cursor..cursor + size]);
        cursor += size + 2;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chunked_trailer_budget_includes_all_fields_and_the_final_crlf() {
        // Eight bytes per field, with a shorter final field and the empty line.
        let fields = "X: abc\r\n".repeat(MAX_HEAD / 8 - 1);
        for (last, accepted) in [("X: a", true), ("X: ab", false)] {
            let input = format!("1\r\na\r\n0\r\n{fields}{last}\r\n\r\n");
            let result = read_chunked_body(&mut input.as_bytes(), &[], 1);
            if accepted {
                assert_eq!(result.unwrap(), (b"a".to_vec(), Vec::new()));
            } else {
                assert_eq!(result.unwrap_err(), "bad request");
            }
        }
    }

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

    #[test]
    fn body_framing_rejects_smuggling_and_chunked_decodes() {
        assert!(body_framing(&[
            ("content-length".into(), "5".into()),
            ("content-length".into(), "5".into()),
        ])
        .is_err());
        assert!(body_framing(&[
            ("content-length".into(), "5".into()),
            ("transfer-encoding".into(), "chunked".into()),
        ])
        .is_err());
        assert_eq!(
            body_framing(&[("transfer-encoding".into(), "chunked".into())]).unwrap(),
            (0, true)
        );

        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let addr = listener.local_addr().unwrap();
        let writer = std::thread::spawn(move || {
            use std::io::Write;
            let mut client = std::net::TcpStream::connect(addr).unwrap();
            client
                .write_all(b"5\r\nhello\r\n6\r\n world\r\n0\r\n\r\n")
                .unwrap();
        });
        let (mut server, _) = listener.accept().unwrap();
        let (decoded, rest) = read_chunked_body(&mut server, b"", 1024).unwrap();
        writer.join().unwrap();
        assert_eq!(decoded, b"hello world");
        assert!(rest.is_empty());
    }
}
