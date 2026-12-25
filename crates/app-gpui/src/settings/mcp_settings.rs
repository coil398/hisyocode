//! 外部アプリ連携。接続手順とデスクトップでの OAuth 承認。

use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use gpui::prelude::*;
use gpui::{div, rgb, ClickEvent, ClipboardItem, Context, IntoElement, ParentElement, Styled};
use hisyocode_server::mcp::mcp_auth::{Authorization, Grant, PendingApproval, Scope};

use crate::{
    root::RootView,
    settings::{control_button, section_label, setting_row, Page, Settings},
    theme::{self, Theme},
    ui,
};

const DEFAULT_MCP_PORT: u16 = 17475;

pub(crate) struct McpSettings {
    pub auth: Authorization,
    pub pending: Option<PendingApproval>,
    pub issued: Option<String>,
    pub tailnet: Option<Tailnet>,
    tailnet_check: TailnetCheck,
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
            tailnet_check: TailnetCheck::default(),
            use_https: false,
            use_bearer: false,
            app: Client::Claude,
            scope: Scope::Read,
        }
    }

    fn accept_tailnet(&mut self, detected: Result<Option<Tailnet>, String>, allow_https: bool, now: Instant) -> bool {
        self.tailnet_check.finish(matches!(detected, Ok(Some(_))), now);
        let detected = match detected {
            Ok(detected) => detected,
            Err(error) => {
                hisyocode_core::dlog::err("mcp.tailnet", &error);
                return false;
            }
        };
        // 外部接続を受け付ける状態でローカルの Tailscale が確認できたときだけ許可する。
        // 既存の Serve 設定や MCP の認証は変更しない。
        self.auth.set_https_origin(detected.as_ref().filter(|_| allow_https).map(|tailnet| tailnet.origin.clone()));
        if self.tailnet == detected {
            return false;
        }
        self.tailnet = detected;
        true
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

#[derive(PartialEq, Eq)]
pub(crate) struct Tailnet {
    pub origin: String,
    pub https_enabled: bool,
    pub(crate) ip: Option<String>,
}

/// Tailscale が無い、またはつながっていないと分かったときは `Ok(None)`。
fn read_tailnet() -> Result<Option<(std::path::PathBuf, Tailnet)>, String> {
    let Some(cli) = hisyocode_core::sys::tailscale_bin() else { return Ok(None) };
    let output = hisyocode_core::sys::cmd(&cli).args(["status", "--json"]).output().map_err(|error| error.to_string())?;
    if !output.status.success() {
        return Err(String::from_utf8_lossy(&output.stderr).trim().to_owned());
    }
    Ok(parse_tailnet(&output.stdout)?.map(|tailnet| (cli, tailnet)))
}

pub(crate) fn detect_tailnet() -> Option<(std::path::PathBuf, Tailnet)> {
    read_tailnet().ok().flatten()
}

#[derive(Default)]
struct TailnetCheck {
    checking: bool,
    ui_generation: Option<u64>,
    next_refresh: Option<Instant>,
}

impl TailnetCheck {
    fn begin(&mut self, generation: Option<u64>, now: Instant) -> bool {
        let opened_settings = generation.is_some() && self.ui_generation != generation;
        if self.checking || (!opened_settings && self.next_refresh.is_some_and(|next| now < next)) {
            return false;
        }
        self.checking = true;
        if opened_settings {
            self.ui_generation = generation;
        }
        true
    }

    fn finish(&mut self, found: bool, now: Instant) {
        self.checking = false;
        self.next_refresh = Some(now + if found { Duration::from_secs(30) } else { Duration::from_secs(5) });
    }
}

pub(crate) fn check_tailnet(root: &mut RootView, cx: &mut Context<RootView>) {
    let generation = root.settings.data_generation;
    refresh_tailnet(root, Some(generation), cx);
}

pub(crate) fn poll_tailnet(root: &mut RootView, cx: &mut Context<RootView>) {
    refresh_tailnet(root, None, cx);
}

fn refresh_tailnet(root: &mut RootView, generation: Option<u64>, cx: &mut Context<RootView>) {
    if !root.settings.mcp.tailnet_check.begin(generation, Instant::now()) {
        return;
    }
    cx.spawn(async move |this, cx| {
        let detected = cx.background_executor().spawn(async move {
            read_tailnet().map(|found| found.map(|(_, tailnet)| tailnet))
        }).await;
        let _ = this.update(cx, |root, cx| {
            let allow_https = root.settings.supports_mcp_https();
            if root.settings.mcp.accept_tailnet(detected, allow_https, Instant::now()) {
                cx.notify();
            }
            if !cfg!(test) {
                root.settings.maybe_start_late_tailnet(cx);
            }
        });
    })
    .detach();
}

fn parse_tailnet(bytes: &[u8]) -> Result<Option<Tailnet>, String> {
    let status: serde_json::Value = serde_json::from_slice(bytes).map_err(|error| error.to_string())?;
    if status["BackendState"] != "Running" {
        return Ok(None);
    }
    let this = &status["Self"];
    let host = this["DNSName"].as_str().unwrap_or_default().trim_end_matches('.');
    if !host.ends_with(".ts.net")
        || !host.split('.').all(|label| {
            !label.is_empty()
                && label
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || c == b'-')
        })
    {
        return Ok(None);
    }
    let ip = this["TailscaleIPs"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|ip| ip.as_str())
        .find(|ip| ip.parse::<std::net::Ipv4Addr>().is_ok())
        .map(str::to_owned);
    Ok(Some(Tailnet {
        origin: format!("https://{}", host.to_ascii_lowercase()),
        https_enabled: this["CapMap"].get("https").is_some()
            || this["Capabilities"].as_array().is_some_and(|caps| caps.iter().any(|cap| cap == "https")),
        ip,
    }))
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
            root.fill.note("コピーしました");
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

fn copy_row(
    id: String,
    label: &'static str,
    description: &str,
    value: String,
    theme: Theme,
    cx: &mut Context<RootView>,
) -> impl IntoElement {
    let detail = (id != "mcp-token-once").then(|| value.clone());
    setting_row(label, description, copy(id, value, theme, cx)
        .when_some(detail, |button, detail| button.tooltip(theme::tooltip(detail))), theme)
}

pub(crate) fn relative_age(time: u64) -> String {
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_millis() as u64;
    hisyocode_core::session::relative_time(time.saturating_mul(1000), now)
}

fn token_row(grant: Grant, theme: Theme, cx: &mut Context<RootView>) -> gpui::Div {
    let mut info = grant.scope.label().to_owned();
    if let Some(last) = grant.last_used {
        info.push_str(&format!(" · {}", relative_age(last)));
    }
    let id = grant.id;
    setting_row(
        grant.client_name,
        &info,
        control_button(format!("mcp-revoke-{id}"), "取り消す", false, theme).on_click(cx.listener(
            move |root, _: &ClickEvent, _, cx| {
                root.last_error = root
                    .settings
                    .mcp
                    .auth
                    .revoke(&id)
                    .err()
                    .map(|_| "接続を取り消せません".into());
                root.settings.mcp.issued = None;
                cx.notify();
            },
        )),
        theme,
    )
}

fn url_for(settings: &Settings, https_origin: Option<&str>) -> (String, bool) {
    if settings.mcp.use_https {
        if let Some(origin) = https_origin {
            return (format!("{origin}/mcp"), true);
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
    let https_origin = mcp.tailnet.as_ref()
        .filter(|tailnet| settings.supports_mcp_https() && tailnet.https_enabled)
        .map(|tailnet| tailnet.origin.as_str());
    let (url, oauth_available) = url_for(settings, https_origin);
    let oauth = oauth_available && !mcp.use_bearer;
    let server_on = settings.server_toggle_on();
    let endpoint_visible = !settings.lan || settings.share_host().is_some()
        || (mcp.use_https && https_origin.is_some());
    let grants = mcp.auth.grants(SystemTime::now());
    let serve_command = format!(
        "tailscale serve --bg http://127.0.0.1:{}",
        settings.listen_port().unwrap_or(DEFAULT_MCP_PORT)
    );
    let network = ui::segment_control("mcp-network", theme);
    let choices = network.row([("この PC だけ", false), ("同じネットワーク", true)].map(
        |(label, lan)| {
            network
                .item(
                    ("mcp-network", lan as usize),
                    label,
                    settings.lan == lan,
                    true,
                )
                .debug_selector(move || format!("mcp-network-{lan}"))
                .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                    if root.settings.lan != lan {
                        let _ = root.dispatch("settings.toggleLan");
                    }
                    cx.notify();
                }))
        },
    ));
    let mut reach = div()
        .flex()
        .flex_col()
        .child(section_label("接続サーバー", theme))
        .child(
            setting_row("待ち受ける範囲", "", choices, theme)
                .border_b_1()
                .border_color(rgb(theme.line)),
        )
        .child(setting_row(
            "サーバーの状態",
            "",
            div()
                .flex()
                .items_center()
                .gap(theme::SP_2)
                .child(crate::settings::hint(
                    if settings.is_running() { "待ち受け中".into() } else { settings.status.clone() },
                    theme,
                ))
                .child(
                    control_button(
                        "mcp-server",
                        if server_on { "停止" } else { "起動" },
                        false,
                        theme,
                    )
                    .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                        let _ = root.dispatch(if server_on {
                            "settings.stop"
                        } else {
                            "settings.start"
                        });
                        cx.notify();
                    })),
                ),
            theme,
        ))
        .when(https_origin.is_some(), |row| {
            row.child(setting_row(
                "Tailscale HTTPS",
                "",
                crate::settings::toggle_switch(
                    "mcp-https",
                    "Tailscale HTTPS",
                    mcp.use_https,
                    theme,
                )
                .on_click(cx.listener(|root, _: &ClickEvent, _, cx| {
                    root.settings.mcp.use_https = !root.settings.mcp.use_https;
                    cx.notify();
                })),
                theme,
            ))
        });
    if settings.lan && !settings.lan_ips.is_empty() {
        reach = reach.child(setting_row("待ち受けるアドレス", "",
            div().flex().flex_wrap().justify_end().gap(theme::SP_2).children(
            settings.lan_ips.iter().enumerate().map(|(index, ip)| {
                let label = if mcp.tailnet.as_ref().and_then(|tail| tail.ip.as_ref()) == Some(ip) {
                    format!("tailnet · {ip}")
                } else {
                    ip.clone()
                };
                let address = ip.clone();
                control_button(
                    format!("mcp-ip-{index}"),
                    label,
                    settings.selected_lan == index,
                    theme,
                )
                .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                    if let Some(supervisor) = root.live.supervisor_handle() {
                        root.settings.select_lan_address(&address, supervisor);
                    }
                    cx.notify();
                }))
            }),
        ), theme));
    }
    reach = reach.when_some(settings.error.as_ref(), |parent, error| parent.child(line(error.clone(), theme)))
        .when(endpoint_visible, |parent| parent.child(copy_row("mcp-url".into(), "MCP URL", &url, url.clone(), theme, cx)))
        .when(mcp.use_https && https_origin.is_some() && settings.managed_https_origin().is_none(), |parent| parent
            .child(copy_row("mcp-serve".into(), "この PC のターミナルで実行", "", serve_command, theme, cx)));

    let app_choices = Client::ALL.into_iter().enumerate().map(|(index, app)| {
        ui::menu_row(("mcp-app", index), None, app.label(), mcp.app == app, true, theme)
            .debug_selector(move || format!("mcp-app-{index}"))
            .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                root.settings.menu = None;
                root.settings.mcp.app = app;
                root.settings.mcp.issued = None;
                cx.notify();
            })).into_any_element()
    }).collect();
    let apps = div().flex().flex_col()
        .child(section_label("つなぐアプリ", theme))
        .child(setting_row("アプリ", "",
            crate::settings::settings_menu("mcp-app-menu", "アプリを選ぶ",
                div().flex().items_center().gap(theme::SP_2).child(mcp.app.label())
                    .child(ui::icon(ui::Icon::ChevronDown, theme::SP_3 + theme::SP_HALF, theme.fg[1])),
                app_choices, settings, theme, cx), theme))
        .when(oauth_available, |group| {
            let auth_choices = ui::segment_control("mcp-authentication", theme);
            group.child(setting_row(
                "認証方法",
                "",
                auth_choices.row([("OAuth", false), ("Bearer トークン", true)].map(
                    |(label, bearer)| {
                        auth_choices
                            .item(
                                ("mcp-auth", bearer as usize),
                                label,
                                mcp.use_bearer == bearer,
                                true,
                            )
                            .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                                root.settings.mcp.use_bearer = bearer;
                                cx.notify();
                            }))
                    },
                )),
                theme,
            ))
        })
        .when(endpoint_visible, |parent| {
            parent.children(mcp.app.steps(&url, oauth).into_iter().enumerate().map(
                |(index, (label, value))| {
                    copy_row(format!("mcp-step-{index}"), label, "", value, theme, cx)
                },
            ))
        });
    let scope_choices = ui::segment_control("mcp-scope", theme);
    let scopes = scope_choices.row(Scope::ALL.into_iter().map(|scope| {
        scope_choices
            .item(scope.as_str(), scope.label(), scope == mcp.scope, true)
            .debug_selector(move || format!("mcp-scope-{}", scope.as_str()))
            .tooltip(theme::tooltip(scope.description()))
            .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                root.settings.mcp.select_scope(scope);
                cx.notify();
            }))
    }));
    let mut tokens = div()
        .flex()
        .flex_col()
        .child(section_label("トークン", theme))
        .child(
            setting_row("権限", "", scopes, theme)
                .border_b_1()
                .border_color(rgb(theme.line)),
        )
        .child(setting_row(
            "アクセストークン",
            "",
            control_button("mcp-issue", "トークンを発行", false, theme).on_click(cx.listener(
                |root, _: &ClickEvent, _, cx| {
                    let mcp = &mut root.settings.mcp;
                    match mcp
                        .auth
                        .issue_bearer(mcp.app.label(), mcp.scope, SystemTime::now())
                    {
                        Ok(token) => {
                            mcp.issued = Some(token);
                            root.last_error = None;
                        }
                        Err(_) => root.last_error = Some("トークンを発行できません".into()),
                    }
                    cx.notify();
                },
            )),
            theme,
        ));
    if let Some(token) = &mcp.issued {
        tokens = tokens
            .child(copy_row(
                "mcp-token-once".into(),
                "発行したトークン",
                "",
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
    let connections = match grants {
        Ok(grants) => {
            let (oauth, bearer): (Vec<_>, Vec<_>) =
                grants.into_iter().partition(|grant| grant.oauth);
            tokens = tokens.children(crate::settings::divided_rows(
                bearer.into_iter().map(|grant| token_row(grant, theme, cx)),
                theme,
            ));
            (!oauth.is_empty()).then(|| {
                div()
                    .flex()
                    .flex_col()
                    .child(section_label("接続中のアプリ", theme))
                    .children(crate::settings::divided_rows(
                        oauth.into_iter().map(|grant| token_row(grant, theme, cx)),
                        theme,
                    ))
            })
        }
        Err(_) => Some(ui::error_banner_shell(theme).child("接続一覧を読めません")),
    };
    div()
        .id("sharing-access")
        .flex()
        .flex_col()
        .child(reach)
        .child(apps)
        .children(connections)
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
                    .w(theme::SHEET_W)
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
                            .child(line(format!("リダイレクト先 {}", pending.redirect_uri), theme))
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
    fn tailnet_probe_retries_offline_and_does_not_overlap() {
        let now = Instant::now();
        let mut check = TailnetCheck::default();
        assert!(check.begin(None, now));
        assert!(!check.begin(Some(1), now));
        check.finish(false, now);
        assert!(!check.begin(None, now + Duration::from_secs(4)));
        assert!(check.begin(None, now + Duration::from_secs(5)));
        check.finish(true, now + Duration::from_secs(5));
        assert!(!check.begin(None, now + Duration::from_secs(34)));
        assert!(check.begin(None, now + Duration::from_secs(35)));
    }

    #[test]
    fn a_failed_probe_keeps_the_tailnet_until_it_is_known_to_be_gone() {
        let now = Instant::now();
        let mut mcp = McpSettings::new();
        let tailnet = || Tailnet { origin: "https://host.test.ts.net".into(), https_enabled: true, ip: None };
        assert!(mcp.accept_tailnet(Ok(Some(tailnet())), false, now));
        assert!(!mcp.accept_tailnet(Err("失敗".into()), false, now));
        assert!(mcp.tailnet == Some(tailnet()));
        assert!(mcp.accept_tailnet(Ok(None), false, now));
        assert!(mcp.tailnet.is_none());
    }

    #[test]
    fn opening_settings_refreshes_tailnet_without_waiting_for_the_poll() {
        let now = Instant::now();
        let mut check = TailnetCheck::default();
        assert!(check.begin(None, now));
        check.finish(true, now);
        assert!(check.begin(Some(1), now));
        check.finish(true, now);
        assert!(!check.begin(Some(1), now));
        assert!(check.begin(Some(2), now));
    }

    #[test]
    fn non_running_tailnet_does_not_supply_an_https_origin() {
        assert!(parse_tailnet(
            br#"{"BackendState":"Starting","Self":{"DNSName":"host.test.ts.net."}}"#
        ).unwrap().is_none());
        assert!(parse_tailnet(b"").is_err());
    }

    #[test]
    fn tailscale_status_supplies_a_safe_https_host() {
        let tail = parse_tailnet(br#"{"BackendState":"Running","Self":{"DNSName":"host.test.ts.net.","TailscaleIPs":["100.64.1.2"]}}"#).unwrap().unwrap();
        assert_eq!(tail.origin, "https://host.test.ts.net");
        assert_eq!(tail.ip.as_deref(), Some("100.64.1.2"));
        assert!(parse_tailnet(
            br#"{"BackendState":"Running","Self":{"DNSName":"http://bad.test.ts.net"}}"#
        )
        .unwrap()
        .is_none());
    }
}
