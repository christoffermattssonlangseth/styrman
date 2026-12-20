//! Replies as they're written: while a shared Claude or Codex session is working,
//! follow its transcript file and pass on each piece of text the agent writes
//! (between tool calls, and the answer itself) as soon as it's in the file, instead
//! of only the last message when the turn ends.
//!
//! Hooks still bring the final message at the end of the turn; `Daemon::ingest`
//! drops a message whose text this turn already brought, from either side.
//! Only text the agent writes is read (no tool output, nothing from subagents), and
//! only from where the file stood when following began: history isn't replayed.

use crate::daemon::Daemon;
use std::collections::{HashMap, HashSet};
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use styr_core::event::{EventKind, PlanEntry, PlanStatus, TextMode};
use styr_core::ids::MessageId;
use styr_core::ids::{AgentKind, NativeSessionRef, SessionId};
use tokio::sync::watch;

const TICK: Duration = Duration::from_millis(500);
/// Most read from a transcript in one go (a huge paste or tool dump in between).
const MAX_READ: u64 = 4 * 1024 * 1024;

/// A session to follow (see `Daemon::follow_targets`).
pub struct Target {
    pub id: SessionId,
    pub native: styr_core::ids::NativeSessionRef,
    pub path: std::path::PathBuf,
    /// Working or asking: read what's new. Otherwise just keep up with the file.
    pub active: bool,
}

type Cursors = HashMap<SessionId, Arc<Mutex<Cursor>>>;

struct Cursor {
    native: NativeSessionRef,
    offset: Option<u64>,
    pending: Vec<EventKind>,
}

impl Cursor {
    fn flush(&mut self, daemon: &Daemon, session: &SessionId) {
        if self.pending.is_empty() {
            return;
        }
        match daemon.ingest_transcript(session, &self.native, &self.pending) {
            Ok(()) => self.pending.clear(),
            Err((committed, error)) => {
                self.pending.drain(..committed);
                tracing::warn!(%session, %error, "passing on transcript text; will retry");
            }
        }
    }
}

/// Where each followed transcript has been read up to, including uncommitted events.
#[derive(Default)]
pub struct Follower {
    cursors: Mutex<Cursors>,
}

impl Follower {
    fn cursors(&self) -> std::sync::MutexGuard<'_, Cursors> {
        self.cursors.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Read what's new in one session's transcript and pass it on.
    pub fn step(&self, daemon: &Daemon, t: &Target) {
        let cursor = self
            .cursors()
            .entry(t.id.clone())
            .or_insert_with(|| {
                Arc::new(Mutex::new(Cursor {
                    native: t.native.clone(),
                    offset: None,
                    pending: Vec::new(),
                }))
            })
            .clone();
        // The polling loop and hook catch-up may read the same session. Only
        // advance its cursor and ingest under this session's lock.
        let mut cursor = cursor.lock().unwrap_or_else(|p| p.into_inner());
        cursor.flush(daemon, &t.id);
        if !cursor.pending.is_empty() {
            return;
        }
        if cursor.native != t.native {
            cursor.native = t.native.clone();
            cursor.offset = None;
        }
        let Ok(len) = std::fs::metadata(&t.path).map(|m| m.len()) else {
            return;
        };
        let from = match cursor.offset {
            Some(from) if t.active && len > from => from,
            _ => {
                // First sight, truncation or idle: keep up without reading history.
                cursor.offset = Some(len);
                return;
            }
        };
        let (texts, ended, consumed) =
            match read_new(&t.path, from, t.native.agent, &t.native.native_id) {
                Ok(r) => r,
                Err(e) => {
                    tracing::debug!(session = %t.id, "reading transcript: {e:#}");
                    return;
                }
            };
        cursor.offset = Some(from + consumed);
        cursor.pending = texts
            .into_iter()
            .map(|(key, text)| EventKind::AssistantMessage {
                message: MessageId(format!("{}:t:{key}", t.native.native_id)),
                text,
                mode: TextMode::Final,
            })
            .chain(ended)
            .collect();
        cursor.flush(daemon, &t.id);
    }

