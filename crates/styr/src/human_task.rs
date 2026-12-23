//! CLI for folder-backed tasks (the pipeline task commands are unchanged).
use anyhow::{Context, Result, bail, ensure};
use serde_json::Value;
use std::{
    collections::BTreeMap,
    fmt::Write,
    fs::File,
    io::{BufRead, BufReader, ErrorKind},
    path::{Path, PathBuf},
    time::{Duration, Instant},
};
use styr_core::{
    deck::{DeckLabels, DeckState},
    ipc::{Request, Response},
    task::*,
};

pub(crate) fn due_ms(s: &str) -> Result<i64> {
    if let Ok(ms) = s.parse::<i64>() {
        return Ok(ms);
    }
    let time = time::OffsetDateTime::parse(s, &time::format_description::well_known::Rfc3339)
        .context("due time must be RFC3339 (with timezone) or UNIX milliseconds")?;
    Ok(i64::try_from(time.unix_timestamp_nanos() / 1_000_000)?)
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn create(
    folder: Option<PathBuf>,
    kind: Option<String>,
    to: Option<String>,
    team: Option<String>,
    due: Option<String>,
    notify: Option<String>,
    labels: Option<String>,
    replaces: Option<String>,
    json: bool,
) -> Result<()> {
    let folder = std::path::absolute(
        folder
            .context("which folder? styr task <folder> --type pick|compare|form|approve|swipe")?,
    )?;
    let kind: TaskType = serde_json::from_value(kind.context("--type is required")?.into())?;
    ensure!(
        labels.is_none() || kind == TaskType::Swipe,
        "--labels only applies to swipe"
    );
    let labels = DeckLabels::parse(labels.as_deref().unwrap_or("right=yes,left=no,up=skip"))
        .map_err(anyhow::Error::msg)?;
    let route = if let Some(name) = to {
        TaskRoute::Person(name)
    } else if let Some(name) = team {
        TaskRoute::Team(name)
    } else {
        TaskRoute::Me
    };
    let options = TaskOptions {
        kind,
        route,
        due_ms: due.as_deref().map(due_ms).transpose()?,
        notify: notify.as_deref().map(super::resolve_session).transpose()?,
        replaces,
    };
    let Response::HumanTask { task, .. } = super::call(Request::HumanTaskCreate {
        folder,
        options,
        labels,
        launch_id: super::launch_id(),
    })?
    else {
        bail!("unexpected response");
    };
    if json {
        println!("{}", serde_json::json!({"id":task.id}));
    } else {
        println!("{}", task.id);
    }
    Ok(())
}

fn wait_status(
    mut status: impl FnMut() -> Result<(TaskSummary, Option<PathBuf>)>,
    timeout: Duration,
    interval: Duration,
) -> Result<(TaskSummary, Option<PathBuf>, bool)> {
    let started = Instant::now();
    loop {
        let (task, answers_path) = status()?;
        let timed_out = started.elapsed() >= timeout;
        if task.state != DeckState::Open || timed_out {
            let timed_out = timed_out && task.state == DeckState::Open;
            return Ok((task, answers_path, timed_out));
        }
        std::thread::sleep(interval.min(timeout.saturating_sub(started.elapsed())));
    }
}

pub(crate) fn wait(id: String, timeout: u64, json: bool) -> Result<()> {
    let (task, answers_path, timed_out) = wait_status(
        || {
            let Response::HumanTask { task, answers_path } =
                super::call(Request::HumanTaskStatus { id: id.clone() })?
            else {
                bail!("unexpected response");
            };
            Ok((task, answers_path))
        },
        Duration::from_secs(timeout),
        Duration::from_millis(500),
    )?;
    print!("{}", wait_output(&task, answers_path.as_deref(), json)?);
    if task.state == DeckState::Done {
        return Ok(());
    }
    if let Some(message) = returned_message(&task) {
        eprintln!("{message}");
        std::io::Write::flush(&mut std::io::stdout())?;
        // The reason is out, so the daemon needn't also send it as a prompt.
        // If this fails, the agent just hears it twice.
        let _ = super::call(return_receipt(&task));
        std::process::exit(EXIT_RETURNED);
    }
    bail!(
        "{}",
        if timed_out {
            "task wait timed out"
        } else if task.state == DeckState::Expired {
            "task expired"
        } else {
            "task cancelled"
        }
    );
}

/// `styr task wait` exits with this when the task came back for revision. Every
/// other unfinished end (cancelled, expired, timed out) is an ordinary error, 1.
pub(crate) const EXIT_RETURNED: i32 = 3;

fn return_receipt(task: &TaskSummary) -> Request {
    Request::HumanTaskReturnRead {
        id: task.id.clone(),
    }
}

/// Why the task came back, and what to do next; `None` unless it was returned.
fn returned_message(task: &TaskSummary) -> Option<String> {
    let returned = task.returned.as_ref()?;
    let next = match &task.successor {
        Some(id) => format!("Already replaced by {id}."),
        None => format!(
            "Post the revised version from a new folder: styr task <folder> --type {} --replaces {}",
            serde_json::to_value(task.kind).ok()?.as_str()?,
            task.id
        ),
    };
    Some(format!(
        "task returned for revision by {}: {}\n{next}",
        returned.by, returned.reason
    ))
}

/// The state as a word; a returned task isn't just "Cancelled".
fn state_word(task: &TaskSummary) -> String {
    if task.returned.is_some() {
        "Returned".into()
    } else {
        format!("{:?}", task.state)
    }
}

fn read_answers(path: Option<&Path>) -> Result<Vec<Value>> {
    let Some(path) = path else {
        return Ok(Vec::new());
    };
    let file = match File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error).with_context(|| format!("reading {}", path.display())),
    };
    let mut answers = Vec::new();
    for line in BufReader::new(file).lines() {
        let line = line.with_context(|| format!("reading {}", path.display()))?;
        if let Ok(Value::Object(answer)) = serde_json::from_str::<Value>(&line) {
            answers.push(Value::Object(answer));
        }
    }
    Ok(answers)
}

