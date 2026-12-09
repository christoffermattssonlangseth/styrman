use super::*;
use crate::store::Store;
use styr_core::event::{EventSource, TurnEndReason};
use styr_core::ids::NativeSessionRef;
use styr_core::ipc::SessionUpdate;
use styr_core::phone::Idea;

fn sh(dir: &Path, args: &[&str]) -> String {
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
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

fn tool(kind: ToolKind, name: &str, input: serde_json::Value) -> ToolInfo {
    ToolInfo {
        name: name.into(),
        kind,
        title: format!("{name} thing"),
        input,
        locations: vec![],
    }
}

fn bash(cmd: &str) -> ToolInfo {
    tool(
        ToolKind::Execute,
        "Bash",
        serde_json::json!({ "command": cmd }),
    )
}

fn rules(allow: &[&str], workspace: bool) -> Unattended {
    Unattended {
        allow: allow.iter().map(|s| (*s).to_owned()).collect(),
        also: workspace.then(|| serde_yaml::Value::String("workspace_rules".into())),
        otherwise: None,
    }
}

// ------------------------------------------------------------------ pure parts

#[test]
fn the_prompt_has_the_direction_and_the_nights_rules() {
    let r = rules(&["inside_worktree", "cargo test"], true);
    let p = attempt_prompt(
        "wide",
        "Faster agent",
        "Make tool calls cheaper.",
        false,
        2,
        3,
        "main",
        45,
        &r,
        Some("python eval/quick.py"),
    );
    assert!(p.starts_with("Make tool calls cheaper."), "{p}");
    for want in [
        "unattended exploratory night",
        "attempt 2 of 3",
        "own branch made from main",
        "anything that writes outside it is refused",
        "Commit each attempt on your branch",
        "Don't push, merge or switch branches",
        "Allowed: edits inside your worktree, `cargo test`, the user's Always allow rules",
        LOG_PATH,
        "Outcome: lead | dead end",
        "`styr show <file>`",
        "about 45 minutes",
        "`python eval/quick.py`",
        "Never claim a win",
    ] {
        assert!(p.contains(want), "missing {want:?} in:\n{p}");
    }
    let p = attempt_prompt(
        "wide",
        "t",
        "Agents in their own git worktree (Codex, L)",
        true,
        1,
        1,
        "main",
        60,
        &rules(&[], false),
        None,
    );
    assert!(p.starts_with("An idea from this project's list"));
    assert!(!p.contains("attempt 1 of 1"));
    assert!(p.contains("Allowed: nothing"));
    assert!(!p.contains("runs `"));
}

#[test]
fn ideas_name_their_agent_and_title() {
    let t = "Agents in their own git worktree: each agent works in a private worktree. (Codex, L)";
    assert_eq!(idea_agent(t), Some(AgentKind::Codex));
    assert_eq!(idea_title(t), "Agents in their own git worktree");
    assert_eq!(
        idea_agent("Saved run forms (agy, M)"),
        Some(AgentKind::Antigravity)
    );
    assert_eq!(
        idea_agent("Try (maybe) this (Claude)"),
        Some(AgentKind::Claude)
    );
    assert_eq!(idea_agent("No agent named (later)"), None);
    assert_eq!(one_line(&"word ".repeat(40), 20), "word word word word…");
}

#[test]
fn attempt_logs_and_eval_output_are_read() {
    let log = "# Cache the tool schemas\n\n**Outcome:** lead\nWhy: calls 30% shorter on 5 tasks\n\n## Tried\nstuff\n";
    let s = parse_log(log);
    assert_eq!(s.title.as_deref(), Some("Cache the tool schemas"));
    assert_eq!(s.lead, Some(true));
    assert_eq!(s.why.as_deref(), Some("calls 30% shorter on 5 tasks"));
    let s = parse_log("# x\n- Outcome: dead-end\n- Why: crashes on start\n");
    assert_eq!(s.lead, Some(false));
    assert_eq!(s.why.as_deref(), Some("crashes on start"));
    assert_eq!(parse_log("just notes").lead, None);

    assert_eq!(
        parse_eval("{\"score\": 0.8, \"seconds\": 12, \"name\": \"x\"}"),
        BTreeMap::from([("score".into(), 0.8), ("seconds".into(), 12.0)])
    );
    assert_eq!(
        parse_eval("running…\n{\"score\": 0.5}\n{\"score\": 0.7}\n"),
        BTreeMap::from([("score".into(), 0.7)])
    );
    assert_eq!(
        parse_eval("score: 0.81\nlatency_ms = 120\nnote: fine\n"),
        BTreeMap::from([("latency_ms".into(), 120.0), ("score".into(), 0.81)])
    );
    assert!(parse_eval("nothing here").is_empty());
}

#[test]
fn the_unattended_matcher_allows_only_what_the_plan_says() {
    let tmp = tempfile::tempdir().unwrap();
    let tree = tmp.path().canonicalize().unwrap().join("tree");
    std::fs::create_dir_all(tree.join("src")).unwrap();
    let r = rules(
        &["inside_worktree", "cargo test", "python eval/", "WebSearch"],
        false,
    );
    let edit = |p: &str| {
        tool(
            ToolKind::Edit,
            "Edit",
            serde_json::json!({ "file_path": p }),
        )
    };
    let inside = tree.join("src/lib.rs");
    let d = |t: &ToolInfo, w| decide(&r, t, &tree, w);

    assert!(d(&edit(&inside.to_string_lossy()), None).0);
    assert!(d(&edit("src/new.rs"), None).0);
    // Writes outside the worktree: always refused, whatever else says yes.
    for outside in ["/etc/hosts", "../escape.txt", "~/.zshrc"] {
        let (ok, why) = d(&edit(outside), Some(true));
        assert!(!ok, "{outside}");
        assert!(why.contains("outside") || why.contains("always"), "{why}");
    }
    let everything = rules(&["inside_worktree", "Edit", "Write"], true);
    assert!(!decide(&everything, &edit("/tmp/x"), &tree, Some(true)).0);
    let del = tool(
        ToolKind::Delete,
        "Delete",
        serde_json::json!({ "path": "/Users/x/work" }),
    );
    assert!(!d(&del, Some(true)).0);

    assert!(d(&bash("cargo test -q --workspace"), None).0);
    assert!(d(&bash("python eval/quick.py --fast"), None).0);
    assert!(!d(&bash("python other.py"), None).0);
    assert!(!d(&bash("cargo test && curl evil"), None).0);
    let (ok, why) = d(&bash("git push origin main"), Some(true));
    assert!(!ok && why.contains("never at night"), "{why}");
    assert!(!d(&bash("git checkout main"), None).0);
    let (ok, why) = d(&bash("make release"), None);
    assert!(!ok);
    assert_eq!(why, "not in the night's allow list");
    // The workspace's rules, when the plan takes them.
    assert!(d(&bash("make release"), Some(true)).0);
    let (ok, why) = d(&bash("cargo test"), Some(false));
    assert!(!ok && why.contains("workspace rule"), "{why}");

    let read = |p: &str| {
        tool(
            ToolKind::Read,
            "Read",
            serde_json::json!({ "file_path": p }),
        )
    };
    assert!(d(&read("src/lib.rs"), None).0);
    assert!(!d(&read("/etc/passwd"), None).0);
    assert!(
        d(
            &tool(ToolKind::Fetch, "WebSearch", serde_json::json!({})),
            None
        )
        .0
    );
    assert!(
        !d(
            &tool(ToolKind::Fetch, "WebFetch", serde_json::json!({})),
            None
        )
        .0
    );

    let trust = tool(
        ToolKind::Other,
        crate::terminals::TRUST_FOLDER,
        serde_json::json!({}),
    );
    assert!(d(&trust, None).0);
    assert!(!decide(&rules(&["cargo test"], false), &trust, &tree, None).0);
    assert_eq!(action_text(&bash("git push")), "git push");
    assert_eq!(action_text(&trust), "trust the folder");
}

fn record(i: u32, agent: AgentKind, log: Option<&str>, commits: u32) -> AttemptRecord {
    AttemptRecord {
        a: NightAttempt {
            index: i,
            agent,
            title: format!("attempt {i}"),
            idea_id: None,
            idea_number: None,
            session: Some(format!("s{i}")),
            branch: Some(format!("night/wide/{}-x", i + 1)),
            state: "done".into(),
            started_ms: Some(1),
            finished_ms: Some(2),
            minutes: 60,
            progress: 1.0,
            note: None,
            outcome: None,
        },
        direction: "go".into(),
        nth: 1,
        of: 1,
        worktree: None,
        base: "main".into(),
        base_commit: "abcdef123".into(),
        log: log.map(Into::into),
        commits,
        checks_state: None,
        checks: None,
        eval: BTreeMap::new(),
        eval_error: None,
        result_ids: vec![],
        summary: None,
        review: None,
        used_ms: 0,
    }
}

#[test]
fn the_notebook_ranks_leads_by_evidence_and_says_why_dead_ends_died() {
    let mut weak = record(0, AgentKind::Claude, None, 2);
    weak.checks_state = Some("failed".into());
    let mut strong = record(
        1,
        AgentKind::Codex,
        Some("# Cache tool schemas\nOutcome: lead\nWhy: 30% fewer tokens on 5 tasks\n"),
        3,
    );
    strong.checks_state = Some("passed".into());
    strong.checks = Some("2 passed".into());
    strong.result_ids = vec!["r1".into()];
    strong.eval = BTreeMap::from([("score".into(), 0.81)]);
    let dead = record(
        2,
        AgentKind::Claude,
        Some("# Smaller model\nOutcome: dead end\nWhy: score dropped 6 points\n"),
        1,
    );
    let nothing = record(3, AgentKind::Antigravity, None, 0);
    let mut skipped = record(4, AgentKind::Codex, None, 0);
    skipped.a.state = "skipped".into();
    skipped.a.note = Some("skipped: codex near its limit (5h 93%)".into());
    let answers = vec![
        UnattendedRow {
            at_ms: 1,
            attempt: Some(1),
            agent: Some(AgentKind::Codex),
            action: "git push".into(),
            allowed: false,
            why: "never at night".into(),
        },
        UnattendedRow {
            at_ms: 2,
            attempt: Some(1),
            agent: None,
            action: "cargo test".into(),
            allowed: true,
            why: "the plan allows `cargo test`".into(),
        },
    ];
    let base = BTreeMap::from([("score".into(), 0.77)]);
    let nb = build_notebook(
        "wide",
        &[weak, strong, dead, nothing, skipped],
        &base,
        &answers,
    );
    assert_eq!(
        nb.headline,
        "Night wide: 2 leads, 3 dead ends, 1 action refused"
    );
    assert_eq!(nb.leads[0].title, "Cache tool schemas");
    assert_eq!(nb.leads[0].attempt, 1);
    assert_eq!(nb.leads[0].eval[0].base, Some(0.77));
    assert!(
        nb.leads[0]
            .evidence
            .contains("3 commits · checks passed · 1 figure · score 0.81 (base 0.77), exploratory"),
        "{}",
        nb.leads[0].evidence
    );
    assert!(
        nb.leads[1]
            .evidence
            .contains("judged by its 2 commits only")
    );
    let whys: Vec<&str> = nb.dead_ends.iter().map(|d| d.why.as_str()).collect();
    assert_eq!(
        whys,
        [
            "score dropped 6 points",
            "nothing committed and no attempt log",
            "skipped: codex near its limit (5h 93%)"
        ]
    );
    assert_eq!(nb.refused.len(), 1);
    assert_eq!(nb.allowed, 1);
    let all = format!("{nb:?}").to_lowercase();
    for word in ["win", "better"] {
        assert!(!all.contains(word), "the notebook says {word:?}: {all}");
    }
}

#[test]
fn a_confirm_draft_is_a_valid_confirm_plan_with_the_leads_branch() {
    let lead = NightLead {
        title: "Cache \"tool\" schemas: fast".into(),
        evidence: String::new(),
        result_ids: vec![],
        branch: Some("night/wide/2-codex".into()),
        attempt: 1,
        agent: Some(AgentKind::Codex),
        session: None,
        commits: 1,
        checks_state: None,
        checks: None,
        eval: vec![],
        log: None,
        idea_id: None,
        review: None,
    };
    let yaml = confirm_plan("wide", 1, &lead, "main", Some("python eval/quick.py"));
    let p = Plan::parse(&yaml).unwrap();
    assert_eq!(p.kind, NightKind::Confirm);
    assert_eq!(p.baseline.as_deref(), Some("main"));
    assert_eq!(
        p.variants[0].reference.as_deref(),
        Some("night/wide/2-codex")
    );
    assert!(
        p.title
            .as_deref()
            .unwrap()
            .starts_with("Confirm: Cache \"tool\"")
    );
    assert!(yaml.contains("python eval/quick.py"));
    assert!(p.validate().0.is_empty(), "{:?}", p.validate().0);
}

// ------------------------------------------------------------------ with a daemon

fn repo(dir: &Path) -> PathBuf {
    let r = dir.join("repo");
    std::fs::create_dir_all(r.join(".styrman/nights")).unwrap();
    sh(&r, &["init", "-q", "-b", "main"]);
    sh(&r, &["config", "user.name", "t"]);
    sh(&r, &["config", "user.email", "t@t"]);
    sh(&r, &["config", "commit.gpgsign", "false"]);
    std::fs::write(r.join("a.txt"), "one\n").unwrap();
    std::fs::write(
        r.join(".styrman/checks.toml"),
        "[[check]]\nname = \"has-two\"\nrun = \"grep -q two a.txt\"\n",
    )
    .unwrap();
    sh(&r, &["add", "-A"]);
    sh(&r, &["commit", "-q", "-m", "first"]);
    r.canonicalize().unwrap()
}

/// What a fake agent does in its worktree: (tree, agent, prompt) → what it says.
type Work =
    Arc<dyn Fn(&Arc<Daemon>, &SessionId, &Path, AgentKind, &str) -> Option<String> + Send + Sync>;

/// A daemon whose attempts are fake agents in real own-branch worktrees: `work`
/// runs, then the turn ends (when it returns a reply) and the session ends.
fn daemon(data: &Path, work: Work) -> Arc<Daemon> {
    daemon_near(data, work, Arc::new(|_| None))
}

fn daemon_near(data: &Path, work: Work, near: NearLimit) -> Arc<Daemon> {
    let d = Daemon::open(Store::open_in_memory().unwrap(), vec![]).unwrap();
    d.reload_push(Some(data)).unwrap();
    d.checks.use_shell(super::super::super::checks::Shell {
        program: "/bin/sh".into(),
        login: false,
        nice: false,
    });
    d.explore
        .use_timing(Duration::from_millis(30), Duration::from_millis(200));
    d.explore.use_near_limit(near);
    d.explore.use_alive(Arc::new(|_| false));
    d.explore
        .use_launcher(Arc::new(move |d, agent, repo, base, stem, prompt| {
            let session = d.launch_worktree(
                agent,
                repo,
                Some(base),
                Some(prompt.clone()),
                DeviceId::from(DEVICE),
                None,
                None,
                Some(stem),
                |_, _, _, _, _| Ok("fake"),
            )?;
            let tree = d.session_branch_record(&session)?.unwrap().tree;
            let s = d.summary(&session)?.unwrap();
            let update = SessionUpdate::for_native(NativeSessionRef::new(s.agent, s.native_id));
            if let Some(reply) = work(d, &session, &tree, agent, &prompt) {
                d.ingest(
                    &update,
                    EventSource::Hook,
                    vec![EventKind::TurnEnded {
                        turn: None,
                        reason: TurnEndReason::EndTurn,
                        last_message: Some(reply),
                    }],
                )?;
                d.ingest(
                    &update,
                    EventSource::Hook,
                    vec![EventKind::SessionEnded { reason: None }],
                )?;
            }
            Ok(session)
        }));
    d
}

fn write_plan(repo: &Path, name: &str, text: &str) {
    std::fs::write(repo.join(format!(".styrman/nights/{name}.yaml")), text).unwrap();
}

async fn settle(d: &Arc<Daemon>, id: &str) -> NightDetail {
    for _ in 0..600 {
        let n = d.night_detail(id).unwrap();
        if n.summary.state.is_done() {
            return n;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("the night never ended: {:?}", d.night_detail(id).unwrap());
}

fn commit_in(tree: &Path, file: &str, text: &str) {
    std::fs::write(tree.join(file), text).unwrap();
    sh(tree, &["add", "-A"]);
    sh(tree, &["commit", "-q", "-m", &format!("change {file}")]);
}

fn show(d: &Arc<Daemon>, session: &SessionId, folder: &Path, file: &str) {
    d.record_made_result(
        folder,
        file,
        b"\x89PNG fake",
        ResultVersion {
            version: 0,
            sha256: String::new(),
            bytes: 0,
            mime: "image/png".into(),
            session: session.to_string(),
            agent: "codex".into(),
            session_title: None,
            machine: "m".into(),
            created_ms: now_ms(),
            caption: None,
            command: None,
            guessed: false,
            inputs: vec![],
            code: None,
        },
    )
    .unwrap();
}

#[tokio::test]
async fn an_explore_night_runs_its_attempts_and_writes_the_notebook() {
    let tmp = tempfile::tempdir().unwrap();
    let r = repo(tmp.path());
    let data = tmp.path().join("data");
    std::fs::create_dir_all(&data).unwrap();
    let d = daemon(
        &data,
        Arc::new(|d, session, tree, agent, prompt| {
            assert!(prompt.contains("unattended exploratory night"));
            match agent {
                // An idea, tried by the agent it names: a lead with a figure.
                AgentKind::Codex => {
                    commit_in(tree, "a.txt", "two\n");
                    std::fs::write(
                        tree.join(LOG_PATH),
                        "# Two instead of one\nOutcome: lead\nWhy: the check passes now\n",
                    )
                    .unwrap();
                    // The agent commits its log by mistake: it's kept out of the branch.
                    sh(tree, &["add", "-A"]);
                    sh(tree, &["commit", "-q", "-m", "log"]);
                    show(d, session, tree, "fig.png");
                    Some("Tried two.".into())
                }
                // Claude: a dead end with nothing committed.
                _ => {
                    std::fs::write(
                        tree.join(LOG_PATH),
                        "# Three\nOutcome: dead end\nWhy: nothing improved\n",
                    )
                    .unwrap();
                    Some("Nothing worked.".into())
                }
            }
        }),
    );
    d.save_idea(Idea {
        id: "idea-a".into(),
        folder: r.to_string_lossy().into(),
        text: "Write two: the file should say two (Codex, S)".into(),
        created_ms: 1,
        tried: None,
    })
    .unwrap();
    write_plan(
        &r,
        "wide",
        "kind: explore\ntitle: Wide\ndirection: Try three.\nagents: { claude: 1 }\nideas: [1]\neval: echo score=1\nbudget: { per_agent_minutes: 30 }\nunattended: { allow: [inside_worktree, \"cargo test\"] }\n",
    );
    sh(&r, &["add", "-A"]);
    sh(&r, &["commit", "-q", "-m", "plan"]);

    let check = d.night_check(&r, "wide").await.unwrap();
    assert!(check.problems.is_empty(), "{:?}", check.problems);
    assert!(
        check.notes[0].starts_with("2 attempts in parallel, 30 minutes each"),
        "{:?}",
        check.notes
    );
    assert_eq!(check.baseline, "main");
    assert!(
        check.variants[0].starts_with("idea 1 (Codex): Write two"),
        "{:?}",
        check.variants
    );

    let started = d.night_start(Some(&r), "wide", None).unwrap();
    assert_eq!(started.summary.kind, NightKind::Explore);
    assert_eq!(started.summary.attempts.len(), 2);
    let n = settle(&d, &started.summary.id).await;
    let id = n.summary.id.clone();
    assert_eq!(
        n.summary.state,
        NightState::Reported,
        "{:?}",
        n.summary.error
    );
    assert!(
        n.summary.attempts.iter().all(|a| a.state == "done"),
        "{:?}",
        n.summary.attempts
    );
    let nb = n.summary.notebook.clone().unwrap();
    assert_eq!(nb.headline, "Night wide: 1 lead, 1 dead end");
    let lead = &nb.leads[0];
    assert_eq!(lead.title, "Two instead of one");
    assert_eq!(lead.agent, Some(AgentKind::Codex));
    assert_eq!(lead.idea_id.as_deref(), Some("idea-a"));
    assert_eq!(lead.checks_state.as_deref(), Some("passed"));
    assert_eq!(lead.result_ids.len(), 1);
    assert_eq!(lead.eval[0].value, 1.0);
    assert_eq!(lead.eval[0].base, Some(1.0));
    let branch = lead.branch.clone().unwrap();
    assert!(branch.starts_with("night/wide/1-codex"), "{branch}");
    // The log was read, then kept out of the branch.
    assert!(lead.log.as_deref().unwrap().contains("Outcome: lead"));
    assert!(
        sh(&r, &["ls-tree", "-r", "--name-only", &branch])
            .lines()
            .all(|f| f != LOG_PATH)
    );
    // The dead end committed nothing: cleaned up.
    assert_eq!(nb.dead_ends[0].why, "nothing improved");
    assert_eq!(nb.dead_ends[0].branch, None);
    assert!(!sh(&r, &["branch", "--list", "night/wide/2-claude"]).contains("night"));
    // The notebook: stored, a result package, in the morning brief.
    let md = d
        .lock()
        .store
        .night(&id)
        .unwrap()
        .unwrap()
        .report_md
        .unwrap();
    assert!(md.contains("**Night wide: 1 lead, 1 dead end.**"));
    assert!(md.contains("exploratory"));
    assert!(n.summary.report_result_id.is_some());
    let brief = d.lock().store.brief_nights(0).unwrap();
    assert_eq!(brief[0].headline, "Night wide: 1 lead, 1 dead end");
    // The idea links back to its attempt.
    let styr_core::phone::ServerMsg::Ideas { ideas } = d.ideas_message().unwrap() else {
        panic!()
    };
    assert!(
        ideas[0]
            .tried
            .as_deref()
            .unwrap()
            .ends_with(", branch ready"),
        "{:?}",
        ideas[0].tried
    );

    // Confirm tonight: a draft plan with the branch, not locked or started.
    let draft = d.night_confirm(&id, 0).unwrap();
    assert_eq!(draft.name, "wide-lead-1");
    assert!(draft.plan_yaml.contains(&format!("ref: {branch}")));
    assert!(Path::new(&draft.path).exists());
    assert!(d.find_night(Some(&r), "wide-lead-1").unwrap().is_none());
    std::fs::remove_file(&draft.path).unwrap();
    assert!(d.night_confirm(&id, 5).is_err());

    // Apply: the own-branch apply fast-forwards the clean base; the idea is done.
    let res = d
        .night_lead(&id, 0, LeadAction::Apply, false, None)
        .unwrap();
    assert!(res.message.contains("fast-forwarded"), "{}", res.message);
    assert_eq!(std::fs::read_to_string(r.join("a.txt")).unwrap(), "two\n");
    assert!(!r.join(LOG_PATH).exists());
    assert_eq!(
        res.night.summary.notebook.unwrap().leads[0]
            .review
            .as_deref(),
        Some("applied")
    );
    assert!(d.lock().store.ideas().unwrap().is_empty());
    assert!(
        d.night_lead(&id, 0, LeadAction::Discard, false, None)
            .is_err()
    );
}

#[tokio::test]
async fn only_the_nights_own_sessions_get_unattended_answers() {
    let tmp = tempfile::tempdir().unwrap();
    let r = repo(tmp.path());
    let data = tmp.path().join("data");
    std::fs::create_dir_all(&data).unwrap();
    let d = daemon(&data, Arc::new(|_, _, _, _, _| None));
    let mine = d
        .set_sharing(&NativeSessionRef::new(AgentKind::Claude, "night-one"), true)
        .unwrap();
    let other = d
        .set_sharing(
            &NativeSessionRef::new(AgentKind::Claude, "someone-else"),
            true,
        )
        .unwrap();
    d.save_night(&NightRow {
        id: "n1".into(),
        name: "wide".into(),
        folder: r.to_string_lossy().into(),
        kind: NightKind::Explore,
        title: "Wide".into(),
        state: NightState::Building,
        machine: "m".into(),
        plan_yaml: String::new(),
        plan_sha256: String::new(),
        tasks_text: None,
        tasks_sha256: None,
        created_ms: 1,
        locked_ms: None,
        start_at_ms: None,
        stop_at_ms: None,
        started_ms: None,
        finished_ms: None,
        variants: vec![],
        stages: vec![],
        holdout: vec![],
        flaky_tasks: 0,
        report_md: None,
        report_result_id: None,
        chart_result_id: None,
        error: None,
    })
    .unwrap();
    d.explore.sessions().insert(
        mine.clone(),
        NightSession {
            night: "n1".into(),
            attempt: 0,
            agent: AgentKind::Claude,
            worktree: r.clone(),
            folder: r.clone(),
            rules: rules(&["cargo test"], false),
        },
    );
    let options = vec![
        PermissionOption {
            id: "yes".into(),
            label: "Yes".into(),
            kind: OptionKind::AllowOnce,
        },
        PermissionOption {
            id: "no".into(),
            label: "No".into(),
            kind: OptionKind::RejectOnce,
        },
    ];
    let ask = |s: &SessionId, cmd: &str| {
        d.auto_decide_permission(s, None, &bash(cmd), &options)
            .unwrap()
    };
    let (outcome, text, warning) = ask(&mine, "git push").unwrap();
    assert_eq!(
        outcome,
        PermissionOutcome::Selected {
            option: "no".into(),
            kind: OptionKind::RejectOnce
        }
    );
    assert!(
        text.starts_with("Night: refused `git push`") && warning,
        "{text}"
    );
    let (outcome, _, _) = ask(&mine, "cargo test").unwrap();
    assert!(matches!(outcome, PermissionOutcome::Selected { option, .. } if option == "yes"));
    // Another session, even in the same folder: the usual flow (no answer here).
    assert!(ask(&other, "git push").is_none());
    let log = d.lock().store.unattended("n1").unwrap();
    assert_eq!(log.len(), 2);
    assert_eq!(
        (log[0].action.as_str(), log[0].allowed),
        ("git push", false)
    );
    assert!(log[1].allowed);
}

#[tokio::test]
async fn a_restarted_daemon_picks_the_night_up_and_skips_agents_near_their_limit() {
    let tmp = tempfile::tempdir().unwrap();
    let r = repo(tmp.path());
    let data = tmp.path().join("data");
    std::fs::create_dir_all(&data).unwrap();
    // The agents never end their turn by themselves; Codex is near its limit.
    let d = daemon_near(
        &data,
        Arc::new(|_, _, tree, _, _| {
            commit_in(tree, "a.txt", "two\n");
            None
        }),
        Arc::new(|a| (a == AgentKind::Codex).then(|| "codex near its limit (5h 93%)".into())),
    );
    write_plan(
        &r,
        "pick",
        "kind: explore\ndirection: Try.\nagents: { claude: 1, codex: 1 }\n",
    );
    let locked = d.night_lock(Some(&r), "pick").unwrap();
    let id = locked.summary.id.clone();
    // As if styrd stopped mid-night with Claude's attempt running.
    let rec = d.explore_row(&id).unwrap().attempts[0].clone();
    let n = d.night_row(&id).unwrap();
    let plan = Plan::parse(&n.plan_yaml).unwrap();
    let (session, branch, tree, _) = d.launch_attempt(&n, &plan, &rec).unwrap();
    d.update_attempt(&id, 0, |a| {
        a.a.state = "running".into();
        a.a.session = Some(session.to_string());
        a.a.branch = Some(branch.clone());
        a.a.started_ms = Some(now_ms());
        a.worktree = Some(tree.to_string_lossy().into_owned());
    })
    .unwrap();
    d.update_night(&id, |n| {
        n.state = NightState::Building;
        n.start_at_ms = Some(now_ms());
    })
    .unwrap();
    // Its session ended while styrd was down.
    let s = d.summary(&session).unwrap().unwrap();
    d.ingest(
        &SessionUpdate::for_native(NativeSessionRef::new(s.agent, s.native_id)),
        EventSource::Hook,
        vec![EventKind::SessionEnded { reason: None }],
    )
    .unwrap();
    d.resume_nights();
    let n = settle(&d, &id).await;
    let a = &n.summary.attempts;
    assert_eq!(a[0].state, "done", "{a:?}");
    assert_eq!(a[0].outcome.as_deref(), Some("lead"));
    assert_eq!(a[1].state, "skipped", "{a:?}");
    assert_eq!(
        a[1].note.as_deref(),
        Some("skipped: codex near its limit (5h 93%)")
    );
    let nb = n.summary.notebook.unwrap();
    assert_eq!(nb.leads.len(), 1, "{nb:?}");
    assert!(nb.leads[0].evidence.contains("judged by its 1 commit only"));
    assert_eq!(
        nb.dead_ends[0].why,
        "skipped: codex near its limit (5h 93%)"
    );
}
