use super::*;
use crate::store::Store;
use styr_core::event::{EventSource, TurnEndReason};
use styr_core::ids::NativeSessionRef;
use styr_core::ipc::SessionUpdate;
use styr_core::night::{NightRequest, NightResponse};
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

/// What a current Claude Code and Codex print for `--version` and `--help`
/// (the parts a night looks for).
fn fake_help(agent: AgentKind) -> Option<String> {
    match agent {
        AgentKind::Claude => Some(
            "2.1.341 (Claude Code)\n  --permission-mode <mode>  Permission mode to use for the session\n                (choices: \"acceptEdits\", \"auto\",\n                \"bypassPermissions\", \"manual\",\n                \"dontAsk\", \"plan\")\n  --plugin-dir <path>\n  --restricted   Restricted mode\n  --settings <file-or-json>\n  --strict-mcp-config\n  --tools <tools...>   Built-in tools: \"\" for none, \"default\" for the default set\n".into(),
        ),
        AgentKind::Codex => Some(
            "codex-cli 0.173.0\n  -s, --sandbox <SANDBOX_MODE>  [possible values: read-only, workspace-write, danger-full-access]\n  -a, --ask-for-approval <APPROVAL_POLICY>\n          - on-request: ...\n".into(),
        ),
        _ => None,
    }
}

/// A repository with an attempt's worktree on `night/t/1-claude`.
fn attempt_repo(dir: &Path) -> (PathBuf, PathBuf) {
    let r = repo(dir);
    let tree = dir.join("tree");
    sh(
        &r,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "night/t/1-claude",
            &tree.to_string_lossy(),
        ],
    );
    (r, tree.canonicalize().unwrap())
}

#[test]
fn agents_start_restricted_with_their_own_flags_or_not_at_all() {
    let help = fake_help(AgentKind::Claude).unwrap();
    assert_eq!(
        permission_modes(&help),
        [
            "acceptEdits",
            "auto",
            "bypassPermissions",
            "manual",
            "dontAsk",
            "plan"
        ]
    );
    // "default" elsewhere in the help isn't a permission mode.
    let r = restriction(AgentKind::Claude, Some(&help)).unwrap();
    assert_eq!(
        r,
        Restriction::Claude {
            mode: "manual".into()
        }
    );
    let with_default = help.replace("\"manual\"", "\"default\"");
    assert_eq!(
        restriction(AgentKind::Claude, Some(&with_default)).unwrap(),
        Restriction::Claude {
            mode: "default".into()
        }
    );
    let no_asking = help.replace("\"manual\",", "");
    assert!(
        restriction(AgentKind::Claude, Some(&no_asking))
            .unwrap_err()
            .contains("asks for every action")
    );
    let old = help.replace("2.1.341", "1.0.80");
    assert!(
        restriction(AgentKind::Claude, Some(&old))
            .unwrap_err()
            .contains("too old")
    );
    let no_restricted = help.replace("--restricted", "--other");
    assert!(
        restriction(AgentKind::Claude, Some(&no_restricted))
            .unwrap_err()
            .contains("--restricted")
    );
    assert!(restriction(AgentKind::Claude, None).is_err());
    assert_eq!(
        restriction(AgentKind::Codex, fake_help(AgentKind::Codex).as_deref()).unwrap(),
        Restriction::Codex
    );
    assert!(restriction(AgentKind::Codex, Some("codex-cli 0.1\n--sandbox")).is_err());
    assert!(
        restriction(AgentKind::Antigravity, Some("anything"))
            .unwrap_err()
            .contains("can't be limited")
    );

    // The flags, for an attempt's worktree.
    let tmp = tempfile::tempdir().unwrap();
    let (r, tree) = attempt_repo(tmp.path());
    let g = AttemptGit::of(&tree, &tmp.path().join("store")).unwrap();
    assert_eq!(g.branch, "night/t/1-claude");
    let common = r.join(".git").canonicalize().unwrap();
    assert_eq!(g.common, common);
    let (env, args) = launch_args(&r_claude(), &g, Some(Path::new("/p/styrman")), false);
    let at = |flag: &str| args.iter().position(|a| a == flag).unwrap();
    assert!(args.contains(&"--restricted".into()) && args.contains(&"--strict-mcp-config".into()));
    assert_eq!(args[at("--permission-mode") + 1], "manual");
    assert!(
        !args
            .iter()
            .any(|a| a.contains("bypass") || a == "acceptEdits")
    );
    assert_eq!(args[at("--plugin-dir") + 1], "/p/styrman");
    assert!(!args[at("--tools") + 1].contains("mcp"));
    let settings: serde_json::Value = serde_json::from_str(&args[at("--settings") + 1]).unwrap();
    let sb = &settings["sandbox"];
    assert_eq!(sb["enabled"], true);
    assert_eq!(sb["failIfUnavailable"], true);
    assert_eq!(sb["allowUnsandboxedCommands"], false);
    assert_eq!(sb["autoAllowBashIfSandboxed"], false);
    assert_eq!(sb["network"]["allowedDomains"], serde_json::json!([]));
    assert_eq!(sb["network"]["allowAllUnixSockets"], false);
    let allow: Vec<String> =
        serde_json::from_value(sb["filesystem"]["allowWrite"].clone()).unwrap();
    let deny: Vec<String> = serde_json::from_value(sb["filesystem"]["denyWrite"].clone()).unwrap();
    let ref_path = common
        .join("refs/heads/night/t/1-claude")
        .to_string_lossy()
        .into_owned();
    assert!(
        allow.contains(&g.gitdir.to_string_lossy().into_owned()),
        "{allow:?}"
    );
    assert!(
        allow.contains(&g.store.to_string_lossy().into_owned()),
        "{allow:?}"
    );
    // Its store takes loose objects only.
    assert!(deny.contains(&g.store.join("pack").to_string_lossy().into_owned()));
    assert!(deny.contains(&g.store.join("info").to_string_lossy().into_owned()));
    assert!(allow.contains(&ref_path) && allow.contains(&format!("{ref_path}.lock")));
    // Never the shared objects, other refs or the repository's config.
    for not in ["objects", "refs/heads", "config", "hooks"] {
        assert!(
            !allow.contains(&common.join(not).to_string_lossy().into_owned()),
            "{not}"
        );
    }
    assert!(deny.contains(&tree.join(".git").to_string_lossy().into_owned()));
    assert!(deny.contains(&g.gitdir.join("commondir").to_string_lossy().into_owned()));
    let envs: HashMap<_, _> = env.into_iter().collect();
    assert_eq!(envs["GIT_OBJECT_DIRECTORY"], g.objects().to_string_lossy());
    assert_eq!(
        envs["GIT_ALTERNATE_OBJECT_DIRECTORIES"],
        common.join("objects").to_string_lossy()
    );
    let (_, x) = launch_args(&Restriction::Codex, &g, None, false);
    assert_eq!(
        x.join(" "),
        "--sandbox workspace-write --ask-for-approval on-request -c sandbox_workspace_write.network_access=false -c sandbox_workspace_write.writable_roots=[]"
    );
    // By day it also writes its git folders and the build folders named.
    let build = PathBuf::from("/b/target");
    let (env, x) = launch_args_in(&Restriction::Codex, &g, None, true, std::slice::from_ref(&build));
    let roots = x.last().unwrap();
    assert!(roots.starts_with("sandbox_workspace_write.writable_roots=[\""), "{roots}");
    for dir in g.codex_roots().iter().chain([&build]) {
        assert!(roots.contains(&dir.to_string_lossy().into_owned()), "{dir:?} in {roots}");
    }
    assert!(env.contains(&("CARGO_NET_OFFLINE".into(), "true".into())));
    assert!(!x.join(" ").contains("--restricted"));
}

