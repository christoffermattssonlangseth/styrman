use anyhow::{Result, bail};
use std::io::{IsTerminal, Write};
use styr_core::ipc::{Request, Response};
use styr_core::usage::{QueuedStart, StartChoice, StartState};

pub fn terminal() -> bool {
    std::io::stdin().is_terminal() && std::io::stderr().is_terminal()
}

fn label(agent: styr_core::ids::AgentKind) -> &'static str {
    match agent {
        styr_core::ids::AgentKind::Claude => "Claude",
        styr_core::ids::AgentKind::Codex => "Codex",
        other => styr_core::size::short_agent(other),
    }
}

fn clock(ms: i64) -> String {
    super::audit::local_time(ms)
}

pub fn print_start(s: &QueuedStart) {
    let who = label(s.agent);
    let status = match s.state {
        StartState::Asking => format!("Waiting for a decision about {who}"),
        StartState::Waiting => format!(
            "Queued for {who} at {}",
            s.reset_ms.map(clock).unwrap_or_else(|| "reset".into())
        ),
        StartState::Ready | StartState::Launching => "Starting".into(),
        StartState::Started => format!(
            "Started {}",
            s.session.as_ref().map(|s| s.as_str()).unwrap_or("")
        ),
        StartState::Canceled => "Canceled".into(),
        StartState::Failed => "Failed to start".into(),
    };
    println!("{}  {} · {status}", s.id, s.title);
    if let Some(note) = &s.note {
        println!("  {note}");
    }
    if s.state != StartState::Started {
        println!("  {}", s.reason);
    }
    if s.state.pending() {
        println!("  Cancel with styr status --cancel-start {}", s.id);
    }
}

pub fn decide(id: &str, choice: StartChoice) -> Result<QueuedStart> {
    let Response::QueuedStart { start } = super::call(Request::DecideStart {
        id: id.into(),
        choice,
    })?
    else {
        bail!("unexpected response");
    };
    Ok(start)
}

pub fn show(json: bool) -> Result<()> {
    let Response::UsageQueue { starts } = super::call(Request::UsageQueue)? else {
        bail!("unexpected response");
    };
    if json {
        println!("{}", serde_json::to_string_pretty(&starts)?);
    } else {
        for s in &starts {
            print_start(s);
        }
    }
    Ok(())
}

pub fn resolve(mut start: QueuedStart, terminal: bool) -> Result<()> {
    if terminal && start.state == StartState::Asking {
        let mut options = Vec::new();
        if let Some(reset) = start.reset_ms {
            options.push((
                StartChoice::Wait,
                format!("Wait for {} (resets {})", label(start.agent), clock(reset)),
            ));
        }
        if let Some(sub) = start.substitute {
            options.push((StartChoice::Substitute, format!("Use {} now", label(sub))));
        }
        options.push((StartChoice::Cancel, "Cancel".into()));
        eprintln!("{} is out of usage. {}", label(start.agent), start.reason);
        for (i, (choice, title)) in options.iter().enumerate() {
            let suffix = if *choice == start.suggested {
                " (suggested)"
            } else {
                ""
            };
            eprintln!("  {}. {title}{suffix}", i + 1);
        }
        eprint!("Choice (Enter for suggested): ");
        std::io::stderr().flush()?;
        let deadline = start.deadline_ms.unwrap_or_else(styr_core::event::now_ms);
        let mut poll_fd = libc::pollfd {
            fd: libc::STDIN_FILENO,
            events: libc::POLLIN,
            revents: 0,
        };
        let choice = loop {
            let remaining = (deadline - styr_core::event::now_ms()).clamp(0, i64::from(i32::MAX));
            // SAFETY: poll_fd is one initialized pollfd for the lifetime of poll.
            let ready = unsafe { libc::poll(&mut poll_fd, 1, remaining as i32) };
            if ready == 0 {
                break None;
            }
            if ready < 0 {
                let error = std::io::Error::last_os_error();
                if error.kind() == std::io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(error.into());
            }
            let mut line = String::new();
            if std::io::stdin().read_line(&mut line)? == 0 {
                break None;
            }
            if line.trim().is_empty() {
                break Some(start.suggested);
            }
            if let Some((choice, _)) = line
                .trim()
                .parse::<usize>()
                .ok()
                .and_then(|i| i.checked_sub(1))
                .and_then(|i| options.get(i))
            {
                break Some(*choice);
            }
            eprint!("Choose a listed number: ");
            std::io::stderr().flush()?;
        };
        if let Some(choice) = choice {
            start = decide(&start.id, choice)?;
            if choice == StartChoice::Substitute {
                println!(
                    "Requested {}. Using {} because {}.",
                    label(start.agent),
                    start.substitute.map(label).unwrap_or("the substitute"),
                    start.reason.trim_end_matches('.')
                );
                let until = std::time::Instant::now() + std::time::Duration::from_secs(30);
                while matches!(start.state, StartState::Ready | StartState::Launching)
                    && std::time::Instant::now() < until
                {
                    std::thread::sleep(std::time::Duration::from_millis(250));
                    let Ok(Response::UsageQueue { starts }) = super::call(Request::UsageQueue)
                    else {
                        break;
                    };
                    let Some(current) = starts.into_iter().find(|row| row.id == start.id) else {
                        break;
                    };
                    start = current;
                }
            }
        } else {
            eprintln!(
                "Terminal input ended. Styrman will use the suggested choice at the deadline."
            );
        }
    }
    print_start(&start);
    Ok(())
}

pub fn history(json: bool) -> Result<()> {
    let Response::UsageHistory { averages } = super::call(Request::UsageHistory)? else {
        bail!("unexpected response");
    };
    if json {
        println!("{}", serde_json::to_string_pretty(&averages)?);
    } else if averages.is_empty() {
        println!("No completed sessions in usage history yet.");
    } else {
        println!("Approximate usage per session (percentage points)");
        for group in averages {
            let size = group
                .size
                .map_or_else(|| "unsized".into(), |s| s.to_string());
            let windows = group
                .windows
                .iter()
                .map(|w| {
                    format!(
                        "{} +{:.2} pp ({} samples)",
                        w.window, w.percentage_points, w.samples
                    )
                })
                .collect::<Vec<_>>()
                .join(" · ");
            println!(
                "{} {size} · {} sessions · {}",
                group.agent,
                group.sessions,
                if windows.is_empty() {
                    "no comparable readings"
                } else {
                    &windows
                }
            );
        }
    }
    Ok(())
}
