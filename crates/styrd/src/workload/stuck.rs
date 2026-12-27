//! The stuck-run watchdog: a run in the workload queue whose processes use no CPU
//! time for a long while is flagged ("Looks stuck"). It only alerts; the owner
//! decides (**Stop it** / **Keep waiting**). Nothing is stopped by itself.
//!
//! Output is judged by CPU time: a process that prints must run, and a run whose
//! whole process tree has used none for 20 minutes has printed nothing either.

use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
    time::Duration,
};

use anyhow::{Result, bail, ensure};
use styr_core::{event::now_ms, ids::SessionId, workload::WorkloadKind};

use super::{Gate, process_alive};
use crate::{Daemon, push::Notification};

/// No CPU time for this long: the run looks stuck. Generous on purpose (a big
/// link, a network wait, a test that sleeps).
pub(super) const STUCK_AFTER: Duration = Duration::from_secs(20 * 60);
/// How often the processes are sampled.
pub(super) const SAMPLE_EVERY: Duration = Duration::from_secs(60);
/// Between a polite stop and a forced one.
const KILL_AFTER: Duration = Duration::from_secs(10);
/// CPU time (seconds) that counts as a change; `ps` resolves hundredths.
const EPSILON: f64 = 0.005;

/// A process's start time: with its number it names one process, and not a later
/// one that got the number.
type Started = (u64, u64);

/// What the watchdog knows about one running item.
pub(super) struct Watch {
    /// The process whose children (and group, when it leads one) are sampled.
    root: u32,
    /// When `root` started. Without it nothing is ever signaled to `root`.
    started: Option<Started>,
    /// The root is an agent's process, looked up again each sample (a retry has a
    /// new one).
    from_agent: bool,
    /// What it is running, for the message (never shown as the item's command).
    what: Option<String>,
    usage: Option<Usage>,
    /// When the usage last changed (ms).
    since: i64,
    /// This run has been pushed about: once per run.
    notified: bool,
    /// The owner chose **Keep waiting**: this run is not flagged again.
    silenced: bool,
}

/// What a sample sees of a run's processes.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Usage {
    /// CPU seconds, all together.
    pub cpu: f64,
    /// Which processes there are: new ones appearing is activity too.
    pub shape: u64,
}

pub(super) enum Verdict {
    /// Not stuck (or never will be flagged: silenced).
    Fine,
    /// Flagged, for this long (ms). `newly`: it is to be pushed about, once.
    Stuck { idle_ms: i64, newly: bool },
}

impl Watch {
    pub(super) fn new(root: u32, what: Option<String>, now: i64) -> Self {
        Self {
            root,
            started: crate::daemon::caller::started(root).filter(|s| *s != (0, 0)),
            from_agent: false,
            what,
            usage: None,
            since: now,
            notified: false,
            silenced: false,
        }
    }

    /// One sample, or `None` when the processes are gone.
    pub(super) fn observe(&mut self, now: i64, usage: Option<Usage>, after: Duration) -> Verdict {
        let moved = match (self.usage, usage) {
            (Some(before), Some(usage)) => {
                (usage.cpu - before.cpu).abs() > EPSILON || usage.shape != before.shape
            }
            // First sample, or the processes vanished: a fresh start either way.
            _ => true,
        };
        self.usage = usage;
        if moved {
            self.since = now;
            return Verdict::Fine;
        }
        let idle_ms = now - self.since;
        if self.silenced || idle_ms < after.as_millis() as i64 {
            return Verdict::Fine;
        }
        let newly = !self.notified;
        self.notified = true;
        Verdict::Stuck { idle_ms, newly }
    }
}

/// A run that has just been flagged.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Stuck {
    pub id: String,
    pub kind: WorkloadKind,
    pub label: String,
    pub session: Option<SessionId>,
    pub what: String,
    pub idle_ms: i64,
}

impl Stuck {
    /// "cargo test looks stuck in nightshift, 0% CPU for 40 min".
    pub(crate) fn line(&self) -> String {
        stuck_line(&self.what, &self.label, self.idle_ms)
    }
}

fn stuck_line(what: &str, label: &str, idle_ms: i64) -> String {
    format!(
        "{what} looks stuck in {label}, 0% CPU for {} min",
        (idle_ms / 60_000).max(1)
    )
}

