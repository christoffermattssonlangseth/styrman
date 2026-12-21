//! Handoff: continue a session's work with another agent in the same folder
//! (`styr handoff`, the app's "Continue with …"). The new session gets a prompt
//! built from the original's goal, what it did, and what's left; the original
//! stays for reference.

use super::Daemon;
#[cfg(test)]
use super::now_ms;
use anyhow::{Context, Result, bail};
use std::path::Path;
use std::sync::Arc;
use styr_core::event::{EventKind, TextMode};
use styr_core::ids::{AgentKind, DeviceId, SessionId};

/// Last replies quoted, and how long each may be.
const REPLIES: usize = 3;
const REPLY_CHARS: usize = 700;
const GIT_LINES: usize = 40;

/// What a handoff prompt is made of.
pub struct Handoff<'a> {
    pub from: &'a str,
    pub session: &'a SessionId,
    pub out: Option<&'a styr_core::budget::BudgetOut>,
    pub brief: Option<&'a str>,
    pub kinds: &'a [EventKind],
    /// `git status --short` and the commits since the session started.
    pub git: Option<String>,
}

fn quote(s: &str, max: usize) -> String {
    let s = s.trim();
    let s = if s.chars().count() > max {
        format!("{}…", s.chars().take(max).collect::<String>())
    } else {
        s.to_owned()
    };
    s.lines()
        .map(|l| format!("> {l}"))
        .collect::<Vec<_>>()
        .join("\n")
}

/// The new agent's first prompt (pure; tested).
pub fn prompt(h: &Handoff) -> String {
    let mut users = Vec::new();
    let mut replies = Vec::new();
    let mut collecting_note = false;
    for kind in h.kinds {
        match kind {
            EventKind::UserMessage { text, .. } => {
                let (_, task) = super::notes::split_background(text);
                collecting_note =
                    task.starts_with("Write a short handoff note for the next agent:");
                if !collecting_note && !task.trim().is_empty() {
                    users.push(task);
                }
            }
            EventKind::AssistantMessage {
                text,
                mode: TextMode::Final,
                ..
            } if !collecting_note
                && !text.trim().is_empty()
                && styr_core::budget::limit_hit(text, 0, 0).is_none() =>
            {
                let (_, reply) = super::notes::split_background(text);
                if !reply.trim().is_empty() {
                    replies.push(reply);
                }
            }
            _ => {}
        }
    }
    let why = match h.out {
        Some(o) => format!("ran out of usage budget ({})", o.message),
        None => "is handing this over".into(),
    };
    let mut p = format!(
        "You're taking over work from {} in this folder: it {why}. Its session stays open for reference (Styrman session {}).\n",
        crate::budget::display_name(h.from),
        h.session
    );
    match (h.brief, users.first()) {
        (Some(b), _) => p.push_str(&format!("\nThe goal (its brief):\n{}\n", quote(b, 2000))),
        (None, Some(first)) => p.push_str(&format!(
            "\nThe goal (its first prompt):\n{}\n",
            quote(first, 2000)
        )),
        (None, None) => p.push_str("\nIts goal wasn't written down: work it out from the files.\n"),
    }
    if let Some(last) = users.last().filter(|_| users.len() > 1) {
        p.push_str(&format!("\nThe latest request:\n{}\n", quote(last, 1000)));
    }
    if !replies.is_empty() {
        p.push_str("\nWhat it did (its last messages, oldest first):\n");
        let from = replies.len().saturating_sub(REPLIES);
        for r in &replies[from..] {
            p.push_str(&format!("{}\n\n", quote(r, REPLY_CHARS)));
        }
    }
    match h.git.as_deref().map(str::trim).filter(|g| !g.is_empty()) {
        Some(g) => p.push_str(&format!("\nChanges in the folder (git):\n{g}\n")),
        None => p.push_str("\nNo git changes to show.\n"),
    }
    p.push_str(
        "\nWhat's left: compare the goal with what's done, then finish it. It may have stopped mid-step, so check its last changes before building on them. Say briefly what you found left before you start.",
    );
    p
}

