use super::*;

pub(super) fn phone_device(home: Option<&Path>, token: &str, kind: DeviceKind) -> Option<String> {
    crate::phone::phone_auth::authenticate(home?, token, kind)
}

pub(super) fn phone_response<I, B: Backend + 'static>(
    shared: &Shared<I, B>,
    token: &str,
    bytes: &[u8],
    kind: DeviceKind,
    secure_web: bool,
) -> RpcResponse {
    let Ok(mut request) = serde_json::from_slice::<RpcRequest>(bytes) else {
        return crate::invalid_request();
    };
    let tagged = matches!(request.method.as_str(), "phone.list" | "phone.detail");
    // `known` names the body the page already has. Pages that do not send it always get a full body.
    let known = request.body.as_object_mut().filter(|_| tagged).and_then(|body| body.remove("known"));
    let mut response = phone_reply(shared, token, request, kind, secure_web);
    if let Some(body) = response.body.as_mut().filter(|_| tagged) {
        crate::phone::phone_rpc::tag_body(body, known.as_ref().and_then(serde_json::Value::as_str));
    }
    response
}

fn phone_reply<I, B: Backend + 'static>(
    shared: &Shared<I, B>,
    token: &str,
    request: RpcRequest,
    kind: DeviceKind,
    secure_web: bool,
) -> RpcResponse {
    let Some(home) = shared.phone_home.as_deref() else {
        return crate::fail(request.id, UNAUTHORIZED);
    };
    let Some(device_id) = phone_device(Some(home), token, kind) else {
        return crate::fail(request.id, UNAUTHORIZED);
    };
    let result = match request.method.as_str() {
        "phone.status" => Ok(crate::phone::phone_rpc::status(home)),
        "phone.webPushStatus" if secure_web => crate::phone::web_push::status(home, &device_id),
        "phone.webPush" if secure_web => crate::phone::web_push::register(home, &device_id, &request.body),
        "phone.webPushStatus" | "phone.webPush" => return crate::fail(request.id, UNAUTHORIZED),
        "phone.projectTask" => crate::phone::phone_rpc::project_task(
            home, request.body, shared.supervisor.as_ref(), shared.phone_sidebar.as_ref(),
        ),
        "phone.list" => {
            if let (DeviceKind::Web, Some(sidebar)) = (kind, &shared.phone_sidebar) {
                return match sidebar.snapshot() {
                    Some(snapshot) => {
                        let now = (shared.clock)().duration_since(SystemTime::UNIX_EPOCH).unwrap_or_default();
                        match hisyocode_core::threads::MetaStore::load(home) {
                            Ok(meta) => {
                                let opened: Vec<String> = request.body.get("open")
                                    .and_then(|open| serde_json::from_value(open.clone()).ok()).unwrap_or_default();
                                let mut body = snapshot.response(now.as_millis() as u64, &meta, &opened);
                                if let Some(project) = request.body.get("project") {
                                    match crate::phone::phone_rpc::project_board(
                                        home, &serde_json::json!({ "id": project }), Some(&snapshot), &[],
                                        shared.supervisor.as_ref(),
                                    ) {
                                        Ok(board) => body["projectBoard"] = board,
                                        Err(error) => body["projectBoardError"] = serde_json::json!(error),
                                    }
                                }
                                crate::json_ok(request.id, body)
                            }

                            Err(error) => {
                                hisyocode_core::dlog::err("phone.list", error);
                                crate::fail(request.id, error)
                            }
                        }
                    }
                    None => crate::fail(request.id, PHONE_LIST_LOADING),
                };
            }
            return phone_list(shared, home.to_owned(), device_id, request);
        }
        method if Phone::is_slow(method) => return phone_slow(shared, home.to_owned(), request, kind),
        _ => {
            let id = request.id.clone();
            let home = home.to_owned();
            // Reading a long conversation here keeps sends and other devices from waiting behind it.
            let page = (kind == DeviceKind::Web && request.method == "phone.detail")
                .then(|| shared.phone_sidebar.as_ref()?.snapshot()).flatten()
                .and_then(|sidebar| crate::phone::phone_rpc::read_page(&sidebar, &request.body));
            let budget = if write_method(&request.method) { PHONE_WRITE_WAIT } else { PHONE_READ_WAIT };
            let deadline = Instant::now() + budget;
            let (reply, result) = mpsc::channel();
            let job: Job<B> = Box::new(move |loopback, phone| {
                if Instant::now() < deadline {
                    let _timer = hisyocode_core::dlog::slow_op("phone.rpc", &request.method);
                    phone.page = page;
                    let _ = reply.send(phone.call_for_device(loopback, &home, &device_id, request, kind));
                    phone.page = None;
                }
            });
            return match shared.rpc.try_send(job) {
                Ok(()) => match result.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
                    Ok(reply) => reply,
                    Err(mpsc::RecvTimeoutError::Timeout) => crate::fail(id, "PC が応答しませんでした"),
                    Err(mpsc::RecvTimeoutError::Disconnected) if Instant::now() >= deadline => crate::fail(id, BACKEND_BUSY),
                    Err(mpsc::RecvTimeoutError::Disconnected) => crate::fail(id, BACKEND_UNAVAILABLE),
                },
                Err(mpsc::TrySendError::Full(_)) => crate::fail(id, BACKEND_BUSY),
                Err(mpsc::TrySendError::Disconnected(_)) => crate::fail(id, BACKEND_UNAVAILABLE),
            };
        }
    };
    match result {
        Ok(value) => crate::json_ok(request.id, value),
        Err(error) => crate::fail(request.id, error),
    }
}

