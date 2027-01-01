use super::*;

#[derive(Clone)]
pub struct RemoteAgent {
    pub(super) origin: String,
    pub(super) token: String,
    pub(super) tunnel: Option<Arc<SshTunnel>>,
    pub(super) pinned: Option<SocketAddr>,
    pub(super) route: Option<Route>,
}

impl PartialEq for RemoteAgent {
    fn eq(&self, other: &Self) -> bool {
        self.origin == other.origin && self.token == other.token
    }
}

impl Eq for RemoteAgent {}

pub(super) fn supervisor_call_waits_until_closed(call: &hisyocode_core::agent::supervisor_rpc::SupervisorCall) -> bool {
    use hisyocode_core::agent::{QueuedTurnAction, supervisor_rpc::SupervisorCall};
    matches!(call,
        SupervisorCall::Steer { .. }
            | SupervisorCall::SteerPrompt { .. }
            | SupervisorCall::Send { .. }
            | SupervisorCall::SendPrompt { .. }
            | SupervisorCall::SendPromptResumingDelegated { .. }
            | SupervisorCall::ActOnQueuedTurn { action: QueuedTurnAction::SendWhileBusy, .. }
            // The catalog has its own worker. Retrying a slow WSL scan leaves the
            // previous scan running on the desktop server.
            | SupervisorCall::Snapshot { probe_providers: true }
    )
}

#[derive(Debug)]
pub(crate) enum RemoteStartError {
    Rejected(String),
    Uncertain(String),
}

impl From<String> for RemoteStartError {
    fn from(error: String) -> Self {
        Self::Uncertain(error)
    }
}

impl RemoteStartError {
    pub(super) fn serialize(value: impl serde::Serialize) -> Result<Value, Self> {
        serde_json::to_value(value).map_err(|error| Self::Rejected(error.to_string()))
    }

    pub(crate) fn into_delegation_error(self) -> hisyocode_core::agent::delegate::DelegateError {
        use hisyocode_core::agent::delegate::DelegateError;
        match self {
            Self::Rejected(error) => DelegateError::Message(error),
            Self::Uncertain(error) => DelegateError::Uncertain(format!("子スレッドの起動を確認できませんでした（{error}）")),
        }
    }

    pub(super) fn into_message(self) -> String {
        match self {
            Self::Rejected(error) | Self::Uncertain(error) => error,
        }
    }
}

impl RemoteAgent {
    pub fn new(origin: impl Into<String>, token: impl Into<String>) -> Self {
        Self {
            origin: origin.into(),
            token: token.into(),
            tunnel: None,
            pinned: None,
            route: None,
        }
    }

    fn open_route(route: &Route) -> Result<Self, String> {
        let (mut agent, effective) = match route {
            Route::Url { origin, .. } => (Self::new(origin, ""), route.clone()),
            Route::Ssh { alias, server_port, .. } => {
                let effective = hisyocode_core::remote::ssh_config::resolve(alias)
                    .map_or_else(|| route.clone(), |host| Route::ssh(&host, *server_port));
                let (origin, tunnel) = SshTunnel::open(alias, *server_port)?;
                let mut agent = Self::new(origin, "");
                agent.tunnel = Some(tunnel);
                (agent, effective)
            }
        };
        agent.route = Some(effective);
        Ok(agent)
    }

    pub(super) fn connect(&self, timeout: Duration) -> Result<(&str, Box<dyn ReadWrite>), String> {
        if let Some(tunnel) = &self.tunnel {
            tunnel.check_alive()?;
        }
        let connection = connect(&self.origin, timeout, self.pinned)?;
        if let Some(tunnel) = &self.tunnel {
            // A successful connect can race the child's exit and a reused port.
            let _pid = tunnel.check_alive()?;
            #[cfg(windows)]
            if !hisyocode_core::sys::tcp_peer_owned_by(connection.1.tcp(), _pid).unwrap_or(false) {
                return Err(SSH_OPEN_ERROR.into());
            }
        }
        Ok(connection)
    }

    pub(super) fn for_route(route: &Route, token: &str, verify: bool) -> Result<Self, String> {
        let mut agent = Self::open_route(route)?;
        if verify || agent.uses_signed_auth() {
            agent.pinned = Some(agent.verify_identity(token)?);
        }
        agent.token = token.into();
        Ok(agent)
    }

    fn uses_signed_auth(&self) -> bool {
        self.pinned.is_some() || self.tunnel.is_some()
            || matches!(self.route, Some(Route::Url { kind: hisyocode_core::text::links::UrlRouteKind::Relay, .. }))
    }

    pub(crate) fn route(&self) -> Option<&Route> {
        self.route.as_ref()
    }

    pub(crate) fn verify_route(route: &Route, token: &str) -> Result<(), String> {
        Self::open_route(route)?.verify_identity(token).map(|_| ())
    }

    pub(crate) fn matches_route_identity(route: &Route, token: &str) -> Result<bool, String> {
        let agent = Self::open_route(route)?;
        agent.probe_identity(token).map(|addr| addr.is_some())
    }