/// `git status --short` plus the commits since `since_ms`, capped.
fn git_summary(cwd: &Path, since_ms: i64) -> Option<String> {
    let run = |args: &[&str]| -> Option<String> {
        let o = std::process::Command::new("git")
            .arg("-C")
            .arg(cwd)
            .args(args)
            .stdin(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .output()
            .ok()?;
        o.status
            .success()
            .then(|| String::from_utf8_lossy(&o.stdout).into_owned())
    };
    let status = run(&["status", "--short"])?;
    let since = format!("--since=@{}", since_ms / 1000);
    let log = run(&["log", "--oneline", &since, "-n", "20"]).unwrap_or_default();
    let cap = |s: &str| {
        let lines: Vec<&str> = s.lines().collect();
        let mut out = lines[..lines.len().min(GIT_LINES)].join("\n");
        if lines.len() > GIT_LINES {
            out.push_str(&format!("\n… and {} more", lines.len() - GIT_LINES));
        }
        out
    };
    let mut out = String::new();
    if !status.trim().is_empty() {
        out.push_str(&format!("Uncommitted:\n{}\n", cap(&status)));
    }
    if !log.trim().is_empty() {
        out.push_str(&format!("Commits since it started:\n{}\n", cap(&log)));
    }
    Some(out)
}

impl Daemon {
    /// Start `to` (or, for None, the agent with the most room that's installed and
    /// verified) in `session`'s folder with a handoff prompt. Returns the new
    /// session, its agent and one line on why that agent.
    pub fn handoff(
        self: &Arc<Self>,
        session: &SessionId,
        to: Option<AgentKind>,
        device: DeviceId,
    ) -> Result<(SessionId, AgentKind, String)> {
        let s = self.summary(session)?.context("no such session")?;
        let cwd = s.cwd.clone().context("that session has no folder")?;
        let from = crate::budget::agent_name(s.agent);
        let (agent, why) = match to {
            Some(a) if a == s.agent => bail!("that session is already {from}"),
            Some(a) => (a, format!("{} (asked for)", crate::budget::agent_name(a))),
            None => self.pick_agent(Some(from))?,
        };
        let kinds = self.lock().store.event_kinds(session)?;
        let brief = self
            .lock()
            .store
            .briefs()?
            .into_iter()
            .find(|b| &b.session == session || b.sent.contains_key(session))
            .map(|b| b.text);
        let out = self.session_out(session);
        let text = prompt(&Handoff {
            from,
            session,
            out: out.as_ref(),
            brief: brief.as_deref(),
            kinds: &kinds,
            git: git_summary(&cwd, s.created_ms),
        });
        // A sized session hands over at the same size, through the new agent's table.
        let size = self.size_of(session).and_then(|c| c.size).map(|size| {
            styr_core::size::resolve(
                &self.size_table(),
                agent,
                size,
                None,
                None,
                None,
                Some(&format!("handed over from {from}")),
            )
        });
        // A handoff replaces the old session: it takes over that session's goal
        // slot, if it had one, and never consumes a new one.
        let id = super::goal_limits::scoped(
            super::goal_limits::LaunchOrigin::Replaces {
                old: session.clone(),
            },
            || {
                self.start_session_in(
                    agent,
                    &cwd.to_string_lossy(),
                    Some(text),
                    device,
                    None,
                    size,
                )
            },
        )?;
        tracing::info!(%session, new = %id, %agent, "handed off");
        Ok((id, agent, why))
    }

    /// The agent with the most room among those installed (launchable) and
    /// verified, other than `except`, and why.
    pub fn pick_agent(&self, except: Option<&str>) -> Result<(AgentKind, String)> {
        self.pick_agent_for_size(except, false)
    }

    pub(crate) fn pick_agent_for_size(
        &self,
        except: Option<&str>,
        probe: bool,
    ) -> Result<(AgentKind, String)> {
        let launchable = crate::launcher::launchable_agents();
        let candidates: Vec<String> = self
            .handoff_candidates(except)
            .into_iter()
            .filter(|a| {
                launchable
                    .iter()
                    .any(|l| crate::budget::agent_name(*l) == a)
            })
            .collect();
        if candidates.is_empty() {
            bail!(
                "no other agent is installed and verified (see `styr agents`; `styr doctor --live` checks them)"
            );
        }
        let names: Vec<&str> = candidates.iter().map(String::as_str).collect();
        let mut budget = self.budget();
        if probe {
            let mut changed = false;
            for reading in budget
                .agents
                .iter()
                .filter(|r| names.contains(&r.agent.as_str()))
            {
                changed |= self.probe_if_unsure(reading, budget.at_ms);
            }
            if changed {
                budget = self.budget();
            }
        }
        let (name, why) = styr_core::budget::pick(&budget, &names, budget.at_ms)
            .context("every installed agent is out of budget (see `styr usage`)")?;
        let agent = match name.as_str() {
            "agy" => AgentKind::Antigravity,
            other => other.parse().map_err(|e| anyhow::anyhow!("{e}"))?,
        };
        Ok((agent, why))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use styr_core::ids::MessageId;

    fn user(t: &str) -> EventKind {
        serde_json::from_value(serde_json::json!({
            "type": "user_message", "text": t, "origin": {"from": "terminal"}
        }))
        .unwrap()
    }
    fn said(t: &str) -> EventKind {
        EventKind::AssistantMessage {
            message: MessageId("m".into()),
            text: t.into(),
            mode: TextMode::Final,
        }
    }

    #[test]
    fn the_prompt_has_the_goal_what_was_done_and_whats_left() {
        let id = SessionId::from("01M8SPT76KKHPS6XJNJJTTG8SZ");
        let kinds = vec![
            user("Add a budget view"),
            said("Read the usage code."),
            said("Wrote budget.rs."),
            said("Added tests."),
            said("Wired the CLI."),
            user("now the app"),
            user(super::super::notes::HANDOFF_ASK),
            said("a historical note that must not recur"),
            said("You've hit your limit · resets 3pm"),
        ];
        let out = styr_core::budget::BudgetOut {
            until_ms: None,
            seen_at_ms: 0,
            message: "You've hit your limit · resets 3pm".into(),
            source: "session".into(),
        };
        let p = prompt(&Handoff {
            from: "claude",
            session: &id,
            out: Some(&out),
            brief: None,
            kinds: &kinds,
            git: Some("Uncommitted:\n M src/budget.rs\n".into()),
        });
        assert!(p.starts_with("You're taking over work from Claude"));
        assert!(p.contains("ran out of usage budget (You've hit your limit"));
        assert!(p.contains("The goal (its first prompt):\n> Add a budget view"));
        assert!(p.contains("The latest request:\n> now the app"));
        assert!(!p.contains("Read the usage code."), "only the last three");
        assert!(p.contains("> Wired the CLI."));
        assert!(!p.contains("Write a short handoff note"));
        assert!(!p.contains("a historical note that must not recur"));
        assert!(
            !p.contains("> You've hit"),
            "the limit message isn't work done"
        );
        assert!(p.contains(" M src/budget.rs"));
        assert!(p.contains("What's left"));
        // A brief beats the first prompt.
        let p = prompt(&Handoff {
            from: "codex",
            session: &id,
            out: None,
            brief: Some("Route work by budget"),
            kinds: &[],
            git: None,
        });
        assert!(p.contains("The goal (its brief):\n> Route work by budget"));
        assert!(p.contains("No git changes"));
    }

    #[test]
    fn git_summary_lists_changes_and_commits() {
        let dir = tempfile::tempdir().unwrap();
        let git = |args: &[&str]| {
            std::process::Command::new("git")
                .arg("-C")
                .arg(dir.path())
                .args(args)
                .env("GIT_AUTHOR_NAME", "t")
                .env("GIT_AUTHOR_EMAIL", "t@t")
                .env("GIT_COMMITTER_NAME", "t")
                .env("GIT_COMMITTER_EMAIL", "t@t")
                .output()
                .unwrap()
        };
        git(&["init", "-q"]);
        std::fs::write(dir.path().join("a"), "1").unwrap();
        git(&["add", "a"]);
        git(&["commit", "-qm", "first step"]);
        std::fs::write(dir.path().join("b"), "2").unwrap();
        let s = git_summary(dir.path(), now_ms() - 60_000).unwrap();
        assert!(s.contains("?? b"), "{s}");
        assert!(s.contains("first step"), "{s}");
        assert!(git_summary(&dir.path().join("nope"), 0).is_none());
    }

    /// Refusals come before anything starts: same agent, no folder, nobody verified.
    #[test]
    fn handoff_refuses_without_starting_anything() {
        use crate::store::Store;
        use styr_core::event::EventSource;
        use styr_core::ids::NativeSessionRef;
        use styr_core::ipc::SessionUpdate;
        let d = Daemon::open(Store::open_in_memory().unwrap(), vec![]).unwrap();
        let native = NativeSessionRef::new(AgentKind::Claude, "n");
        let dir = tempfile::tempdir().unwrap();
        let update = SessionUpdate {
            cwd: Some(dir.path().to_path_buf()),
            ..SessionUpdate::for_native(native.clone())
        };
        let (id, _) = d.ingest(&update, EventSource::Daemon, vec![]).unwrap();
        let err = |to| format!("{:#}", d.handoff(&id, to, "cli".into()).unwrap_err());
        assert!(err(Some(AgentKind::Claude)).contains("already claude"));
        assert!(err(None).contains("no other agent is installed and verified"));
        let (bare, _) = d
            .ingest(
                &SessionUpdate::for_native(NativeSessionRef::new(AgentKind::Codex, "m")),
                EventSource::Daemon,
                vec![],
            )
            .unwrap();
        assert!(
            format!("{:#}", d.handoff(&bare, None, "cli".into()).unwrap_err())
                .contains("no folder")
        );
    }

    /// `styr new auto` asks styrd; with nothing verified it says so plainly.
    #[tokio::test]
    async fn pick_agent_over_ipc_says_why_not() {
        use styr_core::ipc::{Request, Response};
        let d = Daemon::open(crate::store::Store::open_in_memory().unwrap(), vec![]).unwrap();
        match d.handle(Request::PickAgent).await {
            Response::Error { message } => assert!(message.contains("styr agents"), "{message}"),
            other => panic!("{other:?}"),
        }
    }
}
