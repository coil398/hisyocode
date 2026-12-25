use gpui::Context;
use hisyocode_core::agent::location::{LaunchSpec, Location};
use hisyocode_core::providers::provider_login::{self, ProviderLogin};
use hisyocode_core::providers::provider_status::ProviderStatus;
use hisyocode_core::providers::provider_update::PackageManager;
use hisyocode_core::{dlog, providers::provider_status, providers::provider_update, sys, terminal::ProjectTerminal};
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

pub(crate) struct UpdateBatch {
    count: usize,
    finished: usize,
    failed: usize,
    started: Instant,
}

impl UpdateBatch {
    pub(crate) fn label(&self) -> String {
        if self.finished < self.count {
            format!("更新中… {}/{} 件", self.finished, self.count)
        } else {
            format!(
                "更新完了 · 成功 {} 件 · 失敗 {} 件",
                self.count - self.failed,
                self.failed
            )
        }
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
    fresh: bool,
    fetch: impl FnOnce() -> Option<String>,
) -> Option<String> {
    let entry = cache.lock().ok()?.entry(key).or_default().clone();
    if fresh {
        let release = fetch();
        *entry.lock().ok()? = release.clone().map(|v| (Instant::now(), Some(v)));
        return release;
    }
    let mut entry = entry.lock().ok()?;
    if let Some((_, release)) = entry
        .as_ref()
        .filter(|(checked, _)| checked.elapsed() < CHECK_INTERVAL)
    {
        return release.clone();
    }
    let release = fetch();
    if let Some(value) = &release {
        *entry = Some((Instant::now(), Some(value.clone())));
    } else {
        *entry = None;
    }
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

#[cfg(test)]
pub(in crate::root) fn latest_version(
    kind: ProviderLogin,
    place: &Location,
    installed: &str,
) -> Option<String> {
    latest_version_fresh(kind, place, installed, false)
}

pub(in crate::root) fn latest_version_fresh(
    kind: ProviderLogin,
    place: &Location,
    installed: &str,
    fresh: bool,
) -> Option<String> {
    latest_version_with(kind, place, installed, fresh, |package| {
        npm_latest("https://registry.npmjs.org", package)
    })
}

fn latest_version_with(
    kind: ProviderLogin,
    place: &Location,
    installed: &str,
    fresh: bool,
    registry: impl FnOnce(&str) -> Option<String>,
) -> Option<String> {
    static CACHE: OnceLock<Mutex<LatestCache>> = OnceLock::new();
    let cache = CACHE.get_or_init(Mutex::default);
    if let Some(package) = provider_update::registry_package(kind, installed) {
        return cached(cache, package.into(), fresh, || registry(package));
    }
    cached(cache, format!("{kind:?}:{place:?}"), fresh, || {
        provider_update::check_cli(kind, place)
    })
}

struct UpdateJob {
    kind: ProviderLogin,
    place: Location,
    version: String,
    key: String,
}

type UpdatePlan = Result<LaunchSpec, String>;

fn plan_jobs(jobs: Vec<UpdateJob>) -> Vec<Vec<(UpdateJob, UpdatePlan)>> {
    let mut lanes = Vec::new();
    let mut package_lanes = BTreeMap::<PackageManager, Vec<_>>::new();
    for job in jobs {
        match provider_update::launch(job.kind, &job.place, &job.version) {
            Ok((plan, Some(manager))) => package_lanes
                .entry(manager)
                .or_default()
                .push((job, Ok(plan))),
            Ok((plan, None)) => lanes.push(vec![(job, Ok(plan))]),
            Err(error) => lanes.push(vec![(job, Err(error))]),
        }
    }
    lanes.extend(package_lanes.into_values());
    lanes
}

struct UpdateOutcome {
    status: ProviderStatus,
    latest: Option<String>,
    error: Option<String>,
    terminal: Option<ProjectTerminal>,
}

fn run_update(
    job: &UpdateJob,
    plan: UpdatePlan,
    registry: impl FnOnce(&str) -> Option<String>,
) -> UpdateOutcome {
    let mut terminal = None;
    let result = plan.and_then(|plan| {
        let mut command = sys::cmd(&plan.program);
        command.args(plan.args).envs(plan.env);
        if let Some(cwd) = plan.cwd {
            command.current_dir(cwd);
        }
        let output = command
            .output()
            .map_err(|error| format!("更新コマンドを起動できません（{error}）"))?;
        let mut bytes = output.stdout;
        if !bytes.is_empty() && !output.stderr.is_empty() && !bytes.ends_with(b"\n") {
            bytes.push(b'\n');
        }
        bytes.extend(output.stderr);
        terminal = Some(ProjectTerminal::from_output(&bytes));
        if output.status.success() {
            Ok(())
        } else {
            Err(format!("更新コマンドが失敗（{}）", output.status))
        }
    });

    let status = provider_status::probe(job.kind, &job.place);
    let latest = latest_version_with(
        job.kind,
        &job.place,
        status.version.as_deref().unwrap_or(&job.version),
        true,
        registry,
    );
    let error = result.err().or_else(|| match status.version.as_deref() {
        None => Some("更新後のバージョンを確認できません".into()),
        Some(installed) if provider_update::same_version(&job.version, installed) => {
            Some("更新できません（バージョンが変わりません）".into())
        }
        Some(installed)
            if latest
                .as_deref()
                .is_some_and(|latest| provider_update::is_newer(latest, installed)) =>
        {
            Some(format!("現在のバージョンは {installed}"))
        }
        _ => None,
    });
    UpdateOutcome {
        status,
        latest,
        error,
        terminal,
    }
}

impl RootView {
    pub(crate) fn show_update_terminal(&mut self, key: &str) {
        if self.login_terminals.contains_key(key) {
            self.pending_login = None;
            self.active_login_terminal = Some(key.to_owned());
            self.focus = Focus::LoginTerminal;
        }
    }

    pub(crate) fn update_providers(&mut self, only: Option<&str>, cx: &mut Context<Self>) {
        if self.settings.provider_status_loading > 0
            || self
                .settings
                .provider_updates
                .values()
                .any(UpdateRow::pending)
        {
            return;
        }
        let mut locations: Vec<(Location, Vec<UpdateJob>)> = Vec::new();
        let mut count = 0;
        for (name, place, status) in &self.settings.provider_status {
            let Some(kind) = provider_login::from_name(name) else {
                continue;
            };
            let Some(version) = status
                .as_ref()
                .filter(|status| status.installed == Some(true))
                .and_then(|status| status.version.as_deref())
            else {
                continue;
            };
            let key = terminal_key(name, place);
            if only.is_some_and(|only| only != key) {
                continue;
            }
            let Some(row) = self.settings.provider_updates.get_mut(&key) else {
                continue;
            };
            if !row
                .latest
                .as_deref()
                .is_some_and(|latest| provider_update::is_newer(latest, version))
            {
                continue;
            }
            row.progress = UpdateProgress::Queued;
            row.error = None;
            row.has_terminal = false;
            self.login_terminals.remove(&key);
            if self.active_login_terminal.as_deref() == Some(&key) {
                self.active_login_terminal = None;
                self.focus = Focus::Settings;
            }
            let job = UpdateJob {
                kind,
                place: place.clone(),
                version: version.into(),
                key,
            };
            if let Some((_, jobs)) = locations.iter_mut().find(|(location, _)| location == place) {
                jobs.push(job);
            } else {
                locations.push((place.clone(), vec![job]));
            }
            count += 1;
        }
        if count == 0 {
            return;
        }
        self.settings.provider_update_batch = Some(UpdateBatch {
            count,
            finished: 0,
            failed: 0,
            started: Instant::now(),
        });
        dlog::kv("provider_updates_start", &[("count", &count.to_string())]);
        cx.notify();

        for (_, jobs) in locations {
            let plans = cx
                .background_executor()
                .spawn(async move { plan_jobs(jobs) });
            cx.spawn(async move |this, cx| {
                for lane in plans.await {
                    let _ = this.update(cx, |_, cx| {
                        cx.spawn(async move |this, cx| {
                            for (job, plan) in lane {
                                let started = Instant::now();
                                if this
                                    .update(cx, |root, cx| {
                                        root.settings
                                            .provider_updates
                                            .get_mut(&job.key)
                                            .unwrap()
                                            .progress = UpdateProgress::Running;
                                        cx.notify();
                                    })
                                    .is_err()
                                {
                                    return;
                                }
                                let (job, outcome) = cx
                                    .background_executor()
                                    .spawn(async move {
                                        let outcome = run_update(&job, plan, |package| {
                                            npm_latest("https://registry.npmjs.org", package)
                                        });
                                        (job, outcome)
                                    })
                                    .await;
                                if this
                                    .update(cx, |root, cx| {
                                        root.finish_provider_update(job, outcome, started);
                                        cx.notify();
                                    })
                                    .is_err()
                                {
                                    return;
                                }
                            }
                        })
                        .detach();
                    });
                }
            })
            .detach();
        }
    }

    fn finish_provider_update(&mut self, job: UpdateJob, outcome: UpdateOutcome, started: Instant) {
        let UpdateOutcome {
            status,
            latest,
            error,
            terminal,
        } = outcome;
        let (has_terminal, terminal_error) = match terminal {
            Some(terminal) => {
                let title = format!("{} · {} · {}", status.provider, crate::live::location_label(&job.place), self.label("更新"));
                match self.attach_update_terminal(job.key.clone(), terminal, title) {
                    Ok(()) => (true, None),
                    Err(error) => (false, Some(error)),
                }
            }
            None => (false, None),
        };
        let row = self.settings.provider_updates.get_mut(&job.key).unwrap();
        row.progress = UpdateProgress::Idle;
        row.latest = latest;
        row.error = error.or(terminal_error);
        row.has_terminal = has_terminal;
        dlog::kv(
            "provider_update_done",
            &[
                ("target", &job.key),
                ("before", &job.version),
                ("after", status.version.as_deref().unwrap_or("unknown")),
                ("latest", row.latest.as_deref().unwrap_or("unknown")),
                ("elapsed_ms", &started.elapsed().as_millis().to_string()),
                ("result", if row.error.is_some() { "failed" } else { "ok" }),
                ("error", row.error.as_deref().unwrap_or("")),
            ],
        );
        if let Some((_, _, current)) = self
            .settings
            .provider_status
            .iter_mut()
            .find(|(provider, location, _)| *provider == status.provider && location == &job.place)
        {
            *current = Some(status);
        }
        if let Some(batch) = &mut self.settings.provider_update_batch {
            batch.finished += 1;
            batch.failed += usize::from(row.error.is_some());
            if batch.finished == batch.count {
                dlog::kv(
                    "provider_updates_done",
                    &[
                        ("count", &batch.count.to_string()),
                        ("failed", &batch.failed.to_string()),
                        (
                            "elapsed_ms",
                            &batch.started.elapsed().as_millis().to_string(),
                        ),
                    ],
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};

    #[cfg(unix)]
    #[test]
    fn fake_batch_runs_independent_clis_together_and_reprobes_each_result() {
        use std::{fs, os::unix::fs::PermissionsExt};
        const FIXTURE: &str = "HISYOCODE_TEST_BATCH_UPDATES";
        let Some(dir) = std::env::var_os(FIXTURE) else {
            let dir = std::env::temp_dir().join("fake-provider-batch");
            fs::create_dir(&dir).unwrap();
            let script = r#"#!/bin/sh
name=${0##*/}
state=$HISYOCODE_TEST_BATCH_UPDATES
case "$*" in
    --version)
        if [ -f "$state/$name.updated" ]; then
            echo '2.0.0'
        else
            echo '1.0.0'
        fi ;;
    models) printf 'neon-high\tNeon (High)\n' ;;
    'update --help') echo '  --check  Check without installing' ;;
    'update --check')
        if [ -f "$state/$name.started" ]; then
            echo 'Latest version: 2.0.0'
        else
            echo 'Latest version: 1.5.0'
        fi ;;
    update)
        : > "$state/$name.started"
        if [ "$name" = agy ]; then other=grok; else other=agy; fi
        for step in 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 19 20; do
            [ -f "$state/$other.started" ] && break
            /bin/sleep 0.05
        done
        [ -f "$state/$other.started" ] || exit 4
        if [ "$name" = agy ]; then : > "$state/$name.updated"; fi
        printf 'fake %s update stdout\n' "$name"
        printf 'fake %s update stderr\n' "$name" >&2 ;;
    *) exit 6 ;;
esac
"#;
            for name in ["agy", "grok"] {
                let path = dir.join(name);
                fs::write(&path, script).unwrap();
                fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
            }
            let result = sys::cmd(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    concat!(
                        module_path!(),
                        "::fake_batch_runs_independent_clis_together_and_reprobes_each_result",
                    )
                    .trim_start_matches(concat!(env!("CARGO_CRATE_NAME"), "::")),
                ])
                .env(FIXTURE, &dir)
                .env("PATH", &dir)
                .env_remove("HISYOCODE_AGY")
                .env_remove("HISYOCODE_GROK")
                .output()
                .unwrap();
            let stdout = String::from_utf8_lossy(&result.stdout);
            assert!(
                result.status.success() && stdout.contains("1 passed"),
                "{stdout}\n{}",
                String::from_utf8_lossy(&result.stderr)
            );
            return;
        };
        let place = Location::Native;
        let jobs = [ProviderLogin::Agy, ProviderLogin::Grok]
            .into_iter()
            .map(|kind| {
                let status = provider_status::probe(kind, &place);
                let version = status.version.unwrap();
                assert_eq!(version, "1.0.0");
                assert_eq!(
                    latest_version(kind, &place, &version).as_deref(),
                    Some("1.5.0")
                );
                UpdateJob {
                    key: terminal_key(&status.provider, &place),
                    kind,
                    place: place.clone(),
                    version,
                }
            })
            .collect();
        let lanes = plan_jobs(jobs);
        assert_eq!(lanes.len(), 2);
        let mut root = RootView::new();
        root.settings.provider_update_batch = Some(UpdateBatch {
            count: 2,
            finished: 0,
            failed: 0,
            started: Instant::now(),
        });
        for kind in ["Antigravity", "Grok"] {
            let key = terminal_key(kind, &place);
            root.settings
                .provider_status
                .push((kind, place.clone(), None));
            root.settings.provider_updates.insert(
                key,
                UpdateRow {
                    progress: UpdateProgress::Running,
                    latest: Some("1.5.0".into()),
                    ..UpdateRow::default()
                },
            );
        }
        std::thread::scope(|scope| {
            let workers: Vec<_> = lanes
                .into_iter()
                .map(|lane| {
                    scope.spawn(move || {
                        let (job, plan) = lane.into_iter().next().unwrap();
                        let outcome =
                            run_update(&job, plan, |_| panic!("no npm registry for these CLIs"));
                        (job, outcome)
                    })
                })
                .collect();
            for worker in workers {
                let (job, outcome) = worker.join().unwrap();
                root.finish_provider_update(job, outcome, Instant::now());
            }
        });
        assert!(!root
            .settings
            .provider_updates
            .values()
            .any(UpdateRow::pending));
        let agy = &root.settings.provider_updates[&terminal_key("Antigravity", &place)];
        assert_eq!(
            root.settings.provider_status[0]
                .2
                .as_ref()
                .unwrap()
                .version
                .as_deref(),
            Some("2.0.0")
        );
        assert_eq!(agy.latest.as_deref(), Some("2.0.0"));
        assert!(agy.error.is_none());
        let key = terminal_key("Grok", &place);
        let grok = &root.settings.provider_updates[&key];
        assert_eq!(grok.latest.as_deref(), Some("2.0.0"));
        assert_eq!(
            grok.error.as_deref(),
            Some("更新できません（バージョンが変わりません）")
        );
        root.open_settings();
        root.settings.select_page(crate::settings::Page::Providers);
        root.show_update_terminal(&key);
        root.wait_for_terminal_test(|root| {
            let rows = &root.login_terminals[&key].grid.rows;
            ["fake grok update stdout", "fake grok update stderr"].iter().all(|expected| {
                rows.iter().any(|row| row.iter().map(|cell| cell.text).collect::<String>().contains(expected))
            })
        });
        assert_eq!(
            root.settings
                .provider_update_batch
                .as_ref()
                .unwrap()
                .label(),
            "更新完了 · 成功 1 件 · 失敗 1 件"
        );