impl Gate {
    /// A running item's work is `pid`: watch it. A different process (the next
    /// step) starts a fresh clock; the same one keeps it. Not a process number
    /// that cannot be one (0 and 1 would name groups or init).
    pub(crate) fn track_process(&self, id: &str, pid: u32, what: Option<&str>) {
        if pid <= 1 {
            return;
        }
        let mut state = self.lock();
        let silenced_before = state.silenced.contains(id);
        let Some(run) = state.running.iter_mut().find(|run| run.item.id == id) else {
            return;
        };
        if run.watch.as_ref().is_some_and(|w| w.root == pid) {
            return;
        }
        let (silenced, notified) = run
            .watch
            .as_ref()
            .map_or((silenced_before, false), |w| (w.silenced || silenced_before, w.notified));
        let what = what.map(styr_core::workload::safe_command_label);
        let mut watch = Watch::new(pid, what, now_ms());
        watch.silenced = silenced;
        watch.notified = notified;
        run.watch = Some(watch);
        run.item.stuck_ms = None;
    }

    /// The command a `styr turn` runs as `child`. Only a process that really is the
    /// child of that `styr turn` is watched (the number came over a socket).
    pub(crate) fn track_turn_child(&self, id: &str, caller: Option<u32>, child: u32, command: &str) {
        let known = self.lock().running.iter().any(|run| {
            run.item.id == id && run.watch.as_ref().is_some_and(|w| w.root == child)
        });
        if known {
            return;
        }
        let Some(caller) = caller else { return };
        if crate::daemon::caller::parent_and_start(child).map(|(parent, _)| parent) == Some(caller) {
            self.track_process(id, child, Some(command));
        }
    }

    /// Sample every watched run. `agent_pid` finds the process of an agent session
    /// (jobs and nights have no other). Returns the runs to push about.
    pub(crate) fn watch_tick(
        &self,
        now: i64,
        after: Duration,
        agent_pid: &dyn Fn(&SessionId) -> Option<u32>,
    ) -> Vec<Stuck> {
        // Looking an agent up takes the daemon's lock: never with this one held.
        let (probe, lookups) = {
            let state = self.lock();
            let lookups: Vec<(String, Vec<SessionId>)> = state
                .running
                .iter()
                .filter(|run| {
                    !run.agents.is_empty() && run.watch.as_ref().is_none_or(|w| w.from_agent)
                })
                .map(|run| (run.item.id.clone(), run.agents.iter().cloned().collect()))
                .collect();
            (state.probe.clone(), lookups)
        };
        let found: Vec<(String, u32)> = lookups
            .into_iter()
            .filter_map(|(id, sessions)| Some((id, sessions.iter().find_map(agent_pid)?)))
            .filter(|(_, pid)| *pid > 1)
            .collect();
        let roots: Vec<u32> = {
            let mut state = self.lock();
            let silenced: HashSet<String> = state.silenced.clone();
            for (id, pid) in found {
                let Some(run) = state.running.iter_mut().find(|run| run.item.id == id) else {
                    continue;
                };
                if run.watch.as_ref().is_some_and(|w| w.root == pid) {
                    continue;
                }
                // A retry has a new process: a fresh clock, the same silence.
                let mut watch = Watch::new(pid, None, now);
                watch.from_agent = true;
                if let Some(old) = &run.watch {
                    watch.silenced = old.silenced;
                    watch.notified = old.notified;
                }
                watch.silenced |= silenced.contains(&id);
                run.watch = Some(watch);
                run.item.stuck_ms = None;
            }
            state
                .running
                .iter()
                .filter_map(|run| run.watch.as_ref().map(|w| w.root))
                .collect::<HashSet<_>>()
                .into_iter()
                .collect()
        };
        if roots.is_empty() {
            return vec![];
        }
        let usages = match &probe {
            Some(probe) => probe.group_cpus(&roots),
            None => system_group_cpus(&roots),
        };
        let mut flagged = vec![];
        let mut changed = false;
        let mut state = self.lock();
        for run in &mut state.running {
            let Some(watch) = &mut run.watch else { continue };
            let usage = usages.get(&watch.root).copied();
            let before = run.item.stuck_ms;
            match watch.observe(now, usage, after) {
                Verdict::Fine => run.item.stuck_ms = None,
                Verdict::Stuck { idle_ms, newly } => {
                    run.item.stuck_ms = Some(idle_ms);
                    if newly {
                        flagged.push(Stuck {
                            id: run.item.id.clone(),
                            kind: run.item.kind,
                            label: run.item.label.clone(),
                            session: run.item.session.clone(),
                            what: watch.what.clone().unwrap_or_else(|| {
                                run.item
                                    .command
                                    .clone()
                                    .unwrap_or_else(|| run.item.kind.as_str().to_owned())
                            }),
                            idle_ms,
                        });
                    }
                }
            }
            // The age shown moves every minute; only a flag appearing or going matters.
            changed |= before.is_some() != run.item.stuck_ms.is_some();
        }
        drop(state);
        if changed {
            self.wake();
        }
        flagged
    }

