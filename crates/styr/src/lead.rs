use anyhow::{Context, Result, bail};
use clap::Subcommand;
use std::path::{Path, PathBuf};
use std::time::Duration;
use styr_core::ids::{AgentKind, SessionId};
use styr_core::ipc::{Client, Request, Response};
use styr_core::lead_wait::{LeadWait, LeadWaitAction, LeadWaitOutcome, LeadWaitState};
use styr_core::paths::Paths;

const PLAYBOOK: &str = include_str!("../../../docs/lead.md");

#[derive(Subcommand)]
pub(crate) enum LeadCmd {
    /// Be woken with one message when helpers and check runs are done, failed or
    /// cancelled; end your turn after it. Without arguments: show the wait.
    Wait {
        /// Helper sessions to wait for: ids from `styr status` (or a unique part).
        helpers: Vec<String>,
        /// A check run to wait for: its id from `styr workload`, or the folder of a
        /// repository whose checks are running or queued. Repeat for more.
        #[arg(long = "check", value_name = "RUN|FOLDER")]
        checks: Vec<String>,
        /// Wake by then with whatever there is (e.g. 45m, 4h, 2d). Default: 4h.
        #[arg(long, value_parser = timeout_secs)]
        timeout: Option<u64>,
        /// Wake at the first failed or cancelled result.
        #[arg(long)]
        fail_fast: bool,
        /// Stop waiting; nothing will wake the Lead.
        #[arg(long, conflicts_with_all = ["helpers", "checks", "timeout", "fail_fast"])]
        cancel: bool,
        /// Another Lead session (from your own terminal).
        #[arg(long)]
        session: Option<String>,
    },
}

fn timeout_secs(value: &str) -> std::result::Result<u64, String> {
    let error = || "expected a duration such as 45m, 4h or 2d".to_owned();
    let digits = value.trim_end_matches(|c: char| !c.is_ascii_digit());
    let unit = match &value[digits.len()..] {
        "s" => 1,
        "m" => 60,
        "h" => 3600,
        "d" => 86_400,
        _ => return Err(error()),
    };
    digits
        .parse::<u64>()
        .ok()
        .and_then(|n| n.checked_mul(unit))
        .ok_or_else(error)
}

fn wait_action(
    helpers: Vec<String>,
    checks: Vec<String>,
    timeout_secs: Option<u64>,
    fail_fast: bool,
    cancel: bool,
) -> Result<LeadWaitAction> {
    if cancel {
        return Ok(LeadWaitAction::Cancel);
    }
    if helpers.is_empty() && checks.is_empty() {
        if timeout_secs.is_some() || fail_fast {
            bail!("say what to wait for: helper sessions, or --check <run>");
        }
        return Ok(LeadWaitAction::Show);
    }
    // The daemon has another working directory: send folders whole.
    let checks = checks
        .into_iter()
        .map(|check| match std::fs::canonicalize(&check) {
            Ok(path) if path.is_dir() => path.to_string_lossy().into_owned(),
            _ => check,
        })
        .collect();
    Ok(LeadWaitAction::Start {
        helpers,
        checks,
        timeout_secs,
        fail_fast,
    })
}

pub(crate) fn command(action: LeadCmd) -> Result<()> {
    let LeadCmd::Wait {
        helpers,
        checks,
        timeout,
        fail_fast,
        cancel,
        session,
    } = action;
    let Response::LeadWait { wait } = crate::call(Request::LeadWait {
        action: wait_action(helpers, checks, timeout, fail_fast, cancel)?,
        session: session.as_deref().map(SessionId::from),
        launch_id: crate::launch_id(),
    })?
    else {
        bail!("unexpected response");
    };
    match wait {
        Some(wait) => print!("{}", render_wait(&wait, crate::now_ms())),
        None => println!("Not waiting for anything."),
    }
    Ok(())
}

