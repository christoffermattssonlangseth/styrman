//! Attribute mail callers to kernel-observed processes. A launch hint from
//! the request can only select a wrapper already observed on its own socket.

use std::{collections::HashMap, sync::Mutex};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct Identity {
    pub pid: u32,
    pub started: (u64, u64),
}

pub(super) struct Process {
    pub id: Identity,
    pub parent: u32,
    pub name: String,
    /// Set from the process's arguments for Node and for actual styr wrappers.
    pub agent_command: bool,
}

#[derive(Clone, PartialEq, Eq)]
pub(super) struct Binding {
    pub launch: String,
    id: Identity,
}

pub(super) enum Origin {
    Human,
    Agent(Option<Binding>),
}

#[derive(Default)]
pub(super) struct Peers {
    wrappers: Mutex<HashMap<String, Identity>>,
    #[cfg(test)]
    pub processes: std::sync::OnceLock<HashMap<u32, Process>>,
}

impl Peers {
    fn lookup(&self, pid: u32) -> Option<Process> {
        #[cfg(test)]
        if let Some(processes) = self.processes.get() {
            return processes.get(&pid).map(|p| Process {
                id: p.id,
                parent: p.parent,
                name: p.name.clone(),
                agent_command: p.agent_command,
            });
        }
        process(pid)
    }

    pub fn note_wrapper(&self, launch: &str, pid: Option<u32>) {
        let Some(wrapper) = pid.and_then(|pid| self.lookup(pid)) else {
            return;
        };
        if wrapper.name != "styr" || !wrapper.agent_command {
            return;
        }
        let mut wrappers = super::lock(&self.wrappers);
        // Keep a launch bound to its live wrapper and the wrapper to one launch.
        // Compare start times as well as PIDs so recycling cannot inherit a binding.
        wrappers.retain(|_, id| {
            self.lookup(id.pid).map_or_else(
                || {
                    // A temporarily hidden process must not lose its launch.
                    // SAFETY: signal zero checks existence without sending a signal.
                    let Ok(pid) = libc::pid_t::try_from(id.pid) else {
                        return true;
                    };
                    let exists = unsafe { libc::kill(pid, 0) == 0 };
                    exists || std::io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH)
                },
                |p| p.id == *id,
            )
        });
        if !wrappers.values().any(|id| *id == wrapper.id) {
            wrappers.entry(launch.to_owned()).or_insert(wrapper.id);
        }
    }

    pub fn still_bound(&self, binding: &Binding) -> bool {
        super::lock(&self.wrappers).get(&binding.launch) == Some(&binding.id)
    }

    pub fn origin(&self, pid: Option<u32>, known_agent_pids: &[u32]) -> Origin {
        self.origin_from(pid, known_agent_pids, &[])
    }

    /// Like [`origin`](Self::origin), but a walk that reaches one of `owner_roots`
    /// (the shell of a terminal the owner opened from the app, which styrd
    /// started) stops there: the owner, unless an agent sat in between.
    pub fn origin_from(&self, pid: Option<u32>, known_agent_pids: &[u32], owner_roots: &[u32]) -> Origin {
        let Some(mut pid) = pid.filter(|pid| *pid > 1) else {
            return Origin::Agent(None);
        };
        let wrappers = super::lock(&self.wrappers);
        let mut agent = false;
        let mut launch = None;
        let mut unbound_wrapper = false;
        for depth in 0..64 {
            let Some(process) = self.lookup(pid) else {
                return Origin::Agent(None);
            };
            let bound = wrappers.iter().find(|(_, id)| **id == process.id);
            if let Some((id, _)) = bound {
                if launch.is_none() && !unbound_wrapper {
                    launch = Some(Binding {
                        launch: id.clone(),
                        id: process.id,
                    });
                }
                agent = true;
            } else if process.name == "styr" && (depth > 0 || process.agent_command) {
                // A plain styr CLI at depth zero can be the owner's client.
                // An inner, unregistered wrapper must not borrow the outer launch.
                unbound_wrapper = true;
                agent = true;
            }
            agent |= agent_name(&process.name)
                || process.agent_command
                || known_agent_pids.contains(&pid)
                || pid == std::process::id();
            if owner_roots.contains(&pid) && pid != std::process::id() {
                return if agent {
                    Origin::Agent(launch)
                } else {
                    Origin::Human
                };
            }
            if process.parent == 1 {
                return if agent {
                    Origin::Agent(launch)
                } else {
                    Origin::Human
                };
            }
            if process.parent == 0 || process.parent == pid {
                return Origin::Agent(None);
            }
            pid = process.parent;
        }
        Origin::Agent(None)
    }
}

fn agent_name(name: &str) -> bool {
    let name = name.trim_start_matches('-');
    ["claude", "codex", "agy", "gemini", "antigravity"]
        .iter()
        .any(|agent| {
            name == *agent
                || name
                    .strip_prefix(*agent)
                    .is_some_and(|suffix| suffix.starts_with(['-', '.']))
        })
}

fn agent_argument(arg: &[u8]) -> bool {
    std::str::from_utf8(arg).is_ok_and(|arg| arg.split('/').any(agent_name))
}

fn command_is_agent(name: &str, args: impl Iterator<Item = impl AsRef<[u8]>>) -> bool {
    let mut args = args.skip(1);
    match name {
        "styr" => args.next().is_some_and(|arg| {
            matches!(arg.as_ref(), b"claude" | b"codex" | b"agy" | b"antigravity")
        }),
        "node" | "nodejs" => args.any(|arg| agent_argument(arg.as_ref())),
        _ => false,
    }
}

