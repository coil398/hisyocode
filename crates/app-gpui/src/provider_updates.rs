use gpui::Context;
use hisyocode_core::agent::location::Location;
use hisyocode_core::provider_login::{self, ProviderLogin};
use hisyocode_core::{dlog, provider_status, provider_update};
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use super::{Focus, RootView};

pub(crate) const CHECK_INTERVAL: Duration = Duration::from_secs(6 * 60 * 60);

#[derive(Default, PartialEq, Eq, Clone, Copy)]
pub(crate) enum UpdateProgress {
    #[default]
    Idle,
    Queued,
    Running,
}

#[derive(Default)]
pub(crate) struct UpdateRow {
    pub latest: Option<String>,
    pub progress: UpdateProgress,
    pub error: Option<String>,
    pub has_terminal: bool,
}

impl UpdateRow {
    pub(crate) fn pending(&self) -> bool {
        self.progress != UpdateProgress::Idle
    }
}

pub(crate) fn terminal_key(name: &str, location: &Location) -> String {
    let place = match location {
        Location::Native => "native",
        Location::Wsl { distro } => distro,
    };
    format!("update:{}:{place}", name.to_ascii_lowercase())
}

type CachedVersion = Mutex<Option<(Instant, Option<String>)>>;
type LatestCache = BTreeMap<String, Arc<CachedVersion>>;

fn cached(
    cache: &Mutex<LatestCache>,
    key: String,
    fetch: impl FnOnce() -> Option<String>,
) -> Option<String> {
    let entry = cache.lock().ok()?.entry(key).or_default().clone();
    let mut entry = entry.lock().ok()?;
    if let Some((_, release)) = entry
        .as_ref()
        .filter(|(checked, _)| checked.elapsed() < CHECK_INTERVAL)
    {
        return release.clone();
    }
    let release = fetch();
    *entry = Some((Instant::now(), release.clone()));
    release
}

fn npm_latest(registry: &str, package: &str) -> Option<String> {
    let endpoint = format!("{registry}/{}/latest", package.replace('/', "%2f"));
    let client = reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(8))
        .build()
        .ok()?;
    let response = match client.get(endpoint).send() {
        Ok(response) => response,
        Err(_) => {
            dlog::kv(
                "provider_version_check",
                &[
                    ("source", "npm"),
                    ("package", package),
                    ("result", "request_failed"),
                ],
            );
            return None;
        }
    };
    dlog::kv(
        "provider_version_check",
        &[
            ("source", "npm"),
            ("package", package),
            ("status", response.status().as_str()),
        ],
    );
    let text = response.error_for_status().ok()?.text().ok()?;
    let data: serde_json::Value = serde_json::from_str(&text).ok()?;
    Some(data["version"].as_str()?.to_owned())
}

pub(super) fn latest_version(
    kind: ProviderLogin,
    place: &Location,
    installed: &str,
) -> Option<String> {
    static CACHE: OnceLock<Mutex<LatestCache>> = OnceLock::new();
    let cache = CACHE.get_or_init(Mutex::default);
    if let Some(package) = provider_update::registry_package(kind, installed) {
        return cached(cache, package.into(), || {
            npm_latest("https://registry.npmjs.org", package)
        });
    }
    if kind == ProviderLogin::Grok {
        return cached(cache, terminal_key("grok", place), || {
            provider_update::check_grok(place)
        });
    }
    None
}

impl RootView {
    pub(crate) fn show_update_terminal(&mut self, key: &str) {
        if self.login_terminals.contains_key(key) {
            self.active_login_terminal = Some(key.to_owned());
            self.focus = Focus::LoginTerminal;
        }
    }

