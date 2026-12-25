use super::*;

pub(super) struct SshTunnel {
    pub(super) child: Mutex<std::process::Child>,
    pub(super) _logs: tempfile::TempDir,
}

impl Drop for SshTunnel {
    fn drop(&mut self) {
        self.close();
    }
}

pub(super) fn ssh_command(alias: &str, local_port: u16, server_port: u16, log: &Path) -> Result<std::process::Command, String> {
    if !hisyocode_core::remote::ssh_config::valid_alias(alias) || server_port == 0 {
        return Err("SSH の接続先を確認できませんでした".into());
    }
    let mut command = hisyocode_core::sys::cmd("ssh");
    command.env("SSH_ASKPASS_REQUIRE", "never");
    command.arg("-E").arg(log);
    command.args([
        "-N", "-T", "-v", "-o", "BatchMode=yes", "-o", "ExitOnForwardFailure=yes",
        "-o", "StrictHostKeyChecking=yes", "-o", "ConnectTimeout=5",
        "-o", "ServerAliveInterval=15", "-o", "ServerAliveCountMax=2",
        "-o", "ControlPath=none", "-o", "ForkAfterAuthentication=no",
        "-o", "PermitLocalCommand=no",
    ]);
    command.args(["-L", &format!("127.0.0.1:{local_port}:127.0.0.1:{server_port}"), "--", alias]);
    Ok(command)
}

pub(super) const SSH_OPEN_ERROR: &str = "SSH トンネルを開けませんでした";

impl SshTunnel {
    pub(super) fn close(&self) {
        let mut child = self.child.lock().unwrap();
        let _ = child.kill();
        let _ = child.wait();
    }

    pub(super) fn check_alive(&self) -> Result<u32, String> {
        let mut child = self.child.lock().unwrap();
        match child.try_wait() {
            Ok(None) => Ok(child.id()),
            Ok(Some(status)) => Err(format!("{SSH_OPEN_ERROR}: {status}")),
            Err(error) => Err(format!("{SSH_OPEN_ERROR}: {error}")),
        }
    }

