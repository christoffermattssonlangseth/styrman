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

pub fn print_start(s: &QueuedStart) -> std::io::Result<()> {
    let who = label(s.agent);
    let status = match s.state {
        StartState::Asking => format!("Waiting for a decision about {who}"),
        StartState::Waiting if s.awaiting_goal_approval => {
            "Waiting for approval on the phone".into()
        }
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
    super::stdout_line(format_args!("{}  {} · {status}", s.id, s.title))?;
    if let Some(note) = &s.note {
        super::stdout_line(format_args!("  {note}"))?;
    }
    if s.state != StartState::Started {
        super::stdout_line(format_args!("  {}", s.reason))?;
    }
    if s.state.pending() {
        super::stdout_line(format_args!(
            "  Cancel with styr status --cancel-start {}",
            s.id
        ))?;
    }
    Ok(())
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
        super::stdout_line(format_args!("{}", serde_json::to_string_pretty(&starts)?))?;
    } else {
        for s in &starts {
            print_start(s)?;
        }
    }
    Ok(())
}

static INTERRUPTED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

extern "C" fn interrupt_ask(_: libc::c_int) {
    INTERRUPTED.store(true, std::sync::atomic::Ordering::Relaxed);
}

struct AskSignals {
    previous: [(libc::c_int, libc::sigaction); 2],
}

impl AskSignals {
    fn install() -> Self {
        INTERRUPTED.store(false, std::sync::atomic::Ordering::Relaxed);
        // Only the atomic flag is touched from the signal handler.
        unsafe {
            let mut action: libc::sigaction = std::mem::zeroed();
            action.sa_sigaction = interrupt_ask as extern "C" fn(libc::c_int) as usize;
            libc::sigemptyset(&mut action.sa_mask);
            let previous = [libc::SIGINT, libc::SIGHUP].map(|sig| {
                let mut old = std::mem::zeroed();
                libc::sigaction(sig, &action, &mut old);
                (sig, old)
            });
            Self { previous }
        }
    }
}

impl Drop for AskSignals {
    fn drop(&mut self) {
        for (sig, action) in &self.previous {
            unsafe { libc::sigaction(*sig, action, std::ptr::null_mut()) };
        }
    }
}

fn interrupted() -> bool {
    INTERRUPTED.load(std::sync::atomic::Ordering::Relaxed)
}

fn closed_input(events: libc::c_short) -> bool {
    events & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL) != 0
}

fn queued_start(id: &str) -> Result<QueuedStart> {
    let Response::UsageQueue { starts } = super::call(Request::UsageQueue)? else {
        bail!("unexpected usage queue response");
    };
    starts
        .into_iter()
        .find(|row| row.id == id)
        .ok_or_else(|| anyhow::anyhow!("No such queued start."))
}

