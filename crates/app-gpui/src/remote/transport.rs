use super::*;

pub(super) const MAX_RPC_RESPONSE: u64 = 32 * 1024 * 1024;

pub(super) const RPC_RESPONSE_TOO_LARGE: &str = "接続先 PC の応答が大きすぎます";

pub(crate) const IO_TIMEOUT: Duration = Duration::from_secs(5);

#[cfg(test)]
pub(crate) static LINK_FIXTURES: Mutex<()> = Mutex::new(());

pub(super) const IMAGE_IO_TIMEOUT: Duration = Duration::from_secs(60);

pub(super) const MAX_REMOTE_IMAGE: u64 = 10 * 1024 * 1024;

pub(super) trait ReadWrite: Read + Write + Send {
    fn tcp(&self) -> &TcpStream;
}

impl ReadWrite for TcpStream {
    fn tcp(&self) -> &TcpStream { self }
}

impl ReadWrite for rustls::StreamOwned<rustls::ClientConnection, TcpStream> {
    fn tcp(&self) -> &TcpStream { &self.sock }
}

pub(super) fn origin_parts(origin: &str) -> Result<(&str, &str, &str, u16), String> {
    let (scheme, authority) = origin.split_once("://").ok_or("URL を確認")?;
    if !matches!(scheme, "http" | "https")
        || authority.contains(['/', '@', '?', '#'])
        || authority.contains(|c: char| c.is_whitespace() || c.is_control())
    {
        return Err("URL を確認".into());
    }
    let (host, port) = if let Some(bracketed) = authority.strip_prefix('[') {
        let (host, tail) = bracketed.split_once(']').ok_or("URL を確認")?;
        let port = if tail.is_empty() {
            None
        } else {
            Some(tail.strip_prefix(':').ok_or("URL を確認")?)
        };
        (host, port)
    } else if let Some((host, port)) = authority.split_once(':') {
        (host, Some(port))
    } else {
        (authority, None)
    };
    if host.is_empty() {
        return Err("URL を確認".into());
    }
    let port = match port {
        Some(port) => port.parse().map_err(|_| "URL を確認")?,
        None if scheme == "https" => 443,
        None => 80,
    };
    Ok((scheme, authority, host, port))
}

pub(crate) fn route_origin(value: &str) -> Result<String, String> {
    let origin = value.trim().trim_end_matches('/');
    origin_parts(origin).ok().filter(|(_, _, _, port)| *port != 0)
        .ok_or("接続先の URL を読み取れませんでした")?;
    Ok(origin.into())
}

pub(crate) fn link_port(origin: &str) -> Result<u16, String> {
    Ok(origin_parts(origin)?.3)
}

pub(super) fn connect_resolved(addrs: impl Iterator<Item = SocketAddr>) -> Result<TcpStream, String> {
    let mut last_error = None;
    for addr in addrs {
        match TcpStream::connect_timeout(&addr, IO_TIMEOUT) {
            Ok(stream) => return Ok(stream),
            Err(error) => last_error = Some(error),
        }
    }
    Err(last_error.map_or_else(|| "接続先が見つかりません".into(), |error| error.to_string()))
}

pub(super) fn connect(origin: &str, timeout: Duration, pinned: Option<SocketAddr>) -> Result<(&str, Box<dyn ReadWrite>), String> {
    let (scheme, authority, host, port) = origin_parts(origin)?;
    let stream = match pinned {
        Some(addr) => connect_resolved(std::iter::once(addr))?,
        None => connect_resolved((host, port).to_socket_addrs().map_err(|e| e.to_string())?)?,
    };
    stream.set_read_timeout(Some(timeout)).map_err(|e| e.to_string())?;
    stream.set_write_timeout(Some(timeout)).map_err(|e| e.to_string())?;
    if scheme == "http" {
        return Ok((authority, Box::new(stream)));
    }

    let config = cached_tls_config()?;
    let server_name = rustls::pki_types::ServerName::try_from(host.to_string())
        .map_err(|e| e.to_string())?;
    let connection = rustls::ClientConnection::new(config, server_name)
        .map_err(|e| e.to_string())?;
    Ok((authority, Box::new(rustls::StreamOwned::new(connection, stream))))
}

