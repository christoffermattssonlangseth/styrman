//! Ships of throwaway repositories; the steps only touch files in their folders.

use super::runner::{Launch, Plan, PlanStep, State};
use super::*;
use crate::store::Store;
use styr_core::event::EventSource;
use styr_core::ids::{AgentKind, NativeSessionRef};
use styr_core::ipc::SessionUpdate;
use styr_core::work::WorkStage;
use styr_core::workload::WorkloadAction;

const PHONE: &str = "fake-phone";

fn sh(dir: &Path, args: &[&str]) -> String {
    let identity = ["-c", "user.name=Test", "-c", "user.email=test@example.test"];
    git(
        dir,
        &[&identity[..], &["-c", "commit.gpgsign=false"], args].concat(),
    )
    .unwrap()
}

/// Commit `text` as `file` on a new branch `name` off main; its commit.
fn branch(repo: &Path, name: &str, file: &str, text: &str) -> String {
    sh(repo, &["checkout", "-q", "-b", name, "main"]);
    std::fs::write(repo.join(file), text).unwrap();
    sh(repo, &["add", "-A"]);
    sh(repo, &["commit", "-q", "-m", name]);
    let commit = sh(repo, &["rev-parse", "HEAD"]);
    sh(repo, &["checkout", "-q", "main"]);
    commit
}

/// A repository on main with `recipe`, in its real path.
fn repo(root: &Path, recipe: &str) -> PathBuf {
    let repo = root.canonicalize().unwrap().join("harbor");
    std::fs::create_dir_all(repo.join(".styrman")).unwrap();
    std::fs::write(repo.join("app.txt"), "one\n").unwrap();
    std::fs::write(repo.join(CONFIG_PATH), recipe).unwrap();
    sh(&repo, &["init", "-q", "-b", "main"]);
    sh(&repo, &["add", "-A"]);
    sh(&repo, &["commit", "-q", "-m", "Start"]);
    repo
}

/// Each step notes its name in `log`; `extra` runs before that, per step.
fn recipe(log: &Path, extra: &[(&str, &str)]) -> String {
    ["checks", "backup", "install", "health", "undo"]
        .iter()
        .map(|step| {
            let before = extra
                .iter()
                .find(|(name, _)| name == step)
                .map_or("", |(_, script)| *script);
            let (save, verify) = match *step {
                "backup" => (
                    "echo saved > \"$SHIP_DIR/saved\"",
                    "verify = 'test -s \"$SHIP_DIR/saved\"'\n",
                ),
                _ => ("", ""),
            };
            format!(
                "[{step}]\nrun = '''\n{save}\n{before}\necho {step} >> \"{}\"\n'''\ntimeout = 3\n{verify}",
                log.display()
            )
        })
        .collect()
}

fn logged(log: &Path) -> Vec<String> {
    let text = std::fs::read_to_string(log).unwrap_or_default();
    text.lines().map(str::to_owned).collect()
}

// ------------------------------------------------------------------ the runner

struct Fixture {
    root: tempfile::TempDir,
    repo: PathBuf,
    plan: Plan,
    state: State,
}

impl Fixture {
    /// A merged worktree with a plan whose steps log their names after `extra`.
    fn new(extra: &[(&str, &str)]) -> Self {
        let root = tempfile::tempdir().unwrap();
        let log = root.path().join("log");
        let text = recipe(&log, extra);
        let repo = repo(root.path(), &text);
        let base_commit = sh(&repo, &["rev-parse", "HEAD"]);
        let commit = branch(&repo, "work", "work.txt", "work\n");
        let tree = root.path().join("tree");
        sh(
            &repo,
            &["worktree", "add", "-q", &tree.to_string_lossy(), "work"],
        );
        let parsed = config::parse(&text).unwrap();
        let steps = parsed
            .shown()
            .iter()
            .map(|s| ShipStep::new(s.kind))
            .collect();
        let plan = Plan {
            id: "run".into(),
            repo: repo.clone(),
            tree,
            branch: "work".into(),
            base: "main".into(),
            base_commit,
            commit,
            commits: 1,
            changes: 1,
            checks: parsed.checks.as_ref().map(plan_step),
            backup: parsed.backup.as_ref().map(plan_step),
            install: plan_step(&parsed.install),
            health: plan_step(&parsed.health),
            undo: plan_step(&parsed.undo),
            program: "/bin/sh".into(),
            login: false,
            nice: false,
        };
        let mut state = State {
            steps,
            outcome: ShipOutcome::Running,
            message: None,
            landed: false,
        };
        state.steps[0].state = ShipStepState::Passed;
        Self {
            root,
            repo,
            plan,
            state,
        }
    }

