use super::*;

pub fn probe_limit_at(location: &Location, provider: &ProviderId, account: Option<&str>) -> Result<Option<UsageState>, &'static str> {
    let started = Instant::now();
    let Some(kind @ (ProviderLogin::Claude | ProviderLogin::Codex | ProviderLogin::Agy | ProviderLogin::OpenCode | ProviderLogin::Cursor | ProviderLogin::Grok)) =
        provider_login::from_name(provider.as_str())
    else {
        return Ok(None);
    };
    let command = provider_login::login_cmd(kind);
    let program = match location {
        Location::Native => Ok([command.program.as_str(), command.official_name]
            .into_iter()
            .find(|program| crate::sys::has_bin(program))
            .map(str::to_owned)),
        Location::Wsl { distro } => location::program_in_distro(distro, command.official_name),
    };
    let result = match program {
        Ok(Some(program)) => {
            let snapshot = match kind {
                ProviderLogin::Claude => super::super::claude::probe_rate_limits(location, account),
                ProviderLogin::Codex => super::super::codex::probe_rate_limits(location, account),
                ProviderLogin::Agy => probe_agy_limits(location, program).map(Some),
                ProviderLogin::OpenCode => super::super::limit_probe::opencode_go(location),
                ProviderLogin::Cursor => super::super::limit_probe::cursor(location),
                ProviderLogin::Grok => super::super::grok::probe_rate_limits(location),
                _ => Ok(None),
            };
            match snapshot {
                Ok(Some(snapshot)) if !snapshot.windows.is_empty() => {
                    Ok(Some(UsageState::Known { snapshot, at_ms: now_ms() }))
                }
                Err(super::super::limit_probe::NOT_SIGNED_IN) => Ok(None),
                Ok(_) => Err("rate_output_missing"),
                Err(reason) => Err(reason),
            }
        }
        Ok(None) => Ok(None),
        Err(_) => Err("install_probe_failed"),
    };
    let outcome = match result {
        Ok(Some(_)) => "known",
        Ok(None) => "not_installed",
        Err(reason) => reason,
    };
    let place = match location {
        Location::Native => "native",
        Location::Wsl { distro } => distro,
    };
    crate::dlog::kv("agent.usage.probe", &[
        ("location", place),
        ("provider", provider.as_str()),
        ("account", if account.is_some() { "profile" } else { "default" }),
        ("result", outcome),
        ("ms", &started.elapsed().as_millis().to_string()),
    ]);
    result
}

fn probe_agy_limits(location: &Location, program: String) -> Result<RateLimitSnapshot, &'static str> {
    let spec = location::CommandSpec {
        program,
        args: vec!["-p".into(), "/usage".into()],
        cwd: matches!(location, Location::Wsl { .. }).then(|| "/".into()),
        env: Vec::new(),
    };
    #[cfg(windows)]
    let spec = if *location == Location::Native {
        let (path, mut prefix) = provider_login::native_cli(&spec.program).ok_or("rate_launch_failed")?;
        prefix.extend(spec.args);
        location::CommandSpec { program: path.to_string_lossy().into_owned(), args: prefix, ..spec }
    } else {
        spec
    };
    let launch = location::build_launch(location, &spec, HostOs::current())
        .map_err(|_| "rate_launch_failed")?;
    let proc = ChildProc::spawn(&launch).map_err(|_| "rate_launch_failed")?;
    let lines = proc.take_lines().ok_or("rate_output_missing")?;
    let deadline = Instant::now() + Duration::from_secs(45);
    let mut windows = Vec::new();
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err("rate_probe_timeout");
        }
        match lines.recv_timeout(remaining) {
            Ok(ProcLine::Line(line)) => windows.extend(parse_agy_limit(&line)),
            Ok(ProcLine::Oversize { .. }) => {}
            Ok(ProcLine::Closed { code: Some(0) }) if !windows.is_empty() => {
                return Ok(RateLimitSnapshot { windows, plan: None });
            }
            Ok(ProcLine::Closed { code: Some(0) }) => return Err("rate_output_missing"),
            Ok(ProcLine::Closed { .. }) => return Err("rate_exit_failed"),
            Err(mpsc::RecvTimeoutError::Timeout) => return Err("rate_probe_timeout"),
            Err(mpsc::RecvTimeoutError::Disconnected) => return Err("rate_output_missing"),
        }
    }
}

pub(super) fn parse_agy_limit(line: &str) -> Option<RateWindow> {
    let mut columns = line.split('\t').map(str::trim);
    let group = match columns.next()? {
        "" => return None,
        "Gemini Models" => "Gemini",
        "Claude and GPT models" => "Claude・GPT",
        group => group,
    };
    let (period, window_minutes) = match columns.next()? {
        "" => return None,
        "Weekly Limit Remaining" => ("週間", Some(10_080)),
        "Five Hour Limit Remaining" => ("5時間", Some(300)),
        period => (period, None),
    };
    let remaining: f32 = columns.next()?.strip_suffix('%')?.parse().ok()?;
    let reset = columns.next()?;
    if columns.next().is_some() || !(0. ..=100.).contains(&remaining) {
        return None;
    }
    let resets_at_ms = if reset.starts_with("1970-01-01T") {
        None
    } else {
        Some(crate::scan::datetime_ms(reset)?)
    };
    Some(RateWindow {
        label: format!("{group} {period}"),
        used_percent: 100. - remaining,
        window_minutes,
        resets_at_ms,
    })
}