    /// Runs flagged now, with what to tell a Lead waiting for them: by run id, and
    /// by the sessions working in it (a helper's job).
    pub(crate) fn stuck_runs(&self) -> HashMap<String, String> {
        let mut out = HashMap::new();
        for run in &self.lock().running {
            let Some(idle) = run.item.stuck_ms else { continue };
            let what = run
                .watch
                .as_ref()
                .and_then(|w| w.what.clone())
                .or_else(|| run.item.command.clone())
                .unwrap_or_else(|| run.item.kind.as_str().to_owned());
            let line = stuck_line(&what, &run.item.label, idle);
            for session in &run.agents {
                out.insert(session.as_str().to_owned(), line.clone());
            }
            out.insert(run.item.id.clone(), line);
        }
        out
    }

    /// **Keep waiting**: this run is not flagged again, also after a restart.
    pub(super) fn keep_waiting(&self, id: &str) -> Result<()> {
        let mut state = self.lock();
        let Some(run) = state.running.iter_mut().find(|run| run.item.id == id) else {
            bail!("That run is not running.");
        };
        let Some(watch) = &mut run.watch else {
            bail!("That run is not being watched.");
        };
        watch.silenced = true;
        run.item.stuck_ms = None;
        if state.silenced.insert(id.to_owned())
            && let Some(file) = &state.silenced_file
        {
            let appended = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(file)
                .and_then(|mut f| std::io::Write::write_all(&mut f, format!("{id}\n").as_bytes()));
            if let Err(error) = appended {
                tracing::warn!(%error, "couldn't keep a silenced stuck run");
            }
        }
        Ok(())
    }

    /// **Stop it**: ask the flagged run's processes to end, and force the ones still
    /// there after a moment. Each is signaled only while it is the process that was
    /// seen (same number and start time), one by one, never by process group.
    pub(super) fn stop_run(&self, id: &str) -> Result<()> {
        let (root, started) = {
            let state = self.lock();
            let Some(run) = state.running.iter().find(|run| run.item.id == id) else {
                bail!("That run is not running.");
            };
            // Only what was flagged: a stale tap must not hit the next step.
            if run.item.stuck_ms.is_none() {
                bail!("That run isn't flagged as stuck.");
            }
            let Some(watch) = &run.watch else {
                bail!("Styrman does not know which processes that run uses.");
            };
            let Some(started) = watch.started else {
                bail!("Styrman can't tell which process that run is, so it won't stop it.");
            };
            (watch.root, started)
        };
        ensure!(
            crate::daemon::caller::started(root) == Some(started),
            "That run's process has already ended."
        );
        let members = tree_of(root, started);
        for (pid, identity) in &members {
            signal_if(*pid, Some(*identity), libc::SIGTERM);
        }
        std::thread::spawn(move || {
            std::thread::sleep(KILL_AFTER);
            for (pid, identity) in members {
                signal_if(pid, Some(identity), libc::SIGKILL);
            }
        });
        Ok(())
    }
}

/// The runs **Keep waiting** was chosen for, the newest few.
pub(super) fn saved_silenced(file: &std::path::Path) -> HashSet<String> {
    const KEPT: usize = 200;
    let text = std::fs::read_to_string(file).unwrap_or_default();
    let lines: Vec<&str> = text.lines().filter(|l| !l.is_empty()).collect();
    let kept = &lines[lines.len().saturating_sub(KEPT)..];
    if kept.len() < lines.len() {
        let _ = std::fs::write(file, format!("{}\n", kept.join("\n")));
    }
    kept.iter().map(|l| (*l).to_owned()).collect()
}

/// Signal `pid` only if it is still the process that started at `identity`.
fn signal_if(pid: u32, identity: Option<Started>, signal: libc::c_int) {
    if pid <= 1 || identity.is_none() || crate::daemon::caller::started(pid) != identity {
        return;
    }
    // SAFETY: a plain signal to one process just checked to be the one seen.
    unsafe { libc::kill(pid as libc::pid_t, signal) };
}