    fn set(&mut self, kind: ShipStepKind, state: ShipStepState) {
        let step = self.state.steps.iter_mut().find(|s| s.kind == kind);
        step.unwrap().state = state;
    }

    fn run(&self) -> (State, Vec<String>) {
        let dir = self.root.path().join("run");
        runner::write(&dir, &self.plan, &self.state).unwrap();
        runner::run(&dir).unwrap();
        let state = runner::read_state(&dir).unwrap();
        (state, logged(&self.root.path().join("log")))
    }

    fn main(&self) -> String {
        sh(&self.repo, &["rev-parse", "main"])
    }
}

fn step(state: &State, kind: ShipStepKind) -> &ShipStep {
    state.steps.iter().find(|s| s.kind == kind).unwrap()
}

#[test]
fn runs_the_steps_in_order_and_lands_after_the_health_check() {
    let vars = r#"test -f work.txt && test -d "$SHIP_DIR" && test -d "$SHIP_REPO/.git" || exit 9
        test "$(git rev-parse HEAD)" = "$SHIP_COMMIT" || exit 8
        test "$(git rev-parse main)" = "$SHIP_PREVIOUS" || exit 7
        test "$SHIP_BRANCH" = main || exit 6"#;
    let f = Fixture::new(&[("health", vars)]);
    let (state, log) = f.run();
    assert_eq!(state.outcome, ShipOutcome::Installed, "{state:?}");
    assert_eq!(log, ["checks", "backup", "install", "health"]);
    assert!(state.landed);
    assert_eq!(f.main(), f.plan.commit);
    assert_eq!(
        step(&state, ShipStepKind::Undo).state,
        ShipStepState::Skipped
    );
    assert_eq!(
        state.message.as_deref(),
        Some("1 change installed. main is up to date.")
    );
}

#[test]
fn a_failing_health_check_undoes_and_leaves_main_alone() {
    let f = Fixture::new(&[("health", "echo no answer; exit 3")]);
    let (state, log) = f.run();
    assert_eq!(state.outcome, ShipOutcome::Undone);
    assert_eq!(log, ["checks", "backup", "install", "undo"]);
    let health = step(&state, ShipStepKind::Health);
    assert_eq!(health.state, ShipStepState::Failed);
    assert!(health.output.as_ref().unwrap().contains("no answer"));
    assert_eq!(f.main(), f.plan.base_commit);
}

#[test]
fn the_health_check_is_tried_again() {
    let twice = r#"test -f "$SHIP_DIR/once" || { touch "$SHIP_DIR/once"; exit 1; }"#;
    let mut f = Fixture::new(&[("health", twice)]);
    f.plan.health.timeout_secs = 20;
    let (state, _) = f.run();
    assert_eq!(state.outcome, ShipOutcome::Installed, "{state:?}");
}

#[test]
fn a_failed_install_is_undone_and_a_failed_undo_says_so() {
    let f = Fixture::new(&[("install", "exit 1")]);
    let (state, log) = f.run();
    assert_eq!(state.outcome, ShipOutcome::Undone);
    assert_eq!(log, ["checks", "backup", "undo"]);

    let f = Fixture::new(&[("install", "exit 1"), ("undo", "exit 1")]);
    let (state, _) = f.run();
    assert_eq!(state.outcome, ShipOutcome::UndoFailed);
    assert!(state.message.unwrap().contains("look at your Mac"));
}

