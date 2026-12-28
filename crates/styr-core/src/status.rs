//! Derived session status: a pure reducer over events. The session list shows this;
//! it is recomputed from history on daemon start, never trusted from storage alone.

use crate::event::{EventKind, TimestampMs, TurnEndReason};
use crate::ids::RequestId;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionStatus {
    /// The agent is doing something.
    Working,
    /// At least one permission request is waiting for an answer.
    NeedsApproval,
    /// The turn is over and the agent waits for the next prompt.
    Waiting,
    /// The last turn failed or the agent reported a fatal error.
    Error,
    /// The session has ended.
    Done,
}

impl SessionStatus {
    /// Whether the phone should treat this as "needs you".
    pub fn needs_user(self) -> bool {
        matches!(self, Self::NeedsApproval | Self::Waiting)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    Working,
    Waiting,
    Error,
}

#[derive(Debug, Clone)]
pub struct StatusTracker {
    phase: Phase,
    /// Requests and their list titles, in arrival order.
    open_requests: Vec<(RequestId, Option<String>, bool)>,
    ended: bool,
    shared: bool,
    /// One line on what the session is doing or last said, for the phone's list.
    activity: Option<String>,
    /// The first sentence of the agent's latest message. Tool calls don't replace
    /// it, and a new turn keeps it until the agent says something else.
    said: Option<String>,
    /// When `said` last changed (see `apply_at`).
    said_at: TimestampMs,
    /// A permission or question the phone didn't answer in time: the agent now asks
    /// in its terminal, and waits for you there until it moves on.
    asking_in_terminal: Option<(RequestId, String)>,
    /// The open requests came between turns (a dialog of the agent's own, say
    /// "switch to a cheaper model?"): answering them leaves it waiting, not working.
    asked_while_waiting: bool,
}

/// The first non-empty line of `text`, at most 120 characters.
fn first_line(text: &str) -> Option<String> {
    let line = text.lines().map(str::trim).find(|l| !l.is_empty())?;
    let line = line.trim_start_matches(['#', '*', '-', '>', ' ']).trim();
    if line.is_empty() {
        return None;
    }
    Some(if line.chars().count() > 120 {
        format!("{}…", line.chars().take(119).collect::<String>())
    } else {
        line.to_owned()
    })
}

impl Default for StatusTracker {
    fn default() -> Self {
        // A freshly started interactive session sits at its prompt.
        Self {
            phase: Phase::Waiting,
            open_requests: Vec::new(),
            ended: false,
            shared: false,
            activity: None,
            said: None,
            said_at: 0,
            asking_in_terminal: None,
            asked_while_waiting: false,
        }
    }
}

impl StatusTracker {
    pub fn apply(&mut self, ev: &EventKind) {
        use EventKind::*;
        match ev {
            SessionStarted { .. } => {
                // A resume/clear starts a fresh lifecycle.
                self.asking_in_terminal = None;
                self.ended = false;
                self.phase = Phase::Waiting;
                self.open_requests.retain(|(_, _, goal)| *goal);
            }
            SessionEnded { .. } => {
                self.ended = true;
                self.open_requests.clear();
            }
            SharingChanged { shared } => self.shared = *shared,
            UserMessage { .. } | TurnStarted { .. } => {
                self.asked_while_waiting = false;
                self.phase = Phase::Working;
                self.activity = None;
                self.asking_in_terminal = None;
            }
            Reasoning { .. } | Plan { .. } => {
                // Read from the transcript on a timer, so they can arrive after TurnEnded.
                if self.phase != Phase::Waiting {
                    self.phase = Phase::Working;
                }
            }
            ToolCall { tool, .. } => {
                self.asking_in_terminal = None;
                self.phase = Phase::Working;
                self.activity = first_line(&tool.title);
            }
            AssistantMessage { text, mode, .. } => {
                if self.phase != Phase::Waiting {
                    self.phase = Phase::Working;
                }
                if *mode == crate::event::TextMode::Final
                    && let Some(l) = first_line(text)
                {
                    self.activity = Some(l);
                }
                if *mode == crate::event::TextMode::Final
                    && let Some(s) = crate::work::status_from_message(text)
                {
                    self.said = Some(s);
                }
            }
            PermissionRequested { request, tool, .. } => {
                if self.open_requests.is_empty() {
                    self.asked_while_waiting = self.phase == Phase::Waiting;
                }
                self.phase = Phase::Working;
                self.open_requests.retain(|(id, _, _)| id != request);
                self.open_requests.push((
                    request.clone(),
                    first_line(&tool.title),
                    tool.name == crate::event::GOAL_RESERVE_TOOL,
                ));
            }
            PermissionResolved {
                request, outcome, ..
            } => {
                if let Some(index) = self
                    .open_requests
                    .iter()
                    .position(|(id, _, _)| id == request)
                {
                    let (request, title, _) = self.open_requests.remove(index);
                    if *outcome == crate::event::PermissionOutcome::TimedOut {
                        let title = title.map_or_else(
                            || "Asking in the terminal".into(),
                            |title| format!("In the terminal: {title}"),
                        );
                        self.asking_in_terminal = Some((request, title));
                    }
                }
                if self.open_requests.is_empty() && std::mem::take(&mut self.asked_while_waiting) {
                    self.phase = Phase::Waiting;
                }
            }
            TurnEnded {
                reason,
                last_message,
                ..
            } => {
                self.open_requests.retain(|(_, _, goal)| *goal);
                self.asking_in_terminal = None;
                if let Some(l) = last_message.as_deref().and_then(first_line) {
                    self.activity = Some(l);
                }
                if let Some(s) = last_message
                    .as_deref()
                    .and_then(crate::work::status_from_message)
                {
                    self.said = Some(s);
                }
                self.phase = match reason {
                    TurnEndReason::Failed => Phase::Error,
                    _ => Phase::Waiting,
                };
            }
            Error { fatal: true, .. } => self.phase = Phase::Error,
            Error { fatal: false, .. }
            | Notice { .. }
            | TaskEnded { .. }
            | TaskStarted { .. }
            | FileShared { .. }
            | Checks { .. }
            | AgentChecks { .. }
            | GoalReport { .. }
            | GoalReportUpdate { .. } => {}
        }
    }

