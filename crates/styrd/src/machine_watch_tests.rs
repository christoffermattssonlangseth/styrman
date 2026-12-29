use super::*;
use crate::store::Store;
use styr_core::{
    event::{EventKind, EventSource, Origin, TurnEndReason},
    ids::{AgentKind, NativeSessionRef},
    ipc::SessionUpdate,
    workload::WorkloadKind,
};
use tokio::sync::oneshot;

const G: u64 = 1_000_000_000;
use MachineLevel::{Critical, Ok as Fine, Strained};

/// A Mac that is whatever the test says.
#[derive(Default)]
struct FakeMac {
    vitals: Mutex<Vitals>,
    processes: Mutex<Vec<Process>>,
    simulators: Mutex<Vec<(String, String)>>,
    dirty: Mutex<HashSet<PathBuf>>,
    down: Mutex<Vec<String>>,
    /// Starts while git looks at a folder.
    starts_during_git: Mutex<Option<Process>>,
    /// (parent, pid) that started after the last listing.
    just_started: Mutex<Vec<(u32, u32)>>,
    /// Tried while a simulator shuts down: whether the queue started something.
    queue: Mutex<Option<Arc<crate::workload::Gate>>>,
    started: Mutex<Vec<bool>>,
}

impl FakeMac {
    /// With memory pressure at "warning", so that swap counts.
    fn set(&self, swap: u64, free: u64, load: f64) {
        *self.vitals.lock().unwrap() = vitals(swap, free, load, 2);
    }

    fn run(&self, pid: u32, parent: u32, program: &str, args: &str) {
        self.processes
            .lock()
            .unwrap()
            .push(process(pid, parent, program, args));
    }

    /// Like `run`, but it started just now and not hours ago.
    fn start(&self, pid: u32, parent: u32, program: &str, args: &str) {
        self.processes.lock().unwrap().push(Process {
            age_secs: Some(0),
            ..process(pid, parent, program, args)
        });
    }

    fn stop(&self, pid: u32) {
        self.processes.lock().unwrap().retain(|p| p.pid != pid);
    }

    /// A booted simulator with what iOS runs in it.
    fn boot(&self, pid: u32, udid: &str, name: &str) {
        self.simulators
            .lock()
            .unwrap()
            .push((udid.into(), name.into()));
        let args = format!("launchd_sim /Users/x/Devices/{udid}/data/var/run/launchd.plist");
        self.run(pid, 1, "launchd_sim", &args);
        self.run(pid + 1, pid, &in_runtime("Spotlight.app/Spotlight"), "");
    }
}

impl Sampler for FakeMac {
    fn vitals(&self) -> Vitals {
        *self.vitals.lock().unwrap()
    }
    fn processes(&self) -> Option<Vec<Process>> {
        Some(self.processes.lock().unwrap().clone())
    }
    fn booted_simulators(&self) -> Option<Vec<(String, String)>> {
        Some(self.simulators.lock().unwrap().clone())
    }
    fn children(&self, pid: u32) -> Option<Vec<u32>> {
        let mut all: Vec<u32> = self
            .processes
            .lock()
            .unwrap()
            .iter()
            .filter(|p| p.parent == pid)
            .map(|p| p.pid)
            .collect();
        let new = self.just_started.lock().unwrap();
        all.extend(new.iter().filter(|(parent, _)| *parent == pid).map(|p| p.1));
        Some(all)
    }
    fn shut_down_simulator(&self, udid: &str) -> Result<()> {
        if let Some(gate) = &*self.queue.lock().unwrap() {
            gate.set_machine_hold(None);
            let ticket = gate.enqueue("b".into(), WorkloadKind::Checks, "b".into(), None);
            let started = ticket.try_start().unwrap().is_some();
            self.started.lock().unwrap().push(started);
        }
        self.down.lock().unwrap().push(udid.into());
        Ok(())
    }
    fn is_clean(&self, dir: &Path) -> bool {
        self.processes
            .lock()
            .unwrap()
            .extend(self.starts_during_git.lock().unwrap().take());
        !self.dirty.lock().unwrap().contains(dir)
    }
    fn build_folders(&self) -> Vec<BuildFolderSize> {
        vec![BuildFolderSize {
            path: "/private/tmp/x-target".into(),
            bytes: 41 * G,
        }]
    }
}

fn in_runtime(app: &str) -> String {
    format!("/Volumes/x/iOS 27.simruntime/Contents/Resources/RuntimeRoot/Applications/{app}")
}

const YES: &dyn Fn() -> Result<()> = &|| Ok(());

/// It has run for hours.
fn process(pid: u32, parent: u32, program: &str, args: &str) -> Process {
    Process {
        pid,
        parent,
        age_secs: Some(9 * 3600),
        path: program.into(),
        args: args.into(),
    }
}

fn open() -> (Arc<Daemon>, Arc<FakeMac>) {
    let d = Daemon::open(Store::open_in_memory().unwrap(), crate::default_adapters()).unwrap();
    let mac = Arc::new(FakeMac::default());
    mac.set(1, 300, 5.0);
    d.set_machine_sampler(mac.clone());
    (d, mac)
}

/// Critical from now on.
fn make_critical(d: &Daemon, mac: &FakeMac) {
    mac.set(22, 6, 5.0);
    d.machine_sample(now_ms());
    d.machine_sample(now_ms());
    assert_eq!(level(d), Critical);
}

/// Looks for a quarter of an hour, up to `to`.
fn look_until(d: &Daemon, to: i64) {
    for ago in (0..=30).rev() {
        d.machine_look(to - ago * 30_000).unwrap();
    }
}

fn level(d: &Daemon) -> MachineLevel {
    d.machine.health().unwrap().level
}

fn vitals(swap: u64, free: u64, load: f64, memory: u32) -> Vitals {
    Vitals {
        pressure: Pressure {
            load: Some(load),
            cores: 10,
            free_bytes: Some(free * G),
            memory: Some(memory),
        },
        swap_bytes: Some(swap * G),
        processes: None,
    }
}

