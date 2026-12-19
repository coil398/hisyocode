#[cfg(test)]
#[path = "../../test_home.rs"]
mod test_home;

#[cfg(target_os = "macos")]
mod mac_notify;

mod codex_config_file;
pub mod agent;
pub mod agent_projects;
pub mod app_control;
pub mod automation;
pub mod bridge;
pub mod checkpoint;
pub mod cli;
pub mod checkpoints;
pub mod config_edit;
pub mod diff_comments;
pub mod diff_review;
pub mod dlog;
pub mod deep_link;
pub mod edit;
pub mod events;
pub mod guest_links;
pub mod event_replay;
pub mod tool_view;
pub mod extra;
pub mod generate;
pub mod git_flow;
pub mod git_ops;
pub mod githost;
pub mod github;
pub mod health;
pub mod hook_edit;
pub mod hermes;
pub mod instances;
pub mod file_view;
pub mod finish_judge;
pub mod project_files;
pub mod project_git;
pub mod transfer;
pub mod feedback;
pub mod handoff;
pub mod provider_switch;
pub mod issues;
pub mod keybindings;
pub mod markdown;
pub mod mcp_selection;
pub mod math;
pub mod model_prefs;
pub mod multimodel;
pub mod node;
pub mod notify;
pub mod notion;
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
pub mod pr_diff;
pub mod service_auth;
pub mod tracker;
pub mod pr_open;
pub mod pr_watch;
pub mod project_meta;
pub mod provider_probe;
pub mod provider_paths;
pub mod account_profiles;
pub mod acp_agents;
pub mod account_transfer;
pub mod prompt_suggest;
pub mod providers;
pub mod queue;
pub mod reconnect;
pub mod resident;
pub mod resume_work;
pub mod rollback;
pub mod scan;
pub mod search;
pub mod settings_layers;
pub mod settings_catalog;
pub mod session;
pub mod threads;
pub mod background_keys;
pub mod drafts;
pub mod titles;
mod provider_titles;
pub mod secretary;
pub mod send;
pub mod skills;
pub mod bundles;
pub mod subagents;
pub mod sys;
pub mod window_capture;
pub mod ssh_config;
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
pub mod limit_fallback;
pub mod thread_ref;
pub mod thread_details;
pub mod terminal_history;
pub mod session_hooks;
pub mod session_prompts;
pub mod project_ports;
pub mod devices;
pub mod screen_record;
pub mod presets;
pub mod file_seen;
pub mod announce;
#[cfg(any(unix, windows))]
pub mod screen_reader;
pub mod voice_conversation;
pub mod review_guide;
pub mod provider_install;
pub mod provider_login;
pub mod provider_status;
pub mod provider_update;
pub mod model_catalog;
pub mod deepseek_config;
pub mod resources;
pub mod usage_dash;
pub mod usage_history;
pub mod defaults;
pub mod context_chips;
pub mod conversation_image;
pub mod conversation_preview;
pub mod mode_filter;
pub mod plan_card;
pub mod plan_doc;
pub mod i18n;
pub mod ui_prefs;
pub mod browser_automation;
pub mod sidebar_layout;
pub mod sidebar_plugins;
pub mod env_settings;
pub mod turn_diff;
pub mod receipt;
pub mod links;
pub mod usage;
pub mod storage;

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
}
pub mod work_split;