/// `root` and everything below it (and, when it leads its group, the group's
/// other members), each with its start time. Other users' processes are left out.
fn tree_of(root: u32, started: Started) -> Vec<(u32, Started)> {
    let listing = std::process::Command::new("/bin/ps")
        .args(["-ax", "-o", "pid=,ppid=,pgid="])
        .output()
        .ok()
        .filter(|out| out.status.success())
        .map(|out| String::from_utf8_lossy(&out.stdout).into_owned())
        .unwrap_or_default();
    let mut out = vec![(root, started)];
    for pid in tree_pids(&listing, root) {
        if pid == root {
            continue;
        }
        if let Some(identity) = crate::daemon::caller::started(pid).filter(|s| *s != (0, 0)) {
            out.push((pid, identity));
        }
    }
    out
}

/// The numbers of `root`'s descendants, and its group when it leads one.
fn tree_pids(listing: &str, root: u32) -> Vec<u32> {
    let rows: Vec<(u32, u32, u32)> = listing
        .lines()
        .filter_map(|line| {
            let mut parts = line.split_whitespace();
            Some((
                parts.next()?.parse().ok()?,
                parts.next()?.parse().ok()?,
                parts.next()?.parse().ok()?,
            ))
        })
        .collect();
    let leads = rows.iter().any(|(pid, _, pgid)| *pid == root && *pgid == root);
    let mut members: HashSet<u32> = HashSet::from([root]);
    if leads {
        members.extend(rows.iter().filter(|r| r.2 == root).map(|r| r.0));
    }
    let mut grew = true;
    while grew {
        grew = false;
        for (pid, ppid, _) in &rows {
            if members.contains(ppid) && members.insert(*pid) {
                grew = true;
            }
        }
    }
    members.remove(&0);
    let mut pids: Vec<u32> = members.into_iter().filter(|p| *p > 1).collect();
    pids.sort_unstable();
    pids
}

pub(super) fn system_group_cpus(roots: &[u32]) -> HashMap<u32, Usage> {
    let output = std::process::Command::new("/bin/ps")
        .args(["-ax", "-o", "pid=,ppid=,pgid=,time="])
        .output();
    match output {
        Ok(out) if out.status.success() => {
            group_cpus(&String::from_utf8_lossy(&out.stdout), roots)
        }
        _ => HashMap::new(),
    }
}

/// What each root's processes use: its descendants and, when it leads one, its
/// process group. A root that is not listed is gone and has no entry.
pub(super) fn group_cpus(listing: &str, roots: &[u32]) -> HashMap<u32, Usage> {
    let mut cpus: HashMap<u32, f64> = HashMap::new();
    for line in listing.lines() {
        let mut parts = line.split_whitespace();
        if let (Some(pid), Some(_), Some(_), Some(time)) =
            (parts.next(), parts.next(), parts.next(), parts.next())
            && let (Ok(pid), Some(cpu)) = (pid.parse::<u32>(), cpu_seconds(time))
        {
            cpus.insert(pid, cpu);
        }
    }
    let table: String = listing
        .lines()
        .map(|l| l.split_whitespace().take(3).collect::<Vec<_>>().join(" "))
        .collect::<Vec<_>>()
        .join("\n");
    let mut out = HashMap::new();
    for &root in roots {
        if !cpus.contains_key(&root) {
            continue;
        }
        let pids = tree_pids(&table, root);
        let cpu = pids.iter().filter_map(|p| cpus.get(p)).sum();
        let shape = pids.iter().fold(0xcbf29ce484222325_u64, |h, p| {
            (h ^ u64::from(*p)).wrapping_mul(0x100000001b3)
        });
        out.insert(root, Usage { cpu, shape });
    }
    out
}

/// `ps` CPU time: `[[dd-]hh:]mm:ss[.cc]`.
fn cpu_seconds(text: &str) -> Option<f64> {
    let (days, rest) = match text.split_once('-') {
        Some((d, rest)) => (d.parse::<f64>().ok()?, rest),
        None => (0.0, text),
    };
    let mut total = 0.0;
    for part in rest.split(':') {
        total = total * 60.0 + part.parse::<f64>().ok()?;
    }
    Some(days * 86_400.0 + total)
}