#[test]
fn levels_follow_the_default_limits() {
    let judge = |v| Settings::default().judge(&v, 1.0);
    assert_eq!(judge(vitals(8, 20, 30.0, 2)), (Fine, vec![]));
    for (v, want, over) in [
        (vitals(9, 300, 1.0, 1), Strained, "swap 9 GB"),
        (vitals(17, 300, 1.0, 1), Critical, "swap 17 GB"),
        (vitals(0, 19, 1.0, 1), Strained, "disk 19 GB free"),
        (vitals(0, 9, 1.0, 1), Critical, "disk 9 GB free"),
        (vitals(0, 300, 31.0, 1), Strained, "load 31"),
        (vitals(0, 300, 61.0, 1), Critical, "load 61"),
        (vitals(0, 300, 1.0, 4), Critical, "memory pressure critical"),
    ] {
        assert_eq!(judge(v), (want, vec![over.to_owned()]));
    }
    // The day this was written for.
    let (bad, over) = judge(vitals(22, 6, 400.0, 2));
    assert_eq!(bad, Critical);
    assert_eq!(over.join(", "), "swap 22 GB, disk 6 GB free, load 400");
    // What can't be read counts for nothing.
    assert_eq!(judge(Vitals::default()), (Fine, vec![]));
    assert_eq!(gigabytes(9_940_000_000), "9.9 GB");
}

#[test]
fn settings_override_single_limits_and_refuse_nonsense() {
    let s = Settings::parse("strained_free_gb = 40.0\n").unwrap();
    assert_eq!(s.strained_free_gb, 40.0);
    assert_eq!(s.critical_free_gb, 10.0);
    assert!(!Settings::parse("enabled = false\n").unwrap().enabled);
    for bad in [
        "strained_swap_gb = -1.0\n",
        "strained_swap_gb = 20.0\n",
        "critical_free_gb = 30.0\n",
        "swap = 3\n",
    ] {
        assert!(Settings::parse(bad).is_err(), "{bad}");
    }
    let dir = tempfile::tempdir().unwrap();
    assert_eq!(
        Settings::read(&dir.path().join("machine.toml")).unwrap(),
        Settings::default()
    );
}

#[test]
fn a_spike_is_not_critical_and_calm_must_last() {
    let mut g = Gauge::default();
    g.observe(0, Critical, Critical);
    assert_eq!(g.level, Strained, "one critical sample only strains");
    g.observe(1, Fine, Fine);
    g.observe(2, Critical, Critical);
    assert_eq!(g.level, Strained);
    g.observe(3, Critical, Critical);
    assert_eq!((g.level, g.since_ms), (Critical, Some(3)));
    // Just under the limit isn't better yet, and a relapse starts the count over.
    for _ in 0..10 {
        g.observe(4, Strained, Critical);
    }
    assert_eq!(g.level, Critical);
    for seen in [Fine, Fine, Fine, Critical, Fine, Fine, Fine] {
        g.observe(5, seen, seen);
    }
    assert_eq!(g.level, Critical);
    // It goes down to the worst of the better samples.
    g.observe(6, Strained, Strained);
    assert_eq!(g.level, Strained);
    for _ in 0..3 {
        g.observe(7, Fine, Fine);
    }
    assert_eq!(g.level, Strained);
    g.observe(8, Fine, Fine);
    assert_eq!((g.level, g.since_ms), (Fine, Some(8)));
}

#[tokio::test]
async fn strain_holds_new_work_and_lets_it_go_again() {
    let (d, mac) = open();
    d.machine_sample(0);
    let running = d
        .workload
        .enqueue("one".into(), WorkloadKind::Checks, "one".into(), None)
        .wait()
        .await
        .unwrap();
    mac.set(12, 300, 5.0);
    d.machine_sample(1);
    let held = d
        .workload
        .enqueue("two".into(), WorkloadKind::Checks, "two".into(), None);
    let snapshot = d.workload.snapshot();
    assert_eq!(
        snapshot.auto_hold.as_deref(),
        Some("Mac strained: swap 12 GB")
    );
    assert_eq!(snapshot.items.len(), 2, "what runs goes on");
    drop(running);
    assert!(held.try_start().unwrap().is_none());

    // A little better is not enough (hysteresis), and neither is a short while.
    mac.set(7, 300, 5.0);
    for at in 2..12 {
        d.machine_sample(at);
    }
    assert!(held.try_start().unwrap().is_none());
    mac.set(2, 300, 5.0);
    let waiting = tokio::spawn(held.wait());
    for at in 12..15 {
        d.machine_sample(at);
    }
    tokio::task::yield_now().await;
    assert!(!waiting.is_finished());
    d.machine_sample(15);
    let permit = tokio::time::timeout(Duration::from_secs(10), waiting).await;
    assert!(permit.unwrap().unwrap().is_ok());
    assert_eq!(d.workload.snapshot().auto_hold, None);
    let log = &d.machine.health().unwrap().log;
    assert_eq!(log[0].text, "Recovered. Builds may start again.");
    assert_eq!(log[1].text, "Mac strained: swap 12 GB. Holding new builds.");
}

#[test]
fn swap_left_over_from_an_earlier_shortage_holds_nothing() {
    let (d, mac) = open();
    let set = |swap: u64, memory: u32| {
        *mac.vitals.lock().unwrap() = vitals(swap, 300, 5.0, memory);
    };
    let minute = |m: i64| m * 60_000;
    set(17, 1);
    for m in 0..5 {
        d.machine_sample(minute(m));
    }
    assert_eq!(level(&d), Fine, "17 GB of old swap, memory pressure normal");
    // It grows: memory is short now.
    set(19, 1);
    d.machine_sample(minute(5));
    d.machine_sample(minute(6));
    assert_eq!(level(&d), Critical);
    // Ten minutes without growth, and it is old swap again.
    for m in 7..14 {
        d.machine_sample(minute(m));
    }
    assert_eq!(level(&d), Critical);
    for m in 14..20 {
        d.machine_sample(minute(m));
    }
    assert_eq!(level(&d), Fine);
    assert_eq!(d.workload.snapshot().auto_hold, None);
    // Pressure above normal counts at once.
    set(19, 2);
    d.machine_sample(minute(20));
    assert_eq!(level(&d), Strained);
}