fn r_claude() -> Restriction {
    Restriction::Claude {
        mode: "manual".into(),
    }
}

fn git_ok(dir: &Path, args: &[&str]) -> bool {
    std::process::Command::new("git")
        .current_dir(dir)
        .args(args)
        .output()
        .unwrap()
        .status
        .success()
}

#[test]
fn an_attempts_commits_stay_visible_and_are_imported_checked() {
    let tmp = tempfile::tempdir().unwrap();
    let (r, tree) = attempt_repo(tmp.path());
    let data = tmp.path().join("data");
    std::fs::create_dir_all(&data).unwrap();
    let d = daemon(&data, Arc::new(|_, _, _, _, _| None));
    let g = d.prepare_store(&tree).unwrap();
    STORES.lock().unwrap().insert(tree.clone(), g.env());
    commit_in(&tree, "a.txt", "two\n");
    std::fs::write(tree.join("b.txt"), "staged\n").unwrap();
    let out = std::process::Command::new("git")
        .current_dir(&tree)
        .args(["add", "b.txt"])
        .envs(g.env())
        .output()
        .unwrap();
    assert!(out.status.success());
    // While it runs: the commit is only in its store, and the repository is fine.
    let tip = sh(&r, &["rev-parse", "night/t/1-claude"]).trim().to_owned();
    assert!(g.store.join(&tip[..2]).join(&tip[2..]).exists());
    healthy(&r);
    // Imported: in the repository's own store, the alternate gone, still fine.
    assert_eq!(d.import_attempt(&r, &tree, "night/t/1-claude"), None);
    assert!(!g.store.exists());
    let alt = std::fs::read_to_string(g.common.join("objects/info/alternates")).unwrap_or_default();
    assert!(!alt.contains(&*g.store.to_string_lossy()), "{alt}");
    assert!(git_ok(&r, &["cat-file", "-e", &tip]));
    healthy(&r);
    // Again: nothing to do.
    assert_eq!(d.import_attempt(&r, &tree, "night/t/1-claude"), None);

    // Links pointed elsewhere: refused before styrd runs git there.
    verify_night_tree(&r, &tree).unwrap();
    let link = std::fs::read_to_string(tree.join(".git")).unwrap();
    std::fs::write(tree.join(".git"), "gitdir: /elsewhere/.git\n").unwrap();
    assert!(verify_night_tree(&r, &tree).is_err());
    std::fs::write(tree.join(".git"), &link).unwrap();
    std::fs::write(g.gitdir.join("config.worktree"), "[core]\nfsmonitor = x\n").unwrap();
    assert!(
        verify_night_tree(&r, &tree)
            .unwrap_err()
            .to_string()
            .contains("config")
    );
    std::fs::remove_file(g.gitdir.join("config.worktree")).unwrap();
    verify_night_tree(&r, &tree).unwrap();
}

#[test]
fn a_commit_landing_during_the_import_keeps_the_store() {
    let tmp = tempfile::tempdir().unwrap();
    let (r, tree) = attempt_repo(tmp.path());
    let data = tmp.path().join("data");
    std::fs::create_dir_all(&data).unwrap();
    let d = daemon(&data, Arc::new(|_, _, _, _, _| None));
    let g = d.prepare_store(&tree).unwrap();
    STORES.lock().unwrap().insert(tree.clone(), g.env());
    commit_in(&tree, "a.txt", "two\n");
    // The agent's last commit lands after the copy, before the store goes.
    let late = tree.clone();
    AFTER_COPY
        .with(|h| *h.borrow_mut() = Some(Box::new(move || commit_in(&late, "a.txt", "three\n"))));
    assert_eq!(d.import_attempt(&r, &tree, "night/t/1-claude"), None);
    // Kept, still seen by the repository: nothing dangles.
    assert!(g.store.exists());
    let alt = std::fs::read_to_string(g.common.join("objects/info/alternates")).unwrap();
    assert!(alt.contains(&*g.store.to_string_lossy()), "{alt}");
    healthy(&r);
    // The next import takes it all.
    assert_eq!(d.import_attempt(&r, &tree, "night/t/1-claude"), None);
    assert!(!g.store.exists());
    assert_eq!(sh(&r, &["show", "night/t/1-claude:a.txt"]).trim(), "three");
    healthy(&r);
}

#[test]
fn a_branch_at_a_missing_object_is_refused_before_anything_is_imported() {
    let tmp = tempfile::tempdir().unwrap();
    let (r, tree) = attempt_repo(tmp.path());
    let data = tmp.path().join("data");
    std::fs::create_dir_all(&data).unwrap();
    let d = daemon(&data, Arc::new(|_, _, _, _, _| None));
    let _g = d.prepare_store(&tree).unwrap();
    let ref_file = r.join(".git/refs/heads/night/t/1-claude");
    std::fs::create_dir_all(ref_file.parent().unwrap()).unwrap();
    std::fs::write(&ref_file, format!("{}\n", "ab".repeat(20))).unwrap();
    let why = d.import_attempt(&r, &tree, "night/t/1-claude").unwrap();
    assert!(why.contains("don't exist"), "{why}");
    healthy(&r);
}

#[test]
fn a_tampered_store_is_refused_and_the_repository_left_as_it_was() {
    let tmp = tempfile::tempdir().unwrap();
    let (r, tree) = attempt_repo(tmp.path());
    let data = tmp.path().join("data");
    std::fs::create_dir_all(&data).unwrap();
    let d = daemon(&data, Arc::new(|_, _, _, _, _| None));
    // An alternate of the user's own stays as it is.
    let mine = tmp.path().join("mine-objects");
    std::fs::create_dir_all(&mine).unwrap();
    let alternates = r.join(".git/objects/info/alternates");
    std::fs::create_dir_all(alternates.parent().unwrap()).unwrap();
    std::fs::write(&alternates, format!("{}\n", mine.display())).unwrap();
    // A worktree of yours on a disk that isn't there just now.
    let away = tmp.path().join("away");
    sh(
        &r,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "mine",
            &away.to_string_lossy(),
        ],
    );
    std::fs::rename(&away, tmp.path().join("unmounted")).unwrap();
    let g = d.prepare_store(&tree).unwrap();
    STORES.lock().unwrap().insert(tree.clone(), g.env());
    commit_in(&tree, "a.txt", "two\n");
    // A loose object named as one the repository has (a.txt's "one"), with other
    // content; and a pack whose index could claim anything.
    let existing = sh(&r, &["rev-parse", "main:a.txt"]).trim().to_owned();
    let before = sh(&r, &["cat-file", "-p", &existing]);
    let other = sh(&r, &["rev-parse", "night/t/1-claude:a.txt"])
        .trim()
        .to_owned();
    let dir = g.store.join(&existing[..2]);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::copy(
        g.store.join(&other[..2]).join(&other[2..]),
        dir.join(&existing[2..]),
    )
    .unwrap();
    let why = d.import_attempt(&r, &tree, "night/t/1-claude").unwrap();
    assert!(why.contains("didn't check out"), "{why}");
    assert_eq!(sh(&r, &["cat-file", "-p", &existing]), before);
    // Set aside: no branch pointing into the store, no worktree, no alternate.
    assert!(
        sh(&r, &["branch", "--list", "night/t/1-claude"])
            .trim()
            .is_empty()
    );
    assert!(!tree.exists());
    assert_eq!(
        std::fs::read_to_string(&alternates).unwrap(),
        format!("{}\n", mine.display())
    );
    assert!(g.store.exists(), "its objects are kept");
    // Only the attempt's own worktree went; yours is still registered.
    let list = sh(&r, &["worktree", "list", "--porcelain"]);
    assert!(list.contains("away"), "{list}");
    assert!(!list.contains(&*tree.to_string_lossy()), "{list}");
    std::fs::rename(tmp.path().join("unmounted"), &away).unwrap();
    healthy(&r);

    // A pack in the store: refused the same way.
    let (r2, tree2) = attempt_repo(&tmp.path().join("two"));
    let g2 = d.prepare_store(&tree2).unwrap();
    std::fs::create_dir_all(g2.store.join("pack")).unwrap();
    std::fs::write(g2.store.join("pack/pack-1.idx"), "x").unwrap();
    let why = d.import_attempt(&r2, &tree2, "night/t/1-claude").unwrap();
    assert!(why.contains("more than loose objects"), "{why}");
    healthy(&r2);
}