impl Daemon {
    /// Once a minute: sample the watched runs, flag the quiet ones. Returns the
    /// runs flagged now (the caller pushes).
    pub(crate) fn watch_runs(&self) -> Vec<Stuck> {
        let now = now_ms();
        if !self.workload.watch_due(now) {
            return vec![];
        }
        self.workload.watch_tick(now, STUCK_AFTER, &|session| {
            self.workload_agent_pid(session)
        })
    }

    /// The push for a stuck run: about its Lead's session, or the run's own when
    /// it has no Lead. Never stops anything.
    pub(crate) fn stuck_notification(&self, stuck: &Stuck) -> Notification {
        let session = stuck.session.as_ref().map(|session| self.lead_of_run(session));
        Notification {
            title: "Styrman · Looks stuck".into(),
            body: format!(
                "{}. Open the workload to stop it or keep waiting.",
                stuck.line()
            ),
            session,
            category: Some("STUCK_RUN"),
            collapse_id: Some(format!("stuck-{}", stuck.id)),
            request: Some(stuck.id.clone()),
        }
    }
}

pub(crate) async fn watch(daemon: Arc<Daemon>) {
    let d = daemon.clone();
    let flagged = tokio::task::spawn_blocking(move || d.watch_runs())
        .await
        .unwrap_or_default();
    for stuck in flagged {
        tracing::info!(run = %stuck.id, "{}", stuck.line());
        let n = daemon.stuck_notification(&stuck);
        // Slow delivery must not hold up the next samples.
        let d = daemon.clone();
        tokio::spawn(async move { d.push_to_devices(&n, true).await });
    }
}

impl Gate {
    /// Whether a minute passed since the last sample (and note this one).
    pub(crate) fn watch_due(&self, now: i64) -> bool {
        let mut state = self.lock();
        if state
            .last_watch
            .is_some_and(|at| now - at < SAMPLE_EVERY.as_millis() as i64 - 1_000)
        {
            return false;
        }
        state.last_watch = Some(now);
        true
    }
}

/// A probe for tests: chosen CPU seconds per root.
#[cfg(test)]
#[derive(Default)]
pub(crate) struct FixedCpu(pub std::sync::Mutex<HashMap<u32, f64>>);

#[cfg(test)]
impl FixedCpu {
    pub(crate) fn set(&self, root: u32, cpu: f64) {
        self.0.lock().unwrap().insert(root, cpu);
    }
}

#[cfg(test)]
impl super::Probe for FixedCpu {
    fn pressure(&self) -> super::Pressure {
        super::Pressure::default()
    }