/// The level one minute after `before`: (swap, free, load, memory pressure) each.
fn rated(before: (u64, u64, f64, u32), after: (u64, u64, f64, u32)) -> (MachineLevel, String) {
    let (d, mac) = open();
    let set = |(swap, free, load, memory): (u64, u64, f64, u32), at: i64| {
        // In tenths of a GB, so that growth around the limit can be said.
        let mut v = vitals(0, free, load, memory);
        v.swap_bytes = Some(swap * G / 10);
        *mac.vitals.lock().unwrap() = v;
        // Twice: a single critical sample only strains.
        d.machine_sample(at);
        d.machine_sample(at + 15_000);
    };
    set(before, 0);
    set(after, 60_000);
    let health = d.machine.health().unwrap();
    (health.level, health.summary.clone())
}

#[test]
fn swap_counts_only_while_memory_is_short_or_it_grows_fast() {
    // Swap in tenths of a GB.
    for (name, before, after, want, why) in [
        (
            "much swap, normal pressure",
            (200, 300, 8.0, 1),
            (200, 300, 8.0, 1),
            Fine,
            "",
        ),
        (
            "high swap, pressure warning",
            (130, 300, 8.0, 2),
            (130, 300, 8.0, 2),
            Strained,
            "swap 13 GB",
        ),
        (
            "very high swap, pressure warning",
            (170, 300, 8.0, 2),
            (170, 300, 8.0, 2),
            Critical,
            "swap 17 GB",
        ),
        (
            "swap grew 1 GB, not more",
            (130, 300, 8.0, 1),
            (140, 300, 8.0, 1),
            Fine,
            "",
        ),
        (
            "swap grew fast",
            (130, 300, 8.0, 1),
            (142, 300, 8.0, 1),
            Strained,
            "swap 14 GB",
        ),
        (
            "swap shrank",
            (150, 300, 8.0, 1),
            (130, 300, 8.0, 1),
            Fine,
            "",
        ),
        (
            "swap grew fast but stays under its limit",
            (10, 300, 8.0, 1),
            (60, 300, 8.0, 1),
            Fine,
            "",
        ),
        (
            "low disk",
            (200, 19, 8.0, 1),
            (200, 19, 8.0, 1),
            Strained,
            "disk 19 GB free",
        ),
        (
            "high load",
            (200, 300, 31.0, 1),
            (200, 300, 31.0, 1),
            Strained,
            "load 31",
        ),
        (
            "critical pressure",
            (0, 300, 8.0, 4),
            (0, 300, 8.0, 4),
            Critical,
            "memory pressure critical",
        ),
    ] {
        assert_eq!(rated(before, after), (want, why.to_owned()), "{name}");
    }
}

#[test]
fn an_unreadable_value_keeps_the_hold_for_a_while() {
    let (d, mac) = open();
    let unreadable_disk = |v: Vitals| Vitals {
        pressure: Pressure {
            free_bytes: None,
            ..v.pressure
        },
        ..v
    };
    mac.set(0, 12, 5.0);
    d.machine_sample(0);
    assert_eq!(level(&d), Strained);
    // The rest is fine, but whether the disk recovered isn't known.
    *mac.vitals.lock().unwrap() = unreadable_disk(vitals(0, 0, 5.0, 1));
    let mut at = 0;
    while at + 15_000 < READING_KEPT {
        at += 15_000;
        d.machine_sample(at);
    }
    assert_eq!(level(&d), Strained);
    assert_eq!(d.machine.health().unwrap().summary, "disk 12 GB free");
    // Nor does it hold the builds forever.
    for _ in 0..5 {
        at += 15_000;
        d.machine_sample(at);
    }
    assert_eq!(level(&d), Fine);

    // The same when nothing at all can be read.
    mac.set(0, 12, 5.0);
    d.machine_sample(at);
    *mac.vitals.lock().unwrap() = Vitals::default();
    for n in 1..20 {
        d.machine_sample(at + n * 15_000);
    }
    assert_eq!(level(&d), Strained);
}

#[test]
fn old_swap_holds_nothing_where_memory_pressure_is_unknown() {
    let (d, mac) = open();
    let set = |swap: u64| {
        let v = vitals(swap, 300, 5.0, 1);
        *mac.vitals.lock().unwrap() = Vitals {
            pressure: Pressure {
                memory: None,
                ..v.pressure
            },
            ..v
        };
    };
    set(22);
    for n in 0..100 {
        d.machine_sample(n * 15_000);
    }
    assert_eq!(level(&d), Fine);
    // Growing swap still counts.
    set(24);
    d.machine_sample(100 * 15_000);
    assert_eq!(level(&d), Strained);
}

#[test]
fn a_restart_does_not_repeat_the_push() {
    let dir = tempfile::tempdir().unwrap();
    let start = || {
        let (d, mac) = open();
        d.machine.configure(dir.path());
        d.set_machine_sampler(mac.clone());
        (d, mac)
    };
    // All of it in the past: a push from the future isn't believed.
    let now = now_ms() - 10 * 60_000;
    let critical = |d: &Daemon, mac: &FakeMac, at: i64| {
        mac.set(0, 6, 5.0);
        d.machine_sample(at).push | d.machine_sample(at + 15_000).push
    };
    let (d, mac) = start();
    assert!(critical(&d, &mac, now - 40 * 60_000));
    // Still the same strain, however long ago the push was.
    let (d, mac) = start();
    assert!(!critical(&d, &mac, now - 2 * 60_000));
    // It recovers; the next one may be told again.
    mac.set(0, 300, 5.0);
    for n in 0..5 {
        d.machine_sample(now + n);
    }
    let (d, mac) = start();
    assert!(critical(&d, &mac, now));
    // Recovered and back at once, over a restart: too soon.
    mac.set(0, 300, 5.0);
    for n in 0..5 {
        d.machine_sample(now + 20_000 + n);
    }
    let (d, mac) = start();
    assert!(!critical(&d, &mac, now + 60_000));
}