    fn flush_removed(&self, daemon: &Daemon, followed: &HashSet<&SessionId>) {
        let removed: Vec<_> = self
            .cursors()
            .iter()
            .filter(|(id, _)| !followed.contains(id))
            .map(|(id, cursor)| (id.clone(), cursor.clone()))
            .collect();
        for (id, handle) in removed {
            let mut cursor = handle.lock().unwrap_or_else(|p| p.into_inner());
            // A session that just ended can still have an uncommitted suffix.
            // Ingest itself checks that the session is still shared.
            cursor.flush(daemon, &id);
            if cursor.pending.is_empty() {
                let mut cursors = self.cursors();
                if Arc::strong_count(&handle) == 2
                    && cursors
                        .get(&id)
                        .is_some_and(|current| Arc::ptr_eq(current, &handle))
                {
                    cursors.remove(&id);
                }
            }
        }
    }

    /// Before a hook's events (a tool starting, the turn ending): pass on the text
    /// written before them first, so it shows above them.
    pub fn catch_up(&self, daemon: &Daemon, session: &SessionId) {
        if let Ok(Some(t)) = daemon.follow_target(session) {
            self.step(daemon, &t);
        }
    }
}

pub async fn run(daemon: Arc<Daemon>, mut stop: watch::Receiver<bool>) {
    loop {
        tokio::select! {
            _ = stop.wait_for(|v| *v) => return,
            _ = tokio::time::sleep(TICK) => {}
        }
        let d = daemon.clone();
        let stopped = stop.clone();
        let _ = tokio::task::spawn_blocking(move || {
            let targets = match d.follow_targets() {
                Ok(t) => t,
                Err(e) => {
                    tracing::warn!("listing transcripts to follow: {e:#}");
                    return;
                }
            };
            let ids = targets.iter().map(|t| &t.id).collect();
            d.follower.flush_removed(&d, &ids);
            for t in &targets {
                if *stopped.borrow() {
                    break;
                }
                d.follower.step(&d, t);
            }
        })
        .await;
    }
}

/// What's new in the complete lines after `from`: the agent's text, background tasks
/// that finished, and how many bytes the lines took.
type NewLines = (Vec<(String, String)>, Vec<EventKind>, u64);

fn read_new(
    path: &Path,
    from: u64,
    agent: AgentKind,
    native_id: &str,
) -> std::io::Result<NewLines> {
    let mut f = std::fs::File::open(path)?;
    f.seek(SeekFrom::Start(from))?;
    let mut buf = Vec::new();
    f.take(MAX_READ).read_to_end(&mut buf)?;
    // Only whole lines: the last one may still be being written.
    let Some(end) = buf.iter().rposition(|&b| b == b'\n') else {
        // One line longer than MAX_READ: skip it rather than stall.
        return Ok((
            vec![],
            vec![],
            if buf.len() as u64 >= MAX_READ {
                buf.len() as u64
            } else {
                0
            },
        ));
    };
    let lines: Vec<serde_json::Value> = buf[..end]
        .split(|&b| b == b'\n')
        .filter_map(|line| serde_json::from_slice(line).ok())
        .collect();
    let texts = lines
        .iter()
        .flat_map(|v| match agent {
            AgentKind::Claude => claude_text(v),
            AgentKind::Codex => codex_text(v),
            _ => vec![],
        })
        .collect();
    // Background tasks that ended, what the agent thought, its to-do list.
    let ended = match agent {
        AgentKind::Claude => lines
            .iter()
            .flat_map(|v| {
                let mut e = claude_tasks_ended(v);
                e.extend(claude_thinking(v, native_id));
                e
            })
            .collect(),
        AgentKind::Codex => lines
            .iter()
            .flat_map(|v| {
                let mut e = codex_reasoning(v, native_id);
                e.extend(codex_plan(v));
                e
            })
            .collect(),
        _ => vec![],
    };
    Ok((texts, ended, end as u64 + 1))
}