    fn group_cpus(&self, roots: &[u32]) -> HashMap<u32, Usage> {
        let all = self.0.lock().unwrap();
        roots
            .iter()
            .filter_map(|root| all.get(root).map(|cpu| (*root, Usage { cpu: *cpu, shape: 0 })))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use styr_core::workload::{WorkloadAction, WorkloadState};

    const MIN: i64 = 60_000;

    fn u(cpu: f64) -> Option<Usage> {
        Some(Usage { cpu, shape: 1 })
    }

    #[test]
    fn cpu_time_formats() {
        assert_eq!(cpu_seconds("0:01.50"), Some(1.5));
        assert_eq!(cpu_seconds("12:34.00"), Some(754.0));
        assert_eq!(cpu_seconds("1:02:03"), Some(3723.0));
        assert_eq!(cpu_seconds("2-01:00:00"), Some(2.0 * 86_400.0 + 3600.0));
        assert_eq!(cpu_seconds("nope"), None);
    }

    #[test]
    fn group_cpu_sums_children_and_a_led_group_and_skips_others() {
        let listing = "\
 10 1 10 0:01.00
 11 10 10 0:02.00
 12 11 12 0:04.00
 13 1 13 9:00.00
 14 1 10 0:00.50
 20 1 5 0:07.00
 21 20 5 0:01.00
 22 1 5 0:30.00
";
        let cpus = group_cpus(listing, &[10, 13, 20, 99]);
        // 10 leads its group: itself, 11, 14, and 12 below 11.
        assert_eq!(cpus[&10].cpu, 7.5);
        assert_eq!(cpus[&13].cpu, 540.0);
        // 20 shares group 5 with 22 (a caller's group): only 20 and its child count.
        assert_eq!(cpus[&20].cpu, 8.0);
        assert!(!cpus.contains_key(&99));
        assert_ne!(cpus[&10].shape, cpus[&20].shape);
    }

    #[test]
    fn a_tree_never_includes_a_group_it_does_not_lead() {
        let listing = " 20 1 5\n 21 20 5\n 22 1 5\n 23 21 5\n";
        assert_eq!(tree_pids(listing, 20), vec![20, 21, 23]);
        assert_eq!(tree_pids(" 5 1 5\n 6 1 5\n", 5), vec![5, 6]);
        // Never init or the kernel.
        assert_eq!(tree_pids(" 1 0 1\n 2 1 1\n", 1), vec![2]);
    }

    #[test]
    fn flags_only_after_the_whole_window_without_cpu_and_pushes_once() {
        let after = Duration::from_secs(20 * 60);
        let mut watch = Watch::new(10, None, 0);
        assert!(matches!(watch.observe(0, u(5.0), after), Verdict::Fine));
        assert!(matches!(watch.observe(19 * MIN, u(5.0), after), Verdict::Fine));
        match watch.observe(20 * MIN, u(5.0), after) {
            Verdict::Stuck { idle_ms, newly } => assert_eq!((idle_ms, newly), (20 * MIN, true)),
            Verdict::Fine => panic!("should be flagged"),
        }
        match watch.observe(21 * MIN, u(5.0), after) {
            Verdict::Stuck { newly, .. } => assert!(!newly),
            Verdict::Fine => panic!("still stuck"),
        }
        // Any CPU time clears it and restarts the clock...
        assert!(matches!(watch.observe(22 * MIN, u(5.5), after), Verdict::Fine));
        assert!(matches!(watch.observe(41 * MIN, u(5.5), after), Verdict::Fine));
        // ...and a second stall is shown again, but isn't pushed again.
        match watch.observe(43 * MIN, u(5.5), after) {
            Verdict::Stuck { newly, .. } => assert!(!newly, "one push per run"),
            Verdict::Fine => panic!("stalled again"),
        }
        // A new process appearing counts as activity, whatever its CPU.
        let other = Some(Usage { cpu: 5.5, shape: 2 });
        assert!(matches!(watch.observe(44 * MIN, other, after), Verdict::Fine));
    }

    #[test]
    fn gone_processes_and_silence_never_flag() {
        let after = Duration::from_secs(20 * 60);
        let mut watch = Watch::new(10, None, 0);
        assert!(matches!(watch.observe(0, u(1.0), after), Verdict::Fine));
        assert!(matches!(watch.observe(30 * MIN, None, after), Verdict::Fine));
        assert!(matches!(watch.observe(60 * MIN, None, after), Verdict::Fine));

        let mut watch = Watch::new(10, None, 0);
        watch.silenced = true;
        watch.observe(0, u(1.0), after);
        assert!(matches!(watch.observe(90 * MIN, u(1.0), after), Verdict::Fine));
    }

    #[test]
    fn line_reads_like_the_idea() {
        assert_eq!(
            stuck_line("cargo test", "nightshift", 40 * MIN),
            "cargo test looks stuck in nightshift, 0% CPU for 40 min"
        );
    }

    fn daemon_with(cpu: &Arc<FixedCpu>) -> Arc<Daemon> {
        let daemon = Daemon::open(crate::store::Store::open_in_memory().unwrap(), vec![]).unwrap();
        daemon.set_workload_probe(cpu.clone());
        daemon
    }

    #[tokio::test]
    async fn a_quiet_run_is_flagged_once_told_to_leads_and_can_be_silenced() {
        let cpu = Arc::new(FixedCpu::default());
        cpu.set(4242, 3.0);
        let daemon = daemon_with(&cpu);
        let gate = &daemon.workload;
        let _permit = gate
            .enqueue("run".into(), WorkloadKind::Checks, "nightshift".into(), None)
            .wait()
            .await
            .unwrap();
        gate.track_process("run", 4242, Some("cargo test"));
        let after = STUCK_AFTER;
        let none = |_: &SessionId| None;
        let t0 = now_ms();

        assert!(gate.watch_tick(t0, after, &none).is_empty());
        assert!(gate.watch_tick(t0 + 19 * MIN, after, &none).is_empty());
        assert!(gate.stuck_runs().is_empty());

        let flagged = gate.watch_tick(t0 + 40 * MIN, after, &none);
        assert_eq!(flagged.len(), 1);
        assert_eq!(
            flagged[0].line(),
            "cargo test looks stuck in nightshift, 0% CPU for 40 min"
        );
        let item = &gate.snapshot().items[0];
        assert_eq!((item.state, item.stuck_ms), (WorkloadState::Running, Some(40 * MIN)));
        assert_eq!(item.command, None, "the stuck line doesn't rename the item");
        assert!(gate.stuck_runs()["run"].contains("cargo test looks stuck"));

        assert!(gate.watch_tick(t0 + 41 * MIN, after, &none).is_empty());
        let n = daemon.stuck_notification(&flagged[0]);
        assert_eq!(n.category, Some("STUCK_RUN"));
        assert_eq!(n.request.as_deref(), Some("run"));

        // CPU time moving clears the flag; it stalls again later without a new push.
        cpu.set(4242, 9.0);
        assert!(gate.watch_tick(t0 + 42 * MIN, after, &none).is_empty());
        assert_eq!(gate.snapshot().items[0].stuck_ms, None);
        assert!(gate.watch_tick(t0 + 70 * MIN, after, &none).is_empty());
        assert!(gate.snapshot().items[0].stuck_ms.is_some());

        // Keep waiting: never flagged again, however long it stays quiet.
        gate.apply(WorkloadAction::KeepWaiting { id: "run".into() }).unwrap();
        assert_eq!(gate.snapshot().items[0].stuck_ms, None);
        assert!(gate.watch_tick(t0 + 200 * MIN, after, &none).is_empty());
        assert!(gate.stuck_runs().is_empty());
        assert!(gate.apply(WorkloadAction::KeepWaiting { id: "other".into() }).is_err());
    }

    #[tokio::test]
    async fn keep_waiting_survives_a_restart() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("workload-silenced.txt");
        let cpu = Arc::new(FixedCpu::default());
        cpu.set(4242, 1.0);
        let daemon = daemon_with(&cpu);
        let gate = &daemon.workload;
        gate.lock().silenced_file = Some(file.clone());
        let _permit = gate
            .enqueue("run".into(), WorkloadKind::Checks, "app".into(), None)
            .wait()
            .await
            .unwrap();
        gate.track_process("run", 4242, None);
        gate.apply(WorkloadAction::KeepWaiting { id: "run".into() }).unwrap();
        assert!(saved_silenced(&file).contains("run"));

        // A new daemon sees the same run (a command that outlived the old one).
        let again = daemon_with(&cpu);
        again.workload.lock().silenced = saved_silenced(&file);
        let _permit = again
            .workload
            .enqueue("run".into(), WorkloadKind::Checks, "app".into(), None)
            .wait()
            .await
            .unwrap();
        again.workload.track_process("run", 4242, None);
        let none = |_: &SessionId| None;
        let t0 = now_ms();
        again.workload.watch_tick(t0, STUCK_AFTER, &none);
        assert!(again.workload.watch_tick(t0 + 60 * MIN, STUCK_AFTER, &none).is_empty());
        assert_eq!(again.workload.snapshot().items[0].stuck_ms, None);
    }

