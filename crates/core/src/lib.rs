#[cfg(test)]
#[path = "../../test_home.rs"]
mod test_home;

pub mod agent;
pub mod addon;
pub mod bridge;
pub mod checkpoint;
pub mod checkpoints;
pub mod diff_comments;
pub mod dlog;
pub mod edit;
pub mod events;
pub mod event_replay;
pub mod tool_view;
pub mod extra;
pub mod generate;
pub mod git_ops;
pub mod githost;
pub mod github;
pub mod health;
pub mod hermes;
pub mod instances;
pub mod file_view;
pub mod project_files;
pub mod project_git;
pub mod feedback;
pub mod handoff;
pub mod issues;
pub mod keybindings;
pub mod markdown;
pub mod math;
pub mod mcp;
pub mod model_prefs;
pub mod multimodel;
pub mod node;
pub mod notify;
pub mod oauth;
pub mod openai;
pub mod pending;
pub mod permit;
pub mod pi;
pub mod plugins;
pub mod schedule;
pub mod prlink;
pub mod project_providers;
pub mod project_repos;
pub mod project_actions;
pub mod pr_open;
pub mod pr_watch;
pub mod project_meta;
pub mod provider_probe;
pub mod prompt_suggest;
pub mod providers;
pub mod queue;
pub mod reconnect;
pub mod resident;
pub mod rollback;
pub mod scan;
pub mod search;
pub mod settings_layers;
pub mod session;
pub mod threads;
pub mod titles;
pub mod secretary;
pub mod send;
pub mod skills;
pub mod subagents;
pub mod sys;
pub mod terminal;
pub mod update;
pub mod release_update;
pub mod workspaces;
pub mod watch;
pub mod widgets;
pub mod work;
pub mod worker;
pub mod worktrees;
pub mod xai;
pub mod limit_actions;
pub mod thread_ref;
pub mod thread_details;
pub mod project_ports;
pub mod presets;
pub mod file_seen;
pub mod announce;
pub mod review_guide;
pub mod provider_login;
pub mod provider_status;
pub mod provider_update;
pub mod model_catalog;
pub mod usage_dash;
pub mod defaults;
pub mod context_chips;
pub mod mode_filter;
pub mod mcp_confirm;
pub mod plan_card;
pub mod ui_prefs;
pub mod sidebar_layout;
pub mod env_settings;
pub mod voice_input;
pub mod turn_diff;
pub mod receipt;
pub mod links;
pub mod usage;

pub fn app_name() -> &'static str {
    "hisyocode"
}

pub fn version() -> &'static str {
    env!("CARGO_PKG_VERSION")
}

#[cfg(test)]
mod no_foreign_auth;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn app_name_and_version() {
        assert_eq!(app_name(), "hisyocode");
        assert_eq!(version(), env!("CARGO_PKG_VERSION"));
    }

    #[test]
    fn mobile_html_exchanges_fragment_once_and_uses_cookie() {
        let html = include_str!("../mobile.html");
        assert!(html.contains("/session"), "page must exchange the fragment once");
        assert!(html.contains("replaceState"), "page must drop the fragment from the address");
        assert!(html.contains("credentials: \"same-origin\""));
        assert!(!html.contains("sessionStorage"), "page must not store the token");
        assert!(!html.contains("localStorage"), "page must not store the token");
        assert!(!html.contains("?k="), "page must not build a k query");
        assert!(!html.contains("&k="), "page must not append a k query");
        assert!(!html.contains("\"k\":"), "page must not put k in a JSON body");
        let api = html.split("function api").nth(1).expect("api");
        let api = api.split("function ").next().unwrap_or(api);
        assert!(!api.contains("Authorization"), "api calls must not send Authorization");
        assert!(!api.contains("Bearer"), "api calls must not send a bearer token");
        assert!(html.contains("Authorization"), "the one exchange still sends Authorization");
        assert!(html.contains("Bearer "), "the one exchange still sends a bearer token");
    }

    #[test]
    fn hisyocode_mcp_sends_bearer_without_query_token() {
        let src = include_str!("../secretary-agent/hisyocode");
        assert!(src.contains("Authorization"), "script must send Authorization");
        assert!(src.contains("Bearer "), "script must send a bearer token");
        assert!(src.contains("/mcp"), "script must still call /mcp");
        assert!(!src.contains("?k="), "script must not build a k query");
        assert!(!src.contains("&k="), "script must not append a k query");
        assert!(!src.contains("\"k\":"), "script must not put k in a JSON body");
    }
}