    fn verify_identity(&self, token: &str) -> Result<SocketAddr, String> {
        const MISMATCH: &str = "同じ PC への経路か確認できませんでした";
        match self.probe_identity(token) {
            Ok(Some(addr)) => Ok(addr),
            Ok(None) | Err(_) => Err(MISMATCH.into()),
        }
    }

    fn probe_identity(&self, token: &str) -> Result<Option<SocketAddr>, String> {
        use hisyocode_server::link_identity::{Challenge, Proof, PATH};
        let challenge = Challenge::new(token)?;
        let body = serde_json::to_vec(&challenge).map_err(|error| error.to_string())?;
        let (authority, mut stream) = self.connect(IO_TIMEOUT)?;
        write!(stream, "POST {PATH} HTTP/1.1\r\nHost: {authority}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len())
            .and_then(|_| stream.write_all(&body)).map_err(|error| error.to_string())?;
        let value = match read_response(stream.as_mut(), Some(4096)) {
            Ok(value) => value,
            Err(HttpResponseError::Status(401 | 403 | 404)) => return Ok(None),
            Err(error) => return Err(error.message("接続先と確認できませんでした")),
        };
        let Ok(proof) = serde_json::from_value::<Proof>(value) else {
            return Ok(None);
        };
        if !challenge.verifies(token, &proof) {
            return Ok(None);
        }
        stream.tcp().peer_addr().map(Some).map_err(|error| error.to_string())
    }

    pub(crate) fn pair_route(route: &Route, code: &str, local_name: &str) -> Result<(String, String), String> {
        let mut agent = Self::open_route(route)?;
        agent.token = agent.pair_on_route(code, local_name)?;
        let (name, _) = agent.host_and_locations()?;
        Ok((name, agent.token))
    }

    pub(crate) fn start_for_transfer(&self, provider: &ProviderId, params: StartParams) -> Result<ThreadId, RemoteStartError> {
        self.start_with_timeout("agent.start", provider, params, Duration::from_secs(60), Some(MAX_RPC_RESPONSE))
    }

    pub(crate) fn start_remote_child(&self, provider: &ProviderId, params: StartParams) -> Result<ThreadId, RemoteStartError> {
        self.start_with_timeout("agent.startRemoteChild", provider, params, Duration::from_secs(60), Some(MAX_RPC_RESPONSE))
    }

    pub(crate) fn delegate_child(
        &self,
        req: hisyocode_core::agent::delegate::DelegateRequest,
    ) -> Result<hisyocode_core::agent::delegate::Delegated, RemoteStartError> {
        #[derive(serde::Deserialize)]
        struct Output {
            #[serde(rename = "threadId")]
            pub(super) child: ThreadId,
            pub(super) cwd: std::path::PathBuf,
            pub(super) branch: Option<String>,
        }
        let output: Output = self.rpc_with_timeout(
            "agent.delegate",
            json!({
                "parentThreadId": req.parent,
                "provider": req.provider,
                "task": req.task,
                "model": req.model,
                "location": req.location,
                "cwd": RemoteStartError::serialize(&req.cwd)?,
                "worktree": req.worktree.is_some(),
                "branch": req.worktree.and_then(|choice| choice.branch),
            }),
            Duration::from_secs(240),
            Some(MAX_RPC_RESPONSE),
        )?;
        Ok(hisyocode_core::agent::delegate::Delegated {
            child: output.child,
            cwd: output.cwd,
            branch: output.branch,
        })
    }

    pub(crate) fn resume_thread(&self, thread: &ThreadId) -> Result<ThreadId, String> {
        #[derive(serde::Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Resumed { pub(super) thread_id: ThreadId }
        let result: Resumed = self.call_with_timeout("agent.resumeThread", json!({"threadId": thread}), Duration::from_secs(60))?;
        Ok(result.thread_id)
    }

    pub(super) fn start_with_timeout(
        &self, method: &str, provider: &ProviderId, params: StartParams, timeout: Duration,
        response_limit: Option<u64>,
    ) -> Result<ThreadId, RemoteStartError> {
        #[derive(serde::Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Started {
            pub(super) thread_id: ThreadId,
        }
        let mut args = json!({
            "provider": provider.0,
            "cwd": RemoteStartError::serialize(&params.cwd)?,
            "additionalFolders": RemoteStartError::serialize(&params.additional_folders)?,
            "accountProfile": params.account_profile,
            "model": params.model,
            "permissionMode": params.permission_mode,
            "initialPrompt": params.initial_prompt,
            "resumeNativeId": params.resume_native_id,
            "forkFromNativeId": params.fork_from_native_id,
            "effort": params.effort,
            "location": params.location,
        });
        if provider.as_str() == "claude" && params.account_profile.is_none()
            && params.resume_native_id.is_none() && params.fork_from_native_id.is_none() {
            args.as_object_mut().unwrap().remove("accountProfile");
        }
        if let Some(speed) = params.service_tier.filter(|_| provider.as_str() == "codex") {
            args["serviceTier"] = json!(speed);
        }
        if let Some(project) = &params.project {
            args["project"] = json!(project);
        }
        let started: Started = self.rpc_with_timeout(method, args, timeout, response_limit)?;
        Ok(started.thread_id)
    }