#[test]
fn critical_is_pushed_once_with_the_causes() {
    let (d, mac) = open();
    mac.boot(5, "U1", "iPhone 17");
    let _live = helper(&d, &mac, "idle", 100).1;
    mac.set(22, 6, 5.0);
    assert!(!d.machine_sample(0).push);
    let due = d.machine_sample(15_000);
    assert_eq!(
        due,
        Due {
            folders: false,
            push: true
        }
    );
    d.machine_folders();
    let later = now_ms() + 2 * 3_600_000;
    look_until(&d, later);
    let n = d.machine_notification();
    assert_eq!(n.category, Some("MACHINE"));
    assert_eq!(
        n.body,
        "Mac strained: swap 22 GB, disk 6 GB free. Holding builds. Top causes: \
         1 session idle over 1 h, 1 idle simulator, 41 GB of build folders."
    );
    for at in 2..100 {
        assert!(!d.machine_sample(at * 15_000).push, "one push");
    }
    // Recovered and critical again soon after: held again, but no second push yet.
    let push_after = |start: i64| {
        mac.set(0, 300, 5.0);
        for at in 0..8 {
            d.machine_sample(start + at);
        }
        assert_eq!(level(&d), Fine);
        mac.set(22, 6, 5.0);
        d.machine_sample(start + 10);
        d.machine_sample(start + 11).push
    };
    assert!(!push_after(PUSH_EVERY - 1_000));
    assert!(push_after(PUSH_EVERY + 60_000));
}

/// What a simulator with only iOS's own processes in it counts as, next to `others`.
fn busy(booted: &[(&str, &str)], others: &[Process], running: &[Option<String>]) -> Vec<bool> {
    let mac = FakeMac::default();
    for (n, (udid, name)) in booted.iter().enumerate() {
        mac.boot(1000 + 10 * n as u32, udid, name);
    }
    let mut processes = mac.processes().unwrap();
    processes.extend_from_slice(others);
    let builds = Builds::find(&processes, running);
    simulator_roots(&processes)
        .iter()
        .zip(booted)
        .map(|(root, (_, name))| simulator_busy(root, name, &processes, &builds))
        .collect()
}

#[test]
fn simulators_a_build_may_use_are_never_idle() {
    let booted = [
        ("U1", "iPhone 17"),
        ("U2", "iPhone 17 Pro"),
        ("U3", "Clone 1 of iPhone 17"),
    ];
    let used = |program: &str, args: &str| -> Vec<bool> {
        busy(&booted, &[process(9, 1, program, args)], &[])
    };
    let build = |rest: &str| used("xcodebuild", &format!("/x/xcodebuild {rest}"));
    let sim = "platform=iOS Simulator";
    assert_eq!(busy(&booted, &[], &[]), [false; 3]);
    assert_eq!(
        build(&format!("-destination {sim},id=U2 -scheme A test")),
        [false, true, true]
    );
    assert_eq!(build("-destination id=U1 test"), [true, false, true]);
    // Names with spaces end at the next option; "iPhone 17" isn't "iPhone 17 Pro".
    assert_eq!(
        build(&format!(
            "-scheme A -destination {sim},name=iPhone 17,OS=26.0 -quiet test"
        )),
        [true, false, true]
    );
    // As the last option, with the action or a build setting right behind it.
    assert_eq!(
        build(&format!("-destination {sim},name=iPhone 17 A=b test")),
        [true, false, true]
    );
    assert_eq!(
        build(&format!("-destination {sim},name=iPhone 17e test")),
        [false, false, true]
    );
    // In doubt both: the action could be part of the name.
    assert_eq!(
        build(&format!("-destination {sim},name=iPhone 17 Pro test")),
        [true; 3]
    );
    let shell = |which: &str| {
        let line = format!("styr turn -- zsh -c xcodebuild -destination '{sim},{which}' test");
        used("styr", &line)
    };
    assert_eq!(shell("id=U1"), [true, false, true]);
    assert_eq!(shell("id=$SIM"), [true; 3]);
    // It doesn't say which: it may be any.
    assert_eq!(build("-scheme A test"), [true; 3]);
    assert_eq!(build(&format!("-destination {sim} test")), [true; 3]);
    // These use none.
    for none in [
        "-destination platform=macOS build",
        "-destination generic/platform=iOS Simulator build",
        "-destination platform=iOS,id=PHONE test",
        "-version",
    ] {
        assert_eq!(build(none), [false; 3], "{none}");
    }
    // Waiting in the queue counts; a prompt that mentions xcodebuild doesn't.
    let turn = format!("styr turn -- xcodebuild -destination {sim},id=U1 test");
    assert_eq!(used("styr", &turn), [true, false, true]);
    assert_eq!(used("styr", "styr claude run xcodebuild"), [false; 3]);
    assert_eq!(
        used("simctl", "simctl spawn U2 log stream"),
        [false, true, false]
    );
    // Whatever else names one.
    assert_eq!(used("python3", "appium --udid U1"), [true, false, false]);
    // What the queue runs: a script or a job could use any.
    let queue = |command: Option<&str>| busy(&booted, &[], &[command.map(str::to_owned)]);
    assert_eq!(queue(Some("cargo test")), [false; 3]);
    assert_eq!(queue(Some("zsh")), [true; 3]);
    assert_eq!(queue(None), [true; 3]);
}

#[test]
fn a_simulator_with_an_app_or_tool_in_it_is_in_use() {
    let with = |path: &str| busy(&[("U1", "iPhone 17")], &[process(9, 1000, path, "")], &[])[0];
    for app in [
        "/Users/x/Devices/U1/data/Containers/Bundle/Application/A/Kant.app/Kant",
        "/Users/x/Devices/U1/data/Containers/Bundle/Application/A/Kant.app/PlugIns/W.appex/W",
        &in_runtime("MobileSafari.app/MobileSafari"),
        "/Applications/Xcode.app/Contents/Developer/usr/bin/debugserver",
        "/bin/zsh",
        "something",
    ] {
        assert!(with(app), "{app}");
    }
    for system in [
        "/usr/libexec/CoreSimulatorBridge",
        "/System/Library/Frameworks/StoreKit.framework/Support/storekitd",
        "assetsd",
        &in_runtime("Photos.app/PlugIns/PhotosWidget.appex/PhotosWidget"),
        "/x/RuntimeRoot/System/Library/CoreServices/SpringBoard.app/SpringBoard",
    ] {
        assert!(!with(system), "{system}");
    }
}