fn wait_output(task: &TaskSummary, path: Option<&Path>, json: bool) -> Result<String> {
    let answers = read_answers(path)?;
    if json {
        let mut result = serde_json::to_value(task)?;
        result["answers_path"] = serde_json::to_value(path)?;
        result["answers"] = Value::Array(answers);
        return Ok(format!("{result}\n"));
    }

    let mut output = format!(
        "{}: {}/{} answered ({})\n",
        task.id,
        task.answered,
        task.total,
        state_word(task)
    );
    let mut current = BTreeMap::new();
    for line in &answers {
        let Some(id) = line["id"].as_str() else {
            continue;
        };
        if let Some(answer) = line.get("answer") {
            if answer.is_null() {
                current.remove(id);
            } else {
                current.insert(id, answer);
            }
        } else if let Some(label) = line.get("label") {
            if label.as_str() == Some(styr_core::deck::UNSET) {
                current.remove(id);
            } else {
                current.insert(id, label);
            }
        }
    }
    const MAX_LISTED: usize = 10;
    for (id, answer) in current.iter().take(MAX_LISTED) {
        let id = short_answer(&Value::from(*id));
        let answer = short_answer(answer);
        writeln!(output, "  {id}: {answer}")?;
    }
    if let Some(path) = path {
        if current.len() > MAX_LISTED {
            writeln!(output, "  (more in {})", path.display())?;
        }
    }
    Ok(output)
}

fn short_answer(value: &Value) -> String {
    let text = value.to_string();
    if let Some((end, _)) = text.char_indices().nth(160) {
        format!("{}…", &text[..end])
    } else {
        text
    }
}

pub(crate) fn cancel(id: String) -> Result<()> {
    let Response::HumanTask { task, .. } = super::call(Request::HumanTaskCancel {
        id,
        launch_id: super::launch_id(),
    })?
    else {
        bail!("unexpected response");
    };
    println!("{}: {:?}", task.id, task.state);
    Ok(())
}

/// The owner sends an agent's task back to it.
pub(crate) fn return_for_revision(id: String, reason: String) -> Result<()> {
    let Response::HumanTask { task, .. } = super::call(Request::HumanTaskReturn {
        id,
        reason,
        launch_id: super::launch_id(),
    })?
    else {
        bail!("unexpected response");
    };
    println!("{}: {}", task.id, state_word(&task));
    Ok(())
}

pub(crate) fn queue(json: bool, closed: Option<usize>) -> Result<()> {
    let Response::HumanTaskQueue {
        tasks,
        next_closed_before,
    } = super::call(Request::HumanTaskQueue { closed })?
    else {
        bail!("unexpected response");
    };
    if json {
        let mut output = serde_json::json!({ "tasks": tasks });
        if let Some(cursor) = next_closed_before {
            output["next_closed_before"] = cursor.into();
        }
        println!("{output}");
        return Ok(());
    }

    if tasks.is_empty() {
        println!("No tasks.");
    }
    for task in tasks {
        let state = state_word(&task);
        let route = match task.route {
            TaskRoute::Me => "me".into(),
            TaskRoute::Person(id) => format!("person/{id}"),
            TaskRoute::Team(id) => format!("team/{id}"),
        };
        let due = task
            .due_ms
            .map(styr_core::deck::rfc3339_ms)
            .unwrap_or_else(|| "-".into());
        let claimant = task
            .claim
            .map(|claim| format!("{:?} ({})", claim.claimed_by_name, claim.claimed_by))
            .unwrap_or_else(|| "-".into());
        println!(
            "{}  {:?}  {}  {:?}  route {}  due {}  {}/{} answered  claim {}",
            task.id, task.kind, state, task.title, route, due, task.answered, task.total, claimant,
        );
    }
    Ok(())
}

