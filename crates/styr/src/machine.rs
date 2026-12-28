//! `styr machine`: how strained this Mac is, as the daemon's watchdog sees it.

use anyhow::{Result, bail};
use styr_core::{
    event::now_ms,
    ipc::{Request, Response},
    machine::{MachineHealth, MachineLevel},
};

pub(crate) fn run() -> Result<()> {
    let Response::Machine { machine } = super::call(Request::Machine)? else {
        bail!("This daemon does not watch the machine.");
    };
    match machine {
        Some(machine) => println!("{}", lines(&machine, now_ms()).join("\n")),
        None => println!("The machine watchdog is off (enabled = false in machine.toml)."),
    }
    Ok(())
}

fn lines(m: &MachineHealth, now: i64) -> Vec<String> {
    let gb = |bytes: u64| format!("{:.1} GB", bytes as f64 / 1e9);
    let ago = |at: i64| super::ago(now.saturating_sub(at));
    let mut out = vec![match m.level {
        MachineLevel::Ok => "Mac: ok".to_owned(),
        level => format!(
            "Mac: {}{} ({})",
            level.as_str(),
            m.since_ms
                .map(|at| format!(" for {}", ago(at)))
                .unwrap_or_default(),
            m.summary
        ),
    }];
    if m.holding {
        out.push("Holding new builds, checks, jobs and nights".into());
    }
    let mut numbers = Vec::new();
    if let Some(load) = m.load {
        numbers.push(format!("load {load:.1} on {} cores", m.cores));
    }
    if let Some(swap) = m.swap_bytes {
        numbers.push(format!("swap {}", gb(swap)));
    }
    if let Some(free) = m.free_bytes {
        numbers.push(format!("disk {} free", gb(free)));
    }
    if let Some(pressure) = m.memory_pressure {
        numbers.push(format!(
            "memory pressure {}",
            match pressure {
                1 => "normal",
                2 => "warning",
                _ => "critical",
            }
        ));
    }
    if let Some(processes) = m.processes {
        numbers.push(format!("{processes} processes"));
    }
    if !numbers.is_empty() {
        out.push(numbers.join(", "));
    }
    out.push(format!(
        "Agent sessions: {}, {} idle",
        m.sessions, m.idle_sessions
    ));
    if !m.idle_helpers.is_empty() {
        out.push(
            "Idle helpers with nothing uncommitted (end them from the app's Workload):".into(),
        );
        for h in &m.idle_helpers {
            out.push(format!(
                "  {}  {}  idle {}",
                h.session,
                h.name,
                ago(h.idle_since_ms)
            ));
        }
    }
    if !m.simulators.is_empty() {
        out.push("Booted simulators:".into());
        for s in &m.simulators {
            let used = if s.in_use {
                "in use"
            } else {
                "no build uses it"
            };
            out.push(format!("  {}  {}  {used}", s.udid, s.name));
        }
    }
    if !m.build_folders.is_empty() {
        out.push("Largest build folders:".into());
        for f in &m.build_folders {
            out.push(format!("  {}  {}", gb(f.bytes), f.path.display()));
        }
    }
    if !m.log.is_empty() {
        out.push("Lately:".into());
        for e in &m.log {
            out.push(format!("  {} ago  {}", ago(e.at_ms), e.text));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use styr_core::machine::{BootedSimulator, IdleHelper};

    #[test]
    fn prints_the_level_the_numbers_and_the_causes() {
        let ok = lines(&MachineHealth::default(), 0);
        assert_eq!(ok, ["Mac: ok", "Agent sessions: 0, 0 idle"]);

        let text = lines(
            &MachineHealth {
                level: MachineLevel::Critical,
                summary: "swap 22 GB, disk 6 GB free".into(),
                since_ms: Some(0),
                holding: true,
                load: Some(400.0),
                cores: 10,
                swap_bytes: Some(22_000_000_000),
                free_bytes: Some(6_000_000_000),
                sessions: 145,
                idle_sessions: 120,
                idle_helpers: vec![IdleHelper {
                    session: "S1".into(),
                    name: "fixer".into(),
                    idle_since_ms: 0,
                }],
                simulators: vec![BootedSimulator {
                    udid: "U1".into(),
                    name: "iPhone 17".into(),
                    in_use: true,
                }],
                ..Default::default()
            },
            120_000,
        )
        .join("\n");
        for part in [
            "Mac: critical for 2m (swap 22 GB, disk 6 GB free)",
            "Holding new builds",
            "load 400.0 on 10 cores, swap 22.0 GB, disk 6.0 GB free",
            "Agent sessions: 145, 120 idle",
            "S1  fixer  idle 2m",
            "U1  iPhone 17  in use",
        ] {
            assert!(text.contains(part), "{part} not in:\n{text}");
        }
    }
}
