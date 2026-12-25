use super::*;

pub(super) fn handle_terminal<I, B>(mut stream: TcpStream, shared: &Shared<I, B>, request: HttpRequest, stop: &AtomicBool) {
    let Some(link_id) = linked_id(shared, &request) else {
        let _ = http::write_response(&mut stream, 401, UNAUTHORIZED, JSON, br#"{"error":"unauthorized"}"#);
        return;
    };
    let socket = accept_hdr(ReplayStream::new(request.raw, stream), |_: &Request, response| Ok(response));
    if let Ok(socket) = socket {
        let _span = hisyocode_core::dlog::slow("project_terminal.stream");
        let result = crate::terminal_tunnel::serve(socket, |stream| crate::port_tunnel::prepare_tcp(&stream.inner),
            || !stop.load(Ordering::Relaxed), || linked_id_active(shared, &link_id));
        if let Err(error) = result {
            hisyocode_core::dlog::err("project_terminal.stream", &error);
        }
    }
}

pub(super) fn handle_dev_port<I, B: Backend>(
    mut stream: TcpStream, shared: &Shared<I, B>, request: HttpRequest, stop: &AtomicBool,
) {
    use crate::port_tunnel;
    use hisyocode_core::{agent::ThreadId, terminal::ProjectDirectory};

    if linked_id(shared, &request).is_none() {
        let _ = http::write_response(&mut stream, 401, UNAUTHORIZED, JSON, br#"{"error":"unauthorized"}"#);
        return;
    }
    let args = if linked_signature(&request).is_some() {
        request.query.as_deref().and_then(port_tunnel::parse_target)
    } else {
        request.header(port_tunnel::THREAD_HEADER).zip(request.header(port_tunnel::PORT_HEADER))
            .filter(|_| !request.has_query)
            .and_then(|(thread, port)| Some((thread.to_owned(), port.parse::<u16>().ok()?)))
    };
    let Some((thread, port)) = args.filter(|(_, port)| *port != 0) else {
        let _ = http::write_response(&mut stream, 400, BAD_REQUEST, JSON, br#"{"error":"bad request"}"#);
        return;
    };
    let meta = shared.supervisor.as_ref()
        .and_then(|sup| sup.start_meta(&ThreadId(thread.clone())));
    let dial = || {
        let (_, params, _) = meta.ok_or("スレッドが見つかりません")?;
        let project = ProjectDirectory::new(&params.cwd, params.location)?;
        let ip = crate::rpc::agent_rpc::project_listeners(&project)?.remove(&port)
            .ok_or("ポートが見つかりません")?;
        port_tunnel::connect_target(&project.location, SocketAddr::new(ip, port))
            .map_err(|error| error.to_string())
    };
    let target = match dial() {
        Ok(target) => target,
        Err(error) => {
            hisyocode_core::dlog::err("dev_port.connect", &format!("thread={thread} port={port} {error}"));
            let _ = http::write_response(&mut stream, 404, "not found", JSON, br#"{"error":"port unavailable"}"#);
            return;
        }
    };
    let _span = hisyocode_core::dlog::slow("dev_port.forward");
    let socket = accept_hdr(ReplayStream::new(request.raw, stream), |_: &Request, response| Ok(response));
    if let Ok(socket) = socket {
        let result = port_tunnel::prepare_tcp(&socket.get_ref().inner)
            .and_then(|()| port_tunnel::forward(socket, target, || !stop.load(Ordering::Relaxed)));
        if let Err(error) = result {
            hisyocode_core::dlog::err("dev_port.forward", &format!("thread={thread} port={port} {error}"));
        }
    }
}

pub(super) struct ReplayStream {
    pub(super) prefix: std::io::Cursor<Vec<u8>>,
    pub(super) inner: TcpStream,
}

impl ReplayStream {
    pub(super) fn new(prefix: Vec<u8>, inner: TcpStream) -> Self {
        Self {
            prefix: std::io::Cursor::new(prefix),
            inner,
        }
    }
}

impl Read for ReplayStream {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        match self.prefix.read(buf) {
            Ok(0) => self.inner.read(buf),
            other => other,
        }
    }
}

impl Write for ReplayStream {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.inner.write(buf)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}
