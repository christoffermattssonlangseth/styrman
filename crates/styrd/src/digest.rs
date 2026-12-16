//! "While you were away" digest: per shared session with activity after
//! `since_ms`, summarizes completed turns, edited files, executed commands, and
//! the latest assistant answer.

use super::Daemon;
use crate::store::Store;
use anyhow::Result;
use std::collections::{HashMap, HashSet};
use styr_core::event::{EventKind, TextMode, ToolInfo, ToolKind, ToolOutput};
use styr_core::ids::SessionId;
use styr_core::phone::{DigestItem, ServerMsg};

const MAX_EDITS: usize = 20;
const MAX_ANSWER_CHARS: usize = 600;
const MAX_AWAY_MS: i64 = 3 * 24 * 3600 * 1000;

impl Daemon {
    pub(crate) fn digest_message(&self, since_ms: i64, device: &str) -> Result<ServerMsg> {
        // At most the last few days: it reads every event since then, under the lock.
        let floor = super::now_ms() - MAX_AWAY_MS;
        let items = compute(&self.lock().store, since_ms.max(floor))?;
        let person = self.lock().store.person_for_device(device)?;
        let tasks = self
            .task_queue(person.as_ref(), false)?
            .into_iter()
            .filter(|t| t.state == styr_core::deck::DeckState::Open)
            .collect();
        Ok(ServerMsg::Digest {
            since_ms,
            items,
            tasks,
        })
    }
}

/// Compute digest items for all shared sessions with activity after `since_ms`,
/// ordered newest first (`last_ms` descending).
pub fn compute(store: &Store, since_ms: i64) -> Result<Vec<DigestItem>> {
    let rows = store.shared_events_after(since_ms)?;
    let mut by_session: HashMap<SessionId, Acc> = HashMap::new();
    for (session, at_ms, kind) in rows {
        by_session.entry(session).or_default().apply(at_ms, kind);
    }

    let mut items: Vec<DigestItem> = by_session
        .into_iter()
        .filter_map(|(session, acc)| acc.finish(session))
        .collect();
    items.sort_by(|a, b| {
        b.last_ms
            .cmp(&a.last_ms)
            .then_with(|| a.session.0.cmp(&b.session.0))
    });
    Ok(items)
}

#[derive(Default)]
struct Acc {
    turns: u32,
    edits: Vec<String>,
    seen_edits: HashSet<String>,
    commands: u32,
    seen_commands: HashSet<String>,
    messages: HashMap<String, String>,
    answered_in_turn: bool,
    last_answer: Option<String>,
    last_ms: i64,
}

impl Acc {
    fn apply(&mut self, at_ms: i64, kind: EventKind) {
        if at_ms > self.last_ms {
            self.last_ms = at_ms;
        }
        match kind {
            EventKind::TurnStarted { .. } => {
                self.answered_in_turn = false;
            }
            EventKind::TurnEnded { last_message, .. } => {
                self.turns = self.turns.saturating_add(1);
                if !self.answered_in_turn
                    && let Some(text) = last_message
                    && !text.trim().is_empty()
                {
                    self.last_answer = Some(text);
                }
                self.answered_in_turn = false;
            }
            EventKind::AssistantMessage {
                message,
                text,
                mode,
            } => {
                let entry = self.messages.entry(message.0).or_default();
                match mode {
                    TextMode::Delta => entry.push_str(&text),
                    TextMode::Final => *entry = text,
                }
                if !entry.trim().is_empty() {
                    self.last_answer = Some(entry.clone());
                    self.answered_in_turn = true;
                }
            }
            EventKind::ToolCall {
                call, tool, output, ..
            } => match tool.kind {
                ToolKind::Edit => {
                    for path in edit_paths(&tool, output.as_ref()) {
                        if self.edits.len() >= MAX_EDITS {
                            break;
                        }
                        if self.seen_edits.insert(path.clone()) {
                            self.edits.push(path);
                        }
                    }
                }
                ToolKind::Execute => {
                    if call.0.is_empty() || self.seen_commands.insert(call.0) {
                        self.commands = self.commands.saturating_add(1);
                    }
                }
                _ => {}
            },
            _ => {}
        }
    }

    fn finish(self, session: SessionId) -> Option<DigestItem> {
        let last_answer = self.last_answer.and_then(|s| truncate_answer(&s));
        if self.turns == 0 && self.edits.is_empty() && self.commands == 0 && last_answer.is_none() {
            return None;
        }
        Some(DigestItem {
            session,
            turns: self.turns,
            edits: self.edits,
            commands: self.commands,
            last_answer,
            last_ms: self.last_ms,
        })
    }
}

