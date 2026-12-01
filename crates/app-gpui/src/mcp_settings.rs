//! 共有とアクセス。接続手順とデスクトップでの OAuth 承認。

use std::time::{SystemTime, UNIX_EPOCH};

use gpui::prelude::*;
use gpui::{div, px, rgb, ClickEvent, ClipboardItem, Context, IntoElement, ParentElement, Styled};
use hisyocode_server::mcp_auth::{Authorization, Grant, PendingApproval, Scope};

use crate::{
    root::RootView,
    settings::{control_button, Page, Settings},
    theme::Theme,
};

const DEFAULT_MCP_PORT: u16 = 17475;

pub(crate) struct McpSettings {
    pub auth: Authorization,
    pub pending: Option<PendingApproval>,
    pub issued: Option<String>,
    pub tailnet: Option<Tailnet>,
    tailnet_check: Option<u64>,
    use_https: bool,
    use_bearer: bool,
    app: Client,
    scope: Scope,
}

impl McpSettings {
    pub(crate) fn new() -> Self {
        Self {
            auth: Authorization::persisted(&hisyocode_core::sys::home_dir()),
            pending: None,
            issued: None,
            tailnet: None,
            tailnet_check: None,
            use_https: false,
            use_bearer: false,
            app: Client::Claude,
            scope: Scope::Read,
        }
    }

    pub(crate) fn select_client(&mut self, id: Option<&str>) {
        self.app = match id {
            Some("hermes") => Client::Hermes,
            Some("muse") => Client::Muse,
            Some("grok") => Client::Grok,
            _ => Client::Other,
        };
        self.issued = None;
    }

    fn select_scope(&mut self, scope: Scope) {
        if self.scope != scope {
            self.scope = scope;
            self.issued = None;
        }
    }
}

pub(crate) struct Tailnet {
    pub origin: String,
    pub https_enabled: bool,
    pub(crate) ip: Option<String>,
}

pub(crate) fn detect_tailnet() -> Option<(std::path::PathBuf, Tailnet)> {
    let cli = hisyocode_core::bridge::tailscale_bin()?;
    let output = hisyocode_core::sys::cmd(&cli).args(["status", "--json"]).output().ok()?;
    if !output.status.success() {
        return None;
    }
    Some((cli, parse_tailnet(&output.stdout)?))
}

pub(crate) fn check_tailnet(root: &mut RootView, cx: &mut Context<RootView>) {
    let generation = root.settings.data_generation;
    if root.settings.mcp.tailnet_check == Some(generation) {
        return;
    }
    root.settings.mcp.tailnet_check = Some(generation);
    cx.spawn(async move |this, cx| {
        let detected = cx.background_executor().spawn(async move {
            detect_tailnet().map(|(_, tailnet)| tailnet)
        }).await;
        let _ = this.update(cx, |root, cx| {
            if root.settings.mcp.tailnet_check != Some(generation) {
                return;
            }
            root.settings
                .mcp
                .auth
                .set_https_origin(detected.as_ref().map(|tailnet| tailnet.origin.clone()));
            root.settings.mcp.tailnet = detected;
            cx.notify();
        });
    })
    .detach();
}

