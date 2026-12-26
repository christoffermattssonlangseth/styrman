//! Attribute local IPC callers to kernel-observed processes. A launch hint from
//! the request can only select a wrapper already observed on its own socket.

use super::{
    Daemon,
    policy::{Mode, Role},
};
use anyhow::{Result, bail};
use std::{collections::HashMap, sync::Mutex};
use styr_core::ids::{AgentKind, NativeSessionRef, SessionId};

const MAX_ANCESTRY_DEPTH: usize = 64;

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
    pub trusted_login: bool,
}

#[derive(Clone, PartialEq, Eq)]
pub(crate) struct Binding {
    pub launch: String,
    id: Identity,
}

pub(super) enum Origin {
    Human,
    Agent(Option<Binding>),
}

#[derive(Default)]
pub(crate) struct Peers {
    #[cfg(any(test, feature = "testkit"))]
    test_owner_pid: std::sync::OnceLock<u32>,
    wrappers: Mutex<HashMap<String, Identity>>,
    #[cfg(any(test, feature = "testkit"))]
    pub(super) processes: std::sync::OnceLock<HashMap<u32, Process>>,
}

impl Peers {
    #[cfg(any(test, feature = "testkit"))]
    pub(crate) fn allow_test_owner(&self) -> u32 {
        *self.test_owner_pid.get_or_init(std::process::id)
    }

    fn lookup(&self, pid: u32) -> Option<Process> {
        #[cfg(any(test, feature = "testkit"))]
        if let Some(processes) = self.processes.get() {
            return processes.get(&pid).map(|p| Process {
                id: p.id,
                parent: p.parent,
                name: p.name.clone(),
                agent_command: p.agent_command,
                trusted_login: p.trusted_login,
            });
        }
        process(pid)
    }