/// Claude Code: a background task's notification, queued while the agent works:
/// `{"type":"queue-operation","operation":"enqueue","content":"<task-notification>…"}`.
/// (When it's idle, the notification starts a turn and arrives through the hook.)
fn claude_tasks_ended(v: &serde_json::Value) -> Vec<EventKind> {
    if v["type"] != "queue-operation" || v["operation"] != "enqueue" {
        return vec![];
    }
    v["content"]
        .as_str()
        .map(styr_adapter_claude::task_notifications)
        .unwrap_or_default()
}

/// Claude Code: `{"type":"assistant","uuid":…,"message":{"content":[{"type":"text","text":…}]}}`,
/// one content block per line. Subagents' lines (`isSidechain`) are theirs, not the session's.
fn claude_text(v: &serde_json::Value) -> Vec<(String, String)> {
    if v["type"] != "assistant" || v["isSidechain"] == true {
        return vec![];
    }
    let uuid = v["uuid"].as_str().unwrap_or_default();
    let Some(blocks) = v["message"]["content"].as_array() else {
        return vec![];
    };
    blocks
        .iter()
        .enumerate()
        .filter(|(_, b)| b["type"] == "text")
        .filter_map(|(i, b)| {
            let text = b["text"].as_str()?.trim();
            (!text.is_empty()).then(|| (format!("{uuid}:{i}"), text.to_owned()))
        })
        .collect()
}

/// Claude Code: a thinking block, `{"type":"thinking","thinking":…}`, one per line.
/// Redacted ones (empty text, or `redacted_thinking`) say nothing and give no event.
fn claude_thinking(v: &serde_json::Value, native_id: &str) -> Vec<EventKind> {
    if v["type"] != "assistant" || v["isSidechain"] == true {
        return vec![];
    }
    let uuid = v["uuid"].as_str().unwrap_or_default();
    let Some(blocks) = v["message"]["content"].as_array() else {
        return vec![];
    };
    blocks
        .iter()
        .enumerate()
        .filter(|(_, b)| b["type"] == "thinking")
        .filter_map(|(i, b)| {
            let text = b["thinking"].as_str()?.trim();
            (!text.is_empty()).then(|| EventKind::Reasoning {
                message: MessageId(format!("{native_id}:r:{uuid}:{i}")),
                text: text.to_owned(),
                mode: TextMode::Final,
            })
        })
        .collect()
}

/// Codex rollout: a reasoning item's summary,
/// `{"type":"response_item","payload":{"type":"reasoning","summary":[{"type":"summary_text","text":…}]}}`.
/// The reasoning itself is encrypted; no summary, no event.
fn codex_reasoning(v: &serde_json::Value, native_id: &str) -> Vec<EventKind> {
    let p = &v["payload"];
    if v["type"] != "response_item" || p["type"] != "reasoning" {
        return vec![];
    }
    let text: Vec<&str> = p["summary"]
        .as_array()
        .map(|parts| {
            parts
                .iter()
                .filter_map(|b| b["text"].as_str())
                .map(str::trim)
                .filter(|t| !t.is_empty())
                .collect()
        })
        .unwrap_or_default();
    if text.is_empty() {
        return vec![];
    }
    let key = match &v["ordinal"] {
        serde_json::Value::Number(n) => n.to_string(),
        _ => p["id"].as_str().unwrap_or("rs").to_owned(),
    };
    vec![EventKind::Reasoning {
        message: MessageId(format!("{native_id}:r:{key}")),
        text: text.join("\n\n"),
        mode: TextMode::Final,
    }]
}

/// Codex rollout: the `update_plan` tool,
/// `{"type":"response_item","payload":{"type":"function_call","name":"update_plan",
/// "arguments":"{\"plan\":[{\"step\":…,\"status\":\"in_progress\"}]}"}}`.
fn codex_plan(v: &serde_json::Value) -> Vec<EventKind> {
    let p = &v["payload"];
    if v["type"] != "response_item" || p["type"] != "function_call" || p["name"] != "update_plan" {
        return vec![];
    }
    let Some(args) = p["arguments"]
        .as_str()
        .and_then(|a| serde_json::from_str::<serde_json::Value>(a).ok())
    else {
        return vec![];
    };
    let Some(steps) = args["plan"].as_array() else {
        return vec![];
    };
    let entries: Vec<PlanEntry> = steps
        .iter()
        .filter_map(|s| {
            let content = s["step"].as_str()?.trim().to_owned();
            let status = match s["status"].as_str() {
                Some("in_progress") => PlanStatus::InProgress,
                Some("completed") => PlanStatus::Completed,
                _ => PlanStatus::Pending,
            };
            (!content.is_empty()).then_some(PlanEntry { content, status })
        })
        .collect();
    if entries.is_empty() {
        vec![]
    } else {
        vec![EventKind::Plan { entries }]
    }
}