fn render_wait(wait: &LeadWait, now: i64) -> String {
    let open = |i: &&styr_core::lead_wait::LeadWaitItem| i.outcome == LeadWaitOutcome::Pending;
    let mut out = match wait.state {
        LeadWaitState::Waiting => {
            let minutes = (wait.deadline_ms - now).max(0) / 60_000;
            let left = if minutes >= 120 {
                format!("{} h", minutes / 60)
            } else {
                format!("{minutes} min")
            };
            if wait.items.iter().any(|i| open(&i)) {
                format!(
                    "Waiting for {} of {} results. End your turn: Styrman wakes you with all of them, or in {left} with what there is.\n",
                    wait.items.iter().filter(open).count(),
                    wait.items.len()
                )
            } else {
                "All results are in. End your turn: Styrman wakes you with them.\n".into()
            }
        }
        LeadWaitState::Sending => {
            "The results are on their way to the Lead. `styr lead wait --cancel` still stops them.\n".into()
        }
        LeadWaitState::Woken => "The Lead was sent these results.\n".into(),
        LeadWaitState::Expired => "The deadline passed; the Lead was sent what there was.\n".into(),
        LeadWaitState::Cancelled => format!(
            "Not waiting: {}.\n",
            wait.note.as_deref().unwrap_or("cancelled")
        ),
    };
    for item in &wait.items {
        let outcome = match item.outcome {
            LeadWaitOutcome::Pending => "open",
            LeadWaitOutcome::Done => "done",
            LeadWaitOutcome::Failed => "failed",
            LeadWaitOutcome::Cancelled => "cancelled",
        };
        out += &format!("  {outcome:9}  {}  {}", item.label, item.id);
        if let Some(detail) = &item.detail {
            out += &format!("  {detail}");
        }
        out.push('\n');
    }
    out
}

fn launch_request(
    cwd: PathBuf,
    agent: AgentKind,
    name: Option<String>,
    force: bool,
    replace: bool,
    replaces: Option<SessionId>,
    cmux_workspace: Option<String>,
    data_dir: &Path,
) -> Request {
    let notes = data_dir.join("lead/notes.md");
    Request::StartLead {
        agent,
        cwd,
        name,
        prompt: format!(
            "{}\n\nFor this Styrman instance, your notes file is `{}`.",
            PLAYBOOK.trim_end(),
            notes.display()
        ),
        cmux_workspace,
        force,
        replace,
        replaces,
    }
}

/// `y`/`yes` (any case) confirms; anything else, including nothing, declines.
fn confirmed(answer: &str) -> bool {
    matches!(answer.trim().to_ascii_lowercase().as_str(), "y" | "yes")
}

fn ask_replace() -> bool {
    use std::io::{IsTerminal, Write};
    if !(std::io::stdin().is_terminal() && std::io::stdout().is_terminal()) {
        return false;
    }
    print!("Start a fresh Lead? The current one writes a handoff note and stops. [y/N] ");
    let _ = std::io::stdout().flush();
    let mut answer = String::new();
    std::io::stdin().read_line(&mut answer).is_ok() && confirmed(&answer)
}