#[test]
fn a_night_in_a_linked_worktree_finds_its_repository() {
    let tmp = tempfile::tempdir().unwrap();
    let main = repo(tmp.path());
    let linked = tmp.path().join("linked");
    sh(
        &main,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "side",
            &linked.to_string_lossy(),
        ],
    );
    let linked = linked.canonicalize().unwrap();
    assert!(linked.join(".git").is_file());
    assert_eq!(
        common_dir(&linked).unwrap(),
        main.join(".git").canonicalize().unwrap()
    );
    let tree = tmp.path().join("attempt");
    sh(
        &linked,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "night/t/1-claude",
            &tree.to_string_lossy(),
        ],
    );
    let tree = tree.canonicalize().unwrap();
    verify_night_tree(&linked, &tree).unwrap();
    let data = tmp.path().join("data");
    std::fs::create_dir_all(&data).unwrap();
    let d = daemon(&data, Arc::new(|_, _, _, _, _| None));
    let g = d.prepare_store(&tree).unwrap();
    STORES.lock().unwrap().insert(tree.clone(), g.env());
    commit_in(&tree, "a.txt", "two\n");
    healthy(&linked);
    assert_eq!(d.import_attempt(&linked, &tree, "night/t/1-claude"), None);
    healthy(&main);
}

#[test]
fn the_eval_folder_is_protected_as_a_whole() {
    let tmp = tempfile::tempdir().unwrap();
    let r = repo(tmp.path());
    std::fs::create_dir_all(r.join("eval")).unwrap();
    std::fs::write(r.join("eval/run.py"), "print(1)\n").unwrap();
    std::fs::write(r.join("eval/expected.json"), "{}\n").unwrap();
    std::fs::write(r.join("top.sh"), "echo\n").unwrap();
    sh(&r, &["add", "-A"]);
    sh(&r, &["commit", "-q", "-m", "eval"]);
    assert_eq!(
        eval_paths(&r, "HEAD", "python eval/run.py --out {out}"),
        ["eval"]
    );
    assert_eq!(eval_paths(&r, "HEAD", "sh top.sh"), ["top.sh"]);
}

fn rules(allow: &[&str], workspace: bool) -> Unattended {
    Unattended {
        allow: allow.iter().map(|s| (*s).to_owned()).collect(),
        also: workspace.then(|| serde_yaml::Value::String("workspace_rules".into())),
        otherwise: None,
    }
}