#[test]
fn nothing_is_installed_after_failed_checks_or_backup() {
    for (failing, ran) in [("checks", vec![]), ("backup", vec!["checks"])] {
        let f = Fixture::new(&[(failing, "exit 1")]);
        let (state, log) = f.run();
        assert_eq!(state.outcome, ShipOutcome::Failed);
        assert_eq!(log, ran);
        assert!(
            state
                .message
                .as_ref()
                .unwrap()
                .ends_with("Nothing was installed.")
        );
        assert_eq!(
            step(&state, ShipStepKind::Undo).state,
            ShipStepState::Skipped
        );
    }
}

#[test]
fn nothing_is_installed_when_main_moves_during_the_checks() {
    let commit = r#"cd "$SHIP_REPO" && git -c user.name=T -c user.email=t@example.test -c commit.gpgsign=false commit -q --allow-empty -m Meanwhile"#;
    let f = Fixture::new(&[("checks", commit)]);
    let (state, log) = f.run();
    assert_eq!(state.outcome, ShipOutcome::Failed, "{state:?}");
    assert_eq!(log, ["checks"]);
    assert!(state.message.unwrap().contains("main has moved on"));
}

/// Someone committed during the install: it stays installed, on its own branch.
#[test]
fn work_that_cannot_land_keeps_its_branch() {
    let edit = r#"echo mine >> "$SHIP_REPO/app.txt""#;
    let f = Fixture::new(&[("install", edit)]);
    let (state, _) = f.run();
    assert_eq!(state.outcome, ShipOutcome::Installed);
    assert!(!state.landed);
    assert!(state.message.unwrap().contains("Merge branch work into it"));
    assert_eq!(f.main(), f.plan.base_commit);
}

/// The Mac restarted halfway: an install is undone, a health check repeated, and
/// nothing begins that hadn't.
#[test]
fn an_interrupted_run_ends_safely() {
    use ShipStepKind::*;
    for (running, outcome, ran) in [
        (Checks, ShipOutcome::Failed, vec![]),
        (Install, ShipOutcome::Undone, vec!["undo"]),
        (Health, ShipOutcome::Installed, vec!["health"]),
        (Undo, ShipOutcome::Undone, vec!["undo"]),
    ] {
        let mut f = Fixture::new(&[]);
        for kind in [Checks, Backup, Install, Health] {
            if kind == running {
                break;
            }
            f.set(kind, ShipStepState::Passed);
        }
        if running == Undo {
            f.set(Health, ShipStepState::Failed);
        }
        f.set(running, ShipStepState::Running);
        let (state, log) = f.run();
        assert_eq!(
            (state.outcome, log),
            (outcome, ran.iter().map(|s| s.to_string()).collect()),
            "{running:?}"
        );
    }
}

/// What the checks and the backup change in the worktree never gets installed:
/// edits, new and ignored files, even a commit.
#[test]
fn what_is_installed_is_the_commit_that_was_checked() {
    let meddle = r#"echo changed >> app.txt; echo new > new.txt; echo built > out.o
        echo '*.o' >> .gitignore
        git -c user.name=T -c user.email=t@example.test -c commit.gpgsign=false commit -qam Sneaked"#;
    let clean = r#"test "$(git rev-parse HEAD)" = "$SHIP_COMMIT" || exit 9
        test -z "$(git status --porcelain --ignored)" || exit 8
        test "$(cat app.txt)" = one && ! test -e new.txt && ! test -e out.o || exit 7"#;
    for step in ["checks", "backup"] {
        let f = Fixture::new(&[(step, meddle), ("install", clean)]);
        let (state, log) = f.run();
        assert_eq!(state.outcome, ShipOutcome::Installed, "{step}: {state:?}");
        assert_eq!(log, ["checks", "backup", "install", "health"]);
        assert_eq!(f.main(), f.plan.commit);
    }
}

#[test]
fn nothing_is_installed_without_checks_that_ran() {
    let none = |f: &mut Fixture| f.plan.checks = None;
    let empty = |f: &mut Fixture| f.plan.checks.as_mut().unwrap().commands.clear();
    let skipped = |f: &mut Fixture| f.set(ShipStepKind::Checks, ShipStepState::Skipped);
    for unchecked in [&none as &dyn Fn(&mut Fixture), &empty, &skipped] {
        let mut f = Fixture::new(&[]);
        unchecked(&mut f);
        let (state, log) = f.run();
        assert_eq!(state.outcome, ShipOutcome::Failed, "{state:?}");
        assert!(log.is_empty(), "{log:?}");
    }
}