    pub(crate) fn stop_delegated_child(&self, thread: &ThreadId) -> Result<bool, String> {
        let stop = self.rpc::<Value>("agent.stop", json!({"threadId":thread.0}), IO_TIMEOUT, None, RemoteStartError::Uncertain);
        match stop {
            Ok(_) => Ok(true),
            Err(RemoteStartError::Uncertain(error)) => {
                hisyocode_core::dlog::kv("delegate.stop_child.transport", &[("child", &thread.0), ("error", &error)]);
                Ok(false)
            }
            Err(RemoteStartError::Rejected(error)) => match self.list() {
                Err(_) => Ok(false),
                Ok(threads) if threads.iter().all(|info| &info.thread_id != thread || info.status.is_exited()) => Ok(true),
                Ok(_) => Err(error),
            },
        }
    }

    pub(crate) fn first_reply(&self, thread: &ThreadId) -> Result<Option<hisyocode_core::agent::delegate::FirstReplyResult>, String> {
        self.call("agent.firstReply", json!({"threadId":thread.0}))
    }

    pub(crate) fn send_delegate_reply(&self, thread: &ThreadId, text: &str) -> Result<(), RemoteStartError> {
        self.rpc_with_timeout::<Value>("agent.send", json!({"threadId": thread, "text": text}), IO_TIMEOUT, None).map(drop)
    }

    pub fn events_batch(
        &self,
        cursors: &[AgentEventCursor],
    ) -> Result<HashMap<ThreadId, AgentEventsResult>, String> {
        self.call("agent.eventsBatch", json!({"threads": cursors}))
    }

    pub(crate) fn session_mcp(&self, thread: &ThreadId) -> Result<Vec<hisyocode_core::mcp_selection::SessionServer>, String> {
        self.call("agent.sessionMcp", json!({"threadId": thread}))
    }

    pub(crate) fn session_hooks(&self, thread: &ThreadId) -> Result<SessionHooks, String> {
        self.call("agent.sessionHooks", json!({"threadId": thread}))
    }

    pub(crate) fn folders(&self, location: &Location, path: Option<&str>) -> Result<Option<FolderListing>, String> {
        self.call("agent.folders", json!({"location": location, "path": path}))
    }

    pub(crate) fn project_files(
        &self, thread: &ThreadId, directories: &[String], search: bool, show_hidden: bool,
    ) -> Result<ProjectFileListing, String> {
        self.call("agent.projectFiles", json!({"threadId": thread, "directories": directories, "search": search, "showHidden": show_hidden}))
    }

    pub(crate) fn project_file(&self, thread: &ThreadId, path: &str) -> Result<ProjectFile, String> {
        self.call("agent.projectFile", json!({"threadId": thread, "path": path}))
    }

    pub(crate) fn project_git(
        &self, project: &RemoteDirectory, diff: bool, patches: &[PatchRequest],
    ) -> Result<Option<Refresh>, String> {
        self.call("agent.projectGit", json!({"project": project, "op": "refresh", "diff": diff, "patches": patches}))
    }

    pub(crate) fn changes_summary(&self, project: &RemoteDirectory) -> Result<Option<WorkingTreeSummary>, String> {
        self.rpc_with_timeout(
            "agent.projectGit", json!({"project": project, "op": "changesSummary"}),
            Duration::from_secs(20), Some(MAX_RPC_RESPONSE),
        ).map_err(RemoteStartError::into_message)
    }

    pub(crate) fn same_working_tree(&self, project: &RemoteDirectory, other: &RemoteDirectory) -> Result<bool, String> {
        self.call("agent.projectGit", json!({"project": project, "op": "sameWorkingTree", "other": other}))
    }

    pub(crate) fn capture_changes(&self, project: &RemoteDirectory) -> Result<Option<WorkingTreeChanges>, String> {
        self.rpc_with_timeout(
            "agent.projectGit", json!({"project": project, "op": "captureChanges"}),
            Duration::from_secs(45), Some(MAX_RPC_RESPONSE),
        ).map_err(RemoteStartError::into_message)
    }

    pub(crate) fn apply_changes(
        &self, project: &RemoteDirectory, changes: &WorkingTreeChanges, resolve_subdir: Option<&str>,
    ) -> Result<ApplyChangesReport, RemoteStartError> {
        changes.check_json_size().map_err(RemoteStartError::Rejected)?;
        self.rpc_with_timeout(
            "agent.projectGit", json!({"project": RemoteStartError::serialize(project)?, "op": "applyChanges", "changes": changes, "resolveSubdir": resolve_subdir}),
            Duration::from_secs(45), Some(MAX_RPC_RESPONSE),
        )
    }

    pub(crate) fn create_worktree(
        &self, project: &RemoteDirectory, title: &str, branch: Option<&str>, base: Option<&str>,
    ) -> Result<CreatedWorktree, RemoteStartError> {
        self.rpc_with_timeout(
            "agent.projectGit", json!({"project": RemoteStartError::serialize(project)?, "op": "createWorktree", "title": title, "branch": branch, "base": base}),
            Duration::from_secs(180), Some(MAX_RPC_RESPONSE),
        )
    }