        use std::path::PathBuf;
        let dir = PathBuf::from(dir);
        for (binary, package) in [
            ("codex", "@openai/codex"),
            ("claude", "@anthropic-ai/claude-code"),
        ] {
            use std::os::unix::fs::symlink;
            let package = dir.join("lib/node_modules").join(package);
            fs::create_dir_all(&package).unwrap();
            let path = package.join(binary);
            fs::write(&path, "").unwrap();
            symlink(path, dir.join(binary)).unwrap();
        }
        fs::write(dir.join("npm"), "").unwrap();
        let jobs = [ProviderLogin::Codex, ProviderLogin::Claude]
            .into_iter()
            .map(|kind| UpdateJob {
                kind,
                key: format!("{kind:?}"),
                place: place.clone(),
                version: "1.0.0".into(),
            })
            .collect();
        let lanes = plan_jobs(jobs);
        assert_eq!(lanes.len(), 1);
        assert_eq!(lanes[0].len(), 2);
        assert!(lanes[0].iter().all(|(_, plan)| plan.is_ok()));
    }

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
            cached(&cache, package.into(), false, || npm_latest(
                &registry, package
            ))
            .as_deref(),
            Some("10.2.3")
        );
        worker.join().unwrap();
        assert_eq!(
            cached(&cache, package.into(), false, || panic!("cached")).as_deref(),
            Some("10.2.3")
        );
        assert_eq!(
            cached(&cache, package.into(), true, || Some("10.2.5".into())).as_deref(),
            Some("10.2.5")
        );
        assert_eq!(
            cached(&cache, package.into(), false, || panic!(
                "cache should hold the re-probe"
            ))
            .as_deref(),
            Some("10.2.5")
        );
        let entry = cache.lock().unwrap()[package].clone();
        *entry.lock().unwrap() = Some((Instant::now() - CHECK_INTERVAL, None));
        assert_eq!(
            cached(&cache, package.into(), false, || Some("10.2.4".into())).as_deref(),
            Some("10.2.4")
        );
    }
}