#[test]
fn nothing_is_installed_over_a_backup_that_cannot_be_restored() {
    for broken in [
        // Its own check says no, and it isn't where backups are kept.
        r#": > "$SHIP_DIR/saved""#,
        r#"rm "$SHIP_DIR/saved"; exit 0"#,
    ] {
        let f = Fixture::new(&[("backup", broken)]);
        let (state, log) = f.run();
        assert_eq!(state.outcome, ShipOutcome::Failed, "{state:?}");
        assert!(!log.contains(&"install".to_owned()), "{log:?}");
    }
    let mut f = Fixture::new(&[("backup", r#"rm "$SHIP_DIR/saved""#)]);
    f.plan.backup.as_mut().unwrap().commands.truncate(1);
    let (state, _) = f.run();
    let backup = step(&state, ShipStepKind::Backup);
    assert_eq!(
        backup.summary.as_deref(),
        Some("it left nothing in $SHIP_DIR")
    );
    assert_eq!(state.outcome, ShipOutcome::Failed);
}

/// The runner died but its installer didn't: it is stopped before the undo.
#[test]
fn a_leftover_installer_is_stopped_before_the_undo() {
    use std::os::unix::process::CommandExt;
    let mut f = Fixture::new(&[]);
    f.set(ShipStepKind::Checks, ShipStepState::Passed);
    f.set(ShipStepKind::Backup, ShipStepState::Passed);
    f.set(ShipStepKind::Install, ShipStepState::Running);
    let late = f.root.path().join("late");
    let mut old = std::process::Command::new("/bin/sh")
        .args(["-c", "trap '' TERM; sleep 5; echo late > \"$0\""])
        .arg(&late)
        .process_group(0)
        .spawn()
        .unwrap();
    let pid = old.id();
    let (secs, micros) = crate::daemon::caller::started(pid).unwrap();
    let dir = f.root.path().join("run");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("running-install"),
        format!("{pid} {secs} {micros}"),
    )
    .unwrap();
    let old = std::thread::spawn(move || old.wait().unwrap());
    let (state, log) = f.run();
    assert_eq!(state.outcome, ShipOutcome::Undone, "{state:?}");
    assert_eq!(log, ["undo"]);
    assert!(!old.join().unwrap().success(), "it was killed");
    assert!(!late.exists());
}

#[test]
fn no_undo_runs_over_an_installer_that_cannot_be_stopped() {
    let mut f = Fixture::new(&[]);
    f.set(ShipStepKind::Checks, ShipStepState::Passed);
    f.set(ShipStepKind::Backup, ShipStepState::Passed);
    f.set(ShipStepKind::Install, ShipStepState::Running);
    let dir = f.root.path().join("run");
    std::fs::create_dir_all(&dir).unwrap();
    // Something of the install left its group (or is root's) and lives on.
    let held = std::fs::File::create(dir.join("running-install")).unwrap();
    held.lock().unwrap();
    let (state, log) = f.run();
    assert_eq!(state.outcome, ShipOutcome::UndoFailed);
    assert!(state.message.unwrap().contains("still running"));
    assert!(log.is_empty(), "{log:?}");
}

/// A number that now belongs to another process is left alone.
#[test]
fn a_later_process_with_the_same_number_is_not_stopped() {
    use std::os::unix::process::CommandExt;
    let mut f = Fixture::new(&[]);
    f.set(ShipStepKind::Install, ShipStepState::Running);
    let mut other = std::process::Command::new("/bin/sleep")
        .arg("30")
        .process_group(0)
        .spawn()
        .unwrap();
    let dir = f.root.path().join("run");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("running-install"), format!("{} 12 34", other.id())).unwrap();
    let (state, _) = f.run();
    let alive = other.try_wait().unwrap().is_none();
    other.kill().unwrap();
    other.wait().unwrap();
    assert_eq!(state.outcome, ShipOutcome::Undone, "{state:?}");
    assert!(alive);
}

#[test]
fn a_second_runner_leaves_the_first_alone() {
    let f = Fixture::new(&[]);
    let dir = f.root.path().join("run");
    runner::write(&dir, &f.plan, &f.state).unwrap();
    assert!(!runner::is_running(&dir));
    let lock = std::fs::File::create(dir.join("lock")).unwrap();
    lock.lock().unwrap();
    assert!(runner::is_running(&dir));
    runner::run(&dir).unwrap();
    assert_eq!(runner::read_state(&dir).unwrap(), f.state);
}

// ------------------------------------------------------------------ the daemon

struct Mac {
    d: Arc<Daemon>,
    root: tempfile::TempDir,
    repo: PathBuf,
    session: styr_core::ids::SessionId,
}

impl Mac {
    fn new(extra: &[(&str, &str)]) -> Self {
        let root = tempfile::tempdir().unwrap();
        let repo = repo(root.path(), &recipe(&root.path().join("log"), extra));
        let mut store = Store::open_in_memory().unwrap();
        store.insert_device(PHONE, "Phone", b"h", 1).unwrap();
        let d = Daemon::open(store, vec![]).unwrap();
        d.reload_push(Some(&root.path().join("data"))).unwrap();
        d.checks.use_shell(crate::daemon::checks::Shell {
            program: "/bin/sh".into(),
            ..Default::default()
        });
        *d.ship.launch.lock().unwrap() = Launch::Thread;
        let native = NativeSessionRef::new(AgentKind::Claude, "lead");
        d.ingest(
            &SessionUpdate {
                cwd: Some(repo.clone()),
                ..SessionUpdate::for_native(native.clone())
            },
            EventSource::Daemon,
            vec![],
        )
        .unwrap();
        let session = d.set_sharing(&native, true).unwrap();
        Self {
            d,
            root,
            repo,
            session,
        }
    }

    fn item(&self, id: &str, commit: Option<&str>) {
        let item = WorkItem {
            id: id.into(),
            session: self.session.clone(),
            title: format!("Item {id}"),
            stage: WorkStage::Ready,
            note: None,
            outline: vec![],
            helpers: vec![],
            commit: commit.map(str::to_owned),
            updated_ms: now_ms(),
            derived: Default::default(),
        };
        self.d.lock().store.save_work_item(&item).unwrap();
    }

    fn card(&self) -> ShipRepo {
        self.d.ship_cards(PHONE).unwrap().remove(0)
    }

    fn accept(&self) -> ShipRepo {
        let card = self.card();
        self.d.accept_ship(PHONE, &card.repo, &card.sha256).unwrap();
        self.card()
    }

    fn start(&self, card: &ShipRepo) -> Result<String> {
        let picks: Vec<ShipPick> = card
            .items
            .iter()
            .map(|i| ShipPick {
                id: i.id.clone(),
                commit: i.commit.clone(),
            })
            .collect();
        self.d
            .start_ship(PHONE, &card.repo, &card.sha256, &card.base_commit, &picks)
    }

    fn done(&self) -> ShipRun {
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            let run = self.d.lock().store.ship_runs(1).unwrap().remove(0).run;
            if run.outcome.is_done() {
                return run;
            }
            assert!(Instant::now() < deadline, "still going: {run:?}");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn stage(&self, id: &str) -> WorkStage {
        self.d.lock().store.work_item(id).unwrap().unwrap().stage
    }

    fn log(&self) -> Vec<String> {
        logged(&self.root.path().join("log"))
    }

    /// No worktree or branch of a ship is left.
    fn assert_tidy(&self) {
        assert_eq!(sh(&self.repo, &["branch", "--list", "styrman/ship-*"]), "");
        assert_eq!(sh(&self.repo, &["worktree", "list"]).lines().count(), 1);
    }
}

#[test]
fn ready_items_gather_on_one_card_and_ship_together() {
    let mac = Mac::new(&[]);
    assert_eq!(
        mac.d.ship_cards(PHONE).unwrap(),
        vec![],
        "nothing ready, no card"
    );
    let a = branch(&mac.repo, "a", "a.txt", "a\n");
    let b = branch(&mac.repo, "b", "b.txt", "b\n");
    mac.item("a", Some(&a[..10]));
    mac.item("b", Some(&b));
    mac.item("c", None);
    mac.item("d", Some("no-such-commit"));

    let card = mac.card();
    assert!(card.needs_accept);
    assert_eq!(card.blocked, None);
    let commits: Vec<_> = card.items.iter().map(|i| i.commit.as_str()).collect();
    assert_eq!(commits, [a.as_str(), b.as_str()]);
    assert!(
        card.items[0]
            .changes
            .as_ref()
            .unwrap()
            .starts_with("1 file changed")
    );
    assert_eq!(card.left_out.len(), 2);
    let error = mac.start(&card).unwrap_err();
    assert!(error.to_string().contains("Accept"), "{error}");

    let card = mac.accept();
    assert!(!card.needs_accept);
    mac.start(&card).unwrap();
    let run = mac.done();
    assert_eq!(run.outcome, ShipOutcome::Installed, "{run:?}");
    assert_eq!(run.titles, ["Item a", "Item b"]);
    assert_eq!(mac.log(), ["checks", "backup", "install", "health"]);
    assert!(mac.repo.join("a.txt").exists() && mac.repo.join("b.txt").exists());
    assert_eq!(
        (mac.stage("a"), mac.stage("b")),
        (WorkStage::Installed, WorkStage::Installed)
    );
    assert_eq!(mac.stage("c"), WorkStage::Ready);
    mac.assert_tidy();
    assert_eq!(mac.card().run.unwrap().outcome, ShipOutcome::Installed);
}

#[test]
fn only_what_the_card_showed_can_ship() {
    let mac = Mac::new(&[]);
    let a = branch(&mac.repo, "a", "a.txt", "a\n");
    let b = branch(&mac.repo, "b", "b.txt", "b\n");
    mac.item("a", Some(&a));
    let shown = mac.accept();
    let refused = |card: &ShipRepo, says: &str| {
        let error = mac.start(card).unwrap_err().to_string();
        assert!(error.contains(says), "{error}");
    };

    // An agent moved the item to another commit.
    mac.item("a", Some(&b));
    refused(&shown, "changed since the card");
    mac.item("a", Some(&a));

    // Another repository's path, and nothing at all.
    let mut other = shown.clone();
    other.repo = "/etc".into();
    refused(&other, "Nothing is ready");
    let mut none = shown.clone();
    none.items.clear();
    refused(&none, "Nothing was picked");

    // Work in progress in the checkout, then main itself moved.
    std::fs::write(mac.repo.join("app.txt"), "two\n").unwrap();
    assert!(mac.card().blocked.unwrap().contains("uncommitted"));
    refused(&shown, "uncommitted");
    sh(&mac.repo, &["commit", "-q", "-am", "Two"]);
    refused(&shown, "changed since the card");

    // The recipe changed: accepted no longer.
    std::fs::write(
        mac.repo.join(CONFIG_PATH),
        recipe(Path::new("/dev/null"), &[]),
    )
    .unwrap();
    sh(&mac.repo, &["commit", "-q", "-am", "Recipe"]);
    assert!(mac.card().needs_accept);
    let error = mac
        .d
        .accept_ship(PHONE, &shown.repo, &shown.sha256)
        .unwrap_err();
    assert!(error.to_string().contains("changed again"), "{error}");
    refused(&mac.card(), "Accept");
    assert!(mac.log().is_empty());
}

#[test]
fn a_conflict_ends_before_anything_runs() {
    let mac = Mac::new(&[]);
    let a = branch(&mac.repo, "a", "app.txt", "a\n");
    let b = branch(&mac.repo, "b", "app.txt", "b\n");
    mac.item("a", Some(&a));
    mac.item("b", Some(&b));
    let before = sh(&mac.repo, &["rev-parse", "main"]);
    mac.start(&mac.accept()).unwrap();
    let run = mac.done();
    assert_eq!(run.outcome, ShipOutcome::Failed);
    let message = run.message.unwrap();
    assert!(
        message.contains("“Item b” conflicts") && message.contains("app.txt"),
        "{message}"
    );
    assert!(mac.log().is_empty());
    assert_eq!(sh(&mac.repo, &["rev-parse", "main"]), before);
    assert_eq!(mac.stage("a"), WorkStage::Ready);
    mac.assert_tidy();
}

#[test]
fn it_waits_its_turn_and_can_be_taken_out_of_the_queue() {
    let mac = Mac::new(&[("health", "exit 1")]);
    let a = branch(&mac.repo, "a", "a.txt", "a\n");
    mac.item("a", Some(&a));
    let card = mac.accept();
    let pause = |paused| {
        mac.d
            .workload
            .apply(WorkloadAction::Pause { paused })
            .unwrap()
    };
    pause(true);
    let id = mac.start(&card).unwrap();
    assert_eq!(mac.card().run.unwrap().outcome, ShipOutcome::Queued);
    let again = mac.start(&card).unwrap_err().to_string();
    assert!(again.contains("already under way"), "{again}");
    let queued = &mac.d.workload.snapshot().items[0];
    assert_eq!(queued.label, "Ship harbor (1 change)");
    let id = format!("ship-{id}");
    mac.d.workload.apply(WorkloadAction::Cancel { id }).unwrap();
    assert_eq!(mac.done().outcome, ShipOutcome::Canceled);
    assert!(mac.log().is_empty());

    // The next one runs, and is undone.
    mac.start(&mac.card()).unwrap();
    pause(false);
    assert_eq!(mac.done().outcome, ShipOutcome::Undone);
    assert_eq!(mac.log(), ["checks", "backup", "install", "undo"]);
    assert_eq!(mac.stage("a"), WorkStage::Ready);
    mac.assert_tidy();
}

#[test]
fn a_ship_that_was_only_queued_ends_when_styrd_restarts() {
    let mac = Mac::new(&[]);
    let a = branch(&mac.repo, "a", "a.txt", "a\n");
    mac.item("a", Some(&a));
    let card = mac.accept();
    mac.d
        .workload
        .apply(WorkloadAction::Pause { paused: true })
        .unwrap();
    mac.start(&card).unwrap();
    mac.d.workload.stop();
    mac.d.resume_ships();
    let run = mac.done();
    assert_eq!(run.outcome, ShipOutcome::Canceled);
    assert!(run.message.unwrap().contains("restarted"));
    assert!(mac.log().is_empty());
}

/// Work can be withdrawn, or the phone lose its say, while a build holds the queue.
#[test]
fn a_queued_ship_ends_when_its_work_is_no_longer_ready() {
    use crate::policy::{Mode, Role};
    let withdrawn = |mac: &Mac, _: &str| {
        let mut item = mac.d.lock().store.work_item("a").unwrap().unwrap();
        item.stage = WorkStage::Fixing;
        mac.d.lock().store.save_work_item(&item).unwrap();
    };
    let moved = |mac: &Mac, other: &str| mac.item("a", Some(other));
    let demoted = |mac: &Mac, _: &str| {
        let mut g = mac.d.lock();
        g.store.add_person("ada", "Ada", Role::Approver, 1).unwrap();
        g.store.link_device_to_person(PHONE, Some("ada")).unwrap();
        g.store.set_team_mode(Mode::Team).unwrap();
    };
    for (change, says) in [
        (&withdrawn as &dyn Fn(&Mac, &str), "no longer ready"),
        (&moved, "no longer ready"),
        (&demoted, "no longer do so"),
    ] {
        let mac = Mac::new(&[]);
        let a = branch(&mac.repo, "a", "a.txt", "a\n");
        let b = branch(&mac.repo, "b", "b.txt", "b\n");
        mac.item("a", Some(&a));
        let card = mac.accept();
        let pause = |paused| {
            mac.d
                .workload
                .apply(WorkloadAction::Pause { paused })
                .unwrap()
        };
        pause(true);
        mac.start(&card).unwrap();
        change(&mac, &b);
        pause(false);
        let run = mac.done();
        assert_eq!(run.outcome, ShipOutcome::Failed, "{run:?}");
        assert!(run.message.as_ref().unwrap().contains(says), "{run:?}");
        assert!(mac.log().is_empty());
        mac.assert_tidy();
    }
}

#[test]
fn a_project_without_checks_cannot_ship() {
    let mac = Mac::new(&[]);
    let a = branch(&mac.repo, "a", "a.txt", "a\n");
    mac.item("a", Some(&a));
    let text = std::fs::read_to_string(mac.repo.join(CONFIG_PATH)).unwrap();
    let from_backup = &text[text.find("[backup]").unwrap()..];
    std::fs::write(mac.repo.join(CONFIG_PATH), from_backup).unwrap();
    sh(&mac.repo, &["commit", "-qam", "No checks step"]);
    let checks = mac.repo.join(styr_core::checks::CONFIG_PATH);
    for off in [
        None,
        Some("enabled = false\n[[check]]\nrun = 'true'\n"),
        Some(""),
    ] {
        if let Some(off) = off {
            std::fs::write(&checks, off).unwrap();
        }
        let card = mac.accept();
        let blocked = card.blocked.clone().unwrap_or_default();
        assert!(blocked.contains("no checks to run"), "{off:?}: {blocked}");
        assert!(mac.start(&card).is_err());
    }
    std::fs::write(&checks, "[[check]]\nrun = 'true'\n").unwrap();
    mac.start(&mac.card()).unwrap();
    assert_eq!(mac.done().outcome, ShipOutcome::Installed);
}

/// After a failed undo everything it left stays, and nothing ships over it, until
/// the owner says that it's put right.
#[test]
fn a_failed_undo_keeps_what_it_left_until_the_owner_says_so() {
    let undo = "echo precious > recovery.txt; exit 1";
    let mac = Mac::new(&[("install", "exit 1"), ("undo", undo)]);
    let a = branch(&mac.repo, "a", "a.txt", "a\n");
    mac.item("a", Some(&a));
    mac.start(&mac.accept()).unwrap();
    let run = mac.done();
    assert_eq!(run.outcome, ShipOutcome::UndoFailed);
    let tree = PathBuf::from(run.kept.clone().unwrap());
    let left = || std::fs::read_to_string(tree.join("recovery.txt"));
    assert_eq!(left().unwrap(), "precious\n");
    assert_ne!(sh(&mac.repo, &["branch", "--list", "styrman/ship-*"]), "");

    let card = mac.card();
    assert!(card.blocked.as_ref().unwrap().contains("last undo failed"));
    assert!(mac.start(&card).is_err());
    assert!(mac.d.clear_ship(PHONE, &card.repo, "another").is_err());
    assert!(mac.d.clear_ship("stranger", &card.repo, &run.id).is_err());
    assert_eq!(left().unwrap(), "precious\n");

    mac.d.clear_ship(PHONE, &card.repo, &run.id).unwrap();
    mac.assert_tidy();
    let card = mac.card();
    assert_eq!((card.blocked, card.run.unwrap().kept), (None, None));
    // Its backup is kept all the same.
    let files = mac.d.ship_dir().unwrap().join(&run.id).join("files/saved");
    assert!(files.exists());
}

/// Only owners' phones get cards, or may act on one.
#[test]
fn approvers_and_members_cannot_ship() {
    use crate::policy::{Mode, Role};
    let mac = Mac::new(&[]);
    let a = branch(&mac.repo, "a", "a.txt", "a\n");
    mac.item("a", Some(&a));
    let card = mac.accept();
    {
        let mut g = mac.d.lock();
        g.store.add_person("ada", "Ada", Role::Approver, 1).unwrap();
        g.store.link_device_to_person(PHONE, Some("ada")).unwrap();
        g.store.set_team_mode(Mode::Team).unwrap();
    }
    assert_eq!(mac.d.ship_cards(PHONE), None);
    assert!(mac.d.accept_ship(PHONE, &card.repo, &card.sha256).is_err());
    assert!(
        mac.start(&card)
            .unwrap_err()
            .to_string()
            .contains("only an owner")
    );
}

#[test]
fn a_step_is_named_after_its_command() {
    let PlanStep { commands, .. } = plan_step(&config::Commands {
        run: vec!["cargo test\nmore".into()],
        timeout_secs: 1,
    });
    assert_eq!(commands[0].name, "cargo test");
}