    pub(crate) fn cleanup_worktree(&self, project: &RemoteDirectory, path: &Path, delete_branch: Option<&str>) -> Result<(), String> {
        self.rpc_with_timeout(
            "agent.projectGit", json!({"project": project, "op": "cleanupWorktree", "path": path, "deleteBranch": delete_branch}),
            Duration::from_secs(45), Some(MAX_RPC_RESPONSE),
        ).map_err(RemoteStartError::into_message)
    }

    pub(crate) fn project_patch(&self, project: &RemoteDirectory, path: &std::path::Path) -> Result<UntrackedPatch, String> {
        self.call("agent.projectGit", json!({"project": project, "op": "patch", "path": path}))
    }

    pub(crate) fn switch_branch(&self, project: &RemoteDirectory, name: &str, create: bool) -> Result<(), String> {
        self.call("agent.projectGit", json!({"project": project, "op": "switch", "name": name, "create": create}))
    }

    pub(crate) fn open_terminal(&self, project: &RemoteDirectory) -> Result<(Box<dyn ShellIo + Send>, String), String> {
        let (authority, stream) = self.connect(IO_TIMEOUT)?;
        let (shell, title) = RemoteShell::connect(stream, authority, &self.token, project, self.uses_signed_auth())?;
        port_tunnel::prepare_tcp(shell.stream().tcp()).map_err(|error| error.to_string())?;
        Ok((Box::new(shell), title))
    }

    pub(crate) fn session_prompts(&self, thread: &ThreadId) -> Result<hisyocode_core::session::session_prompts::Prompts, String> {
        self.call("agent.sessionPrompts", json!({"threadId": thread}))
    }

    pub(crate) fn agy_worker(&self, thread: &ThreadId) -> std::io::Result<Option<Arc<hisyocode_core::subagents::agy::WorkerState>>> {
        let result: WorkerResult = self.call("agent.agyWorker", json!({"threadId": thread}))
            .map_err(std::io::Error::other)?;
        result.map_err(std::io::Error::other)
    }

    pub(super) fn forward_port(&self, browser: TcpStream, thread: &ThreadId, port: u16, stop: &AtomicBool) -> Result<(), String> {
        let (authority, stream) = self.connect(IO_TIMEOUT)?;
        let socket = port_tunnel::connect_client(stream, authority, &self.token, &thread.0, port, self.uses_signed_auth())?;
        port_tunnel::prepare_tcp(socket.get_ref().tcp()).map_err(|error| error.to_string())?;
        port_tunnel::prepare_tcp(&browser).map_err(|error| error.to_string())?;
        port_tunnel::forward(socket, browser, || !stop.load(Ordering::Relaxed))
            .map_err(|error| error.to_string())
    }

    pub(super) fn call<T: DeserializeOwned>(&self, method: &str, args: Value) -> Result<T, String> {
        self.call_with_timeout(method, args, IO_TIMEOUT)
    }

    fn call_with_timeout<T: DeserializeOwned>(
        &self,
        method: &str,
        args: Value,
        timeout: Duration,
    ) -> Result<T, String> {
        self.rpc_with_timeout(method, args, timeout, None).map_err(RemoteStartError::into_message)
    }

    pub(super) fn rpc_with_timeout<T: DeserializeOwned>(
        &self,
        method: &str,
        args: Value,
        timeout: Duration,
        response_limit: Option<u64>,
    ) -> Result<T, RemoteStartError> {
        self.rpc(method, args, timeout, response_limit, RemoteStartError::Rejected)
    }

    pub(super) fn rpc<T: DeserializeOwned>(
        &self,
        method: &str,
        args: Value,
        timeout: Duration,
        response_limit: Option<u64>,
        connect_error: impl FnOnce(String) -> RemoteStartError,
    ) -> Result<T, RemoteStartError> {
        self.rpc_with_response_wait(method, args, timeout, response_limit, false, connect_error)
    }

