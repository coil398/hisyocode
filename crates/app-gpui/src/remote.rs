//! `/rpc` 経由で他の PC の agent を操作するクライアント。

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream, ToSocketAddrs};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use base64::{engine::general_purpose::STANDARD, Engine};
use hisyocode_core::agent::location::Location;
use hisyocode_core::agent::{
    ApprovalDecision, ApprovalRequest, EventWindow, PromptPart, ProviderId, ProviderInfo,
    StartParams, ThreadEvent, ThreadId, ThreadInfo, UsageState,
};
use hisyocode_core::event_replay::{EventReplay, ThreadMeta};
use hisyocode_core::text::links::{Remote, Route};
use hisyocode_core::providers::model_catalog::ModelCatalog;
use hisyocode_core::git::project_git::{PatchRequest, Refresh, UntrackedPatch};
use hisyocode_core::remote::reconnect::Backoff;
use hisyocode_core::session::Session;
use hisyocode_core::terminal::ShellIo;
use hisyocode_core::threads::ThreadKey;
use hisyocode_core::ui_prefs::{Marker, UiLanguage};
use hisyocode_core::usage::usage_history::ThreadUsage;
use hisyocode_core::remote::transfer::{ApplyChangesReport, CreatedWorktree, WorkingTreeChanges, WorkingTreeSummary};
use hisyocode_server::rpc::agent_rpc::{
    AgentEventCursor, AgentEventsResult, FolderListing, ProjectFile, ProjectFileListing, RemoteDirectory, SessionHooks, WorkerResult,
};
use hisyocode_server::port_tunnel;
use hisyocode_server::terminal_tunnel::RemoteShell;
use serde::de::DeserializeOwned;
use serde_json::{json, Value};

use crate::live::{AgentClient, CACHE_COMPACTION_HISTORY_CHANGED, CacheCompactionProgress, LivePanel};
use crate::root::TurnProgress;

#[cfg(test)]
mod tests;

use hisyocode_core::threads::{ThreadPin, ThreadSidebarState};

mod agent;
mod panel;
mod ssh_desktop;
mod transport;

pub use agent::RemoteAgent;
pub(crate) use agent::LspInstallAction;
pub(super) use agent::RemoteStartError;
use panel::event_window;
#[cfg(test)]
use panel::{RemoteHistoryDiff, RemoteHistoryWorker};
pub(crate) use panel::{sidebar_threads, RemotePanel};
#[cfg(test)]
pub(crate) use panel::{RemotePollResult, RemoteSnapshot, RemoteState};
pub(super) use panel::{RemoteThread, SidebarChange};
use ssh_desktop::SshTunnel;
#[cfg(test)]
use ssh_desktop::{desktop_update, ssh_command, DESKTOP_REPLACING, DesktopUpdate};
#[cfg(windows)]
use ssh_desktop::SSH_OPEN_ERROR;
pub(super) use ssh_desktop::DesktopBackground;
use transport::{
    connect, read_response, HttpResponseError, IMAGE_IO_TIMEOUT, MAX_REMOTE_IMAGE, MAX_RPC_RESPONSE,
    ReadWrite,
};
#[cfg(test)]
use transport::{connect_resolved, origin_parts, RPC_RESPONSE_TOO_LARGE};
#[cfg(test)]
pub(crate) use transport::LINK_FIXTURES;
pub(super) use transport::{IO_TIMEOUT, link_port, route_origin};
