use super::*;
use crate::store::Store;
use serde_json::json;
use styr_core::event::{EventKind, EventSource, OptionKind, PermissionOutcome};
use styr_core::ids::NativeSessionRef;
use styr_core::ipc::SessionUpdate;

fn git(dir: &Path, args: &[&str]) {
    let out = std::process::Command::new("git")
        .arg("-C")
        .arg(dir)
        .args([
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t",
            "-c",
            "commit.gpgsign=false",
        ])
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// A repository and a helper's worktree of it, inside `.git` as Styrman makes them.
fn repo(dir: &Path) -> PathBuf {
    let main = dir.join("repo");
    std::fs::create_dir_all(main.join("src")).unwrap();
    git(&main, &["init", "-q", "-b", "main"]);
    std::fs::write(main.join("src/a.rs"), "a\n").unwrap();
    git(&main, &["add", "."]);
    git(&main, &["commit", "-q", "-m", "first"]);
    let tree = main.join(".git/styrman-worktrees/helper");
    git(
        &main,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "styrman/helper",
            tree.to_str().unwrap(),
        ],
    );
    tree.canonicalize().unwrap()
}

fn tool(kind: ToolKind, name: &str, input: serde_json::Value) -> ToolInfo {
    ToolInfo {
        name: name.into(),
        kind,
        title: name.into(),
        input,
        locations: vec![],
    }
}

fn bash(command: &str) -> ToolInfo {
    tool(ToolKind::Execute, "Bash", json!({ "command": command }))
}

fn edit(path: impl AsRef<Path>) -> ToolInfo {
    tool(
        ToolKind::Edit,
        "Edit",
        json!({ "file_path": path.as_ref() }),
    )
}

fn options() -> Vec<PermissionOption> {
    [
        ("allow", OptionKind::AllowOnce),
        ("deny", OptionKind::RejectOnce),
    ]
    .map(|(id, kind)| PermissionOption {
        id: id.into(),
        kind,
        label: id.into(),
    })
    .to_vec()
}

fn checks() -> Vec<String> {
    vec!["cargo test".into(), "scripts/check".into()]
}

fn help(agent: AgentKind) -> Option<String> {
    match agent {
        AgentKind::Claude => Some(
            "2.1.341 (Claude Code)\n --permission-mode <mode> (choices: \"manual\", \"plan\")\n --plugin-dir --restricted --settings --strict-mcp-config --tools\n".into(),
        ),
        AgentKind::Codex => Some(
            "codex-cli 0.173.0\n --sandbox workspace-write --ask-for-approval on-request\n".into(),
        ),
        _ => None,
    }
}

fn open(dir: &Path) -> Arc<Daemon> {
    let store = Store::open(&dir.join("styrd.sqlite")).unwrap();
    Daemon::open(store, crate::default_adapters()).unwrap()
}

struct Fixture {
    d: Arc<Daemon>,
    lead: SessionId,
    tree: PathBuf,
    _dir: tempfile::TempDir,
}

impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let d = open(dir.path());
        *d.data_dir.lock().unwrap() = Some(dir.path().join("data"));
        d.explore.use_agent_help(Arc::new(help));
        let lead = d
            .set_sharing(&NativeSessionRef::new(AgentKind::Claude, "lead"), true)
            .unwrap();
        d.brief_from_start(&lead, "Ship it", std::slice::from_ref(&lead))
            .unwrap();
        let tree = repo(dir.path());
        Self {
            d,
            lead,
            tree,
            _dir: dir,
        }
    }

    fn grant(&self) -> GoalPermit {
        let permit = self.d.propose_goal_permit(&self.lead, &checks()).unwrap();
        self.answer(&permit.id, true).unwrap();
        self.permit()
    }

    fn answer(&self, id: &str, allow: bool) -> Result<()> {
        self.d
            .answer_goal_permit(&self.lead, id, allow, "phone".into())
    }

    fn permit(&self) -> GoalPermit {
        let lead = self.d.lock().store.current_goal_lead(&self.lead).unwrap();
        self.d.lock().store.goal_permit(&lead).unwrap().unwrap()
    }

    /// A helper opened through the real path; only the terminal is fake.
    fn helper(&self, launch: &str) -> (SessionId, String) {
        let start = self
            .d
            .permit_start(&self.lead, AgentKind::Claude)
            .unwrap()
            .expect("a granted permit")
            .expect("Claude can be restricted");
        let native = super::super::placeholder_native(AgentKind::Claude, launch);
        let update = SessionUpdate {
            cwd: Some(self.tree.clone()),
            launch_id: Some(launch.into()),
            ..SessionUpdate::for_native(native.clone())
        };
        self.d.ingest(&update, EventSource::Daemon, vec![]).unwrap();
        let helper = self.d.set_sharing(&native, true).unwrap();
        self.d.terminals.link(&helper, launch);
        let opened = std::cell::RefCell::new(String::new());
        self.d
            .open_permitted(
                &start,
                "title",
                &self.tree,
                "claude",
                launch,
                None,
                |_, _, command, _, _| {
                    *opened.borrow_mut() = command.into();
                    Ok("fake terminal")
                },
            )
            .unwrap();
        (helper, opened.into_inner())
    }

    fn ask(&self, session: &SessionId, tool: &ToolInfo) -> Option<AutomaticDecision> {
        self.ask_in(Some(&self.tree), session, tool)
    }

    fn ask_in(
        &self,
        cwd: Option<&Path>,
        session: &SessionId,
        tool: &ToolInfo,
    ) -> Option<AutomaticDecision> {
        self.d
            .auto_decide_permission(&self.d.lock().store, session, true, cwd, tool, &options())
            .unwrap()
    }

    fn event(&self, session: &SessionId, kind: EventKind) {
        let s = self.d.summary(session).unwrap().unwrap();
        self.d
            .ingest(
                &SessionUpdate::for_native(NativeSessionRef::new(s.agent, s.native_id)),
                EventSource::Hook,
                vec![kind],
            )
            .unwrap();
    }
}