    fn rpc_with_response_wait<T: DeserializeOwned>(
        &self,
        method: &str,
        args: Value,
        timeout: Duration,
        response_limit: Option<u64>,
        wait_until_closed: bool,
        connect_error: impl FnOnce(String) -> RemoteStartError,
    ) -> Result<T, RemoteStartError> {
        let body = serde_json::to_vec(&hisyocode_server::RpcRequest { id: "1".into(), method: method.into(), body: args })
            .map_err(|error| RemoteStartError::Rejected(error.to_string()))?;
        let authorization = if self.uses_signed_auth() {
            hisyocode_server::link_identity::authorization(&self.token, "POST", "/rpc", &body)
                .map_err(RemoteStartError::Rejected)?
        } else {
            format!("Bearer {}", self.token)
        };
        let (authority, mut stream) = self.connect(timeout).map_err(connect_error)?;
        write!(stream, "POST /rpc HTTP/1.1\r\nHost: {authority}\r\nAuthorization: {authorization}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len())
            .and_then(|_| stream.write_all(&body)).map_err(|e| e.to_string())?;
        if wait_until_closed {
            stream.tcp().set_read_timeout(None).map_err(|error| error.to_string())?;
        }
        let payload = read_response(stream.as_mut(), response_limit).map_err(|error| {
            let rejected = matches!(error, HttpResponseError::Status(401 | 403));
            let message = error.message("接続先が要求を受け付けません");
            if rejected { RemoteStartError::Rejected(message) } else { RemoteStartError::Uncertain(message) }
        })?;
        let response: hisyocode_server::RpcResponse = serde_json::from_value(payload).map_err(|e| e.to_string())?;
        if response.id != "1" {
            return Err(RemoteStartError::Uncertain("応答を要求と照合できませんでした".into()));
        }
        if let Some(error) = response.error {
            return Err(RemoteStartError::Rejected(if error == "invalid request" { "要求が無効".into() } else { error }));
        }
        Ok(serde_json::from_value(response.body.unwrap_or(Value::Null)).map_err(|e| e.to_string())?)
    }

    pub(super) fn supervisor_call(
        &self, call: hisyocode_core::agent::supervisor_rpc::SupervisorCall, timeout: Duration,
    ) -> Result<Value, hisyocode_core::agent::AgentError> {
        use hisyocode_core::agent::AgentError;
        let wait_until_closed = supervisor_call_waits_until_closed(&call);
        let body = RemoteStartError::serialize(call).map_err(|error| AgentError::Rejected {
            message: error.into_message(),
        })?;
        let mut connect_failed = false;
        self.rpc_with_response_wait(hisyocode_core::agent::supervisor_rpc::METHOD, body, timeout, None, wait_until_closed, |error| {
            connect_failed = true;
            RemoteStartError::Rejected(error)
        }).map_err(|error| match error {
            RemoteStartError::Rejected(message) if connect_failed => AgentError::SupervisorUnavailable { message },
            RemoteStartError::Rejected(message) => AgentError::Rejected { message },
            RemoteStartError::Uncertain(message) => AgentError::SupervisorOutcomeUnknown { message },
        })
    }

    pub(super) fn desktop_background(home: &std::path::Path) -> Result<hisyocode_core::text::links::BackgroundEndpoint, String> {
        use hisyocode_core::{text::links, remote::resident};
        let mut endpoint = links::background_endpoint_at(home)?;
        if endpoint.is_none() {
            static STARTING: std::sync::Mutex<()> = std::sync::Mutex::new(());
            // Multiple windows can reach the same cold server together.
            let _starting = STARTING.lock().unwrap_or_else(|error| error.into_inner());
            endpoint = links::background_endpoint_at(home)?;
            if endpoint.is_none() {
                let program = crate::settings::find_server_bin().ok_or("hisyocode-server が見つかりません")?;
                resident::install_desktop(home, &program)?;
                let deadline = std::time::Instant::now() + Duration::from_secs(5);
                while endpoint.is_none() && std::time::Instant::now() < deadline {
                    endpoint = links::background_endpoint_at(home)?;
                    if endpoint.is_none() {
                        std::thread::sleep(Duration::from_millis(50));
                    }
                }
            }
        }
        endpoint.ok_or_else(|| "バックグラウンドサーバーに接続できませんでした".into())
    }

    pub(crate) fn mcp_call(id: &str, scope: hisyocode_server::mcp::mcp_auth::Scope, tool: &str, args: Value, from_thread: bool) -> Result<Value, String> {
        let remote = hisyocode_core::text::links::remotes()?.into_iter().find(|remote| remote.id == id)
            .ok_or("つないだ PC が見つかりません")?;
        // Choose a reachable route with a read-only probe before sending the tool call.
        let mut error = String::new();
        for route in remote.routes() {
            match Self::for_route(&route, &remote.token, !remote.routes.is_empty()).and_then(|agent| {
                agent.host_and_locations().map(|_| agent)
            }) {
                Ok(agent) => return agent.call_with_timeout("mcp.call", json!({"scope":scope,"tool":tool,"arguments":args,"from_thread":from_thread}), Duration::from_secs(45)),
                Err(reason) => error = reason,
            }
        }
        Err(error)
    }

    /// つないだ PC の hisyocode のバージョンと、アプリ内で更新できるか。
    pub(crate) fn app_version(&self) -> Result<(String, bool, Option<String>), String> {
        let value: Value = self.call("app.version", json!({}))?;
        let version = value.get("version").and_then(Value::as_str).map(str::to_owned).ok_or("バージョンが届きません")?;
        let error = value.get("updateError").and_then(Value::as_str).map(str::to_owned);
        Ok((version, value.get("updatable").and_then(Value::as_bool).unwrap_or(false), error))
    }

    /// つないだ PC の更新を始める。更新があれば新しいバージョンを返す。
    pub(crate) fn app_update(&self) -> Result<Option<String>, String> {
        let value: Value = self.call_with_timeout("app.update", json!({}), Duration::from_secs(60))?;
        Ok(value.get("version").and_then(Value::as_str).map(str::to_owned))
    }

    pub fn host_and_locations(&self) -> Result<(String, Vec<Location>), String> {
        let value: Value = self.call("agent.locations", json!({}))?;
        let host = value
            .get("computerName")
            .and_then(Value::as_str)
            .unwrap_or(self.origin.as_str())
            .to_string();
        let locations =
            serde_json::from_value(value.get("locations").cloned().unwrap_or_else(|| json!([])))
                .map_err(|e| e.to_string())?;
        Ok((host, locations))
    }
    pub fn pair(origin: &str, code: &str, name: &str) -> Result<String, String> {
        Self::new(origin, "").pair_on_route(code, name)
    }

    fn pair_on_route(&self, code: &str, name: &str) -> Result<String, String> {
        if code.contains(['\r', '\n']) || name.contains(['\r', '\n']) {
            return Err("接続用の URL を確認".into());
        }
        let (authority, mut stream) = self.connect(IO_TIMEOUT)?;
        write!(stream, "GET /pair HTTP/1.1\r\nHost: {authority}\r\nX-Hisyocode-Pairing-Code: {code}\r\nX-Hisyocode-Token-Scope: link\r\nX-Hisyocode-Link-Name: {name}\r\nConnection: close\r\n\r\n").map_err(|e| e.to_string())?;
        let value = read_response(stream.as_mut(), None)
            .map_err(|error| error.message("リンクを発行できません（コードを確認）"))?;
        value
            .get("ticket")
            .and_then(Value::as_str)
            .map(str::to_string)
            .ok_or("リンクを発行できません".into())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum LspInstallAction {
    Install,
    Update,
    Remove,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize)]
pub(crate) struct LspLocationsResult {
    pub(crate) locations: Vec<hisyocode_core::lsp::LspLocation>,
    pub(crate) fallback: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize)]
pub(crate) struct LspStatusResult {
    pub(crate) servers: Vec<hisyocode_core::lsp::ServerStatusSnapshot>,
    pub(crate) detected: Vec<hisyocode_core::lsp::ServerDetection>,
}

impl RemoteAgent {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn lsp_definition(
        &self,
        cwd: &Path,
        location: &Location,
        thread_id: Option<&str>,
        path: &str,
        line: u32,
        character: u32,
        symbol: Option<&str>,
        language_id: Option<&str>,
    ) -> Result<LspLocationsResult, String> {
        let mut body = json!({
            "cwd": cwd,
            "location": location,
            "path": path,
            "line": line,
            "character": character,
            "symbol": symbol,
            "languageId": language_id,
        });
        if let Some(tid) = thread_id {
            body["threadId"] = json!(tid);
        }
        self.call_with_timeout("lsp.definition", body, Duration::from_secs(30))
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn lsp_references(
        &self,
        cwd: &Path,
        location: &Location,
        thread_id: Option<&str>,
        path: &str,
        line: u32,
        character: u32,
        include_declaration: bool,
        symbol: Option<&str>,
    ) -> Result<LspLocationsResult, String> {
        let mut body = json!({
            "cwd": cwd,
            "location": location,
            "path": path,
            "line": line,
            "character": character,
            "includeDeclaration": include_declaration,
            "symbol": symbol,
        });
        if let Some(tid) = thread_id {
            body["threadId"] = json!(tid);
        }
        self.call_with_timeout("lsp.references", body, Duration::from_secs(30))
    }

    pub(crate) fn lsp_hover(
        &self,
        cwd: &Path,
        location: &Location,
        thread_id: Option<&str>,
        path: &str,
        line: u32,
        character: u32,
    ) -> Result<Option<hisyocode_core::lsp::LspHover>, String> {
        #[derive(serde::Deserialize)]
        struct HoverResponse {
            hover: Option<hisyocode_core::lsp::LspHover>,
        }
        let mut body = json!({
            "cwd": cwd,
            "location": location,
            "path": path,
            "line": line,
            "character": character,
        });
        if let Some(tid) = thread_id {
            body["threadId"] = json!(tid);
        }
        let res: HoverResponse =
            self.call_with_timeout("lsp.hover", body, Duration::from_secs(30))?;
        Ok(res.hover)
    }

    pub(crate) fn lsp_symbols(
        &self,
        cwd: &Path,
        location: &Location,
        thread_id: Option<&str>,
        path: &str,
    ) -> Result<Vec<hisyocode_core::lsp::LspSymbol>, String> {
        #[derive(serde::Deserialize)]
        struct SymbolsResponse {
            symbols: Vec<hisyocode_core::lsp::LspSymbol>,
        }
        let mut body = json!({
            "cwd": cwd,
            "location": location,
            "path": path,
        });
        if let Some(tid) = thread_id {
            body["threadId"] = json!(tid);
        }
        let res: SymbolsResponse =
            self.call_with_timeout("lsp.symbols", body, Duration::from_secs(30))?;
        Ok(res.symbols)
    }

    pub(crate) fn lsp_status(
        &self,
        cwd: &Path,
        location: &Location,
        thread_id: Option<&str>,
        include_versions: bool,
    ) -> Result<LspStatusResult, String> {
        let mut body = json!({
            "cwd": cwd,
            "location": location,
            "includeVersions": include_versions,
        });
        if let Some(tid) = thread_id {
            body["threadId"] = json!(tid);
        }
        self.call_with_timeout("lsp.status", body, Duration::from_secs(30))
    }

    pub(crate) fn lsp_control(
        &self,
        cwd: &Path,
        location: &Location,
        thread_id: Option<&str>,
        server_id: &str,
        action: hisyocode_core::lsp::ServerAction,
    ) -> Result<Vec<hisyocode_core::lsp::ServerStatusSnapshot>, String> {
        #[derive(serde::Deserialize)]
        struct ControlResponse {
            servers: Vec<hisyocode_core::lsp::ServerStatusSnapshot>,
        }
        let action = match action {
            hisyocode_core::lsp::ServerAction::Start => "start",
            hisyocode_core::lsp::ServerAction::Restart => "restart",
            hisyocode_core::lsp::ServerAction::Stop => "stop",
            hisyocode_core::lsp::ServerAction::StopAll => "stop_all",
        };
        let mut body = json!({
            "cwd": cwd,
            "location": location,
            "serverId": server_id,
            "action": action,
        });
        if let Some(tid) = thread_id {
            body["threadId"] = json!(tid);
        }
        let res: ControlResponse =
            self.call_with_timeout("lsp.control", body, Duration::from_secs(60))?;
        Ok(res.servers)
    }

    pub(crate) fn lsp_install(
        &self,
        location: &Location,
        server_id: &str,
        action: LspInstallAction,
    ) -> Result<String, String> {
        #[derive(serde::Deserialize)]
        struct InstallResponse {
            message: String,
        }
        let res: InstallResponse = self.call_with_timeout(
            "lsp.install",
            json!({
                "location": location,
                "serverId": server_id,
                "action": action,
            }),
            Duration::from_secs(120),
        )?;
        Ok(res.message)
    }
}

impl RemoteAgent {
    pub(crate) fn steer_thread(&self, id: &ThreadId, parts: &[PromptPart]) -> Result<(), String> {
        self.send_remote_prompt(id, parts, &Default::default(), Some("steer"))
    }