    pub(super) fn wait_ready(&self, log: &Path, port: u16, timeout: Duration) -> Result<(), String> {
        let started = Instant::now();
        let forward = format!("debug1: Local forwarding listening on 127.0.0.1 port {port}.");
        loop {
            self.check_alive()?;
            // OpenSSH enters its client loop after local bind/listen succeeds
            // with ExitOnForwardFailure. The -E log belongs to this SSH, not a jump.
            let ready = std::fs::read(log).is_ok_and(|bytes| {
                let log = String::from_utf8_lossy(&bytes);
                let mut lines = log.lines();
                lines.any(|line| line == forward)
                    && lines.any(|line| line == "debug1: Entering interactive session.")
            });
            if ready {
                return self.check_alive().map(|_| ());
            }
            if started.elapsed() >= timeout {
                return Err(SSH_OPEN_ERROR.into());
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    pub(super) fn open(alias: &str, server_port: u16) -> Result<(String, Arc<Self>), String> {
        use std::hash::{BuildHasher, RandomState};
        use std::process::Stdio;
        // SSH binds the candidate itself. Never open or probe a listener whose
        // owner we have not verified through SSH's forwarding setup.
        let port = 49152 + (RandomState::new().hash_one(()) % 16384) as u16;
        let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
        let logs = tempfile::tempdir().map_err(|error| format!("{SSH_OPEN_ERROR}: {error}"))?;
        let log = logs.path().join("ssh.log");
        let mut command = ssh_command(alias, port, server_port, &log)?;
        let child = command.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null())
            .spawn().map_err(|error| format!("{SSH_OPEN_ERROR}: {error}"))?;
        let tunnel = Self { child: Mutex::new(child), _logs: logs };
        tunnel.wait_ready(&log, port, IO_TIMEOUT + IO_TIMEOUT)?;
        Ok((format!("http://{addr}"), Arc::new(tunnel)))
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum DesktopUpdate {
    Keep,
    RequestShutdown,
    Replace,
}

pub(super) fn desktop_update(
    current: &str,
    server: &str,
    shutdown: Option<&Result<(), RemoteStartError>>,
    supervisor_supported: Option<bool>,
) -> DesktopUpdate {
    if current == server {
        return DesktopUpdate::Keep;
    }
    match (shutdown, supervisor_supported) {
        (_, Some(false)) => DesktopUpdate::Replace,
        (Some(Err(RemoteStartError::Rejected(error))), _) if error == "unknown method" => {
            DesktopUpdate::Replace
        }
        (None, Some(true)) => DesktopUpdate::RequestShutdown,
        _ => DesktopUpdate::Keep,
    }
}

pub(super) const DESKTOP_REPLACING: &str = "バックグラウンドサーバーを入れ替え中です";

#[derive(Default)]
pub(crate) struct DesktopBackground {
    pub(super) agent: Option<RemoteAgent>,
    pub(super) server_version: Option<String>,
    pub(super) shutdown_requested: bool,
    pub(super) replacing: Option<hisyocode_core::text::links::BackgroundEndpoint>,
    pub(super) mcp_endpoint: Option<hisyocode_core::mcp_selection::Endpoint>,
    pub(super) mcp_pending: bool,
    pub(super) closed: bool,
}

impl DesktopBackground {
    pub(crate) fn call(
        background: &std::sync::Mutex<Self>, home: &std::path::Path,
        call: hisyocode_core::agent::supervisor_rpc::SupervisorCall, timeout: Duration,
    ) -> Result<Value, hisyocode_core::agent::AgentError> {
        use hisyocode_core::agent::{AgentError, supervisor_rpc::SupervisorCall};

        let mut state = background.lock().unwrap_or_else(|error| error.into_inner());
        let setting_mcp = matches!(&call, SupervisorCall::SetMcpEndpoint { .. });
        if let SupervisorCall::SetMcpEndpoint { endpoint } = &call {
            state.mcp_endpoint = endpoint.clone();
            state.mcp_pending = true;
        }
        let agent = state.connect(home).map_err(|message| AgentError::SupervisorUnavailable { message })?;
        if state.mcp_pending {
            let result = agent.supervisor_call(SupervisorCall::SetMcpEndpoint {
                endpoint: state.mcp_endpoint.clone(),
            }, IO_TIMEOUT);
            state.mcp_pending = result.is_err();
            if setting_mcp {
                return result;
            }
            if let Err(error) = result {
                hisyocode_core::dlog::err("desktop_background.restore_mcp", &error.to_string());
            }
        }
        // Calls can run concurrently. Only discovery, replacement and MCP setup
        // share the connection lock.
        drop(state);
        agent.supervisor_call(call, timeout)
    }

    pub(crate) fn stop(&mut self, home: &std::path::Path) -> Result<(), String> {
        self.closed = true;
        hisyocode_core::remote::resident::remove_desktop(home)
    }

    pub(super) fn connect(&mut self, home: &std::path::Path) -> Result<RemoteAgent, String> {
        use hisyocode_core::remote::resident;
        if self.closed {
            return Err("接続を終了しました".into());
        }
        if let Some(old) = &self.replacing {
            if old.is_running()? {
                return Err(DESKTOP_REPLACING.into());
            }
            self.replacing = None;
        }

        let endpoint = RemoteAgent::desktop_background(home)?;
        let remote = &endpoint.remote;
        if self.agent.as_ref().is_none_or(|agent| agent.origin != remote.origin || agent.token != remote.token) {
            self.agent = Some(RemoteAgent::for_route(&Route::direct(remote.origin.clone()), &remote.token, true)?);
            self.server_version = None;
            self.shutdown_requested = false;
            self.mcp_pending |= self.mcp_endpoint.is_some();
        }
        let agent = self.agent.as_ref().unwrap().clone();
        match self.check_version(&agent, hisyocode_core::version()) {
            Ok(true) => {
                // Capture the process identity before removal clears its publication.
                resident::remove_desktop(home)?;
                self.replacing = Some(endpoint);
                return Err(DESKTOP_REPLACING.into());
            }
            Ok(false) => {}
            Err(error) => hisyocode_core::dlog::err("desktop_background.check_version", &error),
        }
        Ok(agent)
    }

    /// True means the mismatched server lacks a required RPC method.
    fn check_version(&mut self, agent: &RemoteAgent, current: &str) -> Result<bool, String> {
        use hisyocode_core::agent::supervisor_rpc::METHOD;
        use hisyocode_server::DESKTOP_SHUTDOWN_WHEN_IDLE;

        if self.shutdown_requested {
            return Ok(false);
        }
        if self.server_version.is_none() {
            self.server_version = Some(agent.app_version()?.0);
        }
        let server = self.server_version.as_deref().unwrap();
        if current == server {
            return Ok(false);
        }

        #[derive(serde::Deserialize)]
        struct Capabilities {
            methods: Vec<String>,
        }
        let capabilities = agent.call::<Capabilities>("server.capabilities", json!({}));
        let supervisor_supported = capabilities.as_ref().ok()
            .map(|capabilities| capabilities.methods.iter().any(|method| method == METHOD));
        let shutdown = if desktop_update(current, server, None, supervisor_supported) == DesktopUpdate::RequestShutdown {
            Some(agent.rpc_with_timeout::<Value>(
                DESKTOP_SHUTDOWN_WHEN_IDLE, json!({}), IO_TIMEOUT, None,
            ).map(drop))
        } else {
            None
        };

        if desktop_update(current, server, shutdown.as_ref(), supervisor_supported) == DesktopUpdate::Replace {
            let method = if supervisor_supported == Some(false) { METHOD } else { DESKTOP_SHUTDOWN_WHEN_IDLE };
            hisyocode_core::dlog::kv("desktop_background.update_unsupported", &[("app", current), ("server", server), ("method", method)]);
            return Ok(true);
        }
        capabilities?;
        if let Some(result) = shutdown {
            result.map_err(RemoteStartError::into_message)?;
            hisyocode_core::dlog::kv("desktop_background.update_requested", &[("app", current), ("server", server)]);
            self.shutdown_requested = true;
        }
        Ok(false)
    }
}
