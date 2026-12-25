use super::RootView;
use crate::remote::{self, RemotePanel};
use crate::settings::{control_button, hint, setting_row, DEFAULT_PORT};
use crate::theme::{self, Theme};
use crate::ui;
use gpui::{div, prelude::*, ClickEvent, Context, Div, Window};
use hisyocode_core::text::links::{self, Route, UrlRouteKind};
use hisyocode_core::remote::ssh_config::{self, Host};

#[derive(Clone)]
pub(crate) struct RouteEdit {
    pc: String,
    token: String,
    previous: Option<Route>,
}

#[derive(Clone)]
pub(crate) enum RouteInput {
    Pair(Host),
    Url(RouteEdit, UrlRouteKind),
    Ssh(RouteEdit, Host),
}

pub(crate) struct SshCandidates {
    edit: Option<RouteEdit>,
    hosts: Result<Vec<Host>, String>,
}

enum RouteChange {
    Save(Route),
    Move(isize),
    Remove,
}

impl RootView {
    pub(crate) fn discover_ssh_hosts(&mut self, edit: Option<RouteEdit>, cx: &mut Context<Self>) {
        self.settings.ssh_candidates = None;
        cx.spawn(async move |this, cx| {
            let hosts = cx
                .background_executor()
                .spawn(async {
                    ssh_config::discover(&hisyocode_core::sys::home_dir())
                        .map(|hosts| hosts.into_iter().map(Host::with_effective_settings).collect())
                        .map_err(|error| format!("SSH 設定を読めませんでした: {error}"))
                })
                .await;
            let _ = this.update(cx, |root, cx| {
                root.settings.ssh_candidates = Some(SshCandidates { edit, hosts });
                cx.notify();
            });
        })
        .detach();
    }

    fn edit_remote_route(
        &mut self,
        input: RouteInput,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let (prompt, value) = match &input {
            RouteInput::Pair(_) => ("SSH 用の接続 URL", String::new()),
            RouteInput::Url(edit, _) => (
                "接続先の URL",
                match &edit.previous {
                    Some(Route::Url { origin, .. }) => origin.clone(),
                    _ => String::new(),
                },
            ),
            RouteInput::Ssh(edit, _) => (
                "接続サーバーのポート",
                match &edit.previous {
                    Some(Route::Ssh { server_port, .. }) => *server_port,
                    _ => DEFAULT_PORT,
                }
                .to_string(),
            ),
        };
        self.settings.menu = None;
        self.edit_settings_key("remote.routeValue");
        self.palette.argument = Some(("remote.routeValue", prompt));
        self.palette.remote_route = Some(input);
        self.palette.edit_query(value);
        self.ensure_focus(cx).focus(window);
        cx.notify();
    }

    pub(in crate::root) fn submit_remote_route(&mut self, value: &str) -> Result<(), String> {
        let input = self
            .palette
            .remote_route
            .clone()
            .ok_or("接続経路が見つかりませんでした")?;
        match input {
            RouteInput::Pair(host) => {
                let (origin, code) = links::parse_link_url(value)?;
                let port = remote::link_port(&origin)?;
                self.pair_remote(
                    format!("ssh-{}-{port}", host.alias),
                    Route::ssh(&host, port),
                    code,
                )
            }
            RouteInput::Url(edit, kind) => self.verify_and_save_remote_route(edit, Route::Url {
                kind,
                origin: remote::route_origin(value)?,
            }),
            RouteInput::Ssh(edit, host) => {
                let port = value
                    .trim()
                    .parse::<u16>()
                    .ok()
                    .filter(|port| *port > 0)
                    .ok_or("接続サーバーのポートを読み取れませんでした")?;
                self.verify_and_save_remote_route(edit, Route::ssh(&host, port))
            }
        }
    }

    fn change_remote_routes(
        &mut self,
        edit: RouteEdit,
        change: RouteChange,
        cx: &mut Context<Self>,
    ) {
        cx.spawn(async move |this, cx| {
            let result = cx.background_executor().spawn(async move {
                Self::save_remote_routes(&edit, change)
            }).await;
            let _ = this.update(cx, |root, cx| {
                root.last_error = result.and_then(|()| root.apply_remote_routes()).err();
                cx.notify();
            });
        }).detach();
    }

    fn verify_and_save_remote_route(&mut self, edit: RouteEdit, route: Route) -> Result<(), String> {
        self.queue_remote(move || {
            remote::RemoteAgent::verify_route(&route, &edit.token)?;
            Self::save_remote_routes(&edit, RouteChange::Save(route))?;
            Ok(Box::new(Self::apply_remote_routes))
        })
    }