/// Codex rollout: `{"type":"response_item","ordinal":…,"payload":{"type":"message",
/// "role":"assistant","content":[{"type":"output_text","text":…}]}}`, both the
/// in-between updates ("commentary") and the final answer.
fn codex_text(v: &serde_json::Value) -> Vec<(String, String)> {
    let p = &v["payload"];
    if v["type"] != "response_item" || p["type"] != "message" || p["role"] != "assistant" {
        return vec![];
    }
    let text: String = p["content"]
        .as_array()
        .map(|blocks| {
            blocks
                .iter()
                .filter(|b| b["type"] == "output_text")
                .filter_map(|b| b["text"].as_str())
                .collect::<Vec<_>>()
                .join("\n")
        })
        .unwrap_or_default();
    let text = text.trim();
    if text.is_empty() {
        return vec![];
    }
    let key = match &v["ordinal"] {
        serde_json::Value::Number(n) => n.to_string(),
        _ => p["id"].as_str().unwrap_or("msg").to_owned(),
    };
    vec![(key, text.to_owned())]
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::io::Write;

    #[test]
    fn claude_text_blocks_only_and_not_subagents() {
        let line = json!({"type": "assistant", "uuid": "u1", "message": {"role": "assistant",
            "content": [{"type": "text", "text": "Looking at the parser first."}]}});
        assert_eq!(
            claude_text(&line),
            [("u1:0".to_owned(), "Looking at the parser first.".to_owned())]
        );
        let tool = json!({"type": "assistant", "uuid": "u2", "message": {"content": [{"type": "tool_use", "name": "Bash"}]}});
        assert!(claude_text(&tool).is_empty());
        let thinking = json!({"type": "assistant", "uuid": "u3", "message": {"content": [{"type": "thinking", "thinking": "hm"}]}});
        assert!(claude_text(&thinking).is_empty());
        let sub = json!({"type": "assistant", "uuid": "u4", "isSidechain": true,
            "message": {"content": [{"type": "text", "text": "subagent says"}]}});
        assert!(claude_text(&sub).is_empty());
        let user = json!({"type": "user", "message": {"content": "hi"}});
        assert!(claude_text(&user).is_empty());
    }

    #[test]
    fn codex_commentary_and_answer() {
        let c = json!({"type": "response_item", "ordinal": 41, "payload": {"type": "message", "role": "assistant",
            "phase": "commentary", "id": "msg_1", "content": [{"type": "output_text", "text": "Checking the tests."}]}});
        assert_eq!(
            codex_text(&c),
            [("41".to_owned(), "Checking the tests.".to_owned())]
        );
        let user = json!({"type": "response_item", "payload": {"type": "message", "role": "user",
            "content": [{"type": "input_text", "text": "hi"}]}});
        assert!(codex_text(&user).is_empty());
        let tool = json!({"type": "response_item", "payload": {"type": "custom_tool_call", "name": "apply_patch"}});
        assert!(codex_text(&tool).is_empty());
    }

    #[test]
    fn background_tasks_that_finish() {
        let q = json!({"type": "queue-operation", "operation": "enqueue",
            "content": "<task-notification>\n<task-id>b1</task-id>\n<tool-use-id>toolu_1</tool-use-id>\n<status>completed</status>\n<summary>Background command \"Build\" completed (exit code 0)</summary>\n</task-notification>"});
        assert_eq!(
            claude_tasks_ended(&q),
            vec![EventKind::TaskEnded {
                call: styr_core::ids::ToolCallId("toolu_1".into()),
                status: "completed".into(),
                summary: Some("Background command \"Build\" completed (exit code 0)".into()),
            }]
        );
        // Taken off the queue again: not a second ending.
        let mut removed = q.clone();
        removed["operation"] = json!("remove");
        assert!(claude_tasks_ended(&removed).is_empty());
        assert!(
            claude_tasks_ended(&json!({"type": "user", "message": {"content": "hi"}})).is_empty()
        );
    }

    #[test]
    fn reads_whole_lines_and_resumes_after_them() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.jsonl");
        let mut f = std::fs::File::create(&path).unwrap();
        let a = json!({"type": "assistant", "uuid": "a", "message": {"content": [{"type": "text", "text": "One."}]}});
        let b = json!({"type": "assistant", "uuid": "b", "message": {"content": [{"type": "text", "text": "Two."}]}});
        // The second line isn't finished yet.
        write!(f, "{a}\n{}", &b.to_string()[..10]).unwrap();
        let (texts, _, used) = read_new(&path, 0, AgentKind::Claude, "n").unwrap();
        assert_eq!(texts.len(), 1);
        assert_eq!(texts[0].1, "One.");
        writeln!(f, "{}", &b.to_string()[10..]).unwrap();
        let (texts, _, _) = read_new(&path, used, AgentKind::Claude, "n").unwrap();
        assert_eq!(
            texts.iter().map(|t| t.1.as_str()).collect::<Vec<_>>(),
            ["Two."]
        );
    }

    const CLAUDE_THINKING: &str =
        include_str!("../tests/fixtures/transcript-claude-thinking.jsonl");
    const CODEX_REASONING: &str =
        include_str!("../tests/fixtures/transcript-codex-reasoning.jsonl");

    fn lines(s: &str) -> Vec<serde_json::Value> {
        s.lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect()
    }

    #[test]
    fn claude_thinking_blocks_skip_redacted_and_subagents() {
        let events: Vec<EventKind> = lines(CLAUDE_THINKING)
            .iter()
            .flat_map(|v| claude_thinking(v, "n1"))
            .collect();
        assert_eq!(
            events,
            vec![EventKind::Reasoning {
                message: MessageId("n1:r:u-think-1:0".into()),
                text: "The parser drops the last line.\nCheck the loop bound first.".into(),
                mode: TextMode::Final,
            }]
        );
    }

    #[test]
    fn codex_reasoning_summaries_and_plan_updates() {
        let rows = lines(CODEX_REASONING);
        let reasoning: Vec<EventKind> =
            rows.iter().flat_map(|v| codex_reasoning(v, "c1")).collect();
        assert_eq!(
            reasoning,
            vec![EventKind::Reasoning {
                message: MessageId("c1:r:12".into()),
                text: "**Reading the tests**\n\nI will look at the failing test first.".into(),
                mode: TextMode::Final,
            }]
        );
        let plans: Vec<EventKind> = rows.iter().flat_map(codex_plan).collect();
        assert_eq!(
            plans,
            vec![EventKind::Plan {
                entries: vec![
                    PlanEntry {
                        content: "Read the tests".into(),
                        status: PlanStatus::Completed
                    },
                    PlanEntry {
                        content: "Fix the loop".into(),
                        status: PlanStatus::InProgress
                    },
                    PlanEntry {
                        content: "Run scripts/check".into(),
                        status: PlanStatus::Pending
                    },
                ]
            }]
        );
    }

    #[test]
    fn thinking_and_plan_come_through_read_new() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.jsonl");
        std::fs::write(&path, CLAUDE_THINKING).unwrap();
        let (_, extra, _) = read_new(&path, 0, AgentKind::Claude, "n1").unwrap();
        assert_eq!(extra.len(), 1);
        std::fs::write(&path, CODEX_REASONING).unwrap();
        let (_, extra, _) = read_new(&path, 0, AgentKind::Codex, "c1").unwrap();
        assert_eq!(extra.len(), 2, "one reasoning summary, one plan");
    }
}