    pub(crate) fn update_providers(&mut self, only: Option<&str>, cx: &mut Context<Self>) {
        if self
            .settings
            .provider_updates
            .values()
            .any(UpdateRow::pending)
        {
            return;
        }
        let jobs: Vec<_> = self
            .settings
            .provider_status
            .iter()
            .filter_map(|(name, place, status)| {
                let status = status
                    .as_ref()
                    .filter(|status| status.installed == Some(true))?;
                let version = status.version.clone().unwrap_or_default();
                let key = terminal_key(name, place);
                let outdated = self
                    .settings
                    .provider_updates
                    .get(&key)
                    .and_then(|row| row.latest.as_deref())
                    .is_some_and(|latest| provider_update::is_newer(latest, &version));
                if only.map_or(outdated, |only| only == key) {
                    Some((*name, place.clone(), version, key))
                } else {
                    None
                }
            })
            .collect();
        if jobs.is_empty() {
            return;
        }
        for (_, _, _, key) in &jobs {
            let row = self
                .settings
                .provider_updates
                .entry(key.clone())
                .or_default();
            row.progress = UpdateProgress::Queued;
            row.error = None;
        }
        dlog::kv(
            "provider_updates_start",
            &[("count", &jobs.len().to_string())],
        );
        cx.notify();
        cx.spawn(async move |this, cx| {
            for (name, place, version, key) in jobs {
                let started = Instant::now();
                let Some(kind) = provider_login::from_name(name) else {
                    continue;
                };
                if this
                    .update(cx, |root, cx| {
                        root.settings
                            .provider_updates
                            .entry(key.clone())
                            .or_default()
                            .progress = UpdateProgress::Running;
                        cx.notify();
                    })
                    .is_err()
                {
                    return;
                }
                let launch_place = place.clone();
                let plan = cx
                    .background_executor()
                    .spawn(async move { provider_update::launch(kind, &launch_place, &version) })
                    .await;
                let outcome = this.update(cx, |root, cx| {
                    let spec = plan?;
                    // The updater belongs to the install location, independent of the active project.
                    let active = root.active_login_terminal.clone();
                    let focus = root.focus;
                    root.open_login_terminal(
                        key.clone(),
                        &format!("{name} の更新"),
                        spec.program,
                        spec.args,
                        spec.cwd,
                    )?;
                    if !root.settings.open
                        || root.settings.page() != crate::settings::Page::Providers
                    {
                        root.active_login_terminal = active;
                        root.focus = focus;
                    }
                    root.settings
                        .provider_updates
                        .entry(key.clone())
                        .or_default()
                        .has_terminal = true;
                    cx.notify();
                    Ok::<_, String>(())
                });
                let result = match outcome {
                    Ok(Ok(())) => loop {
                        cx.background_executor()
                            .timer(Duration::from_millis(80))
                            .await;
                        match this.update(cx, |root, cx| root.update_terminal_exit(&key, cx)) {
                            Ok(Ok(None)) => {}
                            Ok(Ok(Some(0))) => break Ok(()),
                            Ok(Ok(Some(code))) => {
                                break Err(format!(
                                    "更新コマンドが失敗しました（終了コード {code}）"
                                ))
                            }
                            Ok(Err(error)) => break Err(error),
                            Err(_) => return,
                        }
                    },
                    Ok(Err(error)) => Err(error),
                    Err(_) => return,
                };

                let probe_place = place.clone();
                let status = cx
                    .background_executor()
                    .spawn(async move { provider_status::probe(kind, &probe_place) })
                    .await;
                let _ = this.update(cx, |root, cx| {
                    let row = root
                        .settings
                        .provider_updates
                        .entry(key.clone())
                        .or_default();
                    row.progress = UpdateProgress::Idle;
                    row.error = result
                        .err()
                        .or_else(|| {
                            (status.installed != Some(true) || status.version.is_none())
                                .then(|| "更新後のバージョンを確認できない".into())
                        })
                        .or_else(|| {
                            let installed = status.version.as_deref()?;
                            let latest = row.latest.as_deref()?;
                            provider_update::is_newer(latest, installed)
                                .then(|| format!("現在のバージョンは {installed}"))
                        });
                    dlog::kv(
                        "provider_update_done",
                        &[
                            ("target", &key),
                            ("elapsed_ms", &started.elapsed().as_millis().to_string()),
                            ("result", if row.error.is_some() { "failed" } else { "ok" }),
                        ],
                    );
                    if let Some((_, _, current)) = root
                        .settings
                        .provider_status
                        .iter_mut()
                        .find(|(provider, location, _)| *provider == name && location == &place)
                    {
                        *current = Some(status);
                    }
                    cx.notify();
                });
            }
        })
        .detach();
    }

    fn update_terminal_exit(
        &mut self,
        key: &str,
        cx: &mut Context<Self>,
    ) -> Result<Option<i32>, String> {
        let terminal = self
            .login_terminals
            .get_mut(key)
            .ok_or("更新端末が見つからない")?;
        if terminal.poll_changed()? {
            cx.notify();
        }
        let code = terminal.exit_code()?;
        if code.is_some() {
            while terminal.poll_changed()? {}
            terminal.close()?;
            cx.notify();
        }
        Ok(code)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};

    #[test]
    fn npm_checks_the_scoped_latest_endpoint_and_caches_the_answer() {
        let server = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let registry = format!("http://{}", server.local_addr().unwrap());
        let worker = std::thread::spawn(move || {
            let (mut socket, _) = server.accept().unwrap();
            let mut buf = [0; 1024];
            let count = socket.read(&mut buf).unwrap();
            assert!(
                String::from_utf8_lossy(&buf[..count]).starts_with("GET /@openai%2fcodex/latest ")
            );
            let body = r#"{"version":"10.2.3"}"#;
            write!(
                socket,
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
            .unwrap();
        });
        let cache = Mutex::new(BTreeMap::new());
        let package = "@openai/codex";
        assert_eq!(
            cached(&cache, package.into(), || npm_latest(&registry, package)).as_deref(),
            Some("10.2.3")
        );
        worker.join().unwrap();
        assert_eq!(
            cached(&cache, package.into(), || panic!("cached")).as_deref(),
            Some("10.2.3")
        );
        let entry = cache.lock().unwrap()[package].clone();
        *entry.lock().unwrap() = Some((Instant::now() - CHECK_INTERVAL, None));
        assert_eq!(
            cached(&cache, package.into(), || Some("10.2.4".into())).as_deref(),
            Some("10.2.4")
        );
    }
}
