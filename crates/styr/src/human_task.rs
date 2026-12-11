//! CLI for folder-backed tasks (the pipeline task commands are unchanged).
use anyhow::{Context, Result, bail, ensure};
use std::{
    path::PathBuf,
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
    };
    let Response::HumanTask { task } = super::call(Request::HumanTaskCreate {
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
    mut status: impl FnMut() -> Result<TaskSummary>,
    timeout: Duration,
    interval: Duration,
) -> Result<(TaskSummary, bool)> {
    let started = Instant::now();
    loop {
        let task = status()?;
        let timed_out = started.elapsed() >= timeout;
        if task.state != DeckState::Open || timed_out {
            let timed_out = timed_out && task.state == DeckState::Open;
            return Ok((task, timed_out));
        }
        std::thread::sleep(interval.min(timeout.saturating_sub(started.elapsed())));
    }
}

pub(crate) fn wait(id: String, timeout: u64, json: bool) -> Result<()> {
    let (task, timed_out) = wait_status(
        || {
            let Response::HumanTask { task } =
                super::call(Request::HumanTaskStatus { id: id.clone() })?
            else {
                bail!("unexpected response");
            };
            Ok(task)
        },
        Duration::from_secs(timeout),
        Duration::from_millis(500),
    )?;
    if json {
        println!("{}", serde_json::to_string(&task)?);
    } else {
        println!(
            "{}: {}/{} answered ({:?})",
            task.id, task.answered, task.total, task.state
        );
    }
    if task.state == DeckState::Done {
        return Ok(());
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

pub(crate) fn cancel(id: String) -> Result<()> {
    let Response::HumanTask { task } = super::call(Request::HumanTaskCancel {
        id,
        launch_id: super::launch_id(),
    })?
    else {
        bail!("unexpected response");
    };
    println!("{}: {:?}", task.id, task.state);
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
        }
    }
    #[test]
    fn wait_polls_until_done_or_timeout() {
        let mut polls = 0;
        let (s, timeout) = wait_status(
            || {
                polls += 1;
                Ok(task(if polls == 3 {
                    DeckState::Done
                } else {
                    DeckState::Open
                }))
            },
            Duration::from_secs(1),
            Duration::from_millis(1),
        )
        .unwrap();
        assert_eq!(polls, 3);
        assert_eq!(s.state, DeckState::Done);
        assert!(!timeout);
        let (s, timeout) = wait_status(
            || Ok(task(DeckState::Open)),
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
        assert!(
            super::super::Cli::try_parse_from([
                "styr", "task", "./batch", "--type", "form", "--to", "Ann", "--team", "w"
            ])
            .is_err()
        );
    }
}