fn edit_paths(tool: &ToolInfo, output: Option<&ToolOutput>) -> Vec<String> {
    if !tool.locations.is_empty() {
        return tool
            .locations
            .iter()
            .map(|p| p.to_string_lossy().into_owned())
            .filter(|s| !s.is_empty())
            .collect();
    }
    if let Some(ToolOutput::Diff { path, .. }) = output {
        let s = path.to_string_lossy().into_owned();
        if !s.is_empty() {
            return vec![s];
        }
    }
    for key in ["file_path", "path", "TargetFile", "AbsolutePath"] {
        if let Some(s) = tool.input.get(key).and_then(|v| v.as_str())
            && !s.is_empty()
        {
            return vec![s.to_owned()];
        }
    }
    vec![]
}

fn truncate_answer(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.chars().count() <= MAX_ANSWER_CHARS {
        return Some(trimmed.to_owned());
    }
    let mut out: String = trimmed.chars().take(MAX_ANSWER_CHARS - 1).collect();
    while out.ends_with(char::is_whitespace) {
        out.pop();
    }
    out.push('…');
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use styr_core::event::{EventSource, ToolStatus, TurnEndReason};
    use styr_core::ids::{AgentKind, MessageId, NativeSessionRef, ToolCallId};
    use styr_core::ipc::SessionUpdate;

    fn make_session(store: &mut Store, native: &str, shared: bool) -> SessionId {
        let (rec, _) = store
            .upsert_session(
                &SessionUpdate {
                    native: Some(NativeSessionRef::new(AgentKind::Claude, native)),
                    cwd: Some("/repo".into()),
                    ..Default::default()
                },
                100,
            )
            .unwrap();
        if shared {
            store.set_shared(&rec.id, true, 100).unwrap();
        }
        rec.id
    }

    fn edit_tool(path: &str) -> ToolInfo {
        ToolInfo {
            name: "Edit".into(),
            kind: ToolKind::Edit,
            title: format!("Edit {path}"),
            input: serde_json::json!({"file_path": path}),
            locations: vec![PathBuf::from(path)],
        }
    }

    fn exec_tool(cmd: &str) -> ToolInfo {
        ToolInfo {
            name: "Bash".into(),
            kind: ToolKind::Execute,
            title: format!("Run `{cmd}`"),
            input: serde_json::json!({"command": cmd}),
            locations: vec![],
        }
    }

    #[test]
    fn summarizes_shared_activity_after_since_ms_newest_first() {
        let mut store = Store::open_in_memory().unwrap();
        let s1 = make_session(&mut store, "s1", true);
        let s2 = make_session(&mut store, "s2", true);
        let unshared = make_session(&mut store, "unshared", false);

        // Activity at or before since_ms (1000) is ignored.
        store
            .append(
                &s1,
                EventSource::Hook,
                EventKind::TurnEnded {
                    turn: None,
                    reason: TurnEndReason::EndTurn,
                    last_message: Some("old answer".into()),
                },
                1000,
            )
            .unwrap();

        // s1: 2 turns, 2 deduped edits, 1 deduped command (running + completed), delta answer.
        store
            .append(
                &s1,
                EventSource::Hook,
                EventKind::ToolCall {
                    call: ToolCallId::from("e1"),
                    tool: edit_tool("src/a.rs"),
                    status: ToolStatus::Completed,
                    output: None,
                },
                1100,
            )
            .unwrap();
        store
            .append(
                &s1,
                EventSource::Hook,
                EventKind::ToolCall {
                    call: ToolCallId::from("e2"),
                    tool: edit_tool("src/a.rs"),
                    status: ToolStatus::Completed,
                    output: None,
                },
                1150,
            )
            .unwrap();
        store
            .append(
                &s1,
                EventSource::Hook,
                EventKind::ToolCall {
                    call: ToolCallId::from("e3"),
                    tool: edit_tool("src/b.rs"),
                    status: ToolStatus::Completed,
                    output: None,
                },
                1200,
            )
            .unwrap();
        store
            .append(
                &s1,
                EventSource::Hook,
                EventKind::ToolCall {
                    call: ToolCallId::from("c1"),
                    tool: exec_tool("cargo test"),
                    status: ToolStatus::Running,
                    output: None,
                },
                1250,
            )
            .unwrap();
        store
            .append(
                &s1,
                EventSource::Hook,
                EventKind::ToolCall {
                    call: ToolCallId::from("c1"),
                    tool: exec_tool("cargo test"),
                    status: ToolStatus::Completed,
                    output: None,
                },
                1300,
            )
            .unwrap();
        store
            .append(
                &s1,
                EventSource::Transcript,
                EventKind::AssistantMessage {
                    message: MessageId::from("m1"),
                    text: "Hello ".into(),
                    mode: TextMode::Delta,
                },
                1350,
            )
            .unwrap();
        store
            .append(
                &s1,
                EventSource::Transcript,
                EventKind::AssistantMessage {
                    message: MessageId::from("m1"),
                    text: "world!".into(),
                    mode: TextMode::Delta,
                },
                1400,
            )
            .unwrap();
        store
            .append(
                &s1,
                EventSource::Hook,
                EventKind::TurnEnded {
                    turn: None,
                    reason: TurnEndReason::EndTurn,
                    last_message: Some("fallback".into()),
                },
                1450,
            )
            .unwrap();
        store
            .append(
                &s1,
                EventSource::Hook,
                EventKind::TurnEnded {
                    turn: None,
                    reason: TurnEndReason::EndTurn,
                    last_message: None,
                },
                1500,
            )
            .unwrap();

        // s2: newer activity with TurnEnded fallback message.
        store
            .append(
                &s2,
                EventSource::Hook,
                EventKind::TurnEnded {
                    turn: None,
                    reason: TurnEndReason::EndTurn,
                    last_message: Some("Finished s2.".into()),
                },
                2000,
            )
            .unwrap();

        // Unshared session must be excluded.
        store
            .append(
                &unshared,
                EventSource::Hook,
                EventKind::TurnEnded {
                    turn: None,
                    reason: TurnEndReason::EndTurn,
                    last_message: Some("secret".into()),
                },
                3000,
            )
            .unwrap();

        let items = compute(&store, 1000).unwrap();
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].session, s2);
        assert_eq!(items[0].turns, 1);
        assert!(items[0].edits.is_empty());
        assert_eq!(items[0].commands, 0);
        assert_eq!(items[0].last_answer.as_deref(), Some("Finished s2."));
        assert_eq!(items[0].last_ms, 2000);

        assert_eq!(items[1].session, s1);
        assert_eq!(items[1].turns, 2);
        assert_eq!(items[1].edits, vec!["src/a.rs", "src/b.rs"]);
        assert_eq!(items[1].commands, 1);
        assert_eq!(items[1].last_answer.as_deref(), Some("Hello world!"));
        assert_eq!(items[1].last_ms, 1500);
    }

    #[test]
    fn caps_edits_at_20_and_truncates_long_answers() {
        let mut store = Store::open_in_memory().unwrap();
        let s = make_session(&mut store, "big", true);
        for i in 0..25 {
            store
                .append(
                    &s,
                    EventSource::Hook,
                    EventKind::ToolCall {
                        call: ToolCallId::from(format!("e{i}")),
                        tool: edit_tool(&format!("file_{i}.rs")),
                        status: ToolStatus::Completed,
                        output: None,
                    },
                    2000 + i,
                )
                .unwrap();
        }
        let long_text = "a".repeat(800);
        store
            .append(
                &s,
                EventSource::Transcript,
                EventKind::AssistantMessage {
                    message: MessageId::from("m1"),
                    text: long_text,
                    mode: TextMode::Final,
                },
                3000,
            )
            .unwrap();

        let items = compute(&store, 1000).unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].edits.len(), 20);
        let ans = items[0].last_answer.as_deref().unwrap();
        assert_eq!(ans.chars().count(), MAX_ANSWER_CHARS);
        assert!(ans.ends_with('…'));
    }

    #[test]
    fn ignores_sessions_with_only_lifecycle_events() {
        let mut store = Store::open_in_memory().unwrap();
        let s = make_session(&mut store, "quiet", true);
        store
            .append(
                &s,
                EventSource::Daemon,
                EventKind::SharingChanged { shared: true },
                2000,
            )
            .unwrap();
        assert!(compute(&store, 1000).unwrap().is_empty());
    }

    #[test]
    fn reasoning_never_reaches_the_digest() {
        let mut store = Store::open_in_memory().unwrap();
        let s = make_session(&mut store, "think", true);
        for kind in [
            EventKind::Reasoning {
                message: MessageId("r".into()),
                text: "SECRET-REASONING".into(),
                mode: styr_core::event::TextMode::Final,
            },
            EventKind::TurnEnded {
                turn: None,
                reason: TurnEndReason::EndTurn,
                last_message: None,
            },
        ] {
            store.append(&s, EventSource::Hook, kind, 2000).unwrap();
        }
        let items = compute(&store, 1000).unwrap();
        assert!(!format!("{items:?}").contains("SECRET-REASONING"));
    }
}