    pub(crate) fn resume_child_and_send(
        &self, id: &ThreadId, parts: &[PromptPart], options: &hisyocode_core::agent::TurnOptions,
    ) -> Result<(), String> {
        self.send_remote_prompt(id, parts, options, Some("resumeChild"))
    }

    pub(super) fn send_remote_prompt(
        &self, id: &ThreadId, parts: &[PromptPart], options: &hisyocode_core::agent::TurnOptions,
        mode: Option<&str>,
    ) -> Result<(), String> {
        let mut timeout = if mode == Some("resumeChild") { IMAGE_IO_TIMEOUT } else { IO_TIMEOUT };
        let mut encoded = Vec::with_capacity(parts.len());
        for part in parts {
            match part {
                PromptPart::Text(text) => encoded.push(json!({"type":"text","text":text})),
                PromptPart::LocalImage { path } => {
                    let name = path.file_name().ok_or("画像名を読めません")?;
                    let mut data = Vec::new();
                    std::fs::File::open(path)
                        .and_then(|file| file.take(MAX_REMOTE_IMAGE + 1).read_to_end(&mut data))
                        .map_err(|_| "画像を読めません")?;
                    if data.len() as u64 > MAX_REMOTE_IMAGE {
                        return Err("画像は 10MB まで".into());
                    }
                    timeout = IMAGE_IO_TIMEOUT;
                    encoded.push(json!({
                        "type": "image",
                        "name": name.to_string_lossy(),
                        "dataBase64": STANDARD.encode(data),
                    }));
                }
            }
        }
        let mut body = json!({"threadId":id.0,"parts":encoded});
        if let Some(mode) = mode {
            body[mode] = json!(true);
        }
        if *options != hisyocode_core::agent::TurnOptions::default() {
            timeout = IMAGE_IO_TIMEOUT;
            body["options"] = json!(options);
        }
        self.call_with_timeout::<Value>(
            "agent.sendPrompt",
            body,
            timeout,
        )
        .map(|_| ())
    }
}

impl AgentClient for RemoteAgent {
    fn providers(&self) -> Result<Vec<ProviderInfo>, String> {
        self.call("agent.providers", json!({}))
    }
    fn locations(&self) -> Result<Vec<Location>, String> {
        Ok(self.host_and_locations()?.1)
    }
    fn start(&self, provider: &ProviderId, params: StartParams) -> Result<ThreadId, String> {
        self.start_with_timeout("agent.start", provider, params, IO_TIMEOUT, None).map_err(RemoteStartError::into_message)
    }
    fn delegate(
        &self,
        req: hisyocode_core::agent::delegate::DelegateRequest,
    ) -> Result<hisyocode_core::agent::delegate::Delegated, String> {
        self.delegate_child(req).map_err(RemoteStartError::into_delegation_error).map_err(|error| error.to_string())
    }
    fn send(&self, id: &ThreadId, text: &str) -> Result<(), String> {
        self.call::<Value>("agent.send", json!({"threadId":id.0,"text":text}))
            .map(|_| ())
    }
    fn send_prompt_with_options(
        &self, id: &ThreadId, parts: &[PromptPart], options: &hisyocode_core::agent::TurnOptions,
    ) -> Result<(), String> {
        self.send_remote_prompt(id, parts, options, None)
    }

