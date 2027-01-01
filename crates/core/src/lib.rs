#[cfg(test)]
#[path = "../../test_home.rs"]
mod test_home;
#[cfg(test)]
#[path = "../../test_sources.rs"]
mod test_sources;
pub mod git;
pub mod providers;
pub mod project;
pub mod settings;
pub mod desktop;
pub mod remote;
pub mod text;
pub mod agent;
pub mod agent_projects;
pub mod automation;
pub mod cli;
pub mod dlog;
pub mod events;
pub mod event_replay;
pub mod generate;
pub mod hermes;
pub mod mcp_selection;
pub mod oauth;
pub mod permit;
pub mod prompt_suggest;
pub mod queue;
pub mod scan;
pub mod search;
pub mod settings_catalog;
pub mod session;
pub mod threads;
pub mod secretary;
pub mod send;
pub mod subagents;
pub mod sys;
pub mod terminal;
pub mod update;
pub mod watch;
pub mod terminal_history;
pub mod context_chips;
pub mod i18n;
pub mod lsp;
pub mod ui_prefs;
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
}