pub fn resolve(mut start: QueuedStart, terminal: bool) -> Result<()> {
    if start.awaiting_goal_approval {
        print_start(&start)?;
        while start.awaiting_goal_approval
            || matches!(start.state, StartState::Ready | StartState::Launching)
        {
            std::thread::sleep(std::time::Duration::from_millis(250));
            start = queued_start(&start.id)?;
        }
        if matches!(start.state, StartState::Canceled | StartState::Failed) {
            bail!("{}", start.note.as_deref().unwrap_or(&start.reason));
        }
    }
    if terminal && start.state == StartState::Asking {
        let signals = AskSignals::install();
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
        let prompt = (|| -> std::io::Result<()> {
            let mut err = std::io::stderr().lock();
            writeln!(
                err,
                "{} is out of usage. {}",
                label(start.agent),
                start.reason
            )?;
            for (i, (choice, title)) in options.iter().enumerate() {
                let suffix = if *choice == start.suggested {
                    " (suggested)"
                } else {
                    ""
                };
                writeln!(err, "  {}. {title}{suffix}", i + 1)?;
            }
            write!(err, "Choice (Enter for suggested): ")?;
            err.flush()
        })();
        if prompt.is_err() {
            decide(&start.id, StartChoice::Cancel)?;
            return Ok(());
        }
        let deadline = start.deadline_ms.unwrap_or_else(styr_core::event::now_ms);
        let mut poll_fd = libc::pollfd {
            fd: libc::STDIN_FILENO,
            events: libc::POLLIN,
            revents: 0,
        };
        let choice = loop {
            if interrupted() {
                break Some(StartChoice::Cancel);
            }
            let remaining = deadline - styr_core::event::now_ms();
            if remaining <= 0 {
                break None;
            }
            // SAFETY: poll_fd is one initialized pollfd for the lifetime of poll.
            let ready = unsafe { libc::poll(&mut poll_fd, 1, remaining.min(250) as i32) };
            if interrupted() || closed_input(poll_fd.revents) {
                break Some(StartChoice::Cancel);
            }
            if ready == 0 {
                continue;
            }
            if ready < 0 {
                let error = std::io::Error::last_os_error();
                if error.kind() == std::io::ErrorKind::Interrupted {
                    continue;
                }
                break Some(StartChoice::Cancel);
            }
            let mut line = String::new();
            if !matches!(std::io::stdin().read_line(&mut line), Ok(n) if n > 0) || interrupted() {
                break Some(StartChoice::Cancel);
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
            let mut err = std::io::stderr().lock();
            if write!(err, "Choose a listed number: ")
                .and_then(|()| err.flush())
                .is_err()
            {
                break Some(StartChoice::Cancel);
            }
        };
        let choice = if interrupted() {
            Some(StartChoice::Cancel)
        } else {
            choice
        };
        if let Some(choice) = choice {
            start = decide(&start.id, choice)?;
            drop(signals);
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
            eprintln!("Decision timed out. Styrman will wait or cancel at the deadline.");
        }
    }
    print_start(&start)?;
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
            if let Some(usage) = &group.token_average {
                println!(
                    "  Transcript average ({} samples): {:?}, {}",
                    group.token_samples,
                    usage.tokens,
                    estimated_cost(usage)
                );
            }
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

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn terminal_interrupt_and_hangup_cancel_input() {
        let signals = AskSignals::install();
        assert_eq!(unsafe { libc::raise(libc::SIGINT) }, 0);
        assert!(interrupted());
        drop(signals);
        assert!(closed_input(libc::POLLHUP));
        assert!(closed_input(libc::POLLERR));
        assert!(!closed_input(libc::POLLIN));
        INTERRUPTED.store(false, std::sync::atomic::Ordering::Relaxed);
    }
}

pub fn sessions(days: u32, json: bool) -> Result<()> {
    let Response::UsageSessions { sessions } = super::call(Request::UsageSessions { days })? else {
        bail!("unexpected response");
    };
    if json {
        println!("{}", serde_json::to_string_pretty(&sessions)?);
    } else {
        println!("Transcript usage (estimated equivalent USD, not subscription charges)");
        for s in sessions {
            let t = s.usage.tokens;
            println!(
                "{} {} {} {} {} | input {} output {} cache-read {} cache-write {} | {}",
                s.session,
                s.agent.as_str(),
                s.model.as_deref().unwrap_or("unknown model"),
                s.size.map_or("unsized".into(), |v| v.to_string()),
                estimated_cost(&s.usage),
                t.input,
                t.output,
                t.cache_read,
                t.cache_write,
                s.title.as_deref().unwrap_or("")
            );
        }
    }
    Ok(())
}

fn estimated_cost(usage: &styr_core::usage::TokenUsage) -> String {
    match usage.estimated_usd {
        Some(v) if usage.has_unpriced_models => {
            format!("estimated ${v:.4} (priced portion; unpriced models)")
        }
        Some(v) => format!("estimated ${v:.4}"),
        None => "unpriced".into(),
    }
}