#[test]
fn a_simulator_is_idle_only_after_ten_quiet_minutes() {
    let (d, mac) = open();
    mac.boot(10, "U1", "iPhone 17");
    let half = |n: i64| n * 30_000;
    let idle_at = |at: i64| {
        d.machine_look(at).unwrap();
        d.machine.health().unwrap().idle_simulators().count() == 1
    };
    let quiet = |from: i64| {
        for n in 0..20 {
            assert!(!idle_at(from + half(n)), "after {n} half minutes");
        }
        // One more, as looking takes a moment itself.
        idle_at(from + half(20));
        assert!(idle_at(from + half(21)));
    };
    quiet(0);
    // An app opens: in use at once, and for ten minutes after it closes.
    mac.start(
        50,
        10,
        "/x/Containers/Bundle/Application/A/Kant.app/Kant",
        "Kant",
    );
    assert!(!idle_at(half(22)));
    mac.stop(50);
    quiet(half(23));
    // Booted again, or nobody looked for a while: the count starts over.
    mac.stop(10);
    mac.run(60, 1, "launchd_sim", "launchd_sim /x/Devices/U1/data");
    quiet(half(45));
    quiet(half(70));
}

#[test]
fn reads_ps_and_simctl() {
    let all = parse_processes(
        "    1     0 02-02:45:41 /sbin/launchd\n  812     1    01:36 /Applications/Xcode 26.app/x/xcodebuild\n",
        "    1 /sbin/launchd\n  812 xcodebuild -scheme A test\n",
    );
    assert_eq!(all[0].age_secs, Some(((2 * 24 + 2) * 60 + 45) * 60 + 41));
    assert_eq!(
        all[1],
        Process {
            age_secs: Some(96),
            ..process(
                812,
                1,
                "/Applications/Xcode 26.app/x/xcodebuild",
                "xcodebuild -scheme A test"
            )
        }
    );
    assert_eq!(all[1].program(), "xcodebuild");
    let json = r#"{"devices":{"iOS-26":[
        {"udid":"U1","name":"iPhone 17","state":"Booted"},
        {"udid":"U2","name":"iPad","state":"Shutdown"}]}}"#;
    assert_eq!(
        parse_simulators(json).unwrap(),
        [("U1".to_owned(), "iPhone 17".to_owned())]
    );
    assert!(parse_simulators("oops").is_none());
}

#[test]
fn shutting_down_skips_what_was_taken_meanwhile() {
    let (d, mac) = open();
    mac.boot(10, "U1", "iPhone 17");
    mac.boot(20, "U2", "iPad");
    mac.boot(30, "U3", "iPhone Air");
    look_until(&d, now_ms());
    assert_eq!(d.machine.health().unwrap().idle_simulators().count(), 3);
    let all = ["U1", "U2", "U3", "U4"].map(str::to_owned);
    let shut = |allowed| d.shut_down_simulators(&all, now_ms(), allowed);
    // Only while critical, and only for an owner.
    let refused = |result: Result<String>, why: &str| {
        let error = format!("{:#}", result.unwrap_err());
        assert!(
            error.starts_with("Nothing was") && error.contains(why),
            "{error}"
        );
        assert!(mac.down.lock().unwrap().is_empty());
    };
    refused(shut(YES), "no longer critically strained");
    make_critical(&d, &mac);
    refused(shut(&|| anyhow::bail!("not allowed: revoked")), "revoked");
    // Confirmed on the phone while a test run takes U1 and an app opens in U3.
    mac.start(9, 1, "xcodebuild", "xcodebuild -destination id=U1 test");
    mac.start(
        50,
        30,
        "/x/Containers/Bundle/Application/A/Kant.app/Kant",
        "Kant",
    );
    // And the queue starts nothing until the simulator is down.
    *mac.queue.lock().unwrap() = Some(d.workload.clone());
    assert_eq!(
        shut(YES).unwrap(),
        "Shut down 1 simulator. Left 2 that may be in use."
    );
    assert_eq!(*mac.down.lock().unwrap(), ["U2"]);
    assert_eq!(*mac.started.lock().unwrap(), [false]);
    let ticket = d
        .workload
        .enqueue("c".into(), WorkloadKind::Checks, "c".into(), None);
    assert!(ticket.try_start().unwrap().is_some(), "and then goes on");
}

#[test]
fn a_simulator_nobody_watched_is_not_shut_down() {
    let (d, mac) = open();
    mac.boot(10, "U1", "iPhone 17");
    make_critical(&d, &mac);
    let text = d
        .shut_down_simulators(&["U1".into()], now_ms(), YES)
        .unwrap();
    assert_eq!(text, "Shut down 0 simulators. Left 1 that may be in use.");
    assert!(mac.down.lock().unwrap().is_empty());
}

fn native(name: &str) -> NativeSessionRef {
    NativeSessionRef::new(AgentKind::Claude, name)
}

fn event(d: &Daemon, name: &str, kind: EventKind) {
    let update = SessionUpdate::for_native(native(name));
    d.ingest(&update, EventSource::Hook, vec![kind]).unwrap();
}

fn turn(d: &Daemon, name: &str, ends: bool) {
    let said = EventKind::UserMessage {
        text: "go".into(),
        origin: Origin::Terminal,
        prompt_id: None,
    };
    event(d, name, said);
    if ends {
        let ended = EventKind::TurnEnded {
            turn: None,
            reason: TurnEndReason::EndTurn,
            last_message: Some("Done.".into()),
        };
        event(d, name, ended);
    }
}

type Terminal = oneshot::Receiver<crate::terminals::TerminalAction>;

/// A shared session in its own terminal, its turn over.
fn session(d: &Daemon, mac: &FakeMac, name: &str, pid: u32) -> (SessionId, Terminal) {
    let update = SessionUpdate {
        cwd: Some(format!("/x/{name}").into()),
        agent_pid: Some(pid),
        ..SessionUpdate::for_native(native(name))
    };
    d.ingest(&update, EventSource::Daemon, vec![]).unwrap();
    let id = d.set_sharing(&native(name), true).unwrap();
    turn(d, name, true);
    mac.run(pid, 1, "claude", "claude");
    d.terminals.link(&id, name);
    (id, d.terminals.attach(name))
}

/// The same, started by the session "lead".
fn helper(d: &Daemon, mac: &FakeMac, name: &str, pid: u32) -> (SessionId, Terminal) {
    let update = SessionUpdate::for_native(native("lead"));
    d.ingest(&update, EventSource::Daemon, vec![]).unwrap();
    let lead = d.set_sharing(&native("lead"), true).unwrap();
    turn(d, "lead", false);
    let (id, terminal) = session(d, mac, name, pid);
    d.remember_helper(&lead, AgentKind::Claude, &id);
    (id, terminal)
}