#[cfg(target_os = "linux")]
fn process(pid: u32) -> Option<Process> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let (open, close) = (stat.find('(')?, stat.rfind(')')?);
    let name = stat.get(open + 1..close)?.to_owned();
    let mut fields = stat.get(close + 2..)?.split_ascii_whitespace();
    // Field 3 is state, 4 is PPID and 22 is the process start in clock ticks.
    let parent = fields.nth(1)?.parse().ok()?;
    let started = fields.nth(17)?.parse().ok()?;
    let agent_command = if matches!(name.as_str(), "node" | "nodejs" | "styr") {
        let bytes = std::fs::read(format!("/proc/{pid}/cmdline")).ok()?;
        if bytes.is_empty() {
            return None;
        }
        command_is_agent(&name, bytes.split(|&b| b == 0))
    } else {
        false
    };
    Some(Process {
        id: Identity {
            pid,
            started: (started, 0),
        },
        parent,
        name,
        agent_command,
    })
}

#[cfg(target_os = "macos")]
fn process(pid: u32) -> Option<Process> {
    // SAFETY: proc_pidinfo fills a correctly sized writable proc_bsdinfo.
    let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
    let size = std::mem::size_of_val(&info) as libc::c_int;
    let read = unsafe {
        libc::proc_pidinfo(
            pid.try_into().ok()?,
            libc::PROC_PIDTBSDINFO,
            0,
            (&raw mut info).cast(),
            size,
        )
    };
    if read != size {
        // Another user's process (e.g. root's `login` under Terminal.app) only
        // gives its short info: name and parent are enough to keep walking up.
        return short_process(pid);
    }
    let bytes: Vec<u8> = info
        .pbi_comm
        .iter()
        .take_while(|&&b| b != 0)
        .map(|&b| b as u8)
        .collect();
    let name = String::from_utf8_lossy(&bytes).into_owned();
    let agent_command = if matches!(name.as_str(), "node" | "nodejs" | "styr") {
        let bytes = process_arguments(pid)?;
        let argc = i32::from_ne_bytes(bytes.get(..4)?.try_into().ok()?);
        let bytes = bytes.get(4..)?;
        let path_end = bytes.iter().position(|&b| b == 0)?;
        let argv_start = bytes.get(path_end..)?.iter().position(|&b| b != 0)? + path_end;
        let args = bytes
            .get(argv_start..)?
            .split(|&b| b == 0)
            .take(usize::try_from(argc).ok()?);
        command_is_agent(&name, args)
    } else {
        false
    };
    Some(Process {
        id: Identity {
            pid,
            started: (info.pbi_start_tvsec, info.pbi_start_tvusec),
        },
        parent: info.pbi_ppid,
        name,
        agent_command,
    })
}

/// A process whose full info can't be read. Its arguments can't be read either,
/// so a `node` or `styr` here counts as an agent (fail closed); other names are
/// judged by name, and the walk goes on to the parent, which is still checked.
#[cfg(target_os = "macos")]
fn short_process(pid: u32) -> Option<Process> {
    // SAFETY: proc_pidinfo fills a correctly sized writable proc_bsdshortinfo.
    let mut info: libc::proc_bsdshortinfo = unsafe { std::mem::zeroed() };
    let size = std::mem::size_of_val(&info) as libc::c_int;
    let read = unsafe {
        libc::proc_pidinfo(
            pid.try_into().ok()?,
            libc::PROC_PIDT_SHORTBSDINFO,
            0,
            (&raw mut info).cast(),
            size,
        )
    };
    if read != size || info.pbsi_pid != pid {
        return None;
    }
    let bytes: Vec<u8> = info
        .pbsi_comm
        .iter()
        .take_while(|&&b| b != 0)
        .map(|&b| b as u8)
        .collect();
    let name = String::from_utf8_lossy(&bytes).into_owned();
    let agent_command = matches!(name.as_str(), "node" | "nodejs" | "styr");
    Some(Process {
        // No start time without full info; such a process is never a wrapper.
        id: Identity { pid, started: (0, 0) },
        parent: info.pbsi_ppid,
        name,
        agent_command,
    })
}

#[cfg(target_os = "macos")]
fn process_arguments(pid: u32) -> Option<Vec<u8>> {
    let mut mib = [libc::CTL_KERN, libc::KERN_PROCARGS2, pid.try_into().ok()?];
    // KERN_PROCARGS2 includes argv and environment. Interpret only argc and argv.
    let mut bytes = vec![0u8; 1024 * 1024];
    let mut size = bytes.len();
    // SAFETY: mib and bytes are valid for the supplied lengths. This only reads.
    let status = unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            3,
            bytes.as_mut_ptr().cast(),
            &mut size,
            std::ptr::null_mut(),
            0,
        )
    };
    (status == 0 && size <= bytes.len()).then(|| {
        bytes.truncate(size);
        bytes
    })
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn process(_pid: u32) -> Option<Process> {
    None
}

#[cfg(all(test, target_os = "macos"))]
mod macos_tests {
    // Root's processes (launchd here; `login` under Terminal.app) can't give
    // their full info to a user process. Walking up must still pass them.
    #[test]
    fn another_users_process_is_still_read_by_name_and_parent() {
        let launchd = super::process(1).expect("launchd's short info");
        assert_eq!(launchd.name, "launchd");
        assert!(!launchd.agent_command);
    }
}