    #[tokio::test]
    async fn a_job_is_watched_through_its_agent_and_a_retry_starts_a_new_clock() {
        let cpu = Arc::new(FixedCpu::default());
        cpu.set(77, 1.0);
        cpu.set(78, 1.0);
        let daemon = daemon_with(&cpu);
        let gate = &daemon.workload;
        let _permit = gate
            .enqueue("job".into(), WorkloadKind::Job, "Nightly".into(), None)
            .wait()
            .await
            .unwrap();
        let agent = SessionId::from("agent");
        gate.track_agent("job", &agent);
        let pid = std::sync::atomic::AtomicU32::new(77);
        let find = |s: &SessionId| {
            (s == &agent).then(|| pid.load(std::sync::atomic::Ordering::SeqCst))
        };
        let t0 = now_ms();
        assert!(gate.watch_tick(t0, STUCK_AFTER, &find).is_empty());
        let flagged = gate.watch_tick(t0 + 25 * MIN, STUCK_AFTER, &find);
        assert_eq!(flagged.len(), 1);
        assert_eq!(flagged[0].line(), "job looks stuck in Nightly, 0% CPU for 25 min");
        // Told to a Lead waiting on the helper too.
        assert!(gate.stuck_runs().contains_key("agent"));

        // The retry's agent is a new process: nothing is flagged for the old one.
        pid.store(78, std::sync::atomic::Ordering::SeqCst);
        assert!(gate.watch_tick(t0 + 26 * MIN, STUCK_AFTER, &find).is_empty());
        assert_eq!(gate.snapshot().items[0].stuck_ms, None);

        // The processes are gone: nothing to flag.
        cpu.0.lock().unwrap().clear();
        assert!(gate.watch_tick(t0 + 80 * MIN, STUCK_AFTER, &find).is_empty());
        assert_eq!(gate.snapshot().items[0].stuck_ms, None);
    }