#[test]
fn it_covers_exactly_the_edits_commits_and_checks_on_the_card() {
    let dir = tempfile::tempdir().unwrap();
    let tree = repo(dir.path());
    std::os::unix::fs::symlink(dir.path(), tree.join("out")).unwrap();
    let covers = |t: &ToolInfo| super::covers(&checks(), &tree, &tree, t);
    let mut wrong = vec![];
    for yes in [
        edit(tree.join("src/a.rs")),
        edit("src/new.rs"),
        edit(".gitignore"),
        tool(ToolKind::Edit, "Write", json!({"file_path": "src/b.rs"})),
        bash("git add src"),
        bash("git add -A"),
        bash("git commit -m 'Fix the push button; done'"),
        bash("git commit -qam 'Fix (a) & b' -- src/a.rs"),
        bash("git commit -m \"Fix a\""),
        bash("cargo test"),
        bash(" cargo  test "),
        bash("scripts/check"),
    ] {
        if !covers(&yes) {
            wrong.push(format!("asked: {}", yes.input));
        }
    }
    let with = |mut t: ToolInfo, key: &str, value: serde_json::Value| {
        t.input[key] = value;
        t
    };
    let a = tree.join("src/a.rs");
    for no in [
        // Not on the card: deleting, moving, reading, showing.
        tool(ToolKind::Delete, "Delete", json!({"file_path": a})),
        tool(ToolKind::Move, "Move", json!({"file_path": a})),
        tool(ToolKind::Edit, "Rename", json!({"file_path": a})),
        tool(ToolKind::Read, "Read", json!({"file_path": a})),
        tool(
            ToolKind::Edit,
            "apply_patch",
            json!({"command": "*** Begin Patch\n*** Delete File: src/a.rs\n*** End Patch"}),
        ),
        bash("git status"),
        bash("styr show a.png"),
        // A check is the whole command, not how it starts.
        bash("cargo test -q"),
        bash("cargo test -p other --test it"),
        bash("cargo test --manifest-path other/Cargo.toml"),
        bash("cargo testing"),
        bash("scripts/check app"),
        bash("nice -n 10 cargo test"),
        bash("CARGO_TARGET_DIR=/x cargo test"),
        bash("cargo test && git push"),
        bash("cargo test\ncargo install x"),
        bash("cargo test > ../x"),
        // Only a new commit of files in the worktree.
        bash("git push"),
        bash("git merge main"),
        bash("git checkout main"),
        bash("git commit"),
        bash("git commit --amend -m x"),
        bash("git commit --no-verify -m x"),
        bash("git commit -nm x"),
        bash("git commit -m x --author 'a <b>'"),
        bash("git commit -m \"$(touch x)\""),
        bash("git commit -m x && ls"),
        bash("git commit -m x\nls"),
        bash("git -C ../repo commit -m x"),
        bash("./git commit -m x"),
        bash("GIT_DIR=../x git commit -m x"),
        bash("git add -f target"),
        bash("git add . ; ls"),
        bash("git add ../../../src/a.rs"),
        bash("git add"),
        bash("rm -rf target"),
        // Outside the worktree, however it's written.
        edit(dir.path().join("repo/src/a.rs")),
        edit("../../../src/a.rs"),
        edit(tree.join("out/x")),
        edit("~/.zshrc"),
        // What sets up git, agents or Styrman.
        edit(tree.join(".git")),
        edit(tree.join(".claude/settings.json")),
        edit(".Claude/settings.json"),
        edit(".codex/config.toml"),
        edit("sub/.styrman/jobs.toml"),
        // Out of the sandbox, or somewhere else than the hook says.
        with(bash("cargo test"), "dangerouslyDisableSandbox", json!(true)),
        with(bash("cargo test"), "workdir", json!("src")),
        tool(ToolKind::Other, "mcp__mail__send", json!({})),
        tool(ToolKind::Fetch, "WebFetch", json!({"url": "https://x.y"})),
    ] {
        if covers(&no) {
            wrong.push(format!("allowed: {} {}", no.name, no.input));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
    // A check with arguments is that command, and never a tool's name.
    let named = |check: &str, t: &ToolInfo| super::covers(&[check.into()], &tree, &tree, t);
    assert!(named("scripts/check app", &bash("scripts/check app")));
    assert!(!named("scripts/check app", &bash("scripts/check")));
    let fetch = tool(ToolKind::Fetch, "WebFetch", json!({"url": "https://x.y"}));
    assert!(!named("WebFetch", &fetch));
}

#[test]
fn it_judges_a_request_where_the_hook_says_it_runs() {
    let dir = tempfile::tempdir().unwrap();
    let tree = repo(dir.path());
    let main = dir.path().join("repo");
    let covers = |cwd: &Path, t: &ToolInfo| super::covers(&checks(), &tree, cwd, t);
    let commit = bash("git commit -m x");
    // Another checkout, a folder that isn't there, and a link out of the worktree.
    std::os::unix::fs::symlink(&main, tree.join("out")).unwrap();
    for cwd in [
        main.clone(),
        main.join("src"),
        tree.join("gone"),
        tree.join("out"),
        PathBuf::from("src"),
    ] {
        for t in [
            &edit("src/a.rs"),
            &edit(tree.join("src/a.rs")),
            &commit,
            &bash("cargo test"),
        ] {
            assert!(!covers(&cwd, t), "{} {}", cwd.display(), t.input);
        }
    }
    // A subfolder: relative files are that folder's, and a check would run something else.
    let src = tree.join("src");
    assert!(covers(&src, &edit("a.rs")));
    assert!(covers(&src, &commit));
    assert!(!covers(&src, &bash("cargo test")));
    std::fs::create_dir(tree.join(".claude")).unwrap();
    assert!(!covers(&tree.join(".claude"), &edit("settings.json")));
    // Another checkout inside the worktree is not the helper's.
    let nested = tree.join("nested");
    std::fs::create_dir_all(nested.join("deep")).unwrap();
    assert!(covers(&nested.join("deep"), &commit));
    git(&nested, &["init", "-q"]);
    assert!(!covers(&nested.join("deep"), &commit));
}

#[test]
fn a_permit_names_plain_checks_only() {
    assert_eq!(
        permit_checks(&[" cargo  test ".into(), "cargo test".into()]).unwrap(),
        ["cargo test"]
    );
    assert!(permit_checks(&[]).unwrap().is_empty());
    for bad in [
        "",
        "git push",
        "cargo",
        "bash -c x",
        "python -c x",
        "cargo test; ls",
        "cargo test\nls",
        "../x",
        "rm",
        "scripts/",
        "cargo test $X",
    ] {
        assert!(permit_checks(&[bad.into()]).is_err(), "{bad:?}");
    }
    let many: Vec<String> = (0..9).map(|n| format!("cargo test t{n}")).collect();
    assert!(permit_checks(&many).is_err());
}

#[tokio::test]
async fn once_granted_a_helpers_routine_requests_are_answered_and_logged() {
    let f = Fixture::new();
    let asked = f.d.propose_goal_permit(&f.lead, &checks()).unwrap();
    assert_eq!(asked.state, GoalPermitState::Proposed);
    // Asking again is the same proposal; nobody is put under it before the owner's yes.
    assert_eq!(
        f.d.propose_goal_permit(&f.lead, &checks()).unwrap().id,
        asked.id
    );
    assert!(
        f.d.permit_start(&f.lead, AgentKind::Claude)
            .unwrap()
            .is_none()
    );
    assert!(f.answer("another", true).is_err());
    f.answer(&asked.id, true).unwrap();
    assert_eq!(f.permit().state, GoalPermitState::Granted);

    let (helper, command) = f.helper("launch-1");
    // Started restricted like a night's agent, but able to ask to leave its sandbox.
    assert!(
        command.contains("claude '--restricted'"),
        "started unrestricted: {command}"
    );
    assert!(command.contains(r#""allowUnsandboxedCommands":true"#));
    assert!(command.contains(r#""autoAllowBashIfSandboxed":false"#));
    assert!(!command.contains("GIT_OBJECT_DIRECTORY"), "{command}");

    let allowed = f.ask(&helper, &bash("cargo test")).expect("answered");
    assert_eq!(
        allowed.outcome,
        PermissionOutcome::Selected {
            option: "allow".into(),
            kind: OptionKind::AllowOnce
        }
    );
    assert_eq!(allowed.decided_by.kind, PermissionDecisionKind::GoalPermit);
    assert_eq!(allowed.notice, "Goal permit: allowed `cargo test`");
    assert!(f.ask(&helper, &edit("src/a.rs")).is_some());
    // Outside it: not refused, asked.
    assert!(f.ask(&helper, &bash("git push")).is_none());
    // The lead, and any session that isn't a helper under it, ask as before.
    assert!(f.ask(&f.lead, &bash("cargo test")).is_none());

    let permit = f.permit();
    assert_eq!(permit.answered, 2);
    assert_eq!(permit.recent[1].action, "cargo test");
    assert_eq!(permit.recent[1].session, helper);
    let audit = f.d.lock().store.audit_entries(0, 50, None).unwrap();
    assert!(
        audit
            .iter()
            .any(|e| e.detail.contains("allowed `cargo test`")),
        "{audit:?}"
    );

    // Revoked: the very next request asks, and it can't be granted again.
    f.answer(&permit.id, false).unwrap();
    assert_eq!(f.permit().state, GoalPermitState::Revoked);
    assert!(f.ask(&helper, &bash("cargo test")).is_none());
    assert!(f.answer(&permit.id, true).is_err());
    assert!(f.d.propose_goal_permit(&f.lead, &checks()).is_err());
}

#[tokio::test]
async fn it_ends_with_the_goal() {
    let test = bash("cargo test");
    // The lead says the goal is done.
    let f = Fixture::new();
    f.grant();
    let (helper, _) = f.helper("launch-1");
    assert!(f.ask(&helper, &test).is_some());
    f.d.end_goal_permit(&f.lead).unwrap();
    assert_eq!(f.permit().state, GoalPermitState::Ended);
    assert!(f.ask(&helper, &test).is_none());

    // The goal changes: the next one needs a permit of its own.
    let f = Fixture::new();
    let old = f.grant();
    let (helper, _) = f.helper("launch-1");
    f.d.lock().store.set_brief(&f.lead, "Another", 9).unwrap();
    assert_eq!(f.permit().state, GoalPermitState::Ended);
    assert!(f.ask(&helper, &test).is_none());
    assert!(f.answer(&old.id, true).is_err());
    assert_ne!(f.grant().id, old.id);
    // A helper of the old permit isn't under the new one.
    assert!(f.ask(&helper, &test).is_none());
}

#[tokio::test]
async fn an_ended_leads_permit_never_comes_back() {
    use styr_core::event::StartKind;
    let started = |start| EventKind::SessionStarted {
        agent: AgentKind::Claude,
        native: NativeSessionRef::new(AgentKind::Claude, "lead"),
        cwd: None,
        workspace_roots: vec![],
        model: None,
        title: None,
        start,
    };
    let launch = |f: &Fixture, launch: &str| {
        let update = SessionUpdate {
            launch_id: Some(launch.into()),
            ..SessionUpdate::for_native(NativeSessionRef::new(AgentKind::Claude, "lead"))
        };
        f.d.ingest(&update, EventSource::Hook, vec![]).unwrap();
    };
    let share = |f: &Fixture, on| {
        f.d.set_sharing(&NativeSessionRef::new(AgentKind::Claude, "lead"), on)
            .unwrap();
    };
    type Way<'a> = (&'a str, Box<dyn Fn(&Fixture) + 'a>);
    let ways: Vec<Way> = vec![
        (
            "ended, then resumed",
            Box::new(|f| {
                f.event(&f.lead, EventKind::SessionEnded { reason: None });
                f.event(&f.lead, started(StartKind::Resume));
            }),
        ),
        (
            "ended, then started again",
            Box::new(|f| {
                f.event(&f.lead, EventKind::SessionEnded { reason: None });
                f.event(&f.lead, started(StartKind::New));
            }),
        ),
        (
            "resumed after a crash, with no end recorded",
            Box::new(|f| f.event(&f.lead, started(StartKind::Resume))),
        ),
        (
            "back in another terminal",
            Box::new(|f| launch(f, "lead-launch-2")),
        ),
        (
            "unshared, then shared again",
            Box::new(|f| {
                share(f, false);
                share(f, true);
            }),
        ),
    ];
    for (way, happens) in ways {
        for granted in [true, false] {
            let mut f = Fixture::new();
            launch(&f, "lead-launch");
            let permit = f.d.propose_goal_permit(&f.lead, &checks()).unwrap();
            let mut helper = None;
            if granted {
                f.answer(&permit.id, true).unwrap();
                helper = Some(f.helper("launch-1").0);
                // Compacting is the same lead going on.
                f.event(&f.lead, started(StartKind::Compact));
                let helper = helper.as_ref().unwrap();
                assert!(f.ask(helper, &bash("cargo test")).is_some(), "{way}");
            }
            happens(&f);
            for restarted in [false, true] {
                if restarted {
                    f.d = open(f._dir.path());
                }
                assert_eq!(f.permit().state, GoalPermitState::Ended, "{way}");
                assert!(f.answer(&permit.id, true).is_err(), "{way}");
                assert!(
                    f.d.permit_start(&f.lead, AgentKind::Claude)
                        .unwrap()
                        .is_none(),
                    "{way}"
                );
                if let Some(helper) = &helper {
                    assert!(f.ask(helper, &bash("cargo test")).is_none(), "{way}");
                }
            }
            // Not even by writing its state again; the lead has to ask anew.
            f.d.lock()
                .store
                .set_goal_permit_state(&permit.id, GoalPermitState::Granted, 9)
                .unwrap();
            assert_eq!(f.permit().state, GoalPermitState::Ended, "{way}");
            assert_ne!(f.grant().id, permit.id, "{way}");
        }
    }
}

#[tokio::test]
async fn the_hooks_own_folder_decides() {
    let f = Fixture::new();
    f.grant();
    let (helper, _) = f.helper("launch-1");
    let native = f.d.summary(&helper).unwrap().unwrap().native_id;
    let hook = |cwd: Option<&Path>| {
        let mut payload = json!({
            "session_id": native,
            "tool_name": "Edit",
            "tool_input": {"file_path": "src/a.rs", "old_string": "a", "new_string": "b"},
        });
        if let Some(cwd) = cwd {
            payload["cwd"] = json!(cwd);
        }
        let hook = styr_core::adapter::RawHook {
            agent: AgentKind::Claude,
            event: "PermissionRequest".into(),
            payload,
            launched_by_styr: true,
            launch_id: Some("launch-1".into()),
            agent_pid: None,
            agent_version: None,
            hook_timeout_secs: None,
        };
        // A request that asks waits for the phone.
        tokio::time::timeout(Duration::from_secs(3), f.d.handle_hook(hook))
    };
    let reply = hook(Some(&f.tree)).await.expect("answered at once");
    let reply = reply.stdout.unwrap();
    assert_eq!(reply["hookSpecificOutput"]["decision"]["behavior"], "allow");
    assert_eq!(f.permit().answered, 1);
    let main = f._dir.path().join("repo");
    assert!(hook(Some(&main)).await.is_err(), "answered for {main:?}");
    assert!(hook(None).await.is_err(), "answered without a folder");
    assert_eq!(f.permit().answered, 1);
}

#[tokio::test]
async fn a_fresh_lead_takes_the_permit_along() {
    let f = Fixture::new();
    let permit = f.grant();
    let (helper, _) = f.helper("launch-1");
    let fresh =
        f.d.set_sharing(&NativeSessionRef::new(AgentKind::Claude, "fresh"), true)
            .unwrap();
    f.d.set_fresh_successor(&f.lead, &fresh).unwrap();
    f.event(&f.lead, EventKind::SessionEnded { reason: None });
    assert_eq!(f.permit().id, permit.id);
    assert_eq!(f.permit().state, GoalPermitState::Granted);
    assert!(f.ask(&helper, &bash("cargo test")).is_some());
    assert!(f.d.lock().store.goal_permit(&f.lead).unwrap().is_none());
    // The phone may still answer by the old lead's id.
    f.answer(&permit.id, false).unwrap();
    assert!(f.ask(&helper, &bash("cargo test")).is_none());
}

#[tokio::test]
async fn a_helper_that_comes_back_without_its_limits_asks() {
    let f = Fixture::new();
    f.grant();
    let test = bash("cargo test");
    // Resumed in another terminal.
    let (helper, _) = f.helper("launch-1");
    let s = f.d.summary(&helper).unwrap().unwrap();
    f.d.ingest(
        &SessionUpdate {
            launch_id: Some("launch-2".into()),
            ..SessionUpdate::for_native(NativeSessionRef::new(s.agent, s.native_id))
        },
        EventSource::Hook,
        vec![],
    )
    .unwrap();
    assert!(f.ask(&helper, &test).is_none());
    // Ended, whatever happens next.
    let (helper, _) = f.helper("launch-3");
    assert!(f.ask(&helper, &test).is_some());
    f.event(&helper, EventKind::SessionEnded { reason: None });
    assert!(f.ask(&helper, &test).is_none());
}

#[tokio::test]
async fn agy_helpers_say_why_they_work_outside_a_permit() {
    let f = Fixture::new();
    f.grant();
    let why = f.d.permit_start(&f.lead, AgentKind::Antigravity).unwrap().unwrap();
    assert!(why.err().unwrap().contains("agy can't be limited"));
}

#[tokio::test]
async fn a_codex_helper_starts_in_its_sandbox_with_its_git_and_build_folders() {
    let f = Fixture::new();
    let permit = f.grant();
    let start = f
        .d
        .permit_start(&f.lead, AgentKind::Codex)
        .unwrap()
        .expect("a granted permit")
        .expect("Codex can be restricted");
    assert!(start.is_codex());
    assert!(start.codex_notice().unwrap().contains("no network"));
    let native = super::super::placeholder_native(AgentKind::Codex, "launch-9");
    let update = SessionUpdate {
        cwd: Some(f.tree.clone()),
        launch_id: Some("launch-9".into()),
        ..SessionUpdate::for_native(native.clone())
    };
    f.d.ingest(&update, EventSource::Daemon, vec![]).unwrap();
    let codex = f.d.set_sharing(&native, true).unwrap();
    f.d.terminals.link(&codex, "launch-9");
    let opened = std::cell::RefCell::new(String::new());
    f.d.open_permitted(
        &start,
        "title",
        &f.tree,
        "CARGO_TARGET_DIR='/b/target' STYRMAN_SCRATCH_DIR='/b/scratch' codex",
        "launch-9",
        None,
        |_, _, command, _, _| {
            *opened.borrow_mut() = command.into();
            Ok("fake terminal")
        },
    )
    .unwrap();
    let command = opened.into_inner();
    assert!(command.contains("codex '--sandbox' 'workspace-write'"), "{command}");
    assert!(command.contains("'--ask-for-approval' 'on-request'"), "{command}");
    assert!(command.contains("network_access=false"), "{command}");
    assert!(command.contains("CARGO_NET_OFFLINE='true'"), "{command}");
    // Its git folder, own object store, branch files and build folders are writable.
    let store = f.d.permit_store(&f.tree).unwrap();
    let git = AttemptGit::of(&f.tree, &store).unwrap();
    let roots = command
        .split("writable_roots=")
        .nth(1)
        .and_then(|r| r.split(']').next())
        .unwrap()
        .to_owned();
    let q = |p: &Path| format!("\"{}\"", p.display());
    for root in git.codex_roots() {
        assert!(roots.contains(&q(&root)), "{root:?} in {roots}");
    }
    assert!(command.contains("GIT_OBJECT_DIRECTORY"), "{command}");
    // Never the repository's own objects, nor the folders other branches share.
    assert!(!roots.contains(&q(&git.common.join("objects"))), "{roots}");
    for dir in ["refs/heads", "logs/refs/heads", "refs/heads/styrman", "logs/refs/heads/styrman"] {
        assert!(!roots.contains(&q(&git.common.join(dir))), "{dir} in {roots}");
    }
    assert!(roots.contains("styrman/helper"), "{roots}");
    // Its store is in the repository's alternates until it's imported.
    let alt = std::fs::read_to_string(git.common.join("objects/info/alternates")).unwrap();
    assert!(alt.lines().any(|l| l == store.to_string_lossy()), "{alt}");
    // A commit of its own lands in its store; the import adds it to the repository.
    std::fs::write(f.tree.join("src/b.rs"), "b\n").unwrap();
    let run = |args: &[&str]| {
        let mut c = std::process::Command::new("git");
        c.current_dir(&f.tree).args(args).envs(git.env());
        assert!(c.output().unwrap().status.success(), "{args:?}");
    };
    run(&["add", "."]);
    run(&["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-q", "-m", "second"]);
    let tip = String::from_utf8(
        std::process::Command::new("git")
            .current_dir(&f.tree)
            .args(["rev-parse", "HEAD"])
            .output()
            .unwrap()
            .stdout,
    )
    .unwrap()
    .trim()
    .to_owned();
    let dir = &tip[..2];
    assert!(store.join(dir).exists());
    assert!(!git.common.join("objects").join(dir).join(&tip[2..]).exists());
    f.d.import_permit_store(&f.tree, &f.tree, "styrman/helper").unwrap();
    assert!(git.common.join("objects").join(dir).join(&tip[2..]).exists());
    assert!(!store.exists());
    assert!(command.contains("/b/target"), "{command}");
    assert!(command.contains("/b/scratch"), "{command}");
    assert!(!command.contains("--restricted"), "{command}");
    assert!(!command.contains("--plugin-dir"), "{command}");
    // The permit answers nothing for it: its menu asks, and it isn't a listed helper.
    assert!(f.d.lock().store.helper_permit(&codex).unwrap().is_none());
    assert!(f.ask(&codex, &bash("cargo test")).is_none());
    let _ = permit;
}

#[tokio::test]
async fn a_codex_without_the_sandbox_flags_starts_as_before() {
    let dir = tempfile::tempdir().unwrap();
    let d = open(dir.path());
    *d.data_dir.lock().unwrap() = Some(dir.path().join("data"));
    d.explore.use_agent_help(Arc::new(|agent| match agent {
        AgentKind::Codex => Some("codex-cli 0.1.0\n --model\n".into()),
        other => help(other),
    }));
    let lead = d
        .set_sharing(&NativeSessionRef::new(AgentKind::Claude, "lead"), true)
        .unwrap();
    d.brief_from_start(&lead, "Ship it", std::slice::from_ref(&lead))
        .unwrap();
    let permit = d.propose_goal_permit(&lead, &checks()).unwrap();
    d.answer_goal_permit(&lead, &permit.id, true, "phone".into())
        .unwrap();
    let why = d.permit_start(&lead, AgentKind::Codex).unwrap().unwrap();
    assert!(why.err().unwrap().contains("no --sandbox workspace-write"));
}

#[test]
fn a_launch_names_its_build_folders() {
    let c = "CARGO_TARGET_DIR='/b/it'\\''s/target' STYRMAN_SCRATCH_DIR=/b/scratch codex";
    assert_eq!(shell_assignment(c, "CARGO_TARGET_DIR").unwrap(), "/b/it's/target");
    assert_eq!(shell_assignment(c, "STYRMAN_SCRATCH_DIR").unwrap(), "/b/scratch");
    assert!(shell_assignment(c, "TARGET_DIR").is_none());
    assert!(shell_assignment("codex", "CARGO_TARGET_DIR").is_none());
    // A value that holds ` NAME=` is no assignment of that name.
    let c = "CARGO_TARGET_DIR='/b/x STYRMAN_SCRATCH_DIR=/y/target' STYRMAN_SCRATCH_DIR='/b/s' codex";
    assert_eq!(shell_assignment(c, "STYRMAN_SCRATCH_DIR").unwrap(), "/b/s");
    assert_eq!(
        shell_assignment(c, "CARGO_TARGET_DIR").unwrap(),
        "/b/x STYRMAN_SCRATCH_DIR=/y/target"
    );
    // Only the assignments before the command count.
    assert!(shell_assignment("codex CARGO_TARGET_DIR=/x", "CARGO_TARGET_DIR").is_none());
}

#[tokio::test]
async fn a_permit_revoked_before_the_terminal_opens_starts_the_helper_as_limited() {
    let f = Fixture::new();
    let permit = f.grant();
    let start = f
        .d
        .permit_start(&f.lead, AgentKind::Codex)
        .unwrap()
        .unwrap()
        .unwrap();
    f.answer(&permit.id, false).unwrap();
    let opened = std::cell::RefCell::new(String::new());
    f.d.open_permitted(&start, "t", &f.tree, "codex", "launch-5", None, |_, _, c, _, _| {
        *opened.borrow_mut() = c.into();
        Ok("fake terminal")
    })
    .unwrap();
    assert_eq!(opened.into_inner(), "codex");
    assert!(!f.d.has_permit_store(&f.tree));
}

#[tokio::test]
async fn a_team_rule_about_the_request_goes_before_the_permit() {
    use styr_core::team::ApprovalLevel;
    let f = Fixture::new();
    f.grant();
    let (helper, _) = f.helper("launch-1");
    {
        let mut g = f.d.lock();
        g.store.set_team_mode(crate::policy::Mode::Team).unwrap();
    }
    assert!(f.ask(&helper, &bash("cargo test")).is_some());
    let briefs = |d: &Daemon| match d.briefs_message().unwrap() {
        styr_core::phone::ServerMsg::Briefs { briefs } => briefs[0].permit.clone().unwrap(),
        other => panic!("{other:?}"),
    };
    let permit = briefs(&f.d);
    assert_eq!((permit.answered, permit.recent.len()), (1, 0));

    // An approver has to see this one; what no rule names stays with the permit.
    {
        let g = f.d.lock();
        g.store.add_workspace("w", "work", &f.tree, 1).unwrap();
        g.store
            .add_workspace_rule(
                "r",
                "w",
                "execute",
                Some("cargo test"),
                ApprovalLevel::Approver,
                false,
                None,
                1,
            )
            .unwrap();
    }
    assert!(f.ask(&helper, &bash("cargo test")).is_none());
    assert!(f.ask(&helper, &bash("scripts/check")).is_some());
}
