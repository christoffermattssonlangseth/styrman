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

struct Fixture {
    d: Arc<Daemon>,
    lead: SessionId,
    tree: PathBuf,
    _dir: tempfile::TempDir,
}

impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let d = Daemon::open(Store::open_in_memory().unwrap(), vec![]).unwrap();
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
        self.d
            .auto_decide_permission(&self.d.lock().store, session, true, None, tool, &options())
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
fn it_covers_edits_commits_and_the_named_checks_in_the_helpers_worktree_only() {
    let dir = tempfile::tempdir().unwrap();
    let tree = repo(dir.path());
    std::os::unix::fs::symlink(dir.path(), tree.join("out")).unwrap();
    let covers = |t: &ToolInfo| super::covers(&checks(), &tree, t);
    let mut wrong = vec![];
    for yes in [
        edit(tree.join("src/a.rs")),
        edit("src/new.rs"),
        edit(".gitignore"),
        bash("git add src"),
        bash("git commit -m 'Fix the push button; done'"),
        bash("git status"),
        bash("cargo test -q -p styrd"),
        bash("scripts/check app"),
    ] {
        if !covers(&yes) {
            wrong.push(format!("asked: {}", yes.input));
        }
    }
    let mut unsandboxed = bash("cargo test");
    unsandboxed.input["dangerouslyDisableSandbox"] = json!(true);
    for no in [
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
        tool(
            ToolKind::Edit,
            "apply_patch",
            json!({"command": "*** Begin Patch\n*** Add File: .claude/settings.json\n+{}\n*** End Patch"}),
        ),
        // Always the owner's.
        bash("git push"),
        bash("git merge main"),
        bash("git checkout main"),
        bash("git commit --amend -m x"),
        bash("rm -rf target"),
        bash("cargo install --path ."),
        bash("cargo test && git push"),
        bash("cargo test > ../x"),
        bash("styr show a.png"),
        // A check is matched as it was named.
        bash("nice -n 10 cargo test"),
        unsandboxed,
        tool(ToolKind::Other, "mcp__mail__send", json!({})),
        tool(ToolKind::Fetch, "WebFetch", json!({"url": "https://x.y"})),
    ] {
        if covers(&no) {
            wrong.push(format!("allowed: {}", no.input));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
    assert!(super::covers(
        &["nice -n 10 cargo test".into()],
        &tree,
        &bash("nice -n 10 cargo test -q")
    ));
    // A check is never read as a tool's name.
    let fetch = tool(ToolKind::Fetch, "WebFetch", json!({"url": "https://x.y"}));
    assert!(!super::covers(&["WebFetch".into()], &tree, &fetch));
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

    let allowed = f.ask(&helper, &bash("cargo test -q")).expect("answered");
    assert_eq!(
        allowed.outcome,
        PermissionOutcome::Selected {
            option: "allow".into(),
            kind: OptionKind::AllowOnce
        }
    );
    assert_eq!(allowed.decided_by.kind, PermissionDecisionKind::GoalPermit);
    assert_eq!(allowed.notice, "Goal permit: allowed `cargo test -q`");
    assert!(f.ask(&helper, &edit("src/a.rs")).is_some());
    // Outside it: not refused, asked.
    assert!(f.ask(&helper, &bash("git push")).is_none());
    // The lead, and any session that isn't a helper under it, ask as before.
    assert!(f.ask(&f.lead, &bash("cargo test -q")).is_none());

    let permit = f.permit();
    assert_eq!(permit.answered, 2);
    assert_eq!(permit.recent[1].action, "cargo test -q");
    assert_eq!(permit.recent[1].session, helper);
    let audit = f.d.lock().store.audit_entries(0, 50, None).unwrap();
    assert!(
        audit
            .iter()
            .any(|e| e.detail.contains("allowed `cargo test -q`")),
        "{audit:?}"
    );

    // Revoked: the very next request asks, and it can't be granted again.
    f.answer(&permit.id, false).unwrap();
    assert_eq!(f.permit().state, GoalPermitState::Revoked);
    assert!(f.ask(&helper, &bash("cargo test -q")).is_none());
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

    // The lead ends.
    let f = Fixture::new();
    f.grant();
    let (helper, _) = f.helper("launch-1");
    f.event(&f.lead, EventKind::SessionEnded { reason: None });
    assert_eq!(f.permit().state, GoalPermitState::Ended);
    assert!(f.ask(&helper, &test).is_none());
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
async fn an_agent_that_cant_be_restricted_gets_no_permit() {
    let f = Fixture::new();
    f.grant();
    let why =
        f.d.permit_start(&f.lead, AgentKind::Antigravity)
            .unwrap()
            .unwrap();
    assert!(why.err().unwrap().contains("can't be limited"));
    let codex =
        f.d.permit_start(&f.lead, AgentKind::Codex)
            .unwrap()
            .unwrap()
            .ok()
            .unwrap();
    assert_eq!(codex.restriction, Restriction::Codex);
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