pub(crate) fn run(
    dir: Option<PathBuf>,
    agent: AgentKind,
    name: Option<String>,
    force: bool,
    replace: bool,
) -> Result<()> {
    let cwd = match dir {
        Some(dir) => std::path::absolute(dir)?,
        None => std::env::var_os("HOME")
            .map(PathBuf::from)
            .context("HOME is not set")?,
    };
    let paths = Paths::resolve();
    let workspace = std::env::var("CMUX_WORKSPACE_ID").ok();
    let send = |replace: bool, replaces: Option<SessionId>| {
        let request = launch_request(
            cwd.clone(),
            agent,
            name.clone(),
            force,
            replace,
            replaces,
            workspace.clone(),
            &paths.data_dir,
        );
        Client::new(&paths.socket)
            .with_timeout(Some(Duration::from_secs(150)))
            .call(&request)
    };
    let mut response = send(replace, None)?;
    // Replace exactly the Lead the owner was asked about.
    if let Response::LeadAlreadyLive { session } = &response
        && !replace
        && ask_replace()
    {
        response = send(true, Some(session.clone()))?;
    }
    match response {
        Response::LeadAlreadyLive { session } => {
            println!(
                "Lead is already live ({session}). `styr lead --replace` starts a fresh one (the current one writes a handoff note and stops); `styr lead --new` starts another beside it."
            );
        }
        Response::SessionStarting { session, .. } => {
            println!("started Lead ({session}), shared with your phone");
        }
        other => bail!("unexpected Lead response: {other:?}"),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[test]
    fn replace_flag_and_confirmation() {
        let cli = crate::Cli::try_parse_from(["styr", "lead", "--replace"]).unwrap();
        assert!(matches!(cli.cmd, crate::Cmd::Lead { replace: true, new: false, .. }));
        assert!(crate::Cli::try_parse_from(["styr", "lead", "--replace", "--new"]).is_err());
        let request = launch_request(
            "/repo".into(),
            AgentKind::Claude,
            None,
            false,
            true,
            Some(SessionId::from("L1")),
            None,
            Path::new("/data"),
        );
        assert!(matches!(request, Request::StartLead { replace: true, force: false, replaces: Some(_), .. }));
        assert!(confirmed("y\n") && confirmed(" YES "));
        assert!(!confirmed("") && !confirmed("n") && !confirmed("yep"));
    }

    #[test]
    fn lead_command_builds_the_first_prompt_and_launch_request() {
        let cli = crate::Cli::try_parse_from(["styr", "lead"]).unwrap();
        assert!(
            matches!(cli.cmd, crate::Cmd::Lead { action: None, dir: None, agent, name: None, new: false, replace: false } if agent == "claude")
        );
        let cli = crate::Cli::try_parse_from([
            "styr", "lead", "-C", "/repo", "--agent", "codex", "--name", "Captain", "--new",
        ])
        .unwrap();
        let crate::Cmd::Lead {
            action: None,
            dir: Some(dir),
            agent,
            name,
            new,
            replace: false,
        } = cli.cmd
        else {
            panic!("expected Lead options");
        };
        let request = launch_request(
            dir,
            agent.parse().unwrap(),
            name,
            new,
            false,
            None,
            Some("workspace".into()),
            Path::new("/data"),
        );
        let Request::StartLead {
            agent,
            cwd,
            name,
            prompt,
            cmux_workspace,
            force,
            replace,
            replaces,
        } = request
        else {
            panic!("expected a Lead launch request");
        };
        assert_eq!(agent, AgentKind::Codex);
        assert_eq!(cwd, Path::new("/repo"));
        assert_eq!(name.as_deref(), Some("Captain"));
        assert_eq!(cmux_workspace.as_deref(), Some("workspace"));
        assert!(force);
        assert!(!replace && replaces.is_none());
        assert!(prompt.starts_with(PLAYBOOK.trim_end()));
        assert!(prompt.contains("/data/lead/notes.md"));
        assert!(crate::Cli::try_parse_from(["styr", "lead", "--agent", "pty"]).is_err());
    }

    fn wait_args(args: &[&str]) -> Result<LeadWaitAction> {
        let cli = crate::Cli::try_parse_from(["styr", "lead", "wait"].iter().chain(args))?;
        let crate::Cmd::Lead {
            action:
                Some(LeadCmd::Wait {
                    helpers,
                    checks,
                    timeout,
                    fail_fast,
                    cancel,
                    ..
                }),
            ..
        } = cli.cmd
        else {
            bail!("not a wait");
        };
        wait_action(helpers, checks, timeout, fail_fast, cancel)
    }

    #[test]
    fn lead_wait_command_builds_its_action() {
        assert_eq!(wait_args(&[]).unwrap(), LeadWaitAction::Show);
        assert_eq!(wait_args(&["--cancel"]).unwrap(), LeadWaitAction::Cancel);
        assert_eq!(
            wait_args(&["01HX", "01HY", "--check", "run-z", "--timeout", "90m"]).unwrap(),
            LeadWaitAction::Start {
                helpers: vec!["01HX".into(), "01HY".into()],
                checks: vec!["run-z".into()],
                timeout_secs: Some(5400),
                fail_fast: false,
            }
        );
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().to_str().unwrap();
        assert_eq!(
            wait_args(&["--check", path, "--fail-fast"]).unwrap(),
            LeadWaitAction::Start {
                helpers: vec![],
                checks: vec![
                    folder
                        .path()
                        .canonicalize()
                        .unwrap()
                        .to_string_lossy()
                        .into_owned()
                ],
                timeout_secs: None,
                fail_fast: true,
            }
        );
        for bad in [
            &["--cancel", "01HX"][..],
            &["01HX", "--timeout", "soon"],
            &["01HX", "--timeout", "4"],
            &["--timeout", "4h"],
        ] {
            assert!(wait_args(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn lead_wait_says_what_is_open() {
        use styr_core::lead_wait::{LeadWaitItem, LeadWaitKind};
        let item = |id: &str, outcome, detail: Option<&str>| LeadWaitItem {
            kind: LeadWaitKind::Helper,
            id: id.into(),
            label: "Codex (app)".into(),
            outcome,
            detail: detail.map(str::to_owned),
        };
        let mut wait = LeadWait {
            id: "w".into(),
            state: LeadWaitState::Waiting,
            items: vec![
                item("A", LeadWaitOutcome::Pending, None),
                item("B", LeadWaitOutcome::Failed, Some("it refused")),
            ],
            created_ms: 0,
            deadline_ms: 4 * 3_600_000,
            fail_fast: false,
            note: None,
        };
        let text = render_wait(&wait, 0);
        assert!(text.starts_with("Waiting for 1 of 2 results. End your turn"));
        assert!(text.contains("in 4 h"));
        assert!(text.contains("open       Codex (app)  A\n"));
        assert!(text.contains("failed     Codex (app)  B  it refused\n"));
        wait.state = LeadWaitState::Cancelled;
        wait.note = Some("the goal changed".into());
        assert!(render_wait(&wait, 0).starts_with("Not waiting: the goal changed.\n"));
    }
}
