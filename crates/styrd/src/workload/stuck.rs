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

use anyhow::{Result, bail};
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

/// What the watchdog knows about one running item.
pub(super) struct Watch {
    /// The process whose group and children are sampled.
    root: u32,
    /// What it is running, for the message (never shown as the item's command).
    what: Option<String>,
    cpu: Option<f64>,
    /// When the CPU time last changed (ms).
    since: i64,
    flagged: bool,
    /// The owner chose **Keep waiting**: this run is not flagged again.
    silenced: bool,
}

pub(super) enum Verdict {
    /// Not stuck (or never will be flagged: silenced).
    Fine,
    /// Flagged, for this long (ms). `newly`: this sample flagged it.
    Stuck { idle_ms: i64, newly: bool },
}

impl Watch {
    pub(super) fn new(root: u32, what: Option<String>, now: i64) -> Self {
        Self {
            root,
            what,
            cpu: None,
            since: now,
            flagged: false,
            silenced: false,
        }
    }

    /// One sample: the processes' total CPU seconds, or `None` when they are gone.
    pub(super) fn observe(&mut self, now: i64, cpu: Option<f64>, after: Duration) -> Verdict {
        let moved = match (self.cpu, cpu) {
            (Some(before), Some(now)) => (now - before).abs() > EPSILON,
            // First sample, or the processes vanished: a fresh start either way.
            _ => true,
        };
        self.cpu = cpu;
        if moved {
            self.since = now;
            self.flagged = false;
            return Verdict::Fine;
        }
        let idle_ms = now - self.since;
        if self.silenced || idle_ms < after.as_millis() as i64 {
            return Verdict::Fine;
        }
        let newly = !self.flagged;
        self.flagged = true;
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
    /// A running item's work is `pid` (and its group): watch it. A different
    /// process (the next step) starts a fresh clock; the same one keeps it.
    pub(crate) fn track_process(&self, id: &str, pid: u32, what: Option<&str>) {
        let mut state = self.lock();
        let Some(run) = state.running.iter_mut().find(|run| run.item.id == id) else {
            return;
        };
        if run.watch.as_ref().is_some_and(|w| w.root == pid) {
            return;
        }
        let silenced = run.watch.as_ref().is_some_and(|w| w.silenced);
        let what = what.map(styr_core::workload::safe_command_label);
        let mut watch = Watch::new(pid, what, now_ms());
        watch.silenced = silenced;
        run.watch = Some(watch);
        run.item.stuck_ms = None;
    }

    /// Sample every watched run. `agent_pid` finds the process of an agent session
    /// (jobs and nights have no other). Returns the runs flagged by this sample.
    pub(crate) fn watch_tick(
        &self,
        now: i64,
        after: Duration,
        agent_pid: &dyn Fn(&SessionId) -> Option<u32>,
    ) -> Vec<Stuck> {
        let (probe, roots) = {
            let mut state = self.lock();
            let probe = state.probe.clone();
            let mut roots = HashSet::new();
            for run in &mut state.running {
                if run.watch.is_none()
                    && let Some(pid) = run.agents.iter().find_map(agent_pid)
                {
                    run.watch = Some(Watch::new(pid, None, now));
                }
                if let Some(watch) = &run.watch {
                    roots.insert(watch.root);
                }
            }
            (probe, roots)
        };
        if roots.is_empty() {
            return vec![];
        }
        let roots: Vec<u32> = roots.into_iter().collect();
        let cpus = match &probe {
            Some(probe) => probe.group_cpus(&roots),
            None => system_group_cpus(&roots),
        };
        let mut flagged = vec![];
        let mut changed = false;
        let mut state = self.lock();
        for run in &mut state.running {
            let Some(watch) = &mut run.watch else { continue };
            let cpu = cpus.get(&watch.root).copied();
            let before = run.item.stuck_ms;
            match watch.observe(now, cpu, after) {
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

    /// Runs flagged now, with what to tell a Lead waiting for them.
    pub(crate) fn stuck_runs(&self) -> HashMap<String, String> {
        self.lock()
            .running
            .iter()
            .filter_map(|run| {
                let idle = run.item.stuck_ms?;
                let what = run
                    .watch
                    .as_ref()
                    .and_then(|w| w.what.clone())
                    .or_else(|| run.item.command.clone())
                    .unwrap_or_else(|| run.item.kind.as_str().to_owned());
                Some((run.item.id.clone(), stuck_line(&what, &run.item.label, idle)))
            })
            .collect()
    }

    /// **Keep waiting**: this run is not flagged again.
    pub(super) fn keep_waiting(&self, id: &str) -> Result<()> {
        let mut state = self.lock();
        let Some(run) = state.running.iter_mut().find(|run| run.item.id == id) else {
            bail!("That run is not running.");
        };
        let Some(watch) = &mut run.watch else {
            bail!("That run is not being watched.");
        };
        watch.silenced = true;
        watch.flagged = false;
        run.item.stuck_ms = None;
        Ok(())
    }

    /// **Stop it**: ask the run's processes to end, and force them after a moment.
    /// The run's own worker then sees them end and finishes the item.
    pub(super) fn stop_run(&self, id: &str) -> Result<()> {
        let root = {
            let state = self.lock();
            let Some(run) = state.running.iter().find(|run| run.item.id == id) else {
                bail!("That run is not running.");
            };
            let Some(watch) = &run.watch else {
                bail!("Styrman does not know which processes that run uses.");
            };
            watch.root
        };
        terminate(root, libc::SIGTERM);
        std::thread::spawn(move || {
            std::thread::sleep(KILL_AFTER);
            if process_alive(root) {
                terminate(root, libc::SIGKILL);
            }
        });
        Ok(())
    }
}

/// The process and, when it leads one, its group.
fn terminate(root: u32, signal: libc::c_int) {
    // SAFETY: plain signal sends to a process Styrman started and its group.
    unsafe {
        libc::kill(-(root as libc::pid_t), signal);
        libc::kill(root as libc::pid_t, signal);
    }
}

pub(super) fn system_group_cpus(roots: &[u32]) -> HashMap<u32, f64> {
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

/// CPU seconds used by each root's processes: its descendants and everything in
/// its process group. A root that is not listed is gone and has no entry.
pub(super) fn group_cpus(listing: &str, roots: &[u32]) -> HashMap<u32, f64> {
    struct Row {
        pid: u32,
        ppid: u32,
        pgid: u32,
        cpu: f64,
    }
    let rows: Vec<Row> = listing
        .lines()
        .filter_map(|line| {
            let mut parts = line.split_whitespace();
            Some(Row {
                pid: parts.next()?.parse().ok()?,
                ppid: parts.next()?.parse().ok()?,
                pgid: parts.next()?.parse().ok()?,
                cpu: cpu_seconds(parts.next()?)?,
            })
        })
        .collect();
    let mut children: HashMap<u32, Vec<usize>> = HashMap::new();
    for (i, row) in rows.iter().enumerate() {
        children.entry(row.ppid).or_default().push(i);
    }
    let mut out = HashMap::new();
    for &root in roots {
        let Some(top) = rows.iter().find(|row| row.pid == root) else {
            continue;
        };
        let mut members: HashSet<usize> = rows
            .iter()
            .enumerate()
            .filter(|(_, row)| row.pgid == top.pgid && top.pgid != 0)
            .map(|(i, _)| i)
            .collect();
        let mut queue: Vec<usize> = members.iter().copied().collect();
        if let Some(i) = rows.iter().position(|row| row.pid == root)
            && members.insert(i)
        {
            queue.push(i);
        }
        // Children of every member, not only of the root.
        while let Some(i) = queue.pop() {
            for &child in children.get(&rows[i].pid).into_iter().flatten() {
                if members.insert(child) {
                    queue.push(child);
                }
            }
        }
        out.insert(root, members.iter().map(|&i| rows[i].cpu).sum());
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
        daemon.push_to_devices(&n, true).await;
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
impl super::Probe for FixedCpu {
    fn pressure(&self) -> super::Pressure {
        super::Pressure::default()
    }

    fn group_cpus(&self, roots: &[u32]) -> HashMap<u32, f64> {
        let all = self.0.lock().unwrap();
        roots
            .iter()
            .filter_map(|root| all.get(root).map(|cpu| (*root, *cpu)))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::process::CommandExt;
    use styr_core::workload::{WorkloadAction, WorkloadState};

    const MIN: i64 = 60_000;

    #[test]
    fn cpu_time_formats() {
        assert_eq!(cpu_seconds("0:01.50"), Some(1.5));
        assert_eq!(cpu_seconds("12:34.00"), Some(754.0));
        assert_eq!(cpu_seconds("1:02:03"), Some(3723.0));
        assert_eq!(cpu_seconds("2-01:00:00"), Some(2.0 * 86_400.0 + 3600.0));
        assert_eq!(cpu_seconds("nope"), None);
    }

    #[test]
    fn group_cpu_sums_children_and_group_and_skips_others() {
        let listing = "\
 10 1 10 0:01.00
 11 10 10 0:02.00
 12 11 12 0:04.00
 13 1 13 9:00.00
 14 1 10 0:00.50
";
        let cpus = group_cpus(listing, &[10, 13, 99]);
        // 10 (root), 11 (child, same group), 12 (grandchild, own group), 14 (same group).
        assert_eq!(cpus[&10], 7.5);
        assert_eq!(cpus[&13], 540.0);
        assert!(!cpus.contains_key(&99));
    }

    #[test]
    fn flags_only_after_the_whole_window_without_cpu() {
        let after = Duration::from_secs(20 * 60);
        let mut watch = Watch::new(10, None, 0);
        assert!(matches!(watch.observe(0, Some(5.0), after), Verdict::Fine));
        assert!(matches!(
            watch.observe(19 * MIN, Some(5.0), after),
            Verdict::Fine
        ));
        match watch.observe(20 * MIN, Some(5.0), after) {
            Verdict::Stuck { idle_ms, newly } => assert_eq!((idle_ms, newly), (20 * MIN, true)),
            Verdict::Fine => panic!("should be flagged"),
        }
        // Flagged once: later samples report it, but not as new.
        match watch.observe(21 * MIN, Some(5.0), after) {
            Verdict::Stuck { newly, .. } => assert!(!newly),
            Verdict::Fine => panic!("still stuck"),
        }
        // Any CPU time clears it and restarts the clock.
        assert!(matches!(watch.observe(22 * MIN, Some(5.5), after), Verdict::Fine));
        assert!(matches!(
            watch.observe(41 * MIN, Some(5.5), after),
            Verdict::Fine
        ));
    }

    #[test]
    fn gone_processes_and_silence_never_flag() {
        let after = Duration::from_secs(20 * 60);
        let mut watch = Watch::new(10, None, 0);
        assert!(matches!(watch.observe(0, Some(1.0), after), Verdict::Fine));
        assert!(matches!(watch.observe(30 * MIN, None, after), Verdict::Fine));
        assert!(matches!(watch.observe(60 * MIN, None, after), Verdict::Fine));

        let mut watch = Watch::new(10, None, 0);
        watch.silenced = true;
        watch.observe(0, Some(1.0), after);
        assert!(matches!(watch.observe(90 * MIN, Some(1.0), after), Verdict::Fine));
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
        cpu.0.lock().unwrap().insert(4242, 3.0);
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

        // Flagged once: the next sample doesn't push again.
        assert!(gate.watch_tick(t0 + 41 * MIN, after, &none).is_empty());
        let n = daemon.stuck_notification(&flagged[0]);
        assert_eq!(n.category, Some("STUCK_RUN"));
        assert_eq!(n.request.as_deref(), Some("run"));
        assert!(n.body.contains("looks stuck"));

        // CPU time moving clears the flag; the clock starts over.
        cpu.0.lock().unwrap().insert(4242, 9.0);
        assert!(gate.watch_tick(t0 + 42 * MIN, after, &none).is_empty());
        assert_eq!(gate.snapshot().items[0].stuck_ms, None);
        assert!(gate.stuck_runs().is_empty());

        // Keep waiting: never flagged again, however long it stays quiet.
        gate.watch_tick(t0 + 70 * MIN, after, &none);
        assert!(gate.snapshot().items[0].stuck_ms.is_some());
        gate.apply(WorkloadAction::KeepWaiting { id: "run".into() }).unwrap();
        assert_eq!(gate.snapshot().items[0].stuck_ms, None);
        assert!(gate.watch_tick(t0 + 200 * MIN, after, &none).is_empty());
        assert!(gate.stuck_runs().is_empty());
        assert!(gate.apply(WorkloadAction::KeepWaiting { id: "other".into() }).is_err());
    }

    #[tokio::test]
    async fn a_job_is_watched_through_its_agent_and_an_ended_one_is_not_flagged() {
        let cpu = Arc::new(FixedCpu::default());
        cpu.0.lock().unwrap().insert(77, 1.0);
        let daemon = daemon_with(&cpu);
        let gate = &daemon.workload;
        let _permit = gate
            .enqueue("job".into(), WorkloadKind::Job, "Nightly".into(), None)
            .wait()
            .await
            .unwrap();
        let agent = SessionId::from("agent");
        gate.track_agent("job", &agent);
        let pid = |s: &SessionId| (s == &agent).then_some(77);
        let t0 = now_ms();
        assert!(gate.watch_tick(t0, STUCK_AFTER, &pid).is_empty());
        let flagged = gate.watch_tick(t0 + 25 * MIN, STUCK_AFTER, &pid);
        assert_eq!(flagged.len(), 1);
        assert_eq!(flagged[0].line(), "job looks stuck in Nightly, 0% CPU for 25 min");

        // The processes are gone: nothing to flag, the flag goes.
        cpu.0.lock().unwrap().clear();
        assert!(gate.watch_tick(t0 + 50 * MIN, STUCK_AFTER, &pid).is_empty());
        assert_eq!(gate.snapshot().items[0].stuck_ms, None);
    }

    #[tokio::test]
    async fn stop_it_ends_the_runs_processes_and_only_when_asked() {
        let cpu = Arc::new(FixedCpu::default());
        let daemon = daemon_with(&cpu);
        let gate = &daemon.workload;
        let _permit = gate
            .enqueue("run".into(), WorkloadKind::Checks, "app".into(), None)
            .wait()
            .await
            .unwrap();
        let mut child = std::process::Command::new("sleep")
            .arg("60")
            .process_group(0)
            .spawn()
            .unwrap();
        gate.track_process("run", child.id(), Some("sleep 60"));
        // Sampling alone never stops it.
        let none = |_: &SessionId| None;
        gate.watch_tick(now_ms() + 100 * MIN, STUCK_AFTER, &none);
        assert!(child.try_wait().unwrap().is_none());

        gate.apply(WorkloadAction::Stop { id: "run".into() }).unwrap();
        let status = child.wait().unwrap();
        assert!(!status.success());
        assert!(gate.apply(WorkloadAction::Stop { id: "nothing".into() }).is_err());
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
