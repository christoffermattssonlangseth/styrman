//! Styrman core: the normalized event model, the adapter trait, the derived
//! session status, and the local IPC wire types shared by `styrd` and `styr`.

pub mod adapter;
pub mod app_api;
pub mod agy_menu;
pub mod audit;
pub mod budget;
pub mod builds;
pub mod checks;
pub mod codex_menu;
pub mod command;
pub mod crashes;
pub mod deck;
pub mod task;
pub mod diagnostics;
pub mod event;
pub mod ids;
pub mod ipc;
pub mod forms;
pub mod goal_report;
pub mod jobs;
pub mod looks_wrong;
pub mod branches;
pub mod lead_answer;
pub mod lead_wait;
pub mod machine;
pub mod mail;
pub mod morning;
pub mod night;
pub mod nightshift;
pub mod notice;
pub mod paths;
pub mod phone;
pub mod project;
pub mod quiet;
pub mod recovery;
pub mod results;
pub mod resume;
pub mod routing;
pub mod ship;
pub mod size;
pub mod status;
pub mod status_line;
pub mod tailscale;
pub mod team;
pub mod terminal_menu;
pub mod usage;
pub mod voice;
pub mod work;
pub mod workload;

pub use command::Command;
pub use event::{Event, EventKind, EventSource};
pub use ids::{AgentKind, NativeSessionRef, RequestId, SessionId};
pub use status::{SessionStatus, StatusTracker};

/// Crate version, reported by the daemon and CLI.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");