fn parse_tailnet(bytes: &[u8]) -> Option<Tailnet> {
    let status: serde_json::Value = serde_json::from_slice(bytes).ok()?;
    if status["BackendState"] != "Running" {
        return None;
    }
    let this = &status["Self"];
    let host = this["DNSName"].as_str()?.trim_end_matches('.');
    if !host.ends_with(".ts.net")
        || !host.split('.').all(|label| {
            !label.is_empty()
                && label
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || c == b'-')
        })
    {
        return None;
    }
    let ip = this["TailscaleIPs"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|ip| ip.as_str())
        .find(|ip| ip.parse::<std::net::Ipv4Addr>().is_ok())
        .map(str::to_owned);
    Some(Tailnet {
        origin: format!("https://{}", host.to_ascii_lowercase()),
        https_enabled: this["CapMap"].get("https").is_some()
            || this["Capabilities"].as_array().is_some_and(|caps| caps.iter().any(|cap| cap == "https")),
        ip,
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Client {
    Claude,
    Codex,
    Hermes,
    Grok,
    Muse,
    Other,
}

impl Client {
    const ALL: [Self; 6] = [
        Self::Claude,
        Self::Codex,
        Self::Hermes,
        Self::Grok,
        Self::Muse,
        Self::Other,
    ];

    fn label(self) -> &'static str {
        match self {
            Self::Claude => "Claude Code",
            Self::Codex => "Codex",
            Self::Hermes => "Hermes Agent",
            Self::Grok => "Grok Bot",
            Self::Muse => "Muse",
            Self::Other => "その他の MCP クライアント",
        }
    }

    fn steps(self, url: &str, oauth: bool) -> Vec<(&'static str, String)> {
        let add = "ターミナルで登録";
        let sign_in = "ログイン";
        let paste = "チャットに貼るメッセージ";
        if oauth {
            match self {
                Self::Claude => vec![(add, format!("claude mcp add --transport http hisyocode {url}")),
                    (sign_in, "claude mcp login hisyocode".into())],
                Self::Codex => vec![(add, format!("codex mcp add hisyocode --url {url}")),
                    ("必要なときだけログイン", "codex mcp login hisyocode".into())],
                Self::Hermes => vec![(add, format!("hermes mcp add hisyocode --url {url} --auth oauth")),
                    (sign_in, "hermes mcp login hisyocode".into())],
                Self::Grok | Self::Muse => vec![(paste, format!(
                    "hisyocode を MCP サーバーとして追加してください。接続先は {url}、トランスポートは Streamable HTTP、認証は OAuth です。サインイン用のリンクが出たら教えてください。ブラウザで権限を選び、hisyocode の画面で承認します。"
                ))],
                Self::Other => vec![("Streamable HTTP の URL", url.into()),
                    (sign_in, "クライアントで OAuth 接続を開始し、ブラウザと hisyocode で承認".into())],
            }
        } else {
            match self {
                Self::Claude => vec![(add, format!(r#"claude mcp add --transport http hisyocode {url} --header "Authorization: Bearer YOUR_TOKEN""#))],
                Self::Codex => vec![(add, format!("codex mcp add hisyocode --url {url} --bearer-token-env-var HISYOCODE_MCP_TOKEN")),
                    ("環境変数", "発行したトークンを HISYOCODE_MCP_TOKEN に入れて Codex を起動".into())],
                Self::Hermes => vec![(add, format!("hermes mcp add hisyocode --url {url} --auth header")),
                    ("登録時の入力", "求められたら発行したトークンを入力".into())],
                Self::Grok | Self::Muse => vec![(paste, format!(
                    "hisyocode を MCP サーバーとして追加してください。接続先は {url}、トランスポートは Streamable HTTP です。認証用の Authorization: Bearer ヘッダーは接続設定の秘密情報欄から入力します。"
                ))],
                Self::Other => vec![("Streamable HTTP の URL", url.into()), ("ヘッダー", "Authorization: Bearer YOUR_TOKEN".into())],
            }
        }
    }
}

fn copy(
    id: String,
    value: String,
    theme: Theme,
    cx: &mut Context<RootView>,
) -> gpui::Stateful<gpui::Div> {
    control_button(id, "コピー", false, theme).on_click(cx.listener(
        move |root, _: &ClickEvent, _, cx| {
            cx.write_to_clipboard(ClipboardItem::new_string(value.clone()));
            root.fill.note("コピーした");
            cx.notify();
        },
    ))
}

fn line(text: impl Into<gpui::SharedString>, theme: Theme) -> gpui::Div {
    div()
        .text_size(crate::theme::TEXT_XS)
        .text_color(rgb(theme.fg[1]))
        .child(text.into())
}

fn title(text: &'static str) -> gpui::Div {
    div()
        .text_size(crate::theme::TEXT_SM)
        .font_weight(gpui::FontWeight::SEMIBOLD)
        .child(text)
}

fn card(theme: Theme) -> gpui::Div {
    div()
        .flex()
        .flex_col()
        .gap_2()
        .p_3()
        .rounded(crate::theme::R_MD)
        .border_1()
        .border_color(rgb(theme.line))
        .bg(rgb(theme.card))
}

fn copy_row(
    id: String,
    label: &'static str,
    value: String,
    theme: Theme,
    cx: &mut Context<RootView>,
) -> impl IntoElement {
    div()
        .flex()
        .items_start()
        .gap_3()
        .rounded(crate::theme::R_SM)
        .bg(rgb(theme.bg[1]))
        .px_3()
        .py_2()
        .child(
            div()
                .flex()
                .flex_1()
                .min_w_0()
                .flex_col()
                .gap_1()
                .child(line(label, theme))
                .child(div().text_size(crate::theme::TEXT_XS).child(value.clone())),
        )
        .child(copy(id, value, theme, cx))
}

pub(crate) fn relative_age(time: u64) -> String {
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs();
    let age = now.saturating_sub(time);
    match age {
        0..60 => "たった今".into(),
        60..3600 => format!("{} 分前", age / 60),
        3600..86400 => format!("{} 時間前", age / 3600),
        _ => format!("{} 日前", age / 86400),
    }
}

fn token_row(grant: Grant, theme: Theme, cx: &mut Context<RootView>) -> impl IntoElement {
    let last_used = grant.last_used.map(relative_age).unwrap_or_else(|| "使用履歴なし".into());
    let id = grant.id;
    div()
        .flex()
        .items_center()
        .gap_2()
        .border_t_1()
        .border_color(rgb(theme.line))
        .pt_2()
        .child(div().flex_1().min_w_0().child(grant.client_name))
        .child(line(
            format!("{} · {}", grant.scope.label(), last_used),
            theme,
        ))
        .child(
            control_button(format!("mcp-revoke-{id}"), "取り消し", false, theme).on_click(
                cx.listener(move |root, _: &ClickEvent, _, cx| {
                    root.last_error = root
                        .settings
                        .mcp
                        .auth
                        .revoke(&id)
                        .err()
                        .map(|_| "接続を取り消せない".into());
                    root.settings.mcp.issued = None;
                    cx.notify();
                }),
            ),
        )
}

fn url_for(settings: &Settings) -> (String, bool) {
    let mcp = &settings.mcp;
    if !settings.lan && mcp.use_https {
        if let Some(tailnet) = &mcp.tailnet {
            return (format!("{}/mcp", tailnet.origin), true);
        }
    }
    let host = settings.share_host().unwrap_or_else(|| "127.0.0.1".into());
    (
        format!(
            "http://{host}:{}/mcp",
            settings.listen_port().unwrap_or(DEFAULT_MCP_PORT)
        ),
        !settings.lan,
    )
}

pub(crate) fn element(
    root: &RootView,
    theme: Theme,
    cx: &mut Context<RootView>,
) -> impl IntoElement {
    let settings = &root.settings;
    let mcp = &settings.mcp;
    let (url, oauth_available) = url_for(settings);
    let oauth = oauth_available && !mcp.use_bearer;
    let running = settings.is_running();
    let grants = mcp.auth.grants(SystemTime::now());
    let serve_command = format!(
        "tailscale serve --bg {}",
        settings.listen_port().unwrap_or(DEFAULT_MCP_PORT)
    );
    let mut reach = card(theme)
        .child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .child(title("接続サーバー"))
                .child(
                    control_button(
                        "mcp-server",
                        if running { "停止" } else { "起動" },
                        running,
                        theme,
                    )
                    .on_click(cx.listener(
                        move |root, _: &ClickEvent, _, cx| {
                            let _ = root.dispatch(if running {
                                "settings.stop"
                            } else {
                                "settings.start"
                            });
                            cx.notify();
                        },
                    )),
                ),
        )
        .child(
            div()
                .flex()
                .flex_wrap()
                .gap_2()
                .children(
                    [("この PC だけ", false), ("同じネットワーク", true)]
                        .into_iter()
                        .map(|(label, lan)| {
                            control_button(
                                format!("mcp-network-{lan}"),
                                label,
                                settings.lan == lan,
                                theme,
                            )
                            .on_click(cx.listener(
                                move |root, _: &ClickEvent, _, cx| {
                                    if root.settings.lan != lan {
                                        let _ = root.dispatch("settings.toggleLan");
                                    }
                                    cx.notify();
                                },
                            ))
                        }),
                )
                .when_some(mcp.tailnet.as_ref().filter(|_| !settings.lan), |row, _| {
                    row.child(
                        control_button("mcp-https", "Tailscale HTTPS", mcp.use_https, theme)
                            .on_click(cx.listener(|root, _: &ClickEvent, _, cx| {
                                root.settings.mcp.use_https = !root.settings.mcp.use_https;
                                cx.notify();
                            })),
                    )
                }),
        );
    if settings.lan {
        reach = reach.child(div().flex().flex_wrap().gap_2().children(
            settings.lan_ips.iter().enumerate().map(|(index, ip)| {
                let label = if mcp.tailnet.as_ref().and_then(|tail| tail.ip.as_ref()) == Some(ip) {
                    format!("tailnet · {ip}")
                } else {
                    ip.clone()
                };
                control_button(
                    format!("mcp-ip-{index}"),
                    label,
                    settings.selected_lan == index,
                    theme,
                )
                .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                    if let Some(supervisor) = root.live.supervisor_handle() {
                        root.settings.select_lan(index, supervisor);
                    }
                    cx.notify();
                }))
            }),
        ));
    }
    reach = reach.when_some(settings.error.as_ref(), |parent, error| parent.child(line(error.clone(), theme)))
        .when(!settings.lan || settings.share_host().is_some(), |parent| parent.child(copy_row("mcp-url".into(), "MCP URL", url.clone(), theme, cx)))
        .when(mcp.use_https && !settings.lan && mcp.tailnet.is_some(), |parent| parent
            .child(copy_row("mcp-serve".into(), "この PC のターミナルで実行", serve_command, theme, cx)));

    let apps = card(theme).child(div().flex().items_center().justify_between().gap_2()
        .child(title("つなぐアプリ"))
        .when(oauth_available, |row| row.child(div().flex().gap_2()
            .children([("OAuth", false), ("Bearer トークン", true)].into_iter().map(|(label, bearer)| {
                control_button(format!("mcp-auth-{bearer}"), label, mcp.use_bearer == bearer, theme)
                    .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                        root.settings.mcp.use_bearer = bearer;
                        cx.notify();
                    }))
            })))))
        .child(div().flex().flex_wrap().gap_2().children(Client::ALL.into_iter().enumerate().map(|(index, app)| {
            control_button(format!("mcp-app-{index}"), app.label(), mcp.app == app, theme)
                .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                    root.settings.mcp.app = app;
                    root.settings.mcp.issued = None;
                    cx.notify();
                }))
        })))
        .when(!settings.lan || settings.share_host().is_some(), |parent| parent
            .children(mcp.app.steps(&url, oauth).into_iter().enumerate().map(|(index, (label, value))| {
                copy_row(format!("mcp-step-{index}"), label, value, theme, cx)
            })))
        .when(oauth, |parent| parent.child(line("ブラウザで権限を選び、この画面で承認（30 日有効）", theme)));

    let mut tokens = card(theme)
        .child(title("トークン"))
        .child(
            div()
                .flex()
                .flex_wrap()
                .items_center()
                .gap_2()
                .children(Scope::ALL.into_iter().map(|scope| {
                    control_button(
                        format!("mcp-scope-{}", scope.as_str()),
                        scope.label(),
                        scope == mcp.scope,
                        theme,
                    )
                    .on_click(cx.listener(
                        move |root, _: &ClickEvent, _, cx| {
                            root.settings.mcp.select_scope(scope);
                            cx.notify();
                        },
                    ))
                }))
                .child(
                    control_button("mcp-issue", "トークンを発行", true, theme).on_click(
                        cx.listener(|root, _: &ClickEvent, _, cx| {
                            let mcp = &mut root.settings.mcp;
                            match mcp.auth.issue_bearer(
                                mcp.app.label(),
                                mcp.scope,
                                SystemTime::now(),
                            ) {
                                Ok(token) => {
                                    mcp.issued = Some(token);
                                    root.last_error = None;
                                }
                                Err(_) => {
                                    root.last_error = Some("トークンを発行できない".into());
                                }
                            }
                            cx.notify();
                        }),
                    ),
                ),
        )
        .child(line(mcp.scope.description(), theme));
    if let Some(token) = &mcp.issued {
        tokens = tokens
            .child(copy_row(
                "mcp-token-once".into(),
                "閉じる前にトークンをコピー",
                token.clone(),
                theme,
                cx,
            ))
            .child(
                control_button("mcp-hide-token", "閉じる", false, theme).on_click(cx.listener(
                    |root, _: &ClickEvent, _, cx| {
                        root.settings.mcp.issued = None;
                        cx.notify();
                    },
                )),
            );
    }
    let mut connections = card(theme).child(title("接続中のアプリ"));
    match grants {
        Ok(grants) => {
            let (oauth, bearer): (Vec<_>, Vec<_>) =
                grants.into_iter().partition(|grant| grant.oauth);
            connections =
                connections.children(oauth.into_iter().map(|grant| token_row(grant, theme, cx)));
            tokens = tokens.children(bearer.into_iter().map(|grant| token_row(grant, theme, cx)));
        }
        Err(_) => {
            connections = connections.child(line("接続一覧を読めない", theme));
        }
    }
    div()
        .id("sharing-access")
        .flex()
        .flex_col()
        .gap_3()
        .pt_4()
        .child(reach)
        .child(apps)
        .child(connections)
        .child(tokens)
}