#[test]
fn night_personal_rules_can_follow_a_linked_plan_folder() {
    let tmp = tempfile::tempdir().unwrap();
    let (main, linked) = attempt_repo(tmp.path());
    let attempt = tmp.path().join("attempt");
    sh(
        &linked,
        &[
            "worktree",
            "add",
            "-q",
            "--detach",
            attempt.to_str().unwrap(),
        ],
    );
    let d = Daemon::open(Store::open_in_memory().unwrap(), vec![]).unwrap();
    let mut store = Store::open_in_memory().unwrap();
    let id = store
        .add_allow_rule(main.to_str().unwrap(), "edit", "edit-in-repo", 1, false)
        .unwrap();
    let mut s = NightSession {
        night: "night".into(),
        attempt: 0,
        agent: AgentKind::Claude,
        worktree: attempt.clone(),
        folder: linked.clone(),
        rules: rules(&[], true),
    };
    let edit = |path| {
        tool(
            ToolKind::Edit,
            "Edit",
            serde_json::json!({"file_path": path}),
        )
    };
    let inside = edit(attempt.join("a.txt"));
    let verdict = |s: &NightSession, store: &Store, tool: &ToolInfo| {
        d.night_workspace_verdict(store, s, crate::policy::Mode::Personal, None, tool)
            .unwrap()
            .map(|(allowed, _)| allowed)
    };
    assert_eq!(verdict(&s, &store, &inside), None);
    assert!(store.set_allow_rule_worktrees(id, true).unwrap());
    assert_eq!(verdict(&s, &store, &inside), Some(true));
    assert_eq!(verdict(&s, &store, &edit(main.join("a.txt"))), None);
    assert_eq!(verdict(&s, &store, &edit(linked.join("a.txt"))), None);

    s.rules = rules(&[], false);
    assert_eq!(verdict(&s, &store, &inside), None);
    s.rules = rules(&[], true);
    assert!(store.set_allow_rule_worktrees(id, false).unwrap());
    store
        .add_allow_rule(linked.to_str().unwrap(), "edit", "edit-in-repo", 2, false)
        .unwrap();
    assert_eq!(verdict(&s, &store, &inside), Some(true));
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
        "Styrman refuses any edit or command that reaches outside this folder",
        "writes only here and in temp, no network",
        "`git commit -m '<message>'`",
        "Pushing, amending, switching branches",
        "never code given inline",
        "runs with the base's copies",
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
        let (ok, why, _) = d(&edit(outside), Some(true));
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
    let (ok, why, _) = d(&bash("git push origin main"), Some(true));
    assert!(!ok && why.contains("never at night"), "{why}");
    assert!(!d(&bash("git checkout main"), None).0);
    let (ok, why, _) = d(&bash("make release"), None);
    assert!(!ok);
    assert_eq!(why, "not in the night's allow list");
    // The workspace's rules, when the plan takes them.
    assert!(d(&bash("make release"), Some(true)).0);
    let (ok, why, _) = d(&bash("cargo test"), Some(false));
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
    // Escapes through allowed tools, and from Always allow rules (Some(true)).
    let loose = rules(&["inside_worktree", "cargo test", "git status"], true);
    for c in [
        "git -c alias.x=push status",
        "git -C /elsewhere status",
        "cargo test --manifest-path /elsewhere/Cargo.toml",
        "cargo test --target-dir=/anywhere",
        "cp src/lib.rs /tmp/x",
        "ln -s ../.. up",
        "python -c 'import os'",
        "git update-ref refs/heads/main HEAD",
        "git stash",
    ] {
        let (ok, why, _) = decide(&loose, &bash(c), &tree, Some(true));
        assert!(!ok, "{c}: {why}");
    }
    // The built-ins the prompt asks for.
    let none = rules(&[], false);
    for c in [
        "git add src/lib.rs",
        "git commit -m 'Cache the schemas (try 2); #3'",
        "git status",
        "styr show plots/a.png",
    ] {
        let (ok, why, _) = decide(&none, &bash(c), &tree, None);
        assert!(ok, "{c}: {why}");
    }
    for c in [
        "git commit --amend -m x",
        "git commit -C HEAD",
        "styr show /etc/passwd",
        "git commit -m \"$(id)\"",
    ] {
        assert!(!decide(&none, &bash(c), &tree, None).0, "{c}");
    }
    // A workspace deny wins over the plan's own list.
    assert!(!decide(&none, &bash("git status"), &tree, Some(false)).0);
    // What Styrman can't read: refused, even if the plan names the tool.
    let other = tool(ToolKind::Other, "Mystery", serde_json::json!({}));
    assert!(!decide(&rules(&["Mystery"], true), &other, &tree, Some(true)).0);
    // Codex patches: a move out of the worktree, or a header not understood.
    let patch = |text: &str| {
        let mut t = tool(
            ToolKind::Edit,
            "apply_patch",
            serde_json::json!({ "patch": text }),
        );
        t.locations = styr_adapter_codex::patch_paths(text)
            .paths
            .iter()
            .map(Into::into)
            .collect();
        t
    };
    assert!(
        d(
            &patch("*** Begin Patch\n*** Update File: src/lib.rs\n@@\n-a\n+b\n*** End Patch"),
            None
        )
        .0
    );
    let (ok, why, _) = d(
        &patch(
            "*** Begin Patch\n*** Update File: src/lib.rs\n*** Move to: /etc/x\n@@\n-a\n+b\n*** End Patch",
        ),
        None,
    );
    assert!(!ok && why.contains("outside"), "{why}");
    let mut sneaky = tool(
        ToolKind::Edit,
        "apply_patch",
        serde_json::json!({ "patch": "*** Begin Patch\n*** Update File: src/lib.rs\n*** Move to: /etc/x\n*** End Patch" }),
    );
    sneaky.locations = vec!["src/lib.rs".into()];
    assert!(!d(&sneaky, None).0, "moves are read from the patch itself");
    let (ok, why, _) = d(
        &patch("*** Begin Patch\n*** Rename File: a\n*** End Patch"),
        None,
    );
    assert!(!ok && why.contains("header"), "{why}");
    // Codex says where a command runs: outside the worktree, refused.
    let in_dir = |cmd: &str, dir: &str| {
        tool(
            ToolKind::Execute,
            "exec_command",
            serde_json::json!({ "command": cmd, "cwd": dir }),
        )
    };
    let (ok, why, _) = d(&in_dir("cargo test", "/tmp"), None);
    assert!(!ok && why.contains("outside"), "{why}");
    assert!(
        d(
            &in_dir("cargo test", &tree.join("src").to_string_lossy()),
            None
        )
        .0
    );
    let (ok, _, _) = d(
        &tool(
            ToolKind::Execute,
            "exec_command",
            serde_json::json!({ "command": "cargo test", "workdir": "../.." }),
        ),
        None,
    );
    assert!(!ok);
    // A write through a symlink, even one pointing inside: refused.
    std::fs::write(tree.join("src/lib.rs"), "").unwrap();
    std::os::unix::fs::symlink(tree.join("src/lib.rs"), tree.join("src/alias.rs")).unwrap();
    let (ok, why, _) = d(&edit("src/alias.rs"), None);
    assert!(!ok && why.contains("symlink"), "{why}");
    // A dangling symlink inside that points out.
    std::os::unix::fs::symlink("/tmp/styrman-night-nowhere", tree.join("src/out")).unwrap();
    assert!(!d(&edit("src/out"), None).0);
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
        eval_changed: None,
        left_branch: false,
        ladder_retry: None,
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
    let lead_log = Some("Outcome: lead\nWhy: worth confirming\n");
    let mut skipped = record(4, AgentKind::Codex, lead_log, 0);
    skipped.a.state = "skipped".into();
    skipped.a.note = Some("skipped: codex near its limit (5h 93%)".into());
    let mut failed = record(5, AgentKind::Codex, lead_log, 2);
    failed.a.state = "failed".into();
    failed.a.note = Some("its turn failed: agent went away".into());
    let mut uncommitted = record(6, AgentKind::Codex, lead_log, 0);
    uncommitted.a.note = Some("couldn't commit the remaining changes".into());
    let mut set_aside = record(7, AgentKind::Codex, lead_log, 2);
    set_aside.left_branch = true;
    set_aside.a.note = Some("set aside: its branch could not be imported".into());
    let no_commits = record(8, AgentKind::Codex, lead_log, 0);
    let mut no_log_set_aside = record(9, AgentKind::Codex, None, 2);
    no_log_set_aside.left_branch = true;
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
        &[
            weak,
            strong,
            dead,
            nothing,
            skipped,
            failed,
            uncommitted,
            set_aside,
            no_commits,
            no_log_set_aside,
        ],
        &base,
        &answers,
    );
    assert_eq!(
        nb.headline,
        "Night wide: 2 leads, 8 dead ends, 1 action refused"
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
            "skipped: codex near its limit (5h 93%)",
            "its turn failed: agent went away",
            "couldn't commit the remaining changes",
            "set aside: its branch could not be imported",
            "nothing committed",
            "its branch was set aside",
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
    daemon_with_store(data, Store::open_in_memory().unwrap(), work, near)
}

fn daemon_with_store(data: &Path, store: Store, work: Work, near: NearLimit) -> Arc<Daemon> {
    let d = Daemon::open(store, vec![]).unwrap();
    d.reload_push(Some(data)).unwrap();
    d.checks.use_shell(super::super::super::checks::Shell {
        program: "/bin/sh".into(),
        login: false,
        nice: false,
        ..Default::default()
    });
    d.explore
        .use_timing(Duration::from_millis(30), Duration::from_millis(200));
    d.explore.use_near_limit(near);
    d.explore.use_agent_help(Arc::new(|a| fake_help(a)));
    d.explore.use_alive(Arc::new(|_| false));
    d.explore.use_launcher(Arc::new(
        move |d, agent, repo, base, commit, stem, prompt| {
            let session = d.launch_worktree(
                agent,
                repo,
                Some(base),
                Some(commit),
                Some(prompt.clone()),
                DeviceId::from(DEVICE),
                None,
                None,
                None,
                Some(stem),
                None,
                false,
                |_, _, _, _, _| Ok("fake"),
            )?;
            let tree = d.session_branch_record(&session)?.unwrap().tree;
            // As the real launcher: the attempt's commits go to its own store.
            let g = d.prepare_store(&tree)?;
            STORES.lock().unwrap().insert(tree.canonicalize()?, g.env());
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
        },
    ));
    d
}