    fn set_goal(&self, id: &ThreadId, objective: &str) -> Result<(), String> {
        self.call::<Value>("agent.setGoal", json!({"threadId":id.0,"objective":objective}))
            .map(|_| ())
    }
    fn pause_goal(&self, id: &ThreadId) -> Result<(), String> {
        self.call::<Value>("agent.pauseGoal", json!({"threadId":id.0})).map(|_| ())
    }
    fn resume_goal(&self, id: &ThreadId) -> Result<(), String> {
        self.call::<Value>("agent.resumeGoal", json!({"threadId":id.0})).map(|_| ())
    }
    fn clear_goal(&self, id: &ThreadId) -> Result<(), String> {
        self.call::<Value>("agent.clearGoal", json!({"threadId":id.0})).map(|_| ())
    }
    fn set_permission_mode(&self, id: &ThreadId, mode: &hisyocode_core::session::PermissionMode) -> Result<(), String> {
        self.call_with_timeout::<Value>(
            "agent.setPermissionMode", json!({"threadId":id.0,"mode":mode}), IMAGE_IO_TIMEOUT,
        ).map(|_| ())
    }
    fn compact(&self, id: &ThreadId) -> Result<(), String> {
        self.call::<Value>("agent.compact", json!({"threadId":id.0}))
            .map(|_| ())
    }