    pub fn status(&self) -> SessionStatus {
        if self.ended {
            SessionStatus::Done
        } else if !self.open_requests.is_empty() || self.asking_in_terminal.is_some() {
            SessionStatus::NeedsApproval
        } else {
            match self.phase {
                Phase::Working => SessionStatus::Working,
                Phase::Waiting => SessionStatus::Waiting,
                Phase::Error => SessionStatus::Error,
            }
        }
    }

    /// What the session is doing (the open approval first), for the phone's list.
    pub fn activity(&self) -> Option<String> {
        if self.ended {
            return None;
        }
        self.open_requests
            .iter()
            .rev()
            .find_map(|(_, title, _)| title.clone())
            .or_else(|| {
                self.asking_in_terminal
                    .as_ref()
                    .map(|(_, title)| title.clone())
            })
            .or_else(|| self.activity.clone())
    }

    /// What the agent last said, as one short sentence (never a tool call).
    pub fn said(&self) -> Option<&str> {
        self.said.as_deref()
    }

    /// When it said that, among events given with their times.
    pub fn said_at(&self) -> TimestampMs {
        self.said_at
    }

    /// `apply`, noting the time if the agent said something new (a turn's end
    /// repeating its last message isn't new).
    pub fn apply_at(&mut self, ev: &EventKind, at_ms: TimestampMs) {
        let before = self.said.clone();
        self.apply(ev);
        if self.said != before {
            self.said_at = at_ms;
        }
    }

    pub fn shared(&self) -> bool {
        self.shared
    }

    /// Permission requests that never got a `PermissionResolved`.
    pub fn open_requests(&self) -> impl Iterator<Item = &RequestId> {
        self.open_requests.iter().map(|(request, _, _)| request)
    }

    pub fn turn_requests(&self) -> impl Iterator<Item = &RequestId> {
        self.open_requests
            .iter()
            .filter(|(_, _, goal)| !goal)
            .map(|(request, _, _)| request)
    }

    /// The request that timed out on the phone and is still in the agent's terminal.
    pub fn terminal_request(&self) -> Option<&RequestId> {
        self.asking_in_terminal.as_ref().map(|(request, _)| request)
    }