fn offered(d: &Daemon) -> HashSet<SessionId> {
    let health = d.machine.health().unwrap();
    health
        .idle_helpers
        .iter()
        .map(|h| h.session.clone())
        .collect()
}

/// Every way to be busy, and one helper that really is idle.
#[test]
fn only_idle_unused_and_clean_helpers_are_offered_and_ended() {
    let (d, mac) = open();
    let (idle, mut idle_terminal) = helper(&d, &mac, "idle", 100);
    let mut others = vec![
        ("own", session(&d, &mac, "own", 101)),
        ("working", helper(&d, &mac, "working", 102)),
        ("building", helper(&d, &mac, "building", 103)),
        ("dirty", helper(&d, &mac, "dirty", 104)),
        ("gone", helper(&d, &mac, "gone", 105)),
        ("queued", helper(&d, &mac, "queued", 106)),
    ];
    turn(&d, "working", false);
    // Any program will do, and whatever its parent is.
    mac.start(200, 103, "/bin/zsh", "zsh -c x");
    mac.start(201, 200, "node", "node build.js");
    // These don't make it busy.
    mac.start(210, 100, "/x/bin/styr", "/x/bin/styr hook claude StopWait");
    mac.run(211, 100, "/Applications/Lunta.app/x/lunta-mcp", "lunta-mcp");
    mac.dirty.lock().unwrap().insert("/x/dirty".into());
    mac.processes.lock().unwrap().retain(|p| p.pid != 105);
    let queued = others[5].1.0.clone();
    let _ticket = d
        .workload
        .enqueue("q".into(), WorkloadKind::Checks, "q".into(), Some(queued));

    let later = now_ms() + 2 * 3_600_000;
    d.watch_machine_at(later).unwrap();
    assert!(
        offered(&d).is_empty(),
        "nothing is offered while the Mac is fine"
    );
    mac.set(12, 300, 5.0);
    d.watch_machine_at(later).unwrap();
    assert!(offered(&d).is_empty(), "nor while it is only strained");
    make_critical(&d, &mac);
    d.watch_machine_at(now_ms()).unwrap();
    assert!(offered(&d).is_empty(), "nobody has been idle for an hour");
    d.watch_machine_at(later).unwrap();
    assert_eq!(offered(&d), HashSet::from([idle.clone()]));
    let health = d.machine.health().unwrap();
    // The lead and "working" are at it; the rest wait.
    assert_eq!((health.sessions, health.idle_sessions), (8, 6));
    assert_eq!(idle_terminal.try_recv().ok(), None, "never ended by itself");

    // Even asked for by name, the busy ones stay.
    d.machine.lock().settings.idle_hours = 1e-9;
    let mut all: Vec<SessionId> = others.iter().map(|(_, (id, _))| id.clone()).collect();
    all.push(idle.clone());
    let text = d.end_idle_helpers(&all, now_ms(), YES).unwrap();
    assert_eq!(
        text,
        "Ended 1 idle helper. Kept 6 that are in use or have uncommitted changes."
    );
    assert_eq!(
        idle_terminal.try_recv().unwrap(),
        crate::terminals::TerminalAction::End
    );
    for (name, (_, terminal)) in &mut others {
        assert!(terminal.try_recv().is_err(), "{name} was ended");
    }
    // It stays in the owner's list.
    assert!(d.summary(&idle).unwrap().unwrap().shared);
    assert!(offered(&d).is_empty());
}

#[test]
fn a_helper_that_got_a_message_meanwhile_is_kept() {
    let (d, mac) = open();
    let (id, mut terminal) = helper(&d, &mac, "idle", 100);
    d.machine.lock().settings.idle_hours = 1e-9;
    make_critical(&d, &mac);
    turn(&d, "idle", false);
    let text = d.end_idle_helpers(&[id], now_ms(), YES).unwrap();
    assert!(text.starts_with("Ended 0 idle helpers. Kept 1"), "{text}");
    assert!(terminal.try_recv().is_err());
}

/// Work that starts while the helper is being checked.
#[test]
fn a_helper_that_starts_something_during_the_checks_is_kept() {
    let end = |prepare: &dyn Fn(&FakeMac)| {
        let (d, mac) = open();
        let (id, mut terminal) = helper(&d, &mac, "idle", 100);
        d.machine.lock().settings.idle_hours = 1e-9;
        make_critical(&d, &mac);
        prepare(&mac);
        d.end_idle_helpers(&[id], now_ms(), YES).unwrap();
        terminal.try_recv().is_ok()
    };
    assert!(end(&|_| {}));
    // While git looks at its folder.
    assert!(!end(&|mac| {
        *mac.starts_during_git.lock().unwrap() = Some(Process {
            age_secs: Some(0),
            ..process(300, 100, "node", "node build.js")
        });
    }));
    // After the last listing.
    assert!(!end(&|mac| mac
        .just_started
        .lock()
        .unwrap()
        .push((100, 301))));
}

#[test]
fn ending_helpers_stops_when_it_is_no_longer_allowed_or_needed() {
    let (d, mac) = open();
    let (id, mut terminal) = helper(&d, &mac, "idle", 100);
    d.machine.lock().settings.idle_hours = 1e-9;
    let end = |allowed| d.end_idle_helpers(std::slice::from_ref(&id), now_ms(), allowed);
    let calm = format!("{:#}", end(YES).unwrap_err());
    assert!(calm.contains("no longer critically strained"), "{calm}");
    make_critical(&d, &mac);
    // Revoked after the first check, before the helper is ended.
    let asked = std::cell::Cell::new(0);
    let revoked = end(&|| {
        asked.set(asked.get() + 1);
        ensure!(asked.get() < 2, "not allowed: revoked");
        Ok(())
    });
    assert!(format!("{:#}", revoked.unwrap_err()).contains("revoked"));
    assert_eq!(asked.get(), 2);
    assert!(terminal.try_recv().is_err());
}