pub(crate) fn token(action: super::TaskTokenCmd) -> Result<()> {
    use super::TaskTokenCmd;
    let launch_id = super::launch_id();
    let request = match action {
        TaskTokenCmd::Create { name } => Request::TaskTokenCreate { name, launch_id },
        TaskTokenCmd::List => Request::TaskTokenList { launch_id },
        TaskTokenCmd::Revoke { name } => Request::TaskTokenRevoke { name, launch_id },
    };
    match super::call(request)? {
        Response::TaskTokenCreated { token, signing_key } => {
            println!(
                "{}",
                serde_json::json!({"token": token, "signing_key": signing_key})
            );
        }
        Response::TaskTokens { names } => {
            for name in names {
                println!("{name}");
            }
        }
        Response::Ok => {}
        _ => bail!("unexpected response"),
    }
    Ok(())
}

pub(crate) fn claim(request: Request) -> Result<()> {
    let Response::HumanTaskClaim { claim } = super::call(request)? else {
        bail!("unexpected response");
    };
    println!("{}: claimed by {:?}", claim.item_id, claim.claimed_by_name);
    Ok(())
}

pub(crate) fn unclaim(id: String) -> Result<()> {
    let Response::HumanTaskUnclaimed { cleared } = super::call(Request::HumanTaskUnclaim {
        id: id.clone(),
        launch_id: super::launch_id(),
    })?
    else {
        bail!("unexpected response");
    };
    let status = if cleared { "unclaimed" } else { "no claim" };
    println!("{id}: {status}");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    fn task(state: DeckState) -> TaskSummary {
        TaskSummary {
            id: "task".into(),
            title: "Task".into(),
            source: "Styrman".into(),
            state,
            answered: usize::from(state == DeckState::Done),
            total: 1,
            created_ms: 0,
            kind: TaskType::Pick,
            route: TaskRoute::Me,
            due_ms: None,
            claim: None,
            labels: None,
            notice: None,
            shareable: None,
            shared: None,
            returnable: None,
            returned: None,
            successor: None,
            revises: None,
        }
    }

    #[test]
    fn wait_reports_a_returned_task_with_its_reason_and_next_step() {
        let mut task = task(DeckState::Cancelled);
        assert_eq!(returned_message(&task), None);
        assert!(
            wait_output(&task, None, false)
                .unwrap()
                .contains("(Cancelled)")
        );
        task.returned = Some(TaskReturn {
            reason: "Include the baseline image".into(),
            by: "Pat".into(),
            at_ms: 1,
        });
        assert_eq!(
            return_receipt(&task),
            Request::HumanTaskReturnRead { id: "task".into() }
        );
        let message = returned_message(&task).unwrap();
        assert!(message.contains("by Pat: Include the baseline image"));
        assert!(message.contains("--type pick --replaces task"));
        assert!(
            wait_output(&task, None, false)
                .unwrap()
                .contains("(Returned)")
        );
        task.successor = Some("next".into());
        assert!(
            returned_message(&task)
                .unwrap()
                .contains("replaced by next")
        );
        let json: Value = serde_json::from_str(&wait_output(&task, None, true).unwrap()).unwrap();
        assert_eq!(json["state"], "cancelled");
        assert_eq!(json["returned"]["reason"], "Include the baseline image");
        assert_eq!(json["successor"], "next");
    }

    #[test]
    fn return_and_replace_commands_parse() {
        use super::super::{Cli, Cmd, TaskCmd};
        use clap::Parser;
        let cli = |args: &[&str]| {
            Cli::try_parse_from(["styr", "task"].into_iter().chain(args.iter().copied()))
        };
        assert!(matches!(
            cli(&["return", "abc", "--reason", "Add a scale bar"]).unwrap().cmd,
            Cmd::Task { action: Some(TaskCmd::Return { id, reason }), .. }
                if id == "abc" && reason == "Add a scale bar"
        ));
        assert!(cli(&["return", "abc"]).is_err());
        assert!(matches!(
            cli(&["./v2", "--type", "compare", "--replaces", "abc"]).unwrap().cmd,
            Cmd::Task { action: None, replaces: Some(id), .. } if id == "abc"
        ));
    }
    #[test]
    fn wait_polls_until_done_or_timeout() {
        let mut polls = 0;
        let (s, _, timeout) = wait_status(
            || {
                polls += 1;
                Ok((
                    task(if polls == 3 {
                        DeckState::Done
                    } else {
                        DeckState::Open
                    }),
                    None,
                ))
            },
            Duration::from_secs(1),
            Duration::from_millis(1),
        )
        .unwrap();
        assert_eq!(polls, 3);
        assert_eq!(s.state, DeckState::Done);
        assert!(!timeout);
        let (s, _, timeout) = wait_status(
            || Ok((task(DeckState::Open), None)),
            Duration::from_millis(5),
            Duration::from_millis(1),
        )
        .unwrap();
        assert_eq!(s.state, DeckState::Open);
        assert!(timeout);
        assert_eq!(
            due_ms("2026-12-10T00:00:00Z").unwrap(),
            due_ms("2026-12-10T01:00:00+01:00").unwrap()
        );
        assert!(due_ms("yesterday").is_err());
    }

    #[test]
    fn wait_json_includes_answer_log_and_path() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("answers.jsonl");
        let lines = [
            serde_json::json!({"id":"x","answer":"a","at":"t","by":"human"}),
            serde_json::json!({"id":"x","answer":null,"at":"t","by":"human"}),
            serde_json::json!({"id":"y","label":"yes","at":"t","by":"human"}),
        ];
        let log = format!("{}\n{}\n{}\n{{", lines[0], lines[1], lines[2]);
        std::fs::write(&path, log).unwrap();
        let task = task(DeckState::Done);
        let json: Value =
            serde_json::from_str(&wait_output(&task, Some(&path), true).unwrap()).unwrap();
        assert_eq!(json["id"], task.id);
        assert_eq!(json["answers_path"], serde_json::json!(path));
        assert_eq!(json["answers"], serde_json::json!(lines));
        let plain = wait_output(&task, Some(&path), false).unwrap();
        assert!(plain.contains(r#""y": "yes""#));
        assert!(!plain.contains(r#""x":"#));
    }

    #[test]
    fn human_task_and_pipeline_cli_coexist() {
        use clap::Parser;
        assert!(
            super::super::Cli::try_parse_from([
                "styr",
                "task",
                "./batch",
                "--type",
                "pick",
                "--to",
                "Ann",
                "--due",
                "2026-12-10T00:00:00Z",
                "--json"
            ])
            .is_ok()
        );
        assert!(
            super::super::Cli::try_parse_from([
                "styr",
                "task",
                "wait",
                "id",
                "--timeout",
                "2",
                "--json"
            ])
            .is_ok()
        );
        let parsed = super::super::Cli::try_parse_from(["styr", "task", "wait", "id"]).unwrap();
        assert!(matches!(
            parsed.cmd,
            super::super::Cmd::Task {
                action: Some(super::super::TaskCmd::Wait { timeout: 600, .. }),
                ..
            }
        ));
        assert!(super::super::Cli::try_parse_from(["styr", "task", "cancel", "id"]).is_ok());
        assert!(
            super::super::Cli::try_parse_from([
                "styr",
                "config",
                "tasks",
                "agents-to-people",
                "on"
            ])
            .is_ok()
        );
        assert!(super::super::Cli::try_parse_from(["styr", "task", "add", "do something"]).is_ok());
        assert!(super::super::Cli::try_parse_from(["styr", "task", "list"]).is_ok());
        assert!(super::super::Cli::try_parse_from(["styr", "task", "token", "list"]).is_ok());
        for action in ["create", "revoke"] {
            assert!(
                super::super::Cli::try_parse_from(["styr", "task", "token", action, "poster"])
                    .is_ok()
            );
        }
        assert!(
            super::super::Cli::try_parse_from([
                "styr", "task", "./batch", "--type", "form", "--to", "Ann", "--team", "w"
            ])
            .is_err()
        );
    }

    #[test]
    fn people_task_queue_commands_parse() {
        use super::super::{Cli, Cmd, TaskCmd};
        use clap::Parser;
        let action = |args: &[&str]| {
            let parsed =
                Cli::try_parse_from(["styr", "task"].into_iter().chain(args.iter().copied()))
                    .unwrap();
            let Cmd::Task {
                action: Some(action),
                ..
            } = parsed.cmd
            else {
                panic!("expected task subcommand");
            };
            action
        };
        assert!(matches!(
            action(&["queue"]),
            TaskCmd::Queue {
                json: false,
                closed: None
            }
        ));
        assert!(matches!(
            action(&["queue", "--json", "--closed", "0"]),
            TaskCmd::Queue {
                json: true,
                closed: Some(0)
            }
        ));
        assert!(matches!(action(&["claim", "abc"]), TaskCmd::Claim { id } if id == "abc"));
        assert!(matches!(action(&["unclaim", "abc"]), TaskCmd::Unclaim { id } if id == "abc"));
        assert!(matches!(
            action(&["handoff", "abc", "--to", "Ann Smith", "--note", "Please review"]),
            TaskCmd::Handoff { id, to, note: Some(note) }
                if id == "abc" && to == "Ann Smith" && note == "Please review"
        ));
        assert!(Cli::try_parse_from(["styr", "task", "handoff", "abc"]).is_err());
    }
}
