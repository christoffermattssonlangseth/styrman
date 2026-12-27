//! `styr recover`: what the last unclean stop of Styrman (or of the Mac)
//! interrupted, with a suggestion per session. It only reports; nothing is
//! started, reset or committed.

use anyhow::{Result, bail};
use styr_core::event::now_ms;
use styr_core::ipc::{Request, Response};
use styr_core::recovery::RecoveryReport;

pub(crate) fn run(json: bool) -> Result<()> {
    let Response::Recovery { report } = super::call(Request::Recovery)? else {
        bail!("This daemon does not make recovery reports (update Styrman).");
    };
    if json {
        println!("{}", serde_json::to_string_pretty(&report)?);
        return Ok(());
    }
    match report {
        None => println!("Nothing to recover: Styrman has always stopped cleanly here."),
        Some(report) => print!("{}", text(&report, now_ms())),
    }
    Ok(())
}

fn text(r: &RecoveryReport, now: i64) -> String {
    let mut out = format!(
        "{} ({} ago, last heard from {} before that)\n",
        r.summary(),
        super::ago(now.saturating_sub(r.at_ms)),
        super::ago(r.at_ms.saturating_sub(r.last_seen_ms)),
    );
    if let Some(lead) = &r.lead_told {
        out.push_str(&format!("Told the Lead ({lead}).\n"));
    } else if !r.sessions.is_empty() || !r.work.is_empty() {
        out.push_str("Not told to a Lead yet: the next Lead start gets it.\n");
    }
    for s in &r.sessions {
        out.push_str(&format!(
            "\n{}  {}{}  {}\n",
            s.session,
            s.agent,
            s.name.as_deref().map(|n| format!(" · {n}")).unwrap_or_default(),
            if s.lead { "(Lead)" } else { "" },
        ));
        if let Some(tree) = s.worktree.as_ref().or(s.repo.as_ref()) {
            let mut line = format!("  {}", tree.display());
            if let Some(branch) = &s.branch {
                line.push_str(&format!(" · {branch}"));
            }
            if let Some(n) = s.uncommitted {
                line.push_str(&format!(" · {n} uncommitted"));
            }
            out.push_str(&line);
            out.push('\n');
        }
        if let Some(commit) = &s.last_commit {
            out.push_str(&format!("  last commit: {commit}\n"));
        }
        if let Some(goal) = &s.goal {
            out.push_str(&format!("  goal: {goal}\n"));
        }
        out.push_str(&format!(
            "  agent {} → {}: {}\n",
            if s.agent_gone { "gone" } else { "still running" },
            s.suggestion.as_str(),
            s.why,
        ));
    }
    if !r.work.is_empty() {
        out.push_str("\nBuild queue (interrupted, not run again):\n");
        for w in &r.work {
            out.push_str(&format!(
                "  {} {} (was {})\n",
                w.kind,
                w.command.as_deref().unwrap_or(&w.label),
                w.was
            ));
        }
    }
    if r.dismissed {
        out.push_str("\nThe phone's card was put away.\n");
    }
    out
}