    /// A shell with a sleeping child, in the test's own process group (as a
    /// `styr turn` command is in its caller's), its pids.
    fn shell_with_sleeper() -> (std::process::Child, u32) {
        let mut child = std::process::Command::new("sh")
            .args(["-c", "sleep 60 & echo $!; wait"])
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let mut line = String::new();
        std::io::BufRead::read_line(
            &mut std::io::BufReader::new(child.stdout.take().unwrap()),
            &mut line,
        )
        .unwrap();
        let sleeper = line.trim().parse().unwrap();
        (child, sleeper)
    }

    #[tokio::test]
    async fn stop_it_ends_a_flagged_runs_whole_tree_and_nothing_else() {
        let cpu = Arc::new(FixedCpu::default());
        let daemon = daemon_with(&cpu);
        let gate = &daemon.workload;
        let _permit = gate
            .enqueue("run".into(), WorkloadKind::Checks, "app".into(), None)
            .wait()
            .await
            .unwrap();
        let (mut shell, sleeper) = shell_with_sleeper();
        cpu.set(shell.id(), 1.0);
        gate.track_process("run", shell.id(), Some("sh"));
        let none = |_: &SessionId| None;

        // Not flagged: a tap (stale, or a mistake) changes nothing.
        let t0 = now_ms();
        gate.watch_tick(t0, STUCK_AFTER, &none);
        assert!(gate.apply(WorkloadAction::Stop { id: "run".into() }).is_err());
        assert!(shell.try_wait().unwrap().is_none());

        gate.watch_tick(t0 + 30 * MIN, STUCK_AFTER, &none);
        assert!(gate.snapshot().items[0].stuck_ms.is_some());
        gate.apply(WorkloadAction::Stop { id: "run".into() }).unwrap();
        assert!(!shell.wait().unwrap().success());
        // The grandchild, which shares this test's process group, ended too.
        let mut gone = false;
        for _ in 0..50 {
            if crate::daemon::caller::started(sleeper).is_none() || !process_alive(sleeper) {
                gone = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        assert!(gone, "the sleeper outlived its run");
        assert!(gate.apply(WorkloadAction::Stop { id: "nothing".into() }).is_err());
    }

    #[test]
    fn a_reused_number_is_never_signaled() {
        let mut child = std::process::Command::new("sleep").arg("30").spawn().unwrap();
        let real = crate::daemon::caller::started(child.id()).unwrap();
        signal_if(child.id(), Some((real.0, real.1 + 1)), libc::SIGKILL);
        signal_if(child.id(), None, libc::SIGKILL);
        signal_if(0, Some(real), libc::SIGKILL);
        signal_if(1, Some(real), libc::SIGKILL);
        std::thread::sleep(Duration::from_millis(200));
        assert!(child.try_wait().unwrap().is_none(), "signaled by a wrong identity");
        signal_if(child.id(), Some(real), libc::SIGKILL);
        assert!(!child.wait().unwrap().success());
    }

    #[tokio::test]
    async fn a_turn_child_is_watched_only_when_it_is_the_callers_child() {
        let cpu = Arc::new(FixedCpu::default());
        let daemon = daemon_with(&cpu);
        let gate = &daemon.workload;
        let _permit = gate
            .enqueue("run".into(), WorkloadKind::Checks, "app".into(), None)
            .wait()
            .await
            .unwrap();
        let sleeper = std::process::Command::new("sleep").arg("30").spawn();
        let mut sleeper = sleeper.unwrap();
        // Someone else's number claimed as the child: not watched.
        gate.track_turn_child("run", Some(std::process::id() + 1), sleeper.id(), "sleep");
        gate.track_turn_child("run", None, sleeper.id(), "sleep");
        assert!(gate.lock().running[0].watch.is_none());
        gate.track_turn_child("run", Some(std::process::id()), sleeper.id(), "sleep");
        assert!(gate.lock().running[0].watch.is_some());
        let _ = sleeper.kill();
        let _ = sleeper.wait();
    }

    #[test]
    fn samples_are_taken_once_a_minute() {
        let gate = Gate::default();
        assert!(gate.watch_due(1_000_000));
        assert!(!gate.watch_due(1_015_000));
        assert!(!gate.watch_due(1_045_000));
        assert!(gate.watch_due(1_060_000));
    }
}
