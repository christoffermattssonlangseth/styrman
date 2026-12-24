//! What Siri and the Action button ask the Mac (`GET /v1/status-line`): two spoken
//! sentences, the request that has waited longest, and the Lead to tell things to.
//! Built from what the app already shows (open requests, the Work list, the live
//! Lead), and only from sessions this device may see.

use crate::api::Need;
use crate::daemon::Daemon;
use crate::peers::agent_label;
use std::collections::HashMap;
use styr_core::SessionStatus;
use styr_core::event::{EventKind, ToolInfo, ToolKind, now_ms};
use styr_core::ids::SessionId;
use styr_core::ipc::SessionSummary;
use styr_core::status_line::{OldestRequest, StatusLine};
use styr_core::work::{WorkEntry, WorkGroup};

/// A question is cut to this many characters before it is read aloud.
const SPOKEN_QUESTION: usize = 200;
const SPOKEN_OPTIONS: usize = 4;

impl Daemon {
    pub fn status_line(&self, device: &str) -> anyhow::Result<StatusLine> {
        let may_read = |id: &SessionId| self.check(device, Need::Read, Some(id)).is_ok();
        let (sessions, pending) = self.phone_snapshot(false)?;
        let visible: HashMap<SessionId, SessionSummary> = sessions
            .into_iter()
            .filter(|s| s.shared && may_read(&s.id))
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

        let lead = self.live_lead()?.filter(|id| {
            visible.get(id).is_some_and(|s| s.accepts_prompts)
                && self.check(device, Need::Reply, Some(id)).is_ok()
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

/// Who is asking and for what. Commands, paths and diffs are never included.
fn describe(summary: &SessionSummary, tool: &ToolInfo) -> String {
    let agent = agent_label(summary.agent);
    let who = match summary.cwd.as_ref().and_then(|p| p.file_name()) {
        Some(repo) => format!("{agent} in {}", repo.to_string_lossy()),
        None => agent.to_owned(),
    };
    if tool.name == "AskUserQuestion"
        && let Some(first) = tool.input["questions"].get(0)
        && let Some(question) = first["question"].as_str()
    {
        let mut out = format!("{who} asks: {}", end_sentence(&speakable(question)));
        let options: Vec<String> = first["options"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|o| o["label"].as_str())
            .take(SPOKEN_OPTIONS)
            .map(speakable)
            .collect();
        if !options.is_empty() {
            out.push_str(&format!(" The choices are: {}.", options.join(", ")));
        }
        return out;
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

fn end_sentence(text: &str) -> String {
    if text.ends_with(['.', '?', '!', '…']) {
        text.to_owned()
    } else {
        format!("{text}.")
    }
}

/// An agent's words without the code in them: fenced blocks are dropped, and inline
/// code, links, paths and flags become "something".
fn speakable(text: &str) -> String {
    let mut plain = String::new();
    // Odd parts of a split on backticks are code.
    for (i, block) in text.split("```").enumerate() {
        if i % 2 == 1 {
            continue;
        }
        for (j, part) in block.split('`').enumerate() {
            plain.push_str(if j % 2 == 1 { " something " } else { part });
        }
    }
    let words: Vec<&str> = plain
        .split_whitespace()
        .map(|word| {
            let bare = word.trim_end_matches(['.', ',', '?', '!', ':', ';', ')']);
            let code = bare.contains("://")
                || bare.contains("::")
                || bare.contains('\\')
                || bare.contains("()")
                || bare.contains('=')
                || bare.contains('_')
                || bare.starts_with(['/', '~'])
                || bare.starts_with("--")
                || (bare.contains('/') && bare.contains('.'));
            if code { "something" } else { word }
        })
        .collect();
    let line = words.join(" ");
    if line.chars().count() <= SPOKEN_QUESTION {
        return line;
    }
    let cut: String = line.chars().take(SPOKEN_QUESTION).collect();
    let cut = cut.rsplit_once(' ').map_or(cut.as_str(), |(head, _)| head);
    format!("{cut}…")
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

    #[test]
    fn code_is_not_read_aloud() {
        assert_eq!(
            speakable("Run `rm -rf build` or edit src/main.rs with --force?"),
            "Run something or edit something with something"
        );
        assert_eq!(
            speakable("Keep this and/or that?"),
            "Keep this and/or that?"
        );
        assert_eq!(speakable("Use this?\n```sh\nsecret\n```"), "Use this?");
    }
}