    pub fn replay<'a>(events: impl IntoIterator<Item = &'a EventKind>) -> Self {
        let mut t = Self::default();
        for e in events {
            t.apply(e);
        }
        t
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::event::*;
    use crate::ids::*;

    fn tool(title: &str) -> ToolInfo {
        serde_json::from_value(
            serde_json::json!({"name": "Bash", "kind": "execute", "title": title, "input": null}),
        )
        .unwrap()
    }

    /// The follower reads reasoning and plans late: after the turn ended they must not
    /// bring the session back to Working.
    #[test]
    fn late_reasoning_or_plan_leaves_a_finished_turn_waiting() {
        let mut t = StatusTracker::default();
        t.apply(&EventKind::TurnStarted { turn: None });
        t.apply(&EventKind::TurnEnded {
            turn: None,
            reason: TurnEndReason::EndTurn,
            last_message: None,
        });
        assert_eq!(t.phase, Phase::Waiting);
        t.apply(&EventKind::Reasoning {
            message: MessageId("m".into()),
            text: "thinking".into(),
            mode: TextMode::Final,
        });
        assert_eq!(t.phase, Phase::Waiting);
        t.apply(&EventKind::Plan { entries: vec![] });
        assert_eq!(t.phase, Phase::Waiting);
    }

    /// Unanswered on the phone, the agent asks in its terminal: that needs you until
    /// it moves on, though no request is open anymore.
    #[test]
    fn a_dialog_answered_between_turns_leaves_it_waiting() {
        let mut t = StatusTracker::default();
        t.apply(&EventKind::TurnStarted { turn: None });
        t.apply(&EventKind::TurnEnded {
            turn: None,
            reason: TurnEndReason::EndTurn,
            last_message: None,
        });
        t.apply(&EventKind::PermissionRequested {
            request: RequestId("d".into()),
            call: None,
            tool: tool("Switch to a cheaper model?"),
            reason: None,
            options: vec![],
            expires_at_ms: None,
            decided_by: None,
            command_comparison: None,
        });
        assert_eq!(t.status(), SessionStatus::NeedsApproval);
        t.apply(&EventKind::PermissionResolved {
            request: RequestId("d".into()),
            outcome: PermissionOutcome::Cancelled,
            by: Resolver::Daemon,
            decided_by: None,
        });
        assert_eq!(t.status(), SessionStatus::Waiting);
    }

    #[test]
    fn a_question_left_to_the_terminal_still_needs_you() {
        let mut t = StatusTracker::default();
        t.apply(&EventKind::TurnStarted { turn: None });
        t.apply(&EventKind::PermissionRequested {
            request: RequestId("q".into()),
            call: None,
            tool: tool("Which colour?"),
            reason: None,
            options: vec![],
            expires_at_ms: None,
            decided_by: None,
            command_comparison: None,
        });
        t.apply(&EventKind::PermissionResolved {
            request: RequestId("q".into()),
            outcome: PermissionOutcome::TimedOut,
            by: Resolver::Daemon,
            decided_by: None,
        });
        assert_eq!(t.status(), SessionStatus::NeedsApproval);
        assert_eq!(
            t.activity().as_deref(),
            Some("In the terminal: Which colour?")
        );
        t.apply(&EventKind::ToolCall {
            call: ToolCallId("c".into()),
            tool: tool("Run `ls`"),
            status: ToolStatus::Completed,
            output: None,
        });
        assert_eq!(t.status(), SessionStatus::Working, "it moved on");
    }

    #[test]
    fn what_was_said_outlasts_tool_calls_and_a_new_turn() {
        let mut t = StatusTracker::default();
        t.apply(&EventKind::AssistantMessage {
            message: MessageId("m".into()),
            text: "Testing the delay bounds. Then the docs.".into(),
            mode: TextMode::Final,
        });
        t.apply(&EventKind::ToolCall {
            call: ToolCallId("c".into()),
            tool: tool("Run `cargo test`"),
            status: ToolStatus::Running,
            output: None,
        });
        t.apply(&EventKind::TurnStarted { turn: None });
        assert_eq!(t.said(), Some("Testing the delay bounds"));
    }

    #[test]
    fn what_was_said_keeps_the_time_it_was_first_recorded() {
        let mut t = StatusTracker::default();
        let message = EventKind::AssistantMessage {
            message: MessageId("m".into()),
            text: "Writing tests.".into(),
            mode: TextMode::Final,
        };
        t.apply_at(&message, 10);
        t.apply_at(
            &EventKind::ToolCall {
                call: ToolCallId("c".into()),
                tool: tool("Run `ls`"),
                status: ToolStatus::Running,
                output: None,
            },
            20,
        );
        t.apply_at(
            &EventKind::TurnEnded {
                turn: None,
                reason: TurnEndReason::EndTurn,
                last_message: Some("Writing tests.".into()),
            },
            30,
        );
        assert_eq!((t.said(), t.said_at()), (Some("Writing tests"), 10));
    }

    #[test]
    fn activity_follows_what_the_agent_is_doing() {
        let mut t = StatusTracker::default();
        t.apply(&EventKind::UserMessage {
            text: "go".into(),
            origin: Origin::Terminal,
            prompt_id: None,
        });
        assert_eq!(t.activity(), None);
        t.apply(&EventKind::ToolCall {
            call: ToolCallId("c".into()),
            tool: tool("Run `cargo test`"),
            status: ToolStatus::Pending,
            output: None,
        });
        assert_eq!(t.activity().as_deref(), Some("Run `cargo test`"));
        t.apply(&EventKind::PermissionRequested {
            request: RequestId("r".into()),
            call: None,
            tool: tool("Run `rm -rf build`"),
            reason: None,
            options: vec![],
            expires_at_ms: None,
            decided_by: None,
            command_comparison: None,
        });
        assert_eq!(t.activity().as_deref(), Some("Run `rm -rf build`"));
        t.apply(&EventKind::PermissionResolved {
            request: RequestId("r".into()),
            outcome: serde_json::from_value(serde_json::json!({"outcome": "cancelled"})).unwrap(),
            by: serde_json::from_value(serde_json::json!({"by": "terminal"})).unwrap(),
            decided_by: None,
        });
        assert_eq!(t.activity().as_deref(), Some("Run `cargo test`"));
        t.apply(&EventKind::TurnEnded {
            turn: None,
            reason: TurnEndReason::EndTurn,
            last_message: Some("\n## Done. All 41 tests pass\nmore".into()),
        });
        assert_eq!(t.activity().as_deref(), Some("Done. All 41 tests pass"));
        t.apply(&EventKind::SessionEnded { reason: None });
        assert_eq!(t.activity(), None);
    }
}