/// An end that nobody takes must not reach the agent later, when it is at work.
#[test]
fn an_end_is_never_left_for_later() {
    let (d, mac) = open();
    let (id, terminal) = helper(&d, &mac, "idle", 100);
    d.machine.lock().settings.idle_hours = 1e-9;
    make_critical(&d, &mac);
    drop(terminal); // the wrapper is between two polls
    let text = d.end_idle_helpers(&[id], now_ms(), YES).unwrap();
    assert!(text.starts_with("Ended 0"), "{text}");
    assert!(d.terminals.attach("idle").try_recv().is_err());
}

#[test]
fn a_helper_with_an_open_background_task_is_not_idle() {
    use styr_core::{
        event::{ToolInfo, ToolKind, ToolStatus},
        ids::ToolCallId,
    };
    let (d, mac) = open();
    let (id, _terminal) = helper(&d, &mac, "idle", 100);
    make_critical(&d, &mac);
    let later = now_ms() + 2 * 3_600_000;
    let is_offered = || {
        d.machine_look(later).unwrap();
        offered(&d).contains(&id)
    };
    let ended = |call: &str| EventKind::TaskEnded {
        call: ToolCallId(call.into()),
        status: "completed".into(),
        summary: None,
    };
    // A turn that calls `name` and ends.
    let calls = |call: &str, name: &str| {
        let tool = EventKind::ToolCall {
            call: ToolCallId(call.into()),
            tool: ToolInfo {
                name: name.into(),
                kind: ToolKind::Other,
                title: name.into(),
                input: serde_json::json!({}),
                locations: vec![],
            },
            status: ToolStatus::Completed,
            output: None,
        };
        event(&d, "idle", tool);
        turn(&d, "idle", true);
        assert_eq!(
            d.summary(&id).unwrap().unwrap().status,
            SessionStatus::Waiting
        );
    };
    assert!(is_offered());
    let shell = EventKind::TaskStarted {
        call: ToolCallId("c1".into()),
        shell: "b1".into(),
    };
    event(&d, "idle", shell);
    assert!(!is_offered(), "a shell in the background");
    event(&d, "idle", ended("c1"));
    assert!(is_offered());
    // A subagent has no process of its own.
    calls("c2", "Agent");
    assert!(!is_offered());
    event(&d, "idle", ended("c2"));
    assert!(is_offered());
    calls("c3", "Read");
    assert!(is_offered());
    calls("c4", "CronCreate");
    assert!(!is_offered(), "it wakes itself");
}

#[test]
fn only_known_processes_below_an_agent_are_harmless() {
    let now = 1_000_000_000;
    // It got to work an hour ago.
    let below = |children: &[(u32, &str, &str, Option<u64>)]| {
        let mut all = vec![process(100, 1, "claude", "claude")];
        for (n, (parent, path, args, age_secs)) in children.iter().enumerate() {
            all.push(Process {
                age_secs: *age_secs,
                ..process(101 + n as u32, *parent, path, args)
            });
        }
        harmless_below(&all, 100, Some(now - 3_600_000), now).map(|found| found.len())
    };
    let hook = (100, "/x/styr", "/x/styr hook claude StopWait", Some(5));
    let host = (100, "/x/codex-code-mode-host", "x --listen", Some(5));
    assert_eq!(below(&[]), Some(0));
    assert_eq!(
        below(&[hook, host, (100, "lunta-mcp", "", Some(3601))]),
        Some(3)
    );
    for work in [
        (100, "node", "node server.js", Some(3599)),
        (100, "/bin/zsh", "zsh -c x", Some(5)),
        // Something Codex runs, below its host.
        (102, "python3", "python3 train.py", Some(5)),
        (100, "/x/styr", "/x/styr turn -- cargo test", Some(5)),
        (100, "node", "node", None),
    ] {
        assert_eq!(below(&[hook, host, work]), None, "{work:?}");
    }
    assert_eq!(
        harmless_below(&[], 100, None, now),
        None,
        "the agent is gone"
    );
}

#[tokio::test]
async fn agents_are_told_once_of_the_strain_and_once_of_its_end() {
    let (d, mac) = open();
    let _live = session(&d, &mac, "agent", 100);
    let hook = |event: &str, tool: &str| RawHook {
        agent: AgentKind::Claude,
        event: event.into(),
        payload: serde_json::json!({
            "session_id": "agent", "cwd": "/x/agent", "tool_name": "Bash", "tool_use_id": "t",
            "tool_input": {"command": tool}, "prompt": "go"
        }),
        launched_by_styr: false,
        agent_pid: None,
        launch_id: None,
        agent_version: None,
        hook_timeout_secs: None,
    };
    let said = async |event: &str, tool: &str| -> Option<String> {
        let out = d
            .handle_hook_from_peer(hook(event, tool), None)
            .await
            .stdout?;
        let text = out["hookSpecificOutput"]["additionalContext"].as_str()?;
        Some(text.to_owned())
    };
    assert_eq!(said("PreToolUse", "ls").await, None);
    mac.set(12, 300, 5.0);
    d.machine_sample(0);
    let first = said("UserPromptSubmit", "").await.unwrap();
    assert!(
        first.contains("strained (swap 12 GB)") && first.contains("no builds"),
        "{first}"
    );
    assert_eq!(said("PreToolUse", "ls").await, None, "told once");
    // A build of its own gets it again, with the usual hint.
    let build = said("PreToolUse", "cargo test").await.unwrap();
    assert!(build.contains("Start nothing heavy") && build.contains("styr turn -- cargo test"));
    // Worse: once more.
    mac.set(22, 300, 5.0);
    d.machine_sample(1);
    d.machine_sample(2);
    assert!(
        said("PreToolUse", "ls")
            .await
            .unwrap()
            .contains("critically strained")
    );
    assert_eq!(said("PreToolUse", "ls").await, None);
    mac.set(0, 300, 5.0);
    for at in 3..7 {
        d.machine_sample(at);
    }
    assert!(
        said("PreToolUse", "ls")
            .await
            .unwrap()
            .contains("has recovered")
    );
    assert_eq!(said("PreToolUse", "ls").await, None);
}

/// Blocks in `processes` until told to go on.
struct Stuck {
    entered: mpsc::Sender<()>,
    go_on: Mutex<mpsc::Receiver<()>>,
}