    fn save_remote_routes(edit: &RouteEdit, change: RouteChange) -> Result<(), String> {
        links::save_routes(&edit.pc, &edit.token, |routes| {
            let index = edit
                .previous
                .as_ref()
                .map(|previous| {
                    routes
                        .iter()
                        .position(|route| route == previous)
                        .ok_or("接続経路が見つかりませんでした")
                })
                .transpose()?;
            match change {
                RouteChange::Save(route) => {
                    if routes
                        .iter()
                        .enumerate()
                        .any(|(i, other)| Some(i) != index && *other == route)
                    {
                        return Err("同じ接続経路を追加できませんでした".into());
                    }
                    if let Some(index) = index {
                        routes[index] = route;
                    } else {
                        routes.push(route);
                    }
                }
                RouteChange::Move(direction) => {
                    if let Some(index) = index {
                        if let Some(other) = index
                            .checked_add_signed(direction)
                            .filter(|&other| other < routes.len())
                        {
                            routes.swap(index, other);
                        }
                    }
                }
                RouteChange::Remove => {
                    if let Some(index) = index {
                        routes.remove(index);
                    }
                }
            }
            Ok(())
        })
    }

    fn apply_remote_routes(&mut self) -> Result<(), String> {
        self.set_remotes(links::remotes()?);
        self.settings.ssh_candidates = None;
        Ok(())
    }

    fn switch_remote_route(&mut self, id: &str, route: &Route) {
        if let Some(panel) = self.remotes.iter_mut().find(|panel| panel.remote.id == id) {
            if panel.remote.routes().contains(route) && !panel.uses_route(route) {
                let was_connected = panel.connected();
                panel.switch_route(route.clone());
                if was_connected && !panel.connected() {
                    self.cancel_watches_for_remote(id);
                }
            }
        }
    }

    pub(crate) fn render_ssh_candidates(
        &self,
        pc: Option<&str>,
        cx: &mut Context<Self>,
    ) -> Option<Div> {
        let candidates = self.settings.ssh_candidates.as_ref()?;
        if candidates.edit.as_ref().map(|edit| edit.pc.as_str()) != pc {
            return None;
        }
        let theme = Theme::current();
        let lang = self.fill.prefs.language;
        let mut list = div().flex().flex_col().gap_1().min_w_0();
        match &candidates.hosts {
            Err(error) => {
                list = list.child(hint(hisyocode_core::i18n::format_error(lang, error), theme))
            }
            Ok(hosts) if hosts.is_empty() => {
                list = list.child(hint(self.label("SSH ホストが見つかりませんでした"), theme))
            }
            Ok(hosts) => {
                for (index, host) in hosts.iter().enumerate() {
                    let server = match &host.user {
                        Some(user) => format!("{user}@{}:{}", host.hostname, host.port),
                        None => format!("{}:{}", host.hostname, host.port),
                    };
                    let endpoint = match &host.proxy_jump {
                        Some(jump) => format!("{jump} → {server}"),
                        None => server,
                    };
                    let label = format!("{} · {endpoint}", host.alias);
                    let selected = host.clone();
                    let edit = candidates.edit.clone();
                    list = list.child(
                        control_button(format!("ssh-candidate-{index}"), label, false, theme)
                            .on_click(cx.listener(move |root, _: &ClickEvent, window, cx| {
                                let input = match &edit {
                                    Some(edit) => RouteInput::Ssh(edit.clone(), selected.clone()),
                                    None => RouteInput::Pair(selected.clone()),
                                };
                                root.edit_remote_route(input, window, cx);
                            })),
                    );
                }
            }
        }
        Some(list.child(
            control_button("ssh-candidates-close", self.label("閉じる"), false, theme).on_click(
                cx.listener(|root, _: &ClickEvent, _, cx| {
                    root.settings.ssh_candidates = None;
                    cx.notify();
                }),
            ),
        ))
    }

