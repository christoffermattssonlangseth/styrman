//! The Mac's health as the machine watchdog sees it (styrd `machine_watch.rs`):
//! how strained it is, why, and what the owner could end to help.

use crate::ids::SessionId;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

#[derive(
    Debug, Default, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum MachineLevel {
    #[default]
    Ok,
    /// New heavy work is held.
    Strained,
    /// Also pushed to the owner, once.
    Critical,
}

impl MachineLevel {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::Strained => "strained",
            Self::Critical => "critical",
        }
    }
}

/// A helper session that has been idle a while, in a folder with nothing
/// uncommitted: ending it loses nothing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IdleHelper {
    pub session: SessionId,
    pub name: String,
    pub idle_since_ms: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BootedSimulator {
    pub udid: String,
    pub name: String,
    /// It runs an app, a build may be using it, or it hasn't been seen idle for long
    /// enough to say that it isn't used.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub in_use: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BuildFolderSize {
    pub path: PathBuf,
    pub bytes: u64,
}

/// Something the watchdog did or saw.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MachineEvent {
    pub at_ms: i64,
    pub text: String,
}

#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize)]
pub struct MachineHealth {
    pub level: MachineLevel,
    /// What is over its limit: "swap 22 GB, disk 6 GB free". Empty when OK.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub summary: String,
    /// When it got to this level.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub since_ms: Option<i64>,
    /// New builds, checks, jobs and nights wait in the workload queue.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub holding: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub load: Option<f64>,
    #[serde(default)]
    pub cores: u32,
    /// The kernel's level: 1 normal, 2 warning, 4 critical.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory_pressure: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub swap_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub free_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub processes: Option<u32>,
    /// Agent sessions that haven't ended, and how many of them are idle (over an
    /// hour, unless set otherwise).
    #[serde(default)]
    pub sessions: u32,
    #[serde(default)]
    pub idle_sessions: u32,
    /// Those of the idle ones that **End idle helpers** would end.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub idle_helpers: Vec<IdleHelper>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub simulators: Vec<BootedSimulator>,
    /// The largest build folders in the temporary folder. Only ever listed.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub build_folders: Vec<BuildFolderSize>,
    /// The latest events, newest first.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub log: Vec<MachineEvent>,
}

impl MachineHealth {
    /// The level and the numbers, without what names sessions, simulators or folders.
    pub fn without_names(self) -> Self {
        Self {
            idle_helpers: Vec::new(),
            simulators: Vec::new(),
            build_folders: Vec::new(),
            log: Vec::new(),
            ..self
        }
    }

    /// Booted simulators that nothing has used for a while.
    pub fn idle_simulators(&self) -> impl Iterator<Item = &BootedSimulator> {
        self.simulators.iter().filter(|s| !s.in_use)
    }

    /// The top causes in a few words ("84 sessions idle over 1 h", ...).
    /// `idle_hours` is how long the watchdog calls idle.
    pub fn causes(&self, idle_hours: f64) -> Vec<String> {
        let mut out = Vec::new();
        let count = |n: usize, one: &str| format!("{n} {one}{}", if n == 1 { "" } else { "s" });
        if self.idle_sessions > 0 {
            out.push(format!(
                "{} idle over {idle_hours} h",
                count(self.idle_sessions as usize, "session")
            ));
        }
        let idle = self.idle_simulators().count();
        if idle > 0 {
            out.push(count(idle, "idle simulator"));
        }
        let bytes: u64 = self.build_folders.iter().map(|f| f.bytes).sum();
        if bytes >= 1_000_000_000 {
            out.push(format!("{:.0} GB of build folders", bytes as f64 / 1e9));
        }
        out
    }
}
