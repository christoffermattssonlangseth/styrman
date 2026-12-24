//! What Siri and the Action button ask the Mac (`GET /v1/status-line`): two spoken
//! sentences, the request that has waited longest, and the Lead to tell things to.
//! Built from what the app already shows (open requests, the Work list, the live
//! Lead), and only from sessions this device may see.

use crate::api::Need;
use crate::daemon::Daemon;
use crate::peers::agent_label;
use crate::policy::Role;
use std::collections::HashMap;
use styr_core::SessionStatus;
use styr_core::event::{EventKind, ToolInfo, ToolKind, now_ms};
use styr_core::ids::SessionId;
use styr_core::ipc::SessionSummary;
use styr_core::status_line::{OldestRequest, StatusLine};
use styr_core::work::{WorkEntry, WorkGroup};

impl Daemon {
    pub fn status_line(&self, device: &str) -> anyhow::Result<StatusLine> {
        let (sessions, pending) = self.phone_snapshot(false)?;
        // `Need::Read` ignores the session: team workspaces are the Work list's rule.
        let allowed =
            self.phone_visible_sessions(device, sessions.iter().map(|s| (&s.id, s.cwd.as_deref())));
        let visible: HashMap<SessionId, SessionSummary> = sessions
            .into_iter()
            .filter(|s| s.shared && allowed.contains(&s.id))
            .map(|s| (s.id.clone(), s))
            .collect();

        let mut requests = 0u32;
        let mut oldest: Option<OldestRequest> = None;
        for p in &pending {
            let Some(summary) = visible.get(&p.session) else {
                continue;
            };
            requests += 1;
            let Some(event) = self
                .phone_events_between(device, &p.session, p.seq, p.seq)?
                .and_then(|events| events.into_iter().next())
            else {
                continue;
            };
            let EventKind::PermissionRequested { tool, .. } = event.kind else {
                continue;
            };
            if oldest.as_ref().is_none_or(|o| event.at_ms < o.since_ms) {
                oldest = Some(OldestRequest {
                    session: p.session.clone(),
                    request: p.request.clone(),
                    spoken: describe(summary, &tool),
                    since_ms: event.at_ms,
                });
            }
        }

        // Work marked as needing you that isn't one of the requests above.
        let (mut needs_you, mut moving, mut ready) = (requests, 0, 0);
        if let Some((work, _)) = self.work_overview(device) {
            needs_you += work
                .entries
                .iter()
                .filter(|e| e.group() == WorkGroup::NeedsYou)
                .filter(|e| match e {
                    WorkEntry::Feature { item, .. } => item.derived.asking.is_none(),
                    _ => true,
                })
                .count() as u32;
            moving = work.counts.active;
            ready = work.counts.ready;
        }
        // Agents busy without a Work row still count as something moving.
        if moving == 0 {
            moving = visible
                .values()
                .filter(|s| s.status == SessionStatus::Working)
                .count() as u32;
        }

        // The Lead is its owner's: a team member or approver isn't offered it.
        let lead = self.live_lead()?.filter(|id| {
            visible.get(id).is_some_and(|s| s.accepts_prompts)
                && self
                    .check(device, Need::Reply, Some(id))
                    .is_ok_and(|person| person.is_none_or(|p| p.role == Role::Owner))
        });
        Ok(StatusLine {
            text: sentences(needs_you, moving, ready),
            needs_you,
            moving,
            ready,
            lead,
            oldest,
            at_ms: now_ms(),
        })
    }
}

fn sentences(needs_you: u32, moving: u32, ready: u32) -> String {
    let needs = match needs_you {
        0 => "Nothing needs you.".to_owned(),
        1 => "1 thing needs you.".to_owned(),
        n => format!("{n} things need you."),
    };
    let are = |n: u32| if n == 1 { "is" } else { "are" };
    let rest = match (moving, ready) {
        (0, 0) => "Nothing is moving or ready.".to_owned(),
        (m, 0) => format!("{m} {} moving and nothing is ready.", are(m)),
        (0, r) => format!("Nothing is moving and {r} {} ready.", are(r)),
        (m, r) => format!("{m} {} moving and {r} {} ready.", are(m), are(r)),
    };
    format!("{needs} {rest}")
}

/// Who is asking and for what kind of thing. The agent's own words (questions,
/// choices, commands, paths) are never included: they are read in the app.
fn describe(summary: &SessionSummary, tool: &ToolInfo) -> String {
    let agent = agent_label(summary.agent);
    let who = match summary.cwd.as_ref().and_then(|p| p.file_name()) {
        Some(repo) => format!("{agent} in {}", repo.to_string_lossy()),
        None => agent.to_owned(),
    };
    if tool.name == "AskUserQuestion" {
        return format!("{who} has a question. Open Styrman to read it.");
    }
    let want = match tool.kind {
        ToolKind::Execute => "wants to run a command",
        ToolKind::Edit => "wants to change a file",
        ToolKind::Delete => "wants to delete a file",
        ToolKind::Move => "wants to move a file",
        ToolKind::Fetch => "wants to fetch something from the web",
        _ => "needs your approval",
    };
    format!("{who} {want}.")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn two_sentences() {
        assert_eq!(
            sentences(0, 0, 0),
            "Nothing needs you. Nothing is moving or ready."
        );
        assert_eq!(
            sentences(1, 3, 1),
            "1 thing needs you. 3 are moving and 1 is ready."
        );
        assert_eq!(
            sentences(2, 0, 2),
            "2 things need you. Nothing is moving and 2 are ready."
        );
    }
}
