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
    fn shut_down_simulator(&self, udid: &str) -> Result<()> {
        self.down.lock().unwrap().push(udid.into());
        Ok(())
    }
    fn is_clean(&self, dir: &Path) -> bool {
        !self.dirty.lock().unwrap().contains(dir)
    }
    fn build_folders(&self) -> Vec<BuildFolderSize> {
        vec![BuildFolderSize {
            path: "/private/tmp/x-target".into(),
            bytes: 41 * G,
        }]
    }
}

fn process(pid: u32, parent: u32, program: &str, args: &str) -> Process {
    Process {
        pid,
        parent,
        program: program.into(),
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

#[test]
fn a_sample_that_saw_nothing_changes_nothing() {
    let (d, mac) = open();
    mac.set(12, 300, 5.0);
    d.machine_sample(0);
    *mac.vitals.lock().unwrap() = Vitals::default();
    for at in 1..20 {
        d.machine_sample(at);
    }
    assert_eq!(level(&d), Strained);
}

#[test]
fn critical_is_pushed_once_with_the_causes() {
    let (d, mac) = open();
    mac.simulators
        .lock()
        .unwrap()
        .push(("U1".into(), "iPhone 17".into()));
    mac.run(5, 1, "launchd_sim", "launchd_sim U1");
    let _live = helper(&d, &mac, "idle", 100).1;
    mac.set(22, 6, 5.0);
    assert!(!d.machine_sample(0).push);
    let due = d.machine_sample(15_000);
    assert_eq!(
        due,
        Due {
            look: true,
            folders: false,
            push: true
        }
    );
    d.machine_folders();
    let later = now_ms() + 2 * 3_600_000;
    d.machine_look(later).unwrap();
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

fn sims(booted: &[(&str, &str)], processes: &[Process]) -> Vec<(String, bool)> {
    let booted = booted
        .iter()
        .map(|(udid, name)| (udid.to_string(), name.to_string()))
        .collect();
    simulators_in_use(booted, Some(processes))
        .into_iter()
        .map(|s| (s.udid, s.in_use))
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
        sims(&booted, &[process(9, 1, program, args)])
            .into_iter()
            .map(|(_, used)| used)
            .collect()
    };
    let build = |rest: &str| used("xcodebuild", &format!("/x/xcodebuild {rest}"));
    let sim = "platform=iOS Simulator";
    assert_eq!(sims(&booted, &[]).iter().filter(|s| s.1).count(), 0);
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
    // Not known what runs: nothing is idle.
    let unknown = simulators_in_use(vec![("U1".into(), "iPhone 17".into())], None);
    assert!(unknown[0].in_use);
}

#[test]
fn reads_ps_and_simctl() {
    let all = parse_processes(
        "    1     0 /sbin/launchd\n  812     1 /Applications/Xcode 26.app/x/xcodebuild\n",
        "    1 /sbin/launchd\n  812 xcodebuild -scheme A test\n",
    );
    assert_eq!(
        all[1],
        process(812, 1, "xcodebuild", "xcodebuild -scheme A test")
    );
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
fn shutting_down_skips_what_a_build_took_meanwhile() {
    let (d, mac) = open();
    *mac.simulators.lock().unwrap() = vec![
        ("U1".into(), "iPhone 17".into()),
        ("U2".into(), "iPad".into()),
    ];
    mac.run(5, 1, "launchd_sim", "launchd_sim");
    d.watch_machine_at(0).unwrap();
    assert_eq!(d.machine.health().unwrap().idle_simulators().count(), 2);
    // Confirmed on the phone while a test run starts on U1.
    mac.run(9, 1, "xcodebuild", "xcodebuild -destination id=U1 test");
    let text = d
        .shut_down_simulators(&["U1".into(), "U2".into(), "U3".into()])
        .unwrap();
    assert_eq!(
        text,
        "Shut down 1 simulator. Left 1 that a build may be using."
    );
    assert_eq!(*mac.down.lock().unwrap(), ["U2"]);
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
    mac.run(200, 103, "zsh", "zsh -c x");
    mac.run(201, 200, "cargo", "cargo test");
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
    let text = d.end_idle_helpers(&all).unwrap();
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
    turn(&d, "idle", false);
    let text = d.end_idle_helpers(&[id]).unwrap();
    assert!(text.starts_with("Ended 0 idle helpers. Kept 1"), "{text}");
    assert!(terminal.try_recv().is_err());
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

/// While the causes take forever to look up, samples, the hold and what phones
/// read go on.
#[test]
fn a_slow_look_never_holds_up_the_level_or_the_phones() {
    struct Stuck(std::sync::Barrier, std::sync::Barrier);
    impl Sampler for Stuck {
        fn vitals(&self) -> Vitals {
            vitals(22, 6, 400.0, 4)
        }
        fn processes(&self) -> Option<Vec<Process>> {
            self.0.wait();
            self.1.wait();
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
    let (d, _) = open();
    let mac = Arc::new(Stuck(
        std::sync::Barrier::new(2),
        std::sync::Barrier::new(2),
    ));
    d.set_machine_sampler(mac.clone());
    let looking = d.clone();
    let look = std::thread::spawn(move || looking.machine_look(0));
    mac.0.wait();
    // The look hangs in the middle now.
    d.machine_sample(1);
    d.machine_sample(2);
    assert_eq!(level(&d), Critical);
    assert!(d.workload.snapshot().auto_hold.is_some());
    assert!(d.summaries(false).is_ok(), "the daemon's lock is free");
    mac.1.wait();
    // The second listing in the same look (simulators, then what uses them).
    mac.0.wait();
    mac.1.wait();
    look.join().unwrap().unwrap();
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