fn cached_tls_config() -> Result<Arc<rustls::ClientConfig>, String> {
    static TLS_CONFIG: std::sync::OnceLock<Arc<rustls::ClientConfig>> =
        std::sync::OnceLock::new();
    if let Some(config) = TLS_CONFIG.get() {
        return Ok(Arc::clone(config));
    }
    let mut roots = rustls::RootCertStore::empty();
    roots.add_parsable_certificates(rustls_native_certs::load_native_certs().certs);
    if roots.is_empty() {
        return Err("証明書を読めません".into());
    }
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let config = Arc::new(
        rustls::ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .map_err(|e| e.to_string())?
            .with_root_certificates(roots)
            .with_no_client_auth(),
    );
    let _ = TLS_CONFIG.set(Arc::clone(&config));
    Ok(config)
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum HttpResponseError {
    Status(u16),
    Other(String),
}

impl From<String> for HttpResponseError {
    fn from(message: String) -> Self {
        Self::Other(message)
    }
}

impl From<&str> for HttpResponseError {
    fn from(message: &str) -> Self {
        Self::Other(message.into())
    }
}

impl HttpResponseError {
    pub(super) fn message(self, status_error: &str) -> String {
        match self {
            Self::Status(status) => format!("{status_error}（HTTP {status}）"),
            Self::Other(message) => message,
        }
    }
}

pub(super) fn read_response(
    stream: &mut (impl Read + Write + ?Sized),
    response_limit: Option<u64>,
) -> Result<Value, HttpResponseError> {
    let read_limit = response_limit.map_or(u64::MAX, |limit| limit + 1);
    stream.flush().map_err(|e| e.to_string())?;
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    reader.by_ref().take(read_limit).read_line(&mut line).map_err(|e| e.to_string())?;
    let mut words = line.split_ascii_whitespace();
    let status: u16 = words.next().filter(|version| version.starts_with("HTTP/"))
        .and_then(|_| words.next()?.parse().ok())
        .filter(|_| line.ends_with("\r\n"))
        .ok_or("応答を読めません")?;
    if status != 200 {
        return Err(HttpResponseError::Status(status));
    }
    let mut length = None;
    let mut chunked = false;
    loop {
        line.clear();
        if reader.by_ref().take(read_limit).read_line(&mut line).map_err(|e| e.to_string())? == 0
            || (response_limit.is_some() && !line.ends_with("\r\n"))
        {
            return Err("応答を読めません".into());
        }
        if line == "\r\n" {
            break;
        }
        if let Some((name, value)) = line.split_once(':') {
            if name.eq_ignore_ascii_case("content-length") {
                length = Some(value.trim().parse::<u64>().map_err(|_| "応答を読めません")?);
            } else if name.eq_ignore_ascii_case("transfer-encoding") {
                chunked = value.trim().eq_ignore_ascii_case("chunked");
            }
        }
    }
    let mut body = Vec::new();
    if chunked {
        // プロキシが分割した応答も、終端チャンクまで読めばよい。
        loop {
            line.clear();
            reader.by_ref().take(read_limit).read_line(&mut line).map_err(|e| e.to_string())?;
            if response_limit.is_some() && !line.ends_with("\r\n") {
                return Err("応答を読めません".into());
            }
            let size = line.trim_end().split(';').next().unwrap_or("");
            let size = u64::from_str_radix(size, 16).map_err(|_| "応答を読めません")?;
            if size == 0 {
                break;
            }
            if response_limit.is_some_and(|limit| size > limit - body.len() as u64) {
                return Err(RPC_RESPONSE_TOO_LARGE.into());
            }
            let bytes = reader.by_ref().take(size).read_to_end(&mut body)
                .map_err(|e| e.to_string())?;
            let mut ending = [0; 2];
            if bytes as u64 != size || reader.read_exact(&mut ending).is_err() || ending != *b"\r\n" {
                return Err("応答を読めません".into());
            }
        }
    } else if let Some(length) = length {
        if response_limit.is_some_and(|limit| length > limit) {
            return Err(RPC_RESPONSE_TOO_LARGE.into());
        }
        let bytes = reader.take(length).read_to_end(&mut body).map_err(|e| e.to_string())?;
        if bytes as u64 != length {
            return Err("応答を読めません".into());
        }
    } else {
        reader.take(read_limit).read_to_end(&mut body).map_err(|e| e.to_string())?;
        if response_limit.is_some_and(|limit| body.len() as u64 > limit) {
            return Err(RPC_RESPONSE_TOO_LARGE.into());
        }
    }
    Ok(serde_json::from_slice(&body).map_err(|e| e.to_string())?)
}