    fn route_switch_button(
        &self,
        remote: &RemotePanel,
        route: &Route,
        index: usize,
        label: String,
        cx: &mut Context<Self>,
    ) -> gpui::Stateful<Div> {
        let id = remote.remote.id.clone();
        let active = remote.uses_route(route);
        let destination = route.destination();
        let route = route.clone();
        control_button(
            format!("remote-switch-{id}-{index}"),
            label,
            active,
            Theme::current(),
        )
        .tooltip(theme::tooltip(destination))
        .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
            root.switch_remote_route(&id, &route);
            cx.notify();
        }))
    }

    pub(in crate::root) fn destination_route_buttons(
        &self,
        id: &str,
        cx: &mut Context<Self>,
    ) -> Option<Div> {
        let remote = self.remotes.iter().find(|remote| remote.remote.id == id)?;
        let routes = remote.remote.routes();
        if routes.len() == 1 && remote.connected() {
            return None;
        }
        Some(
            div()
                .flex()
                .flex_wrap()
                .gap_1()
                .children(routes.iter().enumerate().map(|(index, route)| {
                    self.route_switch_button(
                        remote,
                        route,
                        index,
                        route.display(self.fill.prefs.language),
                        cx,
                    )
                })),
        )
    }

    pub(crate) fn render_remote_route_settings(
        &self,
        remote: &RemotePanel,
        cx: &mut Context<Self>,
    ) -> Div {
        let theme = Theme::current();
        let id = &remote.remote.id;
        let routes = remote.remote.routes();
        let count = routes.len();
        let add = RouteEdit {
            pc: id.clone(),
            token: remote.remote.token.clone(),
            previous: None,
        };
        let add_ssh = add.clone();
        let mut add_options = UrlRouteKind::ALL
            .into_iter()
            .map(|kind| {
                let add = add.clone();
                ui::menu_row(
                    kind.label(),
                    None,
                    self.label(kind.label()),
                    false,
                    true,
                    theme,
                )
                .on_click(cx.listener(move |root, _: &ClickEvent, window, cx| {
                    root.edit_remote_route(RouteInput::Url(add.clone(), kind), window, cx);
                }))
                .into_any_element()
            })
            .collect::<Vec<_>>();
        add_options.push(
            ui::menu_row(
                "ssh-add",
                None,
                self.label("SSH 設定から候補を見る"),
                false,
                true,
                theme,
            )
            .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                root.settings.menu = None;
                root.discover_ssh_hosts(Some(add_ssh.clone()), cx);
            }))
            .into_any_element(),
        );
        div()
            .flex()
            .flex_col()
            .min_w_0()
            .children(routes.iter().enumerate().map(|(index, route)| {
                let edit = RouteEdit {
                    pc: id.clone(),
                    token: remote.remote.token.clone(),
                    previous: Some(route.clone()),
                };
                let change = edit.clone();
                let route_kind = match route {
                    Route::Url { kind, .. } => Some(*kind),
                    _ => None,
                };
                let mut controls = div()
                    .flex()
                    .flex_wrap()
                    .justify_end()
                    .gap_1()
                    .child(self.route_switch_button(
                        remote,
                        route,
                        index,
                        self.label("この経路でつなぐ").into(),
                        cx,
                    ))
                    .child(
                        control_button(
                            format!("remote-edit-{id}-{index}"),
                            self.label("編集"),
                            false,
                            theme,
                        )
                        .on_click(cx.listener(
                            move |root, _: &ClickEvent, window, cx| {
                                if let Some(kind) = route_kind {
                                    root.edit_remote_route(
                                        RouteInput::Url(change.clone(), kind),
                                        window,
                                        cx,
                                    );
                                } else {
                                    root.discover_ssh_hosts(Some(change.clone()), cx);
                                }
                            },
                        )),
                    );
                for (action, label, available) in [
                    (-1, "上に移動", index > 0),
                    (1, "下に移動", index + 1 < count),
                    (0, "削除", count > 1),
                ] {
                    if available {
                        let edit = edit.clone();
                        controls = controls.child(
                            control_button(
                                format!("remote-route-{action}-{id}-{index}"),
                                self.label(label),
                                false,
                                theme,
                            )
                            .on_click(cx.listener(
                                move |root, _: &ClickEvent, _, cx| {
                                    let operation = if action == 0 {
                                        RouteChange::Remove
                                    } else {
                                        RouteChange::Move(action)
                                    };
                                    root.change_remote_routes(edit.clone(), operation, cx);
                                },
                            )),
                        );
                    }
                }
                let title = format!(
                    "{} · {}",
                    self.label(if index == 0 {
                        "主経路"
                    } else {
                        "代替経路"
                    }),
                    self.label(route.kind_label())
                );
                setting_row(title, &route.destination(), controls, theme)
            }))
            .child(
                div()
                    .flex()
                    .justify_end()
                    .child(crate::settings::settings_menu(
                        &format!("remote-route-add-{id}"),
                        self.label("接続経路を追加"),
                        div().child(self.label("接続経路を追加")),
                        add_options,
                        &self.settings,
                        theme,
                        cx,
                    )),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::remote::RemoteState;
    use hisyocode_core::ui_prefs::UiLanguage;

    #[test]
    fn route_verification_does_not_block_removal_or_restore_deleted_routes() {
        use hisyocode_server::{http, link_identity::Challenge};
        use std::net::{Ipv4Addr, TcpListener};
        use std::sync::mpsc;
        use std::time::Duration;

        let home = tempfile::tempdir().unwrap();
        let (_, token) = links::issue_at(&home.path().join(".hisyocode/links.json"), "test PC").unwrap();
        let server_links = links::list_at_home(home.path()).unwrap();
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let new_route = Route::direct(format!("http://{}", listener.local_addr().unwrap()));
        let primary = Route::direct("http://primary:17475".into());
        let first = Route::direct("http://remove-during:17475".into());
        let second = Route::direct("http://remove-after:17475".into());
        let pc = "route-edit-race";
        links::add_remote(links::Remote {
            id: pc.into(), name: pc.into(), origin: primary.destination(), token: token.clone(),
            routes: vec![primary.clone(), first.clone(), second.clone()],
        }).unwrap();

        let (started, verifying) = mpsc::channel();
        let (release, resume) = mpsc::channel();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            let request = http::read_request(&mut stream).unwrap();
            let challenge: Challenge = serde_json::from_slice(&request.body).unwrap();
            started.send(()).unwrap();
            resume.recv_timeout(Duration::from_secs(5)).unwrap();
            let proof = serde_json::to_vec(&challenge.prove(&server_links).unwrap()).unwrap();
            http::write_response(&mut stream, 200, "OK", "application/json", &proof).unwrap();
        });
        let edit = |previous| RouteEdit { pc: pc.into(), token: token.clone(), previous };
        let mut root = RootView::with_sessions(Vec::new());
        root.apply_remote_routes().unwrap();
        root.verify_and_save_remote_route(edit(None), new_route.clone()).unwrap();
        let job = root.take_remote_job().unwrap();
        let add = std::thread::spawn(job);
        verifying.recv_timeout(Duration::from_secs(5)).unwrap();

        let (deleted, result) = mpsc::channel();
        let remove_first = edit(Some(first.clone()));
        let delete = std::thread::spawn(move || {
            deleted.send(RootView::save_remote_routes(&remove_first, RouteChange::Remove)).unwrap();
        });
        let deletion_during_verification = result.recv_timeout(Duration::from_secs(1));
        release.send(()).unwrap();
        deletion_during_verification.expect("deletion waited for network verification").unwrap();
        delete.join().unwrap();
        let finish_add = add.join().unwrap().unwrap();
        server.join().unwrap();

        RootView::save_remote_routes(&edit(Some(second)), RouteChange::Remove).unwrap();
        root.apply_remote_routes().unwrap();
        finish_add(&mut root).unwrap();
        let expected = [primary, new_route];
        assert_eq!(root.remotes.iter().find(|panel| panel.remote.id == pc).unwrap().remote.routes(), expected);
        assert_eq!(links::remotes().unwrap().iter().find(|remote| remote.id == pc).unwrap().routes(), expected);
        links::remove_remote(pc).unwrap();
    }

    #[gpui::test]
    fn remote_language_location_picker_displays_connection_routes(cx: &mut gpui::TestAppContext) {
        let first = Route::direct("http://192.168.0.10:17475".into());
        let second = Route::direct("http://100.64.0.10:17475".into());
        let alternate = second.clone();
        let (view, cx) = cx.add_window_view(|_, _| {
            let mut root = RootView::with_sessions(Vec::new());
            root.fill.prefs.language = UiLanguage::En;
            let mut remote = RemotePanel::new(links::Remote {
                id: "lab".into(),
                name: "Lab".into(),
                origin: "http://192.168.0.10:17475".into(),
                token: "test".into(),
                routes: vec![first.clone(), second],
            });
            remote.state = RemoteState::Connected;
            root.remotes.push(remote);
            root.dispatch("composer.locationPicker").unwrap();
            root
        });
        cx.simulate_resize(gpui::size(gpui::px(1200.), gpui::px(800.)));
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        assert!(cx.debug_bounds("location-picker-popup").is_some());
        let switch = cx.debug_bounds("remote-switch-lab-1").unwrap();
        view.read_with(cx, |root, _| {
            let remote = &root.remotes[0];
            assert_eq!(
                remote.destination_label(
                    &hisyocode_core::agent::location::Location::Native,
                    UiLanguage::En
                ),
                "Lab · Connected · LAN · http://192.168.0.10:17475"
            );
        });
        cx.simulate_click(switch.center(), gpui::Modifiers::default());
        view.update(cx, |root, _| {
            assert_eq!(
                root.remotes[0].connection_summary(UiLanguage::En),
                "Reconnecting"
            );
            assert_eq!(root.remotes[0].remote.routes()[1], alternate);
        });
    }
}