    fn compact_after_cache_expiry(&self, id: &ThreadId, idle_cutoff_ms: u64) -> Result<Option<u64>, String> {
        #[derive(serde::Deserialize)]
        struct CompactStart {
            cursor: Option<u64>,
        }
        let start: CompactStart =
            self.call("agent.compactAfterCacheExpiry", json!({"threadId": id.0, "idleCutoffMs": idle_cutoff_ms}))?;
        Ok(start.cursor)
    }

    fn wait_for_cache_compaction(&self, thread: &ThreadId, cursor: u64) -> Result<&'static str, String> {
        const POLL_INTERVAL: Duration = Duration::from_millis(300);
        let mut progress = CacheCompactionProgress::new(cursor);
        loop {
            let window = self.events_since(thread, progress.cursor)?;
            if window.truncated {
                return Err(CACHE_COMPACTION_HISTORY_CHANGED.into());
            }
            if let Some(outcome) = window.events.into_iter().find_map(|event| progress.observe(event)) {
                return outcome;
            }
            std::thread::sleep(POLL_INTERVAL);
        }
    }

    fn revert(&self, id: &ThreadId, before_turn_id: &str) -> Result<(), String> {
        self.call::<Value>("agent.revert", json!({"threadId":id.0,"beforeTurnId":before_turn_id}))
            .map(|_| ())
    }
    fn set_name(&self, id: &ThreadId, name: &str) -> Result<(), String> {
        self.call::<Value>("agent.setName", json!({"threadId":id.0,"name":name}))
            .map(|_| ())
    }
    fn clear(&self, id: &ThreadId) -> Result<(), String> {
        self.call::<Value>("agent.clear", json!({"threadId":id.0}))
            .map(|_| ())
    }
    fn answer_input(
        &self,
        id: &ThreadId,
        approval_id: &str,
        answers: &BTreeMap<String, Vec<String>>,
    ) -> Result<(), String> {
        self.call::<Value>(
            "agent.answerInput",
            json!({"threadId":id.0,"approvalId":approval_id,"answers":answers}),
        )
        .map(|_| ())
    }
    fn approve(
        &self,
        id: &ThreadId,
        approval: &str,
        decision: ApprovalDecision,
    ) -> Result<(), String> {
        self.call::<Value>(
            "agent.approve",
            json!({"threadId":id.0,"approvalId":approval,"decision":decision}),
        )
        .map(|_| ())
    }
    fn stop(&self, id: &ThreadId) -> Result<(), String> {
        self.call::<Value>("agent.stop", json!({"threadId":id.0}))
            .map(|_| ())
    }
    fn interrupt(&self, id: &ThreadId) -> Result<(), String> {
        self.call::<Value>("agent.interrupt", json!({"threadId":id.0}))
            .map(|_| ())
    }
    fn list(&self) -> Result<Vec<ThreadInfo>, String> {
        self.call("agent.list", json!({}))
    }
    fn usage(&self) -> Result<Vec<(ProviderId, Option<String>, UsageState)>, String> {
        let rows: Vec<Value> = self.call("agent.usage", json!({}))?;
        rows.into_iter()
            .map(|row| {
                Ok((
                    serde_json::from_value(row["provider"].clone()).map_err(|e| e.to_string())?,
                    serde_json::from_value(row["account"].clone()).map_err(|e| e.to_string())?,
                    serde_json::from_value(row["state"].clone()).map_err(|e| e.to_string())?,
                ))
            })
            .collect()
    }
    fn events_since(&self, id: &ThreadId, since: u64) -> Result<EventWindow, String> {
        let mut results = self.events_batch(&[AgentEventCursor {
            thread_id: id.clone(),
            since_seq: since,
        }])?;
        event_window(results.remove(id))
    }
}