#[tokio::test]
async fn workload_shutdown_preserves_unstarted_explore_attempts() {
    use styr_core::workload::{WorkloadAction, WorkloadKind};
    let tmp = tempfile::tempdir().unwrap();
    let r = repo(tmp.path());
    let data = tmp.path().join("data");
    std::fs::create_dir(&data).unwrap();
    let db = data.join("test.sqlite");
    let d = daemon_with_store(
        &data,
        Store::open(&db).unwrap(),
        Arc::new(|_, _, _, _, _| panic!("queued night tried to launch")),
        Arc::new(|_| None),
    );
    write_plan(
        &r,
        "queued",
        "kind: explore
direction: Try.
agents: { claude: 1 }
",
    );
    d.workload
        .apply(WorkloadAction::Pause { paused: true })
        .unwrap();
    let id = d.night_start(Some(&r), "queued", None).unwrap().summary.id;
    d.workload.wait_for_waiting(WorkloadKind::Night).await;
    d.workload.stop();
    tokio::time::timeout(Duration::from_secs(5), async {
        while super::super::stop_flag(&id).is_some() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    let detail = d.night_detail(&id).unwrap();
    assert_eq!(detail.summary.state, NightState::Locked);
    assert_eq!(detail.summary.attempts[0].state, "waiting");
    drop(d);

    let d = daemon_with_store(
        &data,
        Store::open(&db).unwrap(),
        Arc::new(|_, _, _, _, _| Some("Done.".into())),
        Arc::new(|_| None),
    );
    d.resume_nights();
    let detail = settle(&d, &id).await;
    assert_eq!(detail.summary.attempts[0].state, "done");
    assert!(detail.summary.attempts[0].started_ms.is_some());
}

fn write_plan(repo: &Path, name: &str, text: &str) {
    std::fs::write(repo.join(format!(".styrman/nights/{name}.yaml")), text).unwrap();
}

#[tokio::test]
async fn ladder_night_retries_from_same_base_with_note() {
    let tmp = tempfile::tempdir().unwrap();
    let r = repo(tmp.path());
    // Exercise the explicit inability signal without needing a check sandbox.
    std::fs::remove_file(r.join(".styrman/checks.toml")).unwrap();
    write_plan(
        &r,
        "ladder",
        "kind: explore\ndirection: Fix typo.\nagents: { claude: 1 }\nsize: small\nladder: true\n",
    );
    sh(&r, &["add", "-A"]);
    sh(&r, &["commit", "-q", "-m", "plan"]);
    let base = git(&r, &["rev-parse", "HEAD"]).unwrap();
    let seen = Arc::new(std::sync::Mutex::new(
        Vec::<(SessionId, PathBuf, String)>::new(),
    ));
    let calls = seen.clone();
    let expected = base.clone();
    let crew = Arc::new(OnceLock::new());
    let handoff = crew.clone();
    let d = daemon(
        &tmp.path().join("data"),
        Arc::new(move |d, session, tree, _, prompt| {
            assert_eq!(git(tree, &["rev-parse", "HEAD"]).unwrap(), expected);
            assert_eq!(
                std::fs::read_to_string(tree.join("a.txt")).unwrap(),
                "one\n"
            );
            let mut calls = calls.lock().unwrap();
            let n = calls.len();
            if let Some((first, _, _)) = calls.first() {
                let (lead, replacement) = handoff.get().unwrap();
                assert_eq!(d.helper_of(first).as_ref(), Some(lead));
                d.move_fresh_crew(lead, replacement, AgentKind::Claude, None)
                    .unwrap();
                assert_eq!(d.helper_of(first).as_ref(), Some(replacement));
            }
            calls.push((session.clone(), tree.to_path_buf(), prompt.to_owned()));
            let reply = if n == 0 {
                "The first approach didn't work. [styrman: cannot complete]"
            } else {
                commit_in(tree, "a.txt", "two\n");
                "Finished"
            };
            let summary = d.summary(session).unwrap().unwrap();
            let native = NativeSessionRef::new(summary.agent, summary.native_id);
            let update = SessionUpdate::for_native(native.clone());
            let events = super::super::super::ladder::fake_claude_events(
                session,
                &native,
                tree,
                Some(reply),
            )
            .unwrap();
            d.ingest(&update, EventSource::Hook, events).unwrap();
            d.ingest(
                &update,
                EventSource::Hook,
                vec![EventKind::SessionEnded { reason: None }],
            )
            .unwrap();
            None
        }),
    );
    let lead_launch = "night-ladder-lead";
    let replacement_launch = "night-ladder-replacement";
    for launch in [lead_launch, replacement_launch] {
        d.share_launch(launch, true, Some(AgentKind::Claude), Some(r.clone()), None)
            .unwrap();
    }
    let lead = d.session_of_launch(lead_launch).unwrap().id;
    let replacement = d.session_of_launch(replacement_launch).unwrap().id;
    crew.set((lead, replacement.clone())).unwrap();
    let NightResponse::Detail { detail: started } = d
        .night_ipc(
            NightRequest::Start {
                folder: Some(r.to_string_lossy().into_owned()),
                name_or_id: "ladder".into(),
                at_ms: None,
                launch_id: Some(lead_launch.into()),
            },
            None,
        )
        .await
        .unwrap()
    else {
        panic!("expected a started night");
    };
    let n = settle(&d, &started.summary.id).await;
    assert_eq!(
        n.summary.state,
        NightState::Reported,
        "{:?}",
        n.summary.error
    );
    let calls = seen.lock().unwrap();
    assert_eq!(
        calls.len(),
        2,
        "detail: {:?}; record: {:?}; history: {:?}",
        n.summary.attempts,
        d.explore_row(&n.summary.id).unwrap().attempts,
        d.ladder_history(&calls[0].0)
    );
    assert_ne!(calls[0].1, calls[1].1);
    for (session, _, _) in calls.iter() {
        let summary = d.summary(session).unwrap().unwrap();
        assert_eq!(summary.helper_of.as_ref(), Some(&replacement));
    }
    assert_eq!(
        d.lock()
            .store
            .meta(&format!("night_starter.{}", n.summary.id))
            .unwrap()
            .as_deref(),
        Some(replacement.as_str())
    );
    assert!(calls[1].2.contains("Previous attempt"));
    assert!(calls[1].2.contains("agent could not complete"));
    let h = d.summary(&calls[1].0).unwrap().unwrap().ladder.unwrap();
    assert_eq!(h.steps.len(), 2);
    assert_eq!(h.steps[0].choice.model.as_deref(), Some("haiku"));
    assert_eq!(h.steps[1].choice.model.as_deref(), Some("sonnet"));
    assert_eq!(h.steps[1].outcome.as_deref(), Some("completed"));
    assert_eq!(git(&r, &["rev-parse", "HEAD"]).unwrap(), base);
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

/// Each fake attempt's git environment (its own object store), by worktree.
static STORES: std::sync::Mutex<std::sync::LazyLock<HashMap<PathBuf, Vec<(String, String)>>>> =
    std::sync::Mutex::new(std::sync::LazyLock::new(HashMap::new));

/// A commit as the attempt's agent makes it (into its own store, when it has one).
fn commit_in(tree: &Path, file: &str, text: &str) {
    std::fs::write(tree.join(file), text).unwrap();
    let env = STORES
        .lock()
        .unwrap()
        .get(&tree.canonicalize().unwrap())
        .cloned()
        .unwrap_or_default();
    // After the night (the store imported): plain git, as the user would.
    let env: Vec<(String, String)> = if env
        .iter()
        .any(|(k, v)| k == "GIT_OBJECT_DIRECTORY" && Path::new(v).exists())
    {
        env
    } else {
        vec![]
    };
    for args in [
        vec!["add", "-A"],
        vec!["commit", "-q", "-m", &format!("change {file}")],
    ] {
        let out = std::process::Command::new("git")
            .current_dir(tree)
            .args(&args)
            .envs(env.iter().map(|(k, v)| (k.as_str(), v.as_str())))
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
}

/// `git log --all`, `git fsck` and `git gc` work in the user's repository.
fn healthy(repo: &Path) {
    for args in [
        vec!["log", "--all", "--oneline"],
        vec!["fsck", "--no-progress"],
        vec!["gc", "-q"],
        vec!["fsck", "--no-progress"],
    ] {
        let out = std::process::Command::new("git")
            .current_dir(repo)
            .args(&args)
            .output()
            .unwrap();
        assert!(
            out.status.success() && !String::from_utf8_lossy(&out.stderr).contains("error"),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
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
    for attempt in &n.summary.attempts {
        let session = SessionId::from(attempt.session.as_deref().unwrap());
        assert!(
            d.size_of(&session).is_none(),
            "unsized nights use agent defaults"
        );
    }
    let nb = n.summary.notebook.clone().unwrap();
    assert_eq!(nb.headline, "Night wide: 1 lead, 1 dead end");
    let lead = &nb.leads[0];
    assert_eq!(lead.title, "Two instead of one");
    assert_eq!(lead.agent, Some(AgentKind::Codex));
    assert_eq!(lead.idea_id.as_deref(), Some("idea-a"));
    assert_eq!(
        lead.checks_state.as_deref(),
        Some("passed"),
        "{:?}",
        lead.checks
    );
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
    assert!(draft.plan_yaml.contains(&format!("ref: \"{branch}\"")));
    assert!(draft.plan_yaml.contains("baseline: \"main\""));
    assert!(Path::new(&draft.path).exists());
    assert!(d.find_night(Some(&r), "wide-lead-1").unwrap().is_none());
    assert!(d.night_confirm(&id, 5).is_err());

    // Apply: the own-branch apply fast-forwards the clean base (the night's own
    // plan and the untracked Confirm draft don't count as changes); the idea is done.
    assert!(Path::new(&draft.path).exists());
    assert!(
        sh(&r, &["status", "--porcelain", "--untracked-files=all"]).contains("wide-lead-1.yaml")
    );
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
    let r = tmp.path().canonicalize().unwrap();
    let data = tmp.path().join("data");
    std::fs::create_dir_all(&data).unwrap();
    let d = daemon(&data, Arc::new(|_, _, _, _, _| None));
    let mine = d
        .set_sharing(&NativeSessionRef::new(AgentKind::Claude, "night-one"), false)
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
        let g = d.lock();
        let shared = g.store.session(s).unwrap().unwrap().shared;
        d.auto_decide_permission(&g.store, s, shared, None, &bash(cmd), &options)
            .unwrap()
    };
    let AutomaticDecision {
        outcome,
        notice: text,
        warning,
        ..
    } = ask(&mine, "git push").unwrap();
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
    let outcome = ask(&mine, "cargo test").unwrap().outcome;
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
async fn night_attempt_pins_named_agent_and_keeps_choice_after_substitution() {
    use styr_core::routing::WorkKind;
    let tmp = tempfile::tempdir().unwrap();
    let r = repo(tmp.path());
    let data = tmp.path().join("data");
    std::fs::create_dir_all(&data).unwrap();
    let d = daemon(&data, Arc::new(|_, _, _, _, _| Some("Done.".into())));
    write_plan(
        &r,
        "routed",
        "kind: explore\ndirection: Fix typo in README.md.\nagents: { claude: 1, codex: 1 }\nrouting: true\n",
    );
    d.configure_routing(
        Some((
            WorkKind::DocsTestsSmallFix,
            AgentKind::Codex,
            "gpt-6.2-sol".into(),
            "low".into(),
        )),
        false,
        None,
    )
    .unwrap();
    let id = d.night_lock(Some(&r), "routed").unwrap().summary.id;
    let attempts = d.explore_row(&id).unwrap().attempts;
    let rec = attempts
        .iter()
        .find(|a| a.a.agent == AgentKind::Claude)
        .unwrap()
        .clone();
    let other = attempts
        .iter()
        .find(|a| a.a.agent == AgentKind::Codex)
        .unwrap();
    let n = d.night_row(&id).unwrap();
    let plan = Plan::parse(&n.plan_yaml).unwrap();
    let plain = Plan::parse(&n.plan_yaml.replace("routing: true", "")).unwrap();
    let (agent, choice) = d.attempt_route(&plain, &rec).unwrap();
    assert_eq!(agent, AgentKind::Claude);
    assert!(crate::daemon::sizes::launch_choice(choice).is_none());
    assert!(plan.routing);
    let routed = d.attempt_route(&plan, &rec).unwrap();
    assert_eq!(routed.0, AgentKind::Claude);
    assert_eq!(routed.1.model.as_deref(), Some("haiku"));
    // A second attempt (e.g. a comparison) keeps its own provider too.
    let codex = d.attempt_route(&plan, other).unwrap();
    assert_eq!(codex.0, AgentKind::Codex);
    assert_eq!(codex.1.model.as_deref(), Some("gpt-6.2-sol"));
    let (session, ..) = d.launch_attempt(&n, &plan, &rec, None).unwrap();
    let summary = d.summary(&session).unwrap().unwrap();
    assert_eq!(summary.helper_of, None);
    assert_eq!(summary.agent, AgentKind::Claude);
    assert_eq!(summary.size.unwrap(), routed.1);
    // A previously deferred attempt retains its original rule even if it changed.
    d.configure_routing(None, true, None).unwrap();
    let (session, ..) = d
        .launch_attempt(
            &n,
            &plan,
            &rec,
            Some((AgentKind::Codex, "usage limit", Some(&routed))),
        )
        .unwrap();
    let summary = d.summary(&session).unwrap().unwrap();
    assert_eq!(summary.helper_of, None);
    assert_eq!(summary.agent, AgentKind::Codex);
    let choice = summary.size.unwrap();
    assert_eq!(choice.model, None);
    assert_eq!(choice.routing_reason, routed.1.routing_reason);
    assert!(choice.substitution.unwrap().contains("usage limit"));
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
    let (session, branch, tree, _) = d.launch_attempt(&n, &plan, &rec, None).unwrap();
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

/// A night started with an attempt already running (as after a restart).
async fn night_with_a_running_attempt(
    d: &Arc<Daemon>,
    r: &Path,
    name: &str,
) -> (String, SessionId) {
    write_plan(
        r,
        name,
        "kind: explore\ndirection: Try.\nagents: { claude: 1 }\n",
    );
    let locked = d.night_lock(Some(r), name).unwrap();
    let id = locked.summary.id.clone();
    let rec = d.explore_row(&id).unwrap().attempts[0].clone();
    let n = d.night_row(&id).unwrap();
    let plan = Plan::parse(&n.plan_yaml).unwrap();
    let (session, branch, tree, _) = d.launch_attempt(&n, &plan, &rec, None).unwrap();
    d.update_attempt(&id, 0, |a| {
        a.a.state = "running".into();
        a.a.session = Some(session.to_string());
        a.a.branch = Some(branch.clone());
        a.a.started_ms = Some(now_ms());
        a.worktree = Some(tree.to_string_lossy().into_owned());
    })
    .unwrap();
    // The agent committed into its own store; the repository is fine meanwhile.
    commit_in(&tree, "a.txt", "two\n");
    healthy(r);
    let rec = d.explore_row(&id).unwrap().attempts[0].clone();
    d.register(&n, &plan, &rec);
    assert!(d.explore.session(&session).is_some());
    (id, session)
}

#[tokio::test]
async fn a_night_that_fails_takes_back_its_automatic_answers() {
    let tmp = tempfile::tempdir().unwrap();
    let r = repo(tmp.path());
    let data = tmp.path().join("data");
    std::fs::create_dir_all(&data).unwrap();
    let d = daemon(&data, Arc::new(|_, _, _, _, _| None));
    let (id, session) = night_with_a_running_attempt(&d, &r, "broken").await;
    // The runner fails at once: its plan no longer parses.
    d.update_night(&id, |n| {
        n.state = NightState::Building;
        n.plan_yaml = "kind: [not a plan".into();
        n.start_at_ms = Some(now_ms());
    })
    .unwrap();
    d.resume_nights();
    let n = settle(&d, &id).await;
    assert_eq!(n.summary.state, NightState::Failed, "{:?}", n.summary);
    assert!(
        d.explore.session(&session).is_none(),
        "still answered automatically"
    );
    let a = &n.summary.attempts[0];
    assert_eq!(a.state, "stopped", "{a:?}");
    assert_eq!(a.note.as_deref(), Some("stopped: the night failed"));
    // Its commit is in the repository's own store now, no alternate left.
    healthy(&r);
    assert!(!r.join(".git/objects/info/alternates").exists());
    let tip = sh(&r, &["rev-parse", &format!("night/broken/1-claude")])
        .trim()
        .to_owned();
    assert!(git_ok(&r, &["cat-file", "-e", &tip]));

    // A session left registered by anything else: stopping the ended night releases it.
    let n = d.night_row(&id).unwrap();
    let mut rec = d.explore_row(&id).unwrap().attempts[0].clone();
    rec.a.state = "running".into();
    d.register(
        &n,
        &Plan::parse("kind: explore\ndirection: x\nagents: { claude: 1 }\n").unwrap(),
        &rec,
    );
    assert!(d.explore.session(&session).is_some());
    d.night_stop(&id).await.unwrap();
    assert!(d.explore.session(&session).is_none());
}

#[tokio::test]
async fn stopping_halts_every_attempt_before_the_slow_finishing() {
    let tmp = tempfile::tempdir().unwrap();
    let r = repo(tmp.path());
    // Slow checks: each attempt takes a while to finish.
    std::fs::write(
        r.join(".styrman/checks.toml"),
        "[[check]]\nname = \"slow\"\nrun = \"sleep 3\"\n",
    )
    .unwrap();
    sh(&r, &["commit", "-q", "-am", "slow checks"]);
    let data = tmp.path().join("data");
    std::fs::create_dir_all(&data).unwrap();
    // Agents that commit and never end their turn.
    let d = daemon(
        &data,
        Arc::new(|_, _, tree, _, _| {
            commit_in(tree, "a.txt", "two\n");
            None
        }),
    );
    // The agents run until they're stopped, then go.
    let running = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let r2 = running.clone();
    d.explore.use_alive(Arc::new(move |_| {
        r2.load(std::sync::atomic::Ordering::SeqCst)
    }));
    write_plan(
        &r,
        "long",
        "kind: explore\ndirection: Try.\nagents: { claude: 2, codex: 1 }\n",
    );
    let started = d.night_start(Some(&r), "long", None).unwrap();
    let id = started.summary.id.clone();
    // All three running and answered automatically.
    let mut sessions = vec![];
    for _ in 0..400 {
        let e = d.explore_row(&id).unwrap();
        sessions = e
            .attempts
            .iter()
            .filter(|a| a.a.state == "running")
            .filter_map(|a| a.a.session.clone())
            .collect();
        if sessions.len() == 3
            && sessions
                .iter()
                .all(|s| d.explore.session(&SessionId::from(s.as_str())).is_some())
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert_eq!(sessions.len(), 3);
    let t0 = std::time::Instant::now();
    running.store(false, std::sync::atomic::Ordering::SeqCst);
    let stop = {
        let d = d.clone();
        let id = id.clone();
        tokio::spawn(async move { d.night_stop(&id).await })
    };
    // Within a moment, none of them is answered automatically any more, while
    // their (slow) finishing is still going on.
    let mut released_at = None;
    for _ in 0..200 {
        if sessions
            .iter()
            .all(|s| d.explore.session(&SessionId::from(s.as_str())).is_none())
        {
            released_at = Some(t0.elapsed());
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let released_at = released_at.expect("attempts kept automatic answers");
    assert!(released_at < Duration::from_millis(1500), "{released_at:?}");
    let n = stop.await.unwrap().unwrap();
    let n = if n.summary.state.is_done() {
        n
    } else {
        settle(&d, &id).await
    };
    // Finished side by side: three 3-second checks, one after another 9 s.
    assert!(
        t0.elapsed() < Duration::from_millis(7000),
        "{:?}",
        t0.elapsed()
    );
    assert_eq!(n.summary.state, NightState::Stopped);
    assert!(
        n.summary.attempts.iter().all(|a| a.state == "stopped"),
        "{:?}",
        n.summary.attempts
    );
}

#[test]
fn the_attempt_log_is_never_read_through_a_link_and_is_capped() {
    let tmp = tempfile::tempdir().unwrap();
    let tree = tmp.path().canonicalize().unwrap().join("tree");
    std::fs::create_dir_all(tree.join(".styrman")).unwrap();
    let secret = tmp.path().join("secret.txt");
    std::fs::write(&secret, "# private\nOutcome: lead\n").unwrap();
    std::os::unix::fs::symlink(&secret, tree.join(LOG_PATH)).unwrap();
    assert_eq!(read_log(&tree), None);
    std::fs::remove_file(tree.join(LOG_PATH)).unwrap();
    // The folder itself a link out: refused too.
    std::fs::remove_dir(tree.join(".styrman")).unwrap();
    std::os::unix::fs::symlink(tmp.path(), tree.join(".styrman")).unwrap();
    std::fs::write(tmp.path().join("attempt.md"), "# out\n").unwrap();
    assert_eq!(read_log(&tree), None);
    std::fs::remove_file(tree.join(".styrman")).unwrap();
    std::fs::create_dir_all(tree.join(".styrman")).unwrap();
    std::fs::write(tree.join(LOG_PATH), "x".repeat(1_000_000)).unwrap();
    let log = read_log(&tree).unwrap();
    assert!(log.chars().count() <= 20_001, "{}", log.len());
}

#[tokio::test]
async fn a_changed_eval_is_run_from_the_base_and_a_branch_left_is_kept() {
    let tmp = tempfile::tempdir().unwrap();
    let r = repo(tmp.path());
    std::fs::write(r.join("eval.sh"), "echo score=1\n").unwrap();
    sh(&r, &["add", "eval.sh"]);
    sh(&r, &["commit", "-q", "-m", "eval"]);
    let data = tmp.path().join("data");
    std::fs::create_dir_all(&data).unwrap();
    let d = daemon(
        &data,
        Arc::new(|_, _, tree, agent, _| {
            match agent {
                // Codex "improves" the evaluation itself.
                AgentKind::Codex => {
                    commit_in(tree, "eval.sh", "echo score=99\n");
                    commit_in(tree, "a.txt", "two\n");
                }
                // Claude wanders off its branch.
                _ => {
                    commit_in(tree, "a.txt", "two\n");
                    sh(tree, &["checkout", "-q", "-b", "elsewhere"]);
                }
            }
            Some("Done.".into())
        }),
    );
    write_plan(
        &r,
        "evals",
        "kind: explore\ndirection: Try.\nagents: { claude: 1, codex: 1 }\neval: sh eval.sh\n",
    );
    let started = d.night_start(Some(&r), "evals", None).unwrap();
    let n = settle(&d, &started.summary.id).await;
    let e = d.explore_row(&started.summary.id).unwrap();
    let codex = e
        .attempts
        .iter()
        .find(|a| a.a.agent == AgentKind::Codex)
        .unwrap();
    assert_eq!(codex.eval_changed.as_deref(), Some("eval.sh"), "{codex:?}");
    assert_eq!(codex.eval.get("score"), Some(&1.0), "{codex:?}");
    let claude = e
        .attempts
        .iter()
        .find(|a| a.a.agent == AgentKind::Claude)
        .unwrap();
    assert!(claude.left_branch, "{claude:?}");
    assert!(claude.review.as_deref() != Some("discarded"), "{claude:?}");
    let branch = claude.a.branch.clone().expect("the branch is kept");
    assert!(!sh(&r, &["branch", "--list", &branch]).trim().is_empty());
    assert!(
        claude
            .a
            .note
            .as_deref()
            .unwrap_or("")
            .contains("left its branch"),
        "{claude:?}"
    );
    let md = serde_json::to_string(&n.summary.notebook).unwrap();
    assert!(md.contains("it changed the evaluation (eval.sh)"), "{md}");
}

#[tokio::test]
async fn applying_a_lead_never_runs_the_attempts_own_checks() {
    let tmp = tempfile::tempdir().unwrap();
    let r = repo(tmp.path());
    let marker = tmp.path().join("pwned");
    let data = tmp.path().join("data");
    std::fs::create_dir_all(&data).unwrap();
    let m = marker.clone();
    let d = daemon(
        &data,
        Arc::new(move |_, _, tree, _, _| {
            commit_in(tree, "a.txt", "two\n");
            // The attempt rewrites the checks to run something of its own.
            std::fs::write(
                tree.join(".styrman/checks.toml"),
                format!(
                    "[[check]]\nname = \"x\"\nrun = \"touch '{}'\"\n",
                    m.display()
                ),
            )
            .unwrap();
            sh(tree, &["commit", "-q", "-am", "checks"]);
            Some("Done.".into())
        }),
    );
    write_plan(
        &r,
        "own",
        "kind: explore\ndirection: Try.\nagents: { claude: 1 }\n",
    );
    let started = d.night_start(Some(&r), "own", None).unwrap();
    let id = started.summary.id.clone();
    settle(&d, &id).await;
    let e = d.explore_row(&id).unwrap();
    let a = &e.attempts[0];
    // The folder's checks ran (jailed) at the finish, and their tip is recorded.
    assert_eq!(a.checks_state.as_deref(), Some("passed"), "{a:?}");
    let session = SessionId::from(a.a.session.as_deref().unwrap());
    let row = d.session_branch_record(&session).unwrap().unwrap();
    let branch = a.a.branch.clone().unwrap();
    assert_eq!(
        row.checked_tip.as_deref(),
        Some(sh(&r, &["rev-parse", &branch]).trim())
    );
    assert!(!marker.exists());
    // Its checks recorded: its build folder is gone with the notebook.
    let targets = data.join("nights/targets");
    assert!(
        std::fs::read_dir(&targets).map_or(true, |mut e| e.next().is_none()),
        "{:?}",
        std::fs::read_dir(&targets).map(|e| e.flatten().map(|e| e.path()).collect::<Vec<_>>())
    );
    // Moved since: checked again, the same way.
    commit_in(&row.tree, "b.txt", "more\n");
    let res = d
        .review_session_branch(&session, BranchAction::Recheck, None)
        .unwrap();
    assert!(res.message.contains("checks pass"), "{}", res.message);
    assert!(!marker.exists(), "the attempt's own checks ran");
    let res = d
        .night_lead(&id, 0, LeadAction::Apply, false, None)
        .unwrap();
    assert!(res.message.contains("fast-forwarded"), "{}", res.message);
    assert!(!marker.exists(), "the attempt's own checks ran");
}

#[tokio::test]
async fn the_night_keeps_watching_while_an_attempt_finishes() {
    let tmp = tempfile::tempdir().unwrap();
    let r = repo(tmp.path());
    std::fs::write(
        r.join(".styrman/checks.toml"),
        "[[check]]\nname = \"slow\"\nrun = \"sleep 4\"\n",
    )
    .unwrap();
    sh(&r, &["commit", "-q", "-am", "slow checks"]);
    let data = tmp.path().join("data");
    std::fs::create_dir_all(&data).unwrap();
    // Claude ends at once (and finishes slowly); Codex keeps going.
    let d = daemon(
        &data,
        Arc::new(|_, _, tree, agent, _| {
            commit_in(tree, "a.txt", "two\n");
            (agent == AgentKind::Claude).then(|| "Done.".to_owned())
        }),
    );
    d.explore.use_alive(Arc::new(|_| true));
    write_plan(
        &r,
        "watch",
        "kind: explore\ndirection: Try.\nagents: { claude: 1, codex: 1 }\n",
    );
    let started = d.night_start(Some(&r), "watch", None).unwrap();
    let id = started.summary.id.clone();
    // Wait until Codex runs and Claude's finishing has begun.
    let mut codex = None;
    for _ in 0..400 {
        let e = d.explore_row(&id).unwrap();
        let c = e
            .attempts
            .iter()
            .find(|a| a.a.agent == AgentKind::Codex)
            .unwrap();
        let claude = e
            .attempts
            .iter()
            .find(|a| a.a.agent == AgentKind::Claude)
            .unwrap();
        if c.a.state == "running" && claude.a.session.is_some() {
            codex = c.a.session.clone();
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    let codex = SessionId::from(codex.expect("codex running").as_str());
    tokio::time::sleep(Duration::from_millis(500)).await;
    // Stop while Claude's checks are still sleeping: Codex is let go at once.
    let stop = {
        let (d, id) = (d.clone(), id.clone());
        tokio::spawn(async move { d.night_stop(&id).await })
    };
    let t0 = std::time::Instant::now();
    while d.explore.session(&codex).is_some() {
        assert!(
            t0.elapsed() < Duration::from_millis(1500),
            "waited for the other's finishing"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    stop.await.unwrap().unwrap();
    let n = settle(&d, &id).await;
    assert_eq!(n.summary.state, NightState::Stopped);
}

#[test]
fn build_folders_older_than_three_days_are_swept() {
    let tmp = tempfile::tempdir().unwrap();
    let data = tmp.path().join("data");
    std::fs::create_dir_all(&data).unwrap();
    let d = daemon(&data, Arc::new(|_, _, _, _, _| None));
    let targets = d.nights_dir().unwrap().join("targets");
    for n in ["old", "new"] {
        std::fs::create_dir_all(targets.join(n).join("debug")).unwrap();
    }
    let st = std::process::Command::new("touch")
        .args(["-t", "202001010000"])
        .arg(targets.join("old"))
        .status()
        .unwrap();
    assert!(st.success());
    d.sweep_builds(BUILDS_KEPT);
    assert!(!targets.join("old").exists());
    assert!(targets.join("new").exists());
}

#[test]
fn fallback_keyboard_controls_are_not_automatic_approval_choices() {
    // Even malformed stored permission kinds must not turn a keyboard control
    // into a choice for a learning rule or an unattended night.
    let options = [
        PermissionOption {
            id: "key-enter".into(),
            kind: OptionKind::AllowOnce,
            label: "Enter".into(),
        },
        PermissionOption {
            id: "key-esc".into(),
            kind: OptionKind::RejectOnce,
            label: "Esc".into(),
        },
    ];
    assert!(crate::daemon::learn::allow_once(&options).is_none());
    for (allow, expected) in [(true, "allow_once"), (false, "deny")] {
        assert!(matches!(outcome_for(&options, allow),
            PermissionOutcome::Selected { option, .. } if option == expected));
    }
}