enum SlowPhoneOperation {
    Archive(crate::phone::phone_rpc::ArchiveInspection),
    Workspace(hisyocode_core::terminal::ProjectDirectory),
}

/// 場所の確認だけ作業スレッドで行い、gh・push・コミットは接続のスレッドで待つ。
pub(super) fn phone_slow<I, B: Backend + 'static>(
    shared: &Shared<I, B>, home: PathBuf, request: RpcRequest, kind: DeviceKind,
) -> RpcResponse {
    let RpcRequest { id, method, body } = request;
    let deadline = Instant::now() + PHONE_READ_WAIT;
    let (reply, result) = mpsc::channel();
    let job_body = body.clone();
    let archive = method == "phone.archiveStatus";
    let job: Job<B> = Box::new(move |loopback, phone| {
        if Instant::now() < deadline {
            let operation = if archive {
                phone.prepare_archive(loopback, &home, job_body, kind).map(SlowPhoneOperation::Archive)
            } else {
                phone.locate_workspace(loopback, &home, &job_body, kind).map(SlowPhoneOperation::Workspace)
            };
            let _ = reply.send(operation);
        }
    });
    match shared.rpc.try_send(job) {
        Ok(()) => {}
        Err(mpsc::TrySendError::Full(_)) => return crate::fail(id, BACKEND_BUSY),
        Err(mpsc::TrySendError::Disconnected(_)) => return crate::fail(id, BACKEND_UNAVAILABLE),
    }
    let project = match result.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
        Ok(project) => project,
        Err(mpsc::RecvTimeoutError::Timeout) => return crate::fail(id, "PC が応答しませんでした"),
        Err(mpsc::RecvTimeoutError::Disconnected) => return crate::fail(id, BACKEND_BUSY),
    };
    match project.and_then(|operation| match operation {
        SlowPhoneOperation::Archive(inspection) => Ok(inspection.inspect()),
        SlowPhoneOperation::Workspace(project) => crate::phone::phone_rpc::run_slow(&project, &method, body),
    }) {
        Ok(value) => crate::json_ok(id, value),
        Err(error) => crate::fail(id, error),
    }
}

pub(super) fn phone_list<I, B: Backend + 'static>(
    shared: &Shared<I, B>, home: PathBuf, device_id: String, request: RpcRequest,
) -> RpcResponse {
    let (cache, ready) = &*shared.phone_list;
    let mut list = lock(cache);
    let id = request.id.clone();
    if !list.refreshing {
        let shared_cache = Arc::clone(&shared.phone_list);
        let job: Job<B> = Box::new(move |loopback, phone| {
            let started = Instant::now();
            let response = phone.call(loopback, &home, &device_id, request);
            let elapsed = started.elapsed().as_millis().to_string();
            let (cache, ready) = &*shared_cache;
            if let Some(error) = &response.error {
                hisyocode_core::dlog::err("phone.list", error);
            } else if started.elapsed() >= PHONE_LIST_WAIT {
                let count = response.body.as_ref().and_then(serde_json::Value::as_array).map_or(0, Vec::len);
                hisyocode_core::dlog::kv("phone.list", &[("projects", &count.to_string()), ("elapsed_ms", &elapsed)]);
            }
            let mut list = lock(cache);
            if response.error.is_none() || list.response.as_ref().is_none_or(|cached| cached.body.is_none()) {
                list.response = Some(Arc::new(response));
            }
            list.refreshing = false;
            ready.notify_all();
        });
        match shared.rpc.try_send(job) {
            Ok(()) => list.refreshing = true,
            Err(mpsc::TrySendError::Full(_)) => {}
            Err(mpsc::TrySendError::Disconnected(_)) => return crate::fail(id, BACKEND_UNAVAILABLE),
        }
    }
    let (list, _) = ready.wait_timeout_while(list, PHONE_LIST_WAIT, |list| list.refreshing)
        .unwrap_or_else(|poison| poison.into_inner());
    let response = list.response.clone();
    drop(list);
    match response {
        Some(response) => RpcResponse { id, body: response.body.clone(), error: response.error.clone() },
        None => crate::fail(id, PHONE_LIST_LOADING),
    }
}

pub(super) enum PairAction<'a> {
    Phone(&'a Path, String, Option<PhoneInvite>),
    Move(&'a Path, String),
    Link(String),
    Access(Ticket),
}

pub(super) fn claim_phone<I: Issuer>(
    pairing: &mut Pairing<I>,
    slot: &PhoneInviteSlot,
    code: &PairingCode,
    now: SystemTime,
) -> Result<Option<PhoneInvite>, StatusCode> {
    let slot = lock(slot);
    if let Some(invite) = slot.as_ref().filter(|invite| &invite.code == code) {
        let mut status = lock(&invite.status);
        if *status != InviteStatus::Open || invite.expired(Instant::now()) {
            return Err(StatusCode::UNAUTHORIZED);
        }
        *status = InviteStatus::Enrolling;
        Ok(Some(invite.clone()))
    } else {
        pairing.claim_for_phone(code, now).map(|()| None).map_err(|_| StatusCode::UNAUTHORIZED)
    }
}