    pub fn note_wrapper(&self, launch: &str, pid: Option<u32>) {
        let Some(wrapper) = pid.and_then(|pid| self.lookup(pid)) else {
            return;
        };
        if wrapper.name != "styr" || !wrapper.agent_command || wrapper.id.started == (0, 0) {
            return;
        }
        let mut wrappers = self.wrappers.lock().unwrap_or_else(|e| e.into_inner());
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
        self.wrappers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&binding.launch)
            == Some(&binding.id)
    }

    /// A helper can inherit its parent's wrapper. For privileged session reads,
    /// the first agent in the caller's ancestry must be the one in that session.
    pub(super) fn is_session_process(
        &self,
        pid: Option<u32>,
        binding: &Binding,
        agent_pid: u32,
        known_agent_pids: &[u32],
    ) -> bool {
        let Some(mut pid) = pid else {
            return false;
        };
        let mut matched = false;
        for _ in 0..MAX_ANCESTRY_DEPTH {
            let Some(process) = self.lookup(pid) else {
                return false;
            };
            if process.id == binding.id {
                return matched;
            }
            if !matched {
                if pid == agent_pid {
                    matched = true;
                } else if agent_name(&process.name)
                    || process.agent_command
                    || known_agent_pids.contains(&pid)
                {
                    return false;
                }
            }
            if process.parent <= 1 || process.parent == pid {
                return false;
            }
            pid = process.parent;
        }
        false
    }

    pub(super) fn origin(&self, pid: Option<u32>, known_agent_pids: &[u32]) -> Origin {
        self.origin_from(pid, known_agent_pids, &[])
    }

    /// Like [`origin`](Self::origin), but a walk that reaches one of `owner_roots`
    /// (the shell of a terminal the owner opened from the app, which styrd
    /// started) stops there: the owner, unless an agent sat in between.
    pub(super) fn origin_from(
        &self,
        pid: Option<u32>,
        known_agent_pids: &[u32],
        owner_roots: &[u32],
    ) -> Origin {
        let Some(mut pid) = pid.filter(|pid| *pid > 1) else {
            return Origin::Agent(None);
        };
        let wrappers = self.wrappers.lock().unwrap_or_else(|e| e.into_inner());
        let mut agent = false;
        let mut launch = None;
        let mut unbound_wrapper = false;
        let mut login = false;
        for depth in 0..MAX_ANCESTRY_DEPTH {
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
            login |= process.trusted_login;
            if process.parent == 1 {
                // A detached process can be adopted by init. Reaching PID 1
                // alone says nothing about who started it.
                return if !agent && login {
                    Origin::Human
                } else {
                    Origin::Agent(launch)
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

fn login_name(name: &str) -> bool {
    matches!(name, "login" | "sshd" | "sshd-session")
}

fn agent_name(name: &str) -> bool {
    ["claude", "codex", "agy", "gemini", "antigravity"]
        .iter()
        .any(|agent| matches_agent_name(name, agent))
}

fn matches_agent_name(name: &str, agent: &str) -> bool {
    let name = name.trim_start_matches('-');
    name == agent
        || name
            .strip_prefix(agent)
            .is_some_and(|suffix| suffix.starts_with(['-', '.']))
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
    let trusted_login = login_name(&name)
        && std::fs::read_to_string(format!("/proc/{pid}/status"))
            .ok()
            .and_then(|status| {
                let uid = status.lines().find_map(|line| line.strip_prefix("Uid:"))?;
                Some(uid.split_ascii_whitespace().nth(1)? == "0")
            })
            .unwrap_or(false);
    Some(Process {
        id: Identity {
            pid,
            started: (started, 0),
        },
        parent,
        name,
        agent_command,
        trusted_login,
    })
}

/// When `pid` started: with it, a process is told from a later one that got its
/// number. `None` if there is none, zeros if it is another user's.
pub(crate) fn started(pid: u32) -> Option<(u64, u64)> {
    process(pid).map(|p| p.id.started)
}

/// A process's parent and start time (its identity), or `None` if there is none.
pub(crate) fn parent_and_start(pid: u32) -> Option<(u32, (u64, u64))> {
    process(pid).map(|p| (p.parent, p.id.started))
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
        trusted_login: info.pbi_uid == 0 && login_name(&name),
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
        id: Identity {
            pid,
            started: (0, 0),
        },
        parent: info.pbsi_ppid,
        trusted_login: info.pbsi_uid == 0 && login_name(&name),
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

/// The identity allowed to act on an IPC request. Owners can still supply a
/// launch hint. An agent's launch comes from its observed wrapper.
pub(crate) enum LocalCaller<'a> {
    Owner(Option<&'a str>),
    Agent(Option<Binding>),
}

impl LocalCaller<'_> {
    pub(crate) fn is_owner(&self) -> bool {
        matches!(self, Self::Owner(_))
    }

    pub(crate) fn launch(&self) -> Result<Option<&str>> {
        match self {
            Self::Owner(launch) => Ok(*launch),
            Self::Agent(Some(binding)) => Ok(Some(&binding.launch)),
            Self::Agent(None) => bail!(
                "this launch id does not belong to the calling process; run this from its own Styrman agent session or from your own terminal"
            ),
        }
    }
}

impl Daemon {
    /// Resolve the hook's agent before looking for a lead. A known session in
    /// the reporting process itself may be a resume or another conversation in
    /// the same runtime. A wrapper below any lead belongs to the reporting agent.
    pub(super) fn hook_lead(
        &self,
        peer: u32,
        native: &NativeSessionRef,
        reported_pid: Option<u32>,
    ) -> Result<Option<(u32, SessionId)>> {
        let Some(mut pid) = self.callers.lookup(peer).map(|p| p.parent) else {
            return Ok(None);
        };
        let shell_roots = self.shells.pids_of(|_| true);
        let mut reporting_pid = None;
        let mut saw_lead_process = false;
        for _ in 0..MAX_ANCESTRY_DEPTH {
            if pid <= 1 || pid == std::process::id() || shell_roots.contains(&pid) {
                break;
            }
            let Some(process) = self.callers.lookup(pid) else {
                break;
            };
            let named_agent = agent_name(&process.name);
            let wrapper = process.name == "styr" && process.agent_command;
            let node_agent = !wrapper && process.agent_command;
            if wrapper {
                let launch = self
                    .callers
                    .wrappers
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .iter()
                    .find_map(|(launch, id)| (*id == process.id).then(|| launch.clone()));
                if let Some(reporting_pid) = reporting_pid
                    && let Some(launch) = launch
                    && let Some(lead) =
                        self.hook_lead_in_launch(&launch, native, saw_lead_process)?
                {
                    return Ok(Some((reporting_pid, lead)));
                }
                break;
            }
            if let Some(reporting_pid) = reporting_pid {
                let sessions = self.live_sessions_at_pid(pid)?;
                let mut at_pid = sessions.into_iter();
                if let Some(lead) = at_pid.next() {
                    // A shared runtime can have several conversations. If the
                    // process alone can't distinguish them, leave the hook alone.
                    return Ok((lead.native != *native && at_pid.next().is_none())
                        .then(|| (reporting_pid, lead.id.clone())));
                }
                saw_lead_process |= named_agent;
            } else if matches_agent_name(&process.name, native.agent.as_str())
                || (native.agent == AgentKind::Antigravity
                    && ["agy", "gemini"]
                        .iter()
                        .any(|name| matches_agent_name(&process.name, name)))
                || node_agent
                || (reported_pid == Some(pid) && !named_agent)
            {
                if self
                    .live_sessions_at_pid(pid)?
                    .iter()
                    .any(|r| r.native != *native && !r.native.native_id.starts_with("launch:"))
                {
                    break;
                }
                reporting_pid = Some(pid);
            }
            if process.parent == pid {
                break;
            }
            pid = process.parent;
        }
        Ok(None)
    }

    fn live_sessions_at_pid(&self, pid: u32) -> Result<Vec<crate::store::SessionRecord>> {
        let g = self.lock();
        let mut sessions = g.store.sessions_at_pid(pid)?;
        sessions.retain(|r| {
            !g.trackers
                .get(&r.id)
                .is_some_and(|t| t.status() == styr_core::SessionStatus::Done)
        });
        Ok(sessions)
    }

    fn hook_lead_in_launch(
        &self,
        launch: &str,
        native: &NativeSessionRef,
        saw_lead_process: bool,
    ) -> Result<Option<SessionId>> {
        let linked = self.terminals.sessions_of(launch);
        let g = self.lock();
        let mut lead = None;
        for id in linked {
            let Some(r) = g.store.session(&id)? else {
                continue;
            };
            if r.native == *native || r.native.native_id.starts_with("launch:") {
                return Ok(None);
            }
            if g.trackers
                .get(&id)
                .is_some_and(|t| t.status() == styr_core::SessionStatus::Done)
                || (!saw_lead_process && r.native.agent == native.agent)
            {
                continue;
            }
            if lead.is_some() {
                return Ok(None);
            }
            lead = Some(id);
        }
        Ok(lead)
    }

    /// Processes of sessions that aren't done.
    pub(super) fn agent_pids(&self) -> Result<Vec<u32>> {
        let pids = {
            let g = self.lock();
            g.store
                .sessions()?
                .into_iter()
                .filter(|r| {
                    g.trackers
                        .get(&r.id)
                        .is_none_or(|t| t.status() != styr_core::SessionStatus::Done)
                })
                .filter_map(|r| r.agent_pid)
                .collect::<Vec<_>>()
        };
        Ok(pids)
    }

    pub(super) fn local_origin(&self, pid: Option<u32>) -> Result<Origin> {
        #[cfg(any(test, feature = "testkit"))]
        if self
            .callers
            .test_owner_pid
            .get()
            .copied()
            .is_some_and(|owner| Some(owner) == pid)
        {
            return Ok(Origin::Human);
        }

        let (team, people) = {
            let g = self.lock();
            (g.store.team_mode()? == Mode::Team, g.store.people()?)
        };
        let roots = self.shells.pids_of(|owner| {
            if owner.is_empty() {
                !team
            } else {
                team && people
                    .iter()
                    .any(|p| p.id == owner && p.role == Role::Owner)
            }
        });
        Ok(self.callers.origin_from(pid, &self.agent_pids()?, &roots))
    }

    pub(super) fn cli_start_launch(&self, peer_pid: Option<u32>) -> Result<Option<String>> {
        // Only a verified owner may start without a bound helper session.
        match self.local_origin(peer_pid)? {
            Origin::Human => Ok(None),
            Origin::Agent(Some(binding)) => Ok(Some(binding.launch)),
            Origin::Agent(None) => bail!(
                "start from your own login terminal, a Styrman shell, or a shared Styrman agent session"
            ),
        }
    }

    pub(crate) fn local_caller<'a>(
        &self,
        pid: Option<u32>,
        launch: Option<&'a str>,
    ) -> LocalCaller<'a> {
        match self.local_origin(pid) {
            Ok(Origin::Human) => LocalCaller::Owner(launch),
            Ok(Origin::Agent(binding)) => LocalCaller::Agent(
                binding.filter(|binding| launch == Some(binding.launch.as_str())),
            ),
            Err(_) => LocalCaller::Agent(None),
        }
    }

    /// The owner's shell, including terminals they opened from the app.
    /// Mail deliberately keeps its stricter ancestry check.
    pub(super) fn caller_is_owner(&self, pid: Option<u32>) -> bool {
        self.local_caller(pid, None).is_owner()
    }
}

#[cfg(any(test, feature = "testkit"))]
impl Daemon {
    #[doc(hidden)]
    pub fn handle_as_test_owner(
        self: &std::sync::Arc<Self>,
        request: styr_core::ipc::Request,
    ) -> impl Future<Output = styr_core::ipc::Response> {
        let pid = self.callers.allow_test_owner();
        self.handle_from_peer(request, Some(pid))
    }

    #[doc(hidden)]
    pub fn set_test_processes(&self, processes: &[(u32, u32, &str, bool)]) {
        assert!(
            self.callers
                .processes
                .set(
                    processes
                        .iter()
                        .map(|&(pid, parent, name, agent_command)| {
                            (
                                pid,
                                Process {
                                    id: Identity {
                                        pid,
                                        started: (1, 0),
                                    },
                                    parent,
                                    name: name.into(),
                                    agent_command,
                                    trusted_login: login_name(name),
                                },
                            )
                        })
                        .collect()
                )
                .is_ok()
        );
    }

    #[doc(hidden)]
    pub async fn handle_from_test_peer(
        self: &std::sync::Arc<Self>,
        request: styr_core::ipc::Request,
        pid: u32,
    ) -> styr_core::ipc::Response {
        self.handle_from_peer(request, Some(pid)).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daemon::team::ClaimActor;
    use crate::store::Store;
    use std::{path::Path, sync::Arc};
    use styr_core::{
        checks::ChecksAction,
        deck::{DeckLabels, DeckState},
        event::EventSource,
        forms::{FormsRequest, FormsResponse},
        ids::{AgentKind, NativeSessionRef, SessionId},
        ipc::{Request, Response, SessionUpdate},
        task::{TaskOptions, TaskRoute, TaskSummary, TaskType},
    };

    const OWNER: u32 = 4_200_001;
    const WRAPPER: u32 = 4_200_002;
    const AGENT: u32 = 4_200_003;
    const OTHER_WRAPPER: u32 = 4_200_004;
    const UNBOUND_AGENT: u32 = 4_200_005;
    const HUMAN_SHELL: u32 = 4_200_006;
    const LOGIN: u32 = 4_200_007;

    fn daemon() -> (tempfile::TempDir, Arc<Daemon>) {
        let root = tempfile::tempdir().unwrap();
        let daemon = Daemon::open(Store::open_in_memory().unwrap(), vec![]).unwrap();
        daemon.reload_push(Some(root.path())).unwrap();
        let table = [
            (OWNER, HUMAN_SHELL, "styr", false),
            (HUMAN_SHELL, LOGIN, "zsh", false),
            (LOGIN, 1, "login", false),
            (WRAPPER, 1, "styr", true),
            (AGENT, WRAPPER, "styr", false),
            (OTHER_WRAPPER, 1, "styr", true),
            (UNBOUND_AGENT, 1, "claude", false),
        ];
        daemon.set_test_processes(&table);
        daemon.callers.note_wrapper("own", Some(WRAPPER));
        daemon.callers.note_wrapper("other", Some(OTHER_WRAPPER));
        (root, daemon)
    }

    fn session(daemon: &Daemon, launch: &str) -> SessionId {
        let native = NativeSessionRef::new(AgentKind::Claude, launch);
        daemon
            .ingest(
                &SessionUpdate::for_native(native.clone()),
                EventSource::Daemon,
                vec![],
            )
            .unwrap();
        let session = daemon.set_sharing(&native, true).unwrap();
        daemon.terminals.link_pending(&session, launch);
        session
    }

    fn refused(response: Response, reason: &str) {
        assert!(
            matches!(&response, Response::Error { message } if message.contains(reason)),
            "{response:?} should say {reason}"
        );
    }

    fn task(folder: &Path, launch_id: Option<String>) -> Request {
        Request::HumanTaskCreate {
            folder: folder.into(),
            options: TaskOptions {
                kind: TaskType::Pick,
                route: TaskRoute::Me,
                due_ms: None,
                notify: None,
                replaces: None,
            },
            labels: DeckLabels::parse("right=yes,left=no").unwrap(),
            launch_id,
        }
    }

    /// Post a new one-item compare task, optionally as a replacement.
    fn compare(root: &Path, name: &str, launch: Option<&str>, replaces: Option<&str>) -> Request {
        let folder = root.join(name);
        std::fs::create_dir(&folder).unwrap();
        std::fs::write(
            folder.join("items.json"),
            r#"[{"id":"one","a":{"text":"A"},"b":{"text":"B"}}]"#,
        )
        .unwrap();
        let mut request = task(&folder, launch.map(Into::into));
        if let Request::HumanTaskCreate { options, .. } = &mut request {
            options.kind = TaskType::Compare;
            options.replaces = replaces.map(Into::into);
        }
        request
    }

    fn status(id: &str) -> Request {
        Request::HumanTaskStatus { id: id.into() }
    }

    fn task_of(response: Response) -> TaskSummary {
        let Response::HumanTask { task, .. } = response else {
            panic!("{response:?}");
        };
        task
    }

    fn ask(launch_id: Option<String>, to: &SessionId) -> Request {
        Request::Ask {
            launch_id,
            to: to.to_string(),
            text: "hello".into(),
            wait_secs: None,
            cmux_workspace: None,
            size: None,
            model: None,
            effort: None,
        }
    }

    #[tokio::test]
    async fn owner_ipc_uses_ancestry_even_when_the_request_has_no_launch() {
        let (_root, daemon) = daemon();
        let create = Request::TaskTokenCreate {
            name: "test".into(),
            launch_id: None,
        };
        let list = Request::TaskTokenList { launch_id: None };
        let revoke = Request::TaskTokenRevoke {
            name: "test".into(),
            launch_id: None,
        };
        let routing = Request::HumanTaskRouting {
            enabled: Some(true),
            launch_id: None,
        };
        let forms = Request::Forms {
            forms: FormsRequest::List,
        };
        let queue = Request::HumanTaskQueue { closed: None };
        for request in [&create, &list, &revoke, &routing, &forms, &queue] {
            for pid in [Some(AGENT), Some(UNBOUND_AGENT), None] {
                refused(
                    daemon.handle_from_peer(request.clone(), pid).await,
                    "your own terminal",
                );
            }
        }
        let routing_read = Request::HumanTaskRouting {
            enabled: None,
            launch_id: None,
        };
        assert_eq!(
            daemon.handle_from_peer(routing_read, Some(AGENT)).await,
            Response::HumanTaskRouting { enabled: false }
        );

        assert!(matches!(
            daemon.handle_from_peer(create, Some(OWNER)).await,
            Response::TaskTokenCreated { .. }
        ));
        assert_eq!(
            daemon.handle_from_peer(list, Some(OWNER)).await,
            Response::TaskTokens {
                names: vec!["test".into()]
            }
        );
        assert_eq!(
            daemon.handle_from_peer(revoke, Some(OWNER)).await,
            Response::Ok
        );
        assert_eq!(
            daemon.handle_from_peer(routing, Some(OWNER)).await,
            Response::HumanTaskRouting { enabled: true }
        );
        assert!(matches!(
            daemon.handle_from_peer(forms, Some(OWNER)).await,
            Response::Forms {
                forms: FormsResponse::List { .. }
            }
        ));
        assert!(matches!(
            daemon.handle_from_peer(queue, Some(OWNER)).await,
            Response::HumanTaskQueue { .. }
        ));
    }

    #[tokio::test]
    async fn notify_replies_ipc_respects_caller_identity() {
        let (_root, daemon) = daemon();
        let own = session(&daemon, "own");
        let other = session(&daemon, "other");
        let request = |session, hint: Option<&str>, on| Request::NotifyReplies {
            session,
            launch_id: hint.map(str::to_owned),
            on,
        };

        assert!(matches!(
            daemon
                .handle_from_peer(request(None, Some("own"), Some(true)), Some(AGENT))
                .await,
            Response::NotifyReplies { on: true }
        ));
        assert!(daemon.summary(&own).unwrap().unwrap().notify_replies);
        refused(
            daemon
                .handle_from_peer(request(None, Some("other"), Some(true)), Some(AGENT))
                .await,
            "does not belong",
        );
        refused(
            daemon
                .handle_from_peer(
                    request(Some(other.clone()), Some("own"), Some(true)),
                    Some(AGENT),
                )
                .await,
            "only the owner",
        );
        refused(
            daemon
                .handle_from_peer(request(Some(other.clone()), None, Some(true)), Some(AGENT))
                .await,
            "only the owner",
        );
        assert!(!daemon.summary(&other).unwrap().unwrap().notify_replies);
        assert!(matches!(
            daemon
                .handle_from_peer(request(None, Some("own"), None), Some(AGENT))
                .await,
            Response::NotifyReplies { on: true }
        ));
        assert!(matches!(
            daemon
                .handle_from_peer(request(Some(other.clone()), None, Some(true)), Some(OWNER))
                .await,
            Response::NotifyReplies { on: true }
        ));
        assert!(daemon.summary(&other).unwrap().unwrap().notify_replies);
    }

    #[tokio::test]
    async fn only_the_bound_launch_can_supply_agent_identity() {
        let (root, daemon) = daemon();
        let own = session(&daemon, "own");
        let other = session(&daemon, "other");
        let send = |launch: &str, session: &SessionId| Request::SendPeerPrompt {
            session: session.clone(),
            text: "hello".into(),
            launch_id: launch.into(),
        };
        let other_hint = || Some("other".into());
        let claims = |launch_id: Option<String>| {
            [
                Request::HumanTaskClaim {
                    id: "task".into(),
                    launch_id: launch_id.clone(),
                },
                Request::HumanTaskUnclaim {
                    id: "task".into(),
                    launch_id: launch_id.clone(),
                },
                Request::HumanTaskHandoff {
                    id: "task".into(),
                    to: "other".into(),
                    note: None,
                    launch_id,
                },
            ]
        };
        let forged = [
            send("other", &own),
            ask(other_hint(), &own),
            Request::Peers {
                launch_id: other_hint(),
            },
            Request::Review {
                cwd: root.path().into(),
                target: "changes".into(),
                launch_id: other_hint(),
            },
            Request::AddTask {
                folder: root.path().to_string_lossy().into_owned(),
                text: "step".into(),
                launch_id: other_hint(),
            },
            Request::FinishTask {
                id: "task".into(),
                failed: false,
                result: None,
                launch_id: other_hint(),
            },
            Request::Checks {
                folder: root.path().into(),
                action: ChecksAction::Show,
                launch_id: other_hint(),
            },
            Request::Rehearse {
                folder: root.path().into(),
                base: None,
                items: vec!["main".into()],
                launch_id: other_hint(),
            },
            Request::RehearsalStatus {
                run: "01nosuchrun".into(),
                launch_id: other_hint(),
            },
            task(root.path(), other_hint()),
        ];
        for request in forged.into_iter().chain(claims(other_hint())) {
            refused(
                daemon.handle_from_peer(request, Some(AGENT)).await,
                "this launch id does not belong to the calling process",
            );
        }
        refused(
            daemon
                .handle_from_peer(ask(None, &other), Some(AGENT))
                .await,
            "this launch id does not belong to the calling process",
        );
        for hint in [None, Some("own".into())] {
            for request in claims(hint) {
                refused(
                    daemon.handle_from_peer(request, Some(AGENT)).await,
                    "only the machine owner",
                );
            }
        }

        let local_send = Request::SendPrompt {
            session: other.clone(),
            text: "hello".into(),
        };
        refused(
            daemon
                .handle_from_peer(local_send.clone(), Some(AGENT))
                .await,
            "only the machine owner",
        );
        assert!(matches!(
            daemon.handle_from_peer(local_send, Some(OWNER)).await,
            Response::PromptAccepted { .. }
        ));

        for pid in [AGENT, OWNER] {
            let peers = daemon
                .handle_from_peer(
                    Request::Peers {
                        launch_id: Some("own".into()),
                    },
                    Some(pid),
                )
                .await;
            assert!(
                matches!(peers, Response::Peers { me: Some(ref id), .. } if id == &own),
                "{peers:?}"
            );
            let sent = daemon
                .handle_from_peer(send("own", &other), Some(pid))
                .await;
            assert!(matches!(sent, Response::PromptAccepted { .. }), "{sent:?}");
            let response = daemon
                .handle_from_peer(ask(Some("own".into()), &other), Some(pid))
                .await;
            assert!(
                matches!(
                    response,
                    Response::AskReply {
                        timed_out: false,
                        ..
                    }
                ),
                "{response:?}"
            );
        }
        assert!(matches!(
            daemon
                .handle_from_peer(ask(None, &other), Some(OWNER))
                .await,
            Response::AskReply {
                timed_out: false,
                ..
            }
        ));
    }

    #[tokio::test]
    async fn owner_ancestry_can_claim_release_and_hand_off() {
        let (root, daemon) = daemon();
        {
            let mut g = daemon.lock();
            g.store.set_team_mode(Mode::Team).unwrap();
            g.store
                .add_person("owner", "Owner", Role::Owner, 0)
                .unwrap();
            g.store
                .add_person("member", "Member", Role::Member, 0)
                .unwrap();
        }
        let folder = root.path().join("team-task");
        std::fs::create_dir(&folder).unwrap();
        std::fs::write(
            folder.join("items.json"),
            r#"[{"id":"one","options":[{"id":"a","text":"A"},{"id":"b","text":"B"}]}]"#,
        )
        .unwrap();
        let response = daemon
            .handle_from_peer(task(&folder, None), Some(OWNER))
            .await;
        let Response::HumanTask { task, .. } = response else {
            panic!("{response:?}");
        };
        let claim = Request::HumanTaskClaim {
            id: task.id.clone(),
            launch_id: Some("own".into()),
        };
        let claimed = daemon.handle_from_peer(claim, Some(OWNER)).await;
        assert!(
            matches!(claimed, Response::HumanTaskClaim { claim } if claim.claimed_by == "owner")
        );
        let release = Request::HumanTaskUnclaim {
            id: task.id.clone(),
            launch_id: None,
        };
        assert_eq!(
            daemon.handle_from_peer(release, Some(OWNER)).await,
            Response::HumanTaskUnclaimed { cleared: true }
        );
        let handoff = Request::HumanTaskHandoff {
            id: task.id,
            to: "member".into(),
            note: Some("Please review".into()),
            launch_id: None,
        };
        let reassigned = daemon.handle_from_peer(handoff, Some(OWNER)).await;
        assert!(
            matches!(reassigned, Response::HumanTaskClaim { claim } if claim.claimed_by == "member")
        );
    }

    #[tokio::test]
    async fn cancellation_requires_owner_or_the_authorized_poster() {
        let (root, daemon) = daemon();
        session(&daemon, "own");
        session(&daemon, "other");
        let folder = root.path().join("task");
        std::fs::create_dir(&folder).unwrap();
        std::fs::write(
            folder.join("items.json"),
            r#"[{"id":"one","options":[{"id":"a","text":"A"},{"id":"b","text":"B"}]}]"#,
        )
        .unwrap();

        for pid in [AGENT, OWNER] {
            let created = daemon
                .handle_from_peer(task(&folder, Some("own".into())), Some(AGENT))
                .await;
            let Response::HumanTask { task, .. } = created else {
                panic!("{created:?}");
            };
            let cancel = |launch_id| Request::HumanTaskCancel {
                id: task.id.clone(),
                launch_id,
            };
            for hint in [None, Some("other".into())] {
                refused(
                    daemon.handle_from_peer(cancel(hint), Some(AGENT)).await,
                    "this launch id does not belong to the calling process",
                );
            }
            refused(
                daemon
                    .handle_from_peer(cancel(Some("own".into())), Some(OTHER_WRAPPER))
                    .await,
                "this launch id does not belong to the calling process",
            );
            refused(
                daemon
                    .handle_from_peer(cancel(Some("other".into())), Some(OTHER_WRAPPER))
                    .await,
                "only the owner or poster",
            );
            assert_eq!(daemon.task_status(&task.id).unwrap().state, DeckState::Open);
            let hint = (pid == AGENT).then(|| "own".into());
            let response = daemon.handle_from_peer(cancel(hint), Some(pid)).await;
            assert!(matches!(
                response,
                Response::HumanTask { task, .. } if task.state == DeckState::Cancelled
            ));
        }
    }

    #[tokio::test]
    async fn deck_cancel_checks_the_poster_of_swipe_tasks() {
        let (root, daemon) = daemon();
        let own = session(&daemon, "own");
        let folder = root.path().join("deck");
        std::fs::create_dir(&folder).unwrap();
        std::fs::write(folder.join("card.png"), b"\x89PNG\r\n\x1a\n").unwrap();
        std::fs::write(
            folder.join("items.json"),
            r#"[{"id":"one","image":"card.png"}]"#,
        )
        .unwrap();
        let deck = daemon
            .create_deck_record(
                &folder,
                DeckLabels::parse("right=yes,left=no").unwrap(),
                true,
                Some(own),
            )
            .unwrap();

        let cancel = |launch_id| Request::DeckCancel {
            id: deck.id.clone(),
            launch_id,
        };
        for hint in [None, Some("other".into())] {
            refused(
                daemon.handle_from_peer(cancel(hint), Some(AGENT)).await,
                "this launch id does not belong to the calling process",
            );
        }
        let response = daemon
            .handle_from_peer(cancel(Some("own".into())), Some(AGENT))
            .await;
        assert!(matches!(response, Response::Deck { deck } if deck.state == DeckState::Cancelled));
    }

    #[tokio::test]
    async fn only_the_owner_returns_a_task_and_its_waiting_poster_needs_no_prompt() {
        let (root, daemon) = daemon();
        let own = session(&daemon, "own");
        session(&daemon, "other");
        let request = compare(root.path(), "task", Some("own"), None);
        let task = task_of(daemon.handle_from_peer(request, Some(AGENT)).await);
        let send_back = |launch_id| Request::HumanTaskReturn {
            id: task.id.clone(),
            reason: "Add a scale bar".into(),
            launch_id,
        };
        for hint in [None, Some("own".into())] {
            refused(
                daemon.handle_from_peer(send_back(hint), Some(AGENT)).await,
                "only the machine owner",
            );
        }
        let response = daemon.handle_from_peer(send_back(None), Some(OWNER)).await;
        assert!(matches!(
            &response,
            Response::HumanTask { task, .. } if task.returned.is_some()
        ));
        let pending = || {
            daemon.notify_completed_tasks();
            daemon.task_record(&task.id).unwrap()
        };
        let seen = task_of(daemon.handle_from_peer(status(&task.id), Some(AGENT)).await);
        assert_eq!(seen.returned.unwrap().reason, "Add a scale bar");
        // Reading the status isn't proof the reason was shown, and nobody but
        // the poster can say it was.
        assert!(!pending().notified);
        let receipt = Request::HumanTaskReturnRead {
            id: task.id.clone(),
        };
        for pid in [Some(OWNER), Some(OTHER_WRAPPER), Some(UNBOUND_AGENT), None] {
            daemon.handle_from_peer(receipt.clone(), pid).await;
            assert!(!pending().notified);
        }
        let response = daemon.handle_from_peer(receipt, Some(AGENT)).await;
        assert_eq!(response, Response::Ok);
        assert!(pending().notified);
        assert!(
            daemon
                .wait_for_prompt(&own, std::time::Duration::from_millis(30))
                .await
                .is_none()
        );
    }

    #[tokio::test]
    async fn an_older_task_wait_still_gets_the_reason_as_a_prompt() {
        let (root, daemon) = daemon();
        let own = session(&daemon, "own");
        let request = compare(root.path(), "task", Some("own"), None);
        let task = task_of(daemon.handle_from_peer(request, Some(AGENT)).await);
        daemon
            .return_task(&task.id, "Add a scale bar", ClaimActor::LocalOwner)
            .unwrap();
        // It polls the status, sees a cancelled task and sends no receipt.
        let seen = task_of(daemon.handle_from_peer(status(&task.id), Some(AGENT)).await);
        assert_eq!(seen.state, DeckState::Cancelled);
        let prompt = daemon
            .wait_for_prompt(&own, std::time::Duration::from_secs(30))
            .await
            .expect("the reason arrives as a prompt after the grace period");
        assert!(prompt.text.contains("Add a scale bar"));
    }

    #[tokio::test]
    async fn status_shows_a_return_and_its_links_only_to_the_owner_and_poster() {
        let (root, daemon) = daemon();
        session(&daemon, "own");
        session(&daemon, "other");
        let post = async |name: &str, launch: Option<&str>, pid: u32, replaces: Option<&str>| {
            let request = compare(root.path(), name, launch, replaces);
            task_of(daemon.handle_from_peer(request, Some(pid)).await)
        };
        let read = async |id: &str, pid: Option<u32>| {
            task_of(daemon.handle_from_peer(status(id), pid).await)
        };
        let strangers = [Some(OTHER_WRAPPER), Some(UNBOUND_AGENT), None];
        let send_back = |id: &str| {
            daemon
                .return_task(id, "secret", ClaimActor::LocalOwner)
                .unwrap()
        };

        let first = post("first", Some("own"), AGENT, None).await;
        send_back(&first.id);
        let second = post("second", Some("own"), AGENT, Some(&first.id)).await;
        for pid in [OWNER, AGENT] {
            let old = read(&first.id, Some(pid)).await;
            assert_eq!(old.returned.unwrap().reason, "secret");
            assert_eq!(old.successor.as_ref(), Some(&second.id));
            let new = read(&second.id, Some(pid)).await;
            assert_eq!(new.revises.unwrap().id, first.id);
        }
        for pid in strangers {
            let old = read(&first.id, pid).await;
            assert_eq!(old.state, DeckState::Cancelled, "the state stays readable");
            assert_eq!((old.returned, old.successor), (None, None));
            assert_eq!(read(&second.id, pid).await.revises, None);
        }

        // The owner replaced this one: its poster may read only its own side.
        send_back(&second.id);
        let third = post("third", None, OWNER, Some(&second.id)).await;
        let old = read(&second.id, Some(AGENT)).await;
        assert_eq!(old.returned.unwrap().reason, "secret");
        assert_eq!(old.successor, None);
        assert_eq!(read(&third.id, Some(AGENT)).await.revises, None);
        let new = read(&third.id, Some(OWNER)).await;
        assert_eq!(new.revises.unwrap().id, second.id);
        let again = compare(root.path(), "fourth", Some("own"), Some(&second.id));
        let response = daemon.handle_from_peer(again, Some(AGENT)).await;
        assert!(!format!("{response:?}").contains(&third.id));
        refused(response, "already has a replacement");
    }
}