pub(crate) fn approval(
    root: &RootView,
    theme: Theme,
    cx: &mut Context<RootView>,
) -> impl IntoElement {
    let mut layer = div();
    if let Some(pending) = root.settings.mcp.pending.clone() {
        layer = layer
            .absolute()
            .inset_0()
            .flex()
            .items_center()
            .justify_center()
            .child(
                crate::ui::scrim("mcp-approval-scrim", theme)
                    .id("mcp-approval-backdrop").absolute().inset_0().occlude(),
            )
            .child(
                div()
                    .id("mcp-approval")
                    .occlude()
                    .w(px(480.))
                    .max_w_full()
                    .child(
                        crate::ui::surface_motion("mcp-approval-motion", crate::ui::modal_surface(theme)
                            .child(title("MCP の接続を承認"))
                            .child(div().child(pending.client_name.clone()))
                            .child(line(
                                format!(
                                    "{} · {}",
                                    pending.scope.label(),
                                    pending.scope.description()
                                ),
                                theme,
                            ))
                            .child(line(format!("戻り先 {}", pending.redirect_uri), theme))
                            .child(line(
                                format!(
                                    "確認コード {} · ブラウザの表示と照合",
                                    pending.display_code()
                                ),
                                theme,
                            ))
                            .child(div().flex().justify_end().gap_2().children(
                                [(false, "拒否"), (true, "承認")].into_iter().map(
                                    |(allow, label)| {
                                        let id = pending.id.clone();
                                        control_button(
                                            format!("mcp-approval-{allow}"),
                                            label,
                                            allow,
                                            theme,
                                        )
                                        .on_click(
                                            cx.listener(move |root, _: &ClickEvent, _, cx| {
                                                let mcp = &mut root.settings.mcp;
                                                root.last_error = mcp
                                                    .auth
                                                    .decide(&id, allow, SystemTime::now())
                                                    .err()
                                                    .map(str::to_owned);
                                                mcp.pending = None;
                                                if !root.settings.open && allow {
                                                    let _ = root.dispatch("mcp.sharing");
                                                } else if root.settings.open && allow {
                                                    root.hermes.editing = None;
                                                    root.settings.select_page(Page::Sharing);
                                                }
                                                cx.notify();
                                            }),
                                        )
                                    },
                                ),
                            )), crate::theme::MOTION_BASE, crate::theme::MOTION_SHIFT),
                    ),
            );
    }
    layer
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn switching_scope_hides_the_previous_bearer_token() {
        let mut mcp = McpSettings::new();
        mcp.select_scope(Scope::Full);
        mcp.issued = Some("issued-for-full-access".into());
        mcp.select_scope(Scope::Full);
        assert!(mcp.issued.is_some());
        mcp.select_scope(Scope::Read);
        assert_eq!(mcp.scope, Scope::Read);
        assert!(mcp.issued.is_none());
    }

    #[test]
    fn app_steps_fill_the_url_for_oauth_and_bearer() {
        let url = "https://example.ts.net/mcp";
        for app in Client::ALL {
            for oauth in [false, true] {
                let steps = app.steps(url, oauth);
                assert!(steps[0].1.contains(url), "{app:?} oauth={oauth}");
                assert!(!steps[0].1.contains("<url>"));
            }
        }
        assert_eq!(
            Client::Claude.steps(url, true)[0].1,
            format!("claude mcp add --transport http hisyocode {url}")
        );
        assert_eq!(
            Client::Codex.steps(url, true)[1].1,
            "codex mcp login hisyocode"
        );
        assert_eq!(
            Client::Hermes.steps(url, true)[0].1,
            format!("hermes mcp add hisyocode --url {url} --auth oauth")
        );
        assert!(Client::Grok.steps(url, true)[0].1.contains("OAuth"));
        assert!(Client::Muse.steps(url, false)[0].1.contains("Bearer"));
    }

    #[test]
    fn tailscale_status_supplies_a_safe_https_host() {
        let tail = parse_tailnet(br#"{"BackendState":"Running","Self":{"DNSName":"host.test.ts.net.","TailscaleIPs":["100.64.1.2"]}}"#).unwrap();
        assert_eq!(tail.origin, "https://host.test.ts.net");
        assert_eq!(tail.ip.as_deref(), Some("100.64.1.2"));
        assert!(parse_tailnet(
            br#"{"BackendState":"Running","Self":{"DNSName":"http://bad.test.ts.net"}}"#
        )
        .is_none());
    }
}