impl Sampler for Stuck {
    fn vitals(&self) -> Vitals {
        vitals(22, 6, 400.0, 4)
    }
    fn processes(&self) -> Option<Vec<Process>> {
        let _ = self.entered.send(());
        let _ = self.go_on.lock().unwrap().recv();
        None
    }
    fn children(&self, _: u32) -> Option<Vec<u32>> {
        None
    }
    fn booted_simulators(&self) -> Option<Vec<(String, String)>> {
        None
    }
    fn shut_down_simulator(&self, _: &str) -> Result<()> {
        Ok(())
    }
    fn is_clean(&self, _: &Path) -> bool {
        false
    }
    fn build_folders(&self) -> Vec<BuildFolderSize> {
        vec![]
    }
}

/// While the causes take forever to look up, samples, the hold and what phones
/// read go on, and further looks don't pile up behind it.
#[tokio::test(flavor = "multi_thread")]
async fn a_slow_look_holds_nothing_up_and_the_next_ones_become_one() {
    let (d, _) = open();
    let (entered, inside) = mpsc::channel();
    let (release, go_on) = mpsc::channel();
    d.set_machine_sampler(Arc::new(Stuck {
        entered,
        go_on: Mutex::new(go_on),
    }));
    let looking = tokio::spawn(look(d.clone()));
    let wait = Duration::from_secs(10);
    inside.recv_timeout(wait).unwrap();
    // The look hangs in the middle now.
    d.machine_sample(1);
    d.machine_sample(2);
    assert_eq!(level(&d), Critical);
    assert!(d.workload.snapshot().auto_hold.is_some());
    assert!(d.summaries(false).is_ok(), "the daemon's lock is free");
    for _ in 0..5 {
        tokio::time::timeout(wait, look(d.clone())).await.unwrap();
    }
    release.send(()).unwrap();
    inside.recv_timeout(wait).unwrap();
    release.send(()).unwrap();
    tokio::time::timeout(wait, looking).await.unwrap().unwrap();
    assert!(inside.try_recv().is_err(), "one more look for all five");
}

/// The session list is read without the daemon's lock: here something else holds it.
#[test]
fn sessions_are_read_without_the_daemons_lock() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(&dir.path().join("db")).unwrap();
    let d = Daemon::open(store, crate::default_adapters()).unwrap();
    let id = d.set_sharing(&native("one"), true).unwrap();
    d.read_store(|_| Ok(())).unwrap(); // connected
    let (stalled, is_stalled) = mpsc::channel();
    let (release, until) = mpsc::channel::<()>();
    let holder = d.clone();
    let holding = std::thread::spawn(move || holder.stall_until(&stalled, &until));
    is_stalled.recv().unwrap();
    let (done, result) = mpsc::channel();
    let reader = d.clone();
    let read = id.clone();
    std::thread::spawn(move || {
        let rows = reader
            .read_store(|store| store.summary_rows(false))
            .unwrap();
        let work = reader
            .read_store(|store| store.work_since(&read, 0))
            .unwrap();
        let _ = done.send((rows.len(), work));
    });
    let found = result.recv_timeout(Duration::from_secs(10));
    drop(release);
    holding.join().unwrap();
    assert_eq!(found.unwrap(), (1, (None, false)));
}

#[test]
fn a_probe_is_bounded_with_everything_it_started() {
    let limit = Duration::from_secs(20);
    assert_eq!(
        run_for(&["/bin/echo", "hi"], limit).as_deref(),
        Some("hi\n")
    );
    assert_eq!(run_for(&["/usr/bin/false"], limit), None);
    // It ends, but leaves something behind that keeps the output open.
    let started = Instant::now();
    let left = ["/bin/sh", "-c", "sleep 30 & echo hi"];
    assert_eq!(run_for(&left, Duration::from_millis(300)), None);
    assert_eq!(
        run_for(&["/bin/sleep", "30"], Duration::from_millis(300)),
        None
    );
    assert!(started.elapsed() < Duration::from_secs(10));
}

#[test]
fn lists_the_children_of_a_process() {
    let mut child = Command::new("/bin/sleep").arg("30").spawn().unwrap();
    let children = children_of(std::process::id()).unwrap();
    child.kill().unwrap();
    child.wait().unwrap();
    assert!(children.contains(&child.id()));
}

/// In team mode, names and paths across sessions are for the owner's own terminal.
#[tokio::test]
async fn styr_machine_names_nothing_to_others_in_team_mode() {
    use styr_core::ipc::{Request, Response};
    let (d, mac) = open();
    mac.boot(10, "U1", "iPhone 17");
    make_critical(&d, &mac);
    d.machine_look(now_ms()).unwrap();
    let named = async |owner: bool| {
        let reply = if owner {
            d.handle_as_test_owner(Request::Machine).await
        } else {
            d.handle_from_test_peer(Request::Machine, u32::MAX).await
        };
        let Response::Machine { machine: Some(m) } = reply else {
            panic!("{reply:?}")
        };
        assert_eq!(m.level, Critical);
        assert_eq!(m.sessions, 0);
        (m.simulators.len(), m.log.is_empty())
    };
    assert_eq!(named(false).await, (1, false), "your own Mac");
    d.lock()
        .store
        .set_team_mode(crate::policy::Mode::Team)
        .unwrap();
    assert_eq!(named(false).await, (0, true));
    assert_eq!(named(true).await, (1, false));
}

#[test]
fn finds_build_folders_by_what_is_in_them() {
    let dir = tempfile::tempdir().unwrap();
    let make = |path: &str| std::fs::create_dir_all(dir.path().join(path)).unwrap();
    make("a/target/debug");
    std::fs::write(dir.path().join("a/target/CACHEDIR.TAG"), "x").unwrap();
    make("dd/Build");
    make("dd/ModuleCache.noindex");
    make("notes");
    assert!(is_build_folder(&dir.path().join("a/target")));
    assert!(is_build_folder(&dir.path().join("dd")));
    assert!(!is_build_folder(&dir.path().join("a")));
    assert!(!is_build_folder(&dir.path().join("notes")));
    let soon = Instant::now() + Duration::from_secs(30);
    assert!(size_until(&dir.path().join("a"), soon) > 0);
    // Small ones aren't worth a line.
    assert!(largest_build_folders(dir.path(), soon).is_empty());
}
