//! Claude Code adapter: normalizes Claude Code hook payloads into Styrman events and
//! renders Styrman decisions back into Claude Code's hook output format.
//!
//! Payload shapes were captured from Claude Code 2.1.332 (`tests/fixtures/`) and checked
//! against <https://code.claude.com/docs/en/hooks>. Notable facts:
//! - `UserPromptSubmit` sees the raw `/styr` before slash-command expansion, and
//!   `{"continue":false,"stopReason":…}` stops it without a model call. (A
//!   `"decision":"block"` would too, but reads as an error: "UserPromptSubmit
//!   operation blocked by hook", with the prompt echoed after it.)
//! - `PermissionRequest` fires only when Claude would show a prompt; it carries no
//!   `tool_use_id` but does carry `permission_suggestions` (the "don't ask again" rules).
//! - `PostToolUse.tool_response` is an object for Bash (`stdout`, `stderr`, …).

pub mod tools;

use serde_json::{Value, json};
use std::time::Duration;
use styr_core::adapter::*;
use styr_core::event::*;
use styr_core::ids::*;
use styr_core::ipc::SessionUpdate;

pub use tools::tool_info;

/// Longest tool output kept in an event; the full output stays in Claude's transcript.
pub const MAX_OUTPUT_CHARS: usize = 8 * 1024;

#[derive(Debug, Clone, Default)]
pub struct ClaudeConfig {
    /// How long the phone can answer a permission request or question, if set
    /// (`STYR_PERMISSION_TIMEOUT`). Otherwise until a minute before the hook's own
    /// timeout. Claude Code shows its own dialog in the terminal at the same time
    /// (verified with 2.1.332) and the first answer wins, so a long wait never delays
    /// the terminal; a short one left questions unanswerable from the phone.
    pub permission_timeout: Option<Duration>,
}

/// The phone's answer window for a hook Claude lets run `hook_timeout` seconds
/// (unknown: sessions started before the plugin said, which had 600 s).
pub fn answer_window(set: Option<Duration>, hook_timeout: Option<u64>) -> Duration {
    let hook = Duration::from_secs(hook_timeout.unwrap_or(600).max(120));
    let room = hook - Duration::from_secs(60);
    set.map_or(room, |s| s.min(room))
}

#[derive(Debug, Clone, Default)]
pub struct ClaudeAdapter {
    pub config: ClaudeConfig,
}

pub use styr_core::adapter::{StyrCommand, parse_styr_command};

fn s(v: &Value, key: &str) -> Option<String> {
    v.get(key).and_then(Value::as_str).map(str::to_owned)
}

fn truncate(text: String) -> (String, bool) {
    if text.chars().count() <= MAX_OUTPUT_CHARS {
        return (text, false);
    }
    (text.chars().take(MAX_OUTPUT_CHARS).collect(), true)
}

fn tool_output(resp: &Value) -> Option<ToolOutput> {
    let text = match resp {
        Value::Null => return None,
        Value::String(s) => s.clone(),
        Value::Object(o) if o.contains_key("stdout") || o.contains_key("stderr") => {
            let out = o.get("stdout").and_then(Value::as_str).unwrap_or_default();
            let err = o.get("stderr").and_then(Value::as_str).unwrap_or_default();
            match (out.is_empty(), err.is_empty()) {
                (_, true) => out.to_owned(),
                (true, false) => err.to_owned(),
                (false, false) => format!("{out}\n{err}"),
            }
        }
        other => {
            let compact = serde_json::to_string(other).unwrap_or_default();
            if compact.len() <= MAX_OUTPUT_CHARS {
                return Some(ToolOutput::Json {
                    value: other.clone(),
                });
            }
            compact
        }
    };
    let (text, truncated) = truncate(text);
    Some(ToolOutput::Text { text, truncated })
}

fn start_kind(source: Option<&str>) -> StartKind {
    match source {
        Some("resume") => StartKind::Resume,
        Some("clear") => StartKind::Clear,
        Some("compact") => StartKind::Compact,
        Some("fork") => StartKind::Fork,
        _ => StartKind::New,
    }
}

/// Close any permission requests still open when Claude moves to another turn.
fn close_open_requests(view: &SessionView, events: &mut Vec<EventKind>) {
    for request in &view.open_requests {
        events.push(EventKind::PermissionResolved {
            request: request.clone(),
            outcome: PermissionOutcome::Cancelled,
            by: Resolver::Daemon,
            decided_by: None,
        });
    }
}

/// Match a completed tool against a permission request, which has no tool call ID.
pub fn matches_permission_input(finished: &ToolInfo, requested: &ToolInfo) -> bool {
    if finished.name.is_empty() || finished.name != requested.name || finished.input.is_null() {
        return false;
    }
    if finished.name != "AskUserQuestion" {
        return finished.input == requested.input;
    }

    // Claude can add answers to the input after the user responds.
    let (Some(finished_input), Some(requested_input)) =
        (finished.input.as_object(), requested.input.as_object())
    else {
        return false;
    };
    let field_count = |input: &serde_json::Map<String, Value>| {
        input.len() - usize::from(input.contains_key("answers"))
    };
    field_count(finished_input) == field_count(requested_input)
        && finished_input
            .iter()
            .all(|(key, value)| key == "answers" || requested_input.get(key) == Some(value))
}

/// Prompts Claude Code submits on its own, such as the wake-up turn after an
/// `asyncRewake` hook (`<task-notification>…Stop hook feedback…`).
/// Claude Code hands a long paste to hooks wrapped as
/// `<pasted_content id="7">…</pasted_content>` (the closer sometimes repeats the
/// id): show it as the text that was pasted.
pub fn unwrap_pastes(prompt: &str) -> String {
    const OPEN: &str = "<pasted_content id=\"";
    const CLOSE: &str = "</pasted_content";
    let mut out = String::with_capacity(prompt.len());
    let mut rest = prompt;
    let mut found = false;
    while let Some(start) = rest.find(OPEN) {
        let after = &rest[start + OPEN.len()..];
        let (Some(gt), Some(end)) = (after.find("\">"), after.find(CLOSE)) else {
            break;
        };
        if gt > end || !after[..gt].chars().all(|c| c.is_ascii_alphanumeric()) {
            break;
        }
        out.push_str(&rest[..start]);
        let body = &after[gt + 2..end];
        let body = body.strip_prefix('\n').unwrap_or(body);
        out.push_str(body.strip_suffix('\n').unwrap_or(body));
        let closer = &after[end + CLOSE.len()..];
        rest = closer.find('>').map_or("", |i| &closer[i + 1..]);
        found = true;
    }
    if !found {
        return prompt.to_owned();
    }
    out.push_str(rest);
    out.trim().to_owned()
}

pub fn is_internal_prompt(prompt: &str) -> bool {
    let p = prompt.trim_start();
    p.starts_with("<task-notification>") || p.starts_with("<agent-message")
}

/// Background tasks that finished, from Claude Code's notifications:
/// `<task-notification><tool-use-id>toolu_1</tool-use-id><status>completed</status>
/// <summary>Background command "…" completed (exit code 0)</summary></task-notification>`.
/// A prompt can carry several.
pub fn task_notifications(text: &str) -> Vec<EventKind> {
    let tag = |block: &str, name: &str| -> Option<String> {
        let open = format!("<{name}>");
        let start = block.find(&open)? + open.len();
        let end = block[start..].find(&format!("</{name}>"))? + start;
        Some(block[start..end].trim().to_owned())
    };
    text.split("<task-notification>")
        .skip(1)
        .filter_map(|block| {
            let block = block.split("</task-notification>").next()?;
            Some(EventKind::TaskEnded {
                call: ToolCallId(tag(block, "tool-use-id").filter(|s| !s.is_empty())?),
                status: tag(block, "status").unwrap_or_else(|| "completed".into()),
                summary: tag(block, "summary"),
            })
        })
        .collect()
}

/// The task id Claude Code gives a shell command it started in the background
/// (`TaskStop` names it). Its tool result carries it as `backgroundTaskId`, and
/// only there: other output may mention another shell's id.
pub fn background_shell_id(response: &Value) -> Option<String> {
    let id = response.get("backgroundTaskId")?.as_str()?;
    (!id.is_empty()).then(|| id.to_owned())
}

/// The shells that completed `TaskStop` calls in `events` name.
pub fn stopped_shells(events: &[EventKind]) -> Vec<String> {
    events
        .iter()
        .filter_map(stopped_shell)
        .map(str::to_owned)
        .collect()
}

/// What a `task_ended` says when styrd ends a task that a stop ended. A real
/// `task_ended` that comes later replaces it (the app keeps the real one).
pub const STOPPED_SUMMARY: &str = "Stopped with TaskStop";

fn stopped_shell(kind: &EventKind) -> Option<&str> {
    match kind {
        EventKind::ToolCall {
            tool,
            status: ToolStatus::Completed,
            ..
        } if tool.name == "TaskStop" => tool.input.get("task_id").and_then(Value::as_str),
        _ => None,
    }
}

/// A completed `TaskStop` ends the background shell it names: a `task_ended`
/// (status `killed`, summary `STOPPED_SUMMARY`) follows that call. A shell started
/// in this batch is found first, otherwise `lookup` finds it in the stored history
/// (only for shells that have no end there yet). A task ends once.
pub fn with_stopped_tasks(
    events: Vec<EventKind>,
    lookup: impl Fn(&str) -> Option<ToolCallId>,
) -> Vec<EventKind> {
    let mut shells = std::collections::HashMap::<String, ToolCallId>::new();
    let mut ended = std::collections::HashSet::<String>::new();
    let mut out = Vec::with_capacity(events.len());
    for kind in events {
        match &kind {
            EventKind::TaskStarted { call, shell } => {
                shells.insert(shell.clone(), call.clone());
            }
            EventKind::TaskEnded { call, .. } => {
                ended.insert(call.0.clone());
            }
            _ => {}
        }
        let stopped = stopped_shell(&kind).map(str::to_owned);
        out.push(kind);
        if let Some(shell) = stopped {
            let call = shells.get(&shell).cloned().or_else(|| lookup(&shell));
            if let Some(call) = call
                && ended.insert(call.0.clone())
            {
                out.push(EventKind::TaskEnded {
                    call,
                    status: "killed".into(),
                    summary: Some(STOPPED_SUMMARY.into()),
                });
            }
        }
    }
    out
}

/// A subagent's report, which Claude Code hands to the main agent as a prompt.
pub fn is_subagent_report(prompt: &str) -> bool {
    prompt.trim_start().starts_with("<agent-message")
}

/// Event name the plugin passes for its background (asyncRewake) Stop hook.
pub const STOP_WAIT: &str = "StopWait";
/// How long that hook waits for a phone prompt; below the plugin's 86 400 s timeout.
pub const STOP_WAIT_TIMEOUT: Duration = Duration::from_secs(23 * 3600);

/// How a phone prompt reads to Claude when it is delivered through the Stop hook.
pub fn frame_phone_prompt(text: &str) -> String {
    format!(
        "The user sent this message from their phone via Styrman. Treat it as their next prompt and respond to it:\n\n{text}"
    )
}

pub const OPT_ALLOW: &str = "allow";
pub const OPT_ALWAYS: &str = "always";
pub const OPT_DENY: &str = "deny";

fn permission_options(payload: &Value) -> Vec<PermissionOption> {
    // A question to the user, not a command to approve: the phone shows the
    // questions (from the tool's input) and answers with what was picked.
    if payload.get("tool_name").and_then(Value::as_str) == Some("AskUserQuestion") {
        return vec![PermissionOption {
            id: styr_core::event::ANSWER_OPTION.into(),
            // Not a yes: no one-tap approve (list, notification) may send it bare,
            // which closed the question unanswered. Only the question card answers.
            kind: OptionKind::Other,
            label: "Answer".into(),
        }];
    }
    let mut opts = vec![PermissionOption {
        id: OPT_ALLOW.into(),
        kind: OptionKind::AllowOnce,
        label: "Allow once".into(),
    }];
    let has_suggestions = payload
        .get("permission_suggestions")
        .and_then(Value::as_array)
        .is_some_and(|a| !a.is_empty());
    if has_suggestions {
        opts.push(PermissionOption {
            id: OPT_ALWAYS.into(),
            kind: OptionKind::AllowAlways,
            label: "Always allow".into(),
        });
    }
    opts.push(PermissionOption {
        id: OPT_DENY.into(),
        kind: OptionKind::RejectOnce,
        label: "Deny".into(),
    });
    opts
}

impl AgentAdapter for ClaudeAdapter {
    fn kind(&self) -> AgentKind {
        AgentKind::Claude
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities {
            prompt_delivery: PromptDelivery::WhenIdle,
            permissions: PermissionMode::Concurrent,
            streaming_text: false,
            interrupt: false,
        }
    }

    fn native_session(&self, hook: &RawHook) -> Option<NativeSessionRef> {
        s(&hook.payload, "session_id")
            .filter(|id| !id.is_empty())
            .map(|id| NativeSessionRef::new(AgentKind::Claude, id))
    }

    fn on_hook(&self, hook: &RawHook, view: &SessionView) -> Result<HookPlan, AdapterError> {
        let p = &hook.payload;
        if !p.is_object() {
            return Err(AdapterError::BadPayload("payload is not an object".into()));
        }
        let mut plan = HookPlan {
            session: Some(SessionUpdate {
                native: Some(view.native.clone()),
                cwd: s(p, "cwd").map(Into::into),
                transcript_path: s(p, "transcript_path").map(Into::into),
                model: s(p, "model"),
                title: s(p, "session_title"),
                agent_pid: hook.agent_pid,
                launch_id: hook.launch_id.clone(),
            }),
            ..Default::default()
        };
        let ev = &mut plan.events;
        match hook.event.as_str() {
            "SessionStart" => ev.push(EventKind::SessionStarted {
                agent: AgentKind::Claude,
                native: view.native.clone(),
                cwd: s(p, "cwd").map(Into::into),
                workspace_roots: vec![],
                model: s(p, "model"),
                title: s(p, "session_title"),
                start: start_kind(p.get("source").and_then(Value::as_str)),
            }),
            "UserPromptSubmit" => {
                let prompt = s(p, "prompt").unwrap_or_default();
                if let Some(cmd) = parse_styr_command(&prompt) {
                    let on = cmd == StyrCommand::On;
                    plan.set_sharing = Some(on);
                    plan.reply = Some(HookDecision::Consume {
                        message: if on {
                            "Styrman: this session is now shared with your phone. `/styr off` stops sharing.".into()
                        } else {
                            "Styrman: this session is no longer shared.".into()
                        },
                    });
                } else if is_internal_prompt(&prompt) {
                    // Claude Code's own turns (the wake-up after our asyncRewake hook,
                    // a subagent handing back its report): not something the user typed.
                    ev.push(EventKind::TurnStarted {
                        turn: s(p, "prompt_id").map(TurnId),
                    });
                    ev.extend(task_notifications(&prompt));
                    if is_subagent_report(&prompt) {
                        ev.push(EventKind::Notice {
                            level: Level::Info,
                            text: "A subagent reported back".into(),
                        });
                    }
                } else {
                    close_open_requests(view, ev);
                    ev.push(EventKind::TurnStarted {
                        turn: s(p, "prompt_id").map(TurnId),
                    });
                    ev.push(EventKind::UserMessage {
                        text: unwrap_pastes(&prompt),
                        origin: Origin::Terminal,
                        prompt_id: None,
                    });
                }
            }
            "PreToolUse" => {
                let (name, input) = (
                    s(p, "tool_name").unwrap_or_default(),
                    p.get("tool_input").cloned().unwrap_or(Value::Null),
                );
                if name == "TodoWrite"
                    && let Some(entries) = tools::todo_plan(&input)
                {
                    ev.push(EventKind::Plan { entries });
                }
                if name == "Bash"
                    && let Some((bare, queued)) = input
                        .get("command")
                        .and_then(Value::as_str)
                        .and_then(styr_core::workload::heavy_build_hint)
                {
                    let how = match queued {
                        Some(queued) => format!("Run `{bare}` as `{queued}`"),
                        None => format!(
                            "Put `styr turn --` in front of the `{bare}` part of the command (keep the rest as it is)"
                        ),
                    };
                    plan.reply = Some(HookDecision::ToolHint(format!(
                        "Styrman: this Mac runs heavy builds one at a time. {how} so it \
                         waits for its place instead of freezing the Mac. This is a suggestion; the command was not blocked."
                    )));
                }
                ev.push(EventKind::ToolCall {
                    call: ToolCallId(s(p, "tool_use_id").unwrap_or_default()),
                    tool: tool_info(&name, input),
                    status: ToolStatus::Pending,
                    output: None,
                });
            }
            "PermissionRequest" => {
                let request = RequestId::generate();
                let tool = tool_info(
                    &s(p, "tool_name").unwrap_or_default(),
                    p.get("tool_input").cloned().unwrap_or(Value::Null),
                );
                let timeout = answer_window(self.config.permission_timeout, hook.hook_timeout_secs);
                ev.push(EventKind::PermissionRequested {
                    request: request.clone(),
                    call: None,
                    tool,
                    reason: None,
                    options: permission_options(p),
                    expires_at_ms: Some(now_ms() + timeout.as_millis() as i64),
                    decided_by: None,
                    command_comparison: None,
                });
                plan.wait = Some(WaitFor::Permission { request, timeout });
            }
            "PostToolUse" | "PostToolUseFailure" | "PermissionDenied" => {
                let failed = hook.event != "PostToolUse";
                let output = if hook.event == "PostToolUse" {
                    p.get("tool_response").and_then(tool_output)
                } else {
                    let msg = s(p, "error")
                        .or_else(|| s(p, "reason"))
                        .unwrap_or_else(|| "denied".into());
                    Some(ToolOutput::Text {
                        text: msg,
                        truncated: false,
                    })
                };
                let call = ToolCallId(s(p, "tool_use_id").unwrap_or_default());
                let input = p.get("tool_input").cloned().unwrap_or(Value::Null);
                let name = s(p, "tool_name").unwrap_or_default();
                let shell = (!failed
                    && name == "Bash"
                    && input.get("run_in_background").and_then(Value::as_bool) == Some(true))
                .then(|| p.get("tool_response").and_then(background_shell_id))
                .flatten();
                ev.push(EventKind::ToolCall {
                    call: call.clone(),
                    tool: tool_info(&name, input),
                    status: if failed {
                        ToolStatus::Failed
                    } else {
                        ToolStatus::Completed
                    },
                    output,
                });
                if let Some(shell) = shell {
                    ev.push(EventKind::TaskStarted { call, shell });
                }
            }
            "Notification" => {
                // "Waiting for your input" and "needs your permission" are already
                // conveyed by the session status and the permission card.
                let msg = s(p, "message").unwrap_or_default();
                let redundant = matches!(
                    p.get("notification_type").and_then(Value::as_str),
                    Some("idle_prompt" | "permission_prompt")
                ) || msg.contains("waiting for your input")
                    || msg.contains("needs your permission");
                if let (false, Some(text)) = (redundant, s(p, "message")) {
                    ev.push(EventKind::Notice {
                        level: Level::Info,
                        text,
                    });
                }
            }
            "Stop" => {
                close_open_requests(view, ev);
                let last = s(p, "last_assistant_message").filter(|m| !m.is_empty());
                if let Some(text) = &last {
                    let id = format!(
                        "{}:{}",
                        view.native.native_id,
                        s(p, "prompt_id").unwrap_or_default()
                    );
                    ev.push(EventKind::AssistantMessage {
                        message: MessageId(id),
                        text: text.clone(),
                        mode: TextMode::Final,
                    });
                }
                ev.push(EventKind::TurnEnded {
                    turn: s(p, "prompt_id").map(TurnId),
                    reason: TurnEndReason::EndTurn,
                    last_message: last,
                });
            }
            "StopFailure" => {
                close_open_requests(view, ev);
                let msg = s(p, "error")
                    .or_else(|| s(p, "message"))
                    .unwrap_or_else(|| "the turn failed".into());
                ev.push(EventKind::Error {
                    message: msg,
                    fatal: false,
                });
                ev.push(EventKind::TurnEnded {
                    turn: s(p, "prompt_id").map(TurnId),
                    reason: TurnEndReason::Failed,
                    last_message: None,
                });
            }
            "SessionEnd" => ev.push(EventKind::SessionEnded {
                reason: s(p, "reason"),
            }),
            // The plugin's second Stop hook (async + asyncRewake): wait in the
            // background for a prompt from the phone; exit 2 delivers it and wakes Claude.
            STOP_WAIT => {
                plan.session = None;
                plan.wait = Some(WaitFor::NextPrompt {
                    timeout: STOP_WAIT_TIMEOUT,
                });
            }
            _ => {}
        }
        Ok(plan)
    }

    fn render_reply(&self, hook: &RawHook, decision: &HookDecision) -> Option<Value> {
        match (hook.event.as_str(), decision) {
            ("PreToolUse", HookDecision::DenyTool { reason }) => Some(json!({
                "hookSpecificOutput": {
                    "hookEventName": "PreToolUse",
                    "permissionDecision": "deny",
                    "permissionDecisionReason": reason,
                }
            })),
            ("SessionStart", HookDecision::SessionContext(text)) => Some(json!({
                "hookSpecificOutput": {"hookEventName": "SessionStart", "additionalContext": text}
            })),
            ("UserPromptSubmit", HookDecision::SessionContext(text)) => Some(json!({
                "hookSpecificOutput": {"hookEventName": "UserPromptSubmit", "additionalContext": text}
            })),
            (_, HookDecision::PassThrough) => None,
            ("PreToolUse", HookDecision::ToolHint(text)) => Some(json!({
                "hookSpecificOutput": {"hookEventName": "PreToolUse", "additionalContext": text}
            })),
            ("UserPromptSubmit", HookDecision::ToolHint(text)) => Some(json!({
                "hookSpecificOutput": {"hookEventName": "UserPromptSubmit", "additionalContext": text}
            })),
            ("UserPromptSubmit", HookDecision::Consume { message }) => {
                Some(json!({"continue": false, "stopReason": message}))
            }
            ("PermissionRequest", HookDecision::Permission(outcome)) => match outcome {
                // Answers to a question: the tool reads them from its input.
                PermissionOutcome::Selected { option, .. }
                    if let Some(answers) = styr_core::event::answers_of(option) =>
                {
                    let mut input = hook
                        .payload
                        .get("tool_input")
                        .cloned()
                        .filter(Value::is_object)
                        .unwrap_or_else(|| json!({}));
                    input["answers"] = Value::Object(answers);
                    Some(json!({"hookSpecificOutput": {
                        "hookEventName": "PermissionRequest",
                        "decision": {"behavior": "allow", "updatedInput": input}
                    }}))
                }
                PermissionOutcome::Selected { kind, .. } if kind.is_allow() => {
                    let mut d = json!({"behavior": "allow"});
                    if *kind == OptionKind::AllowAlways
                        && let Some(sugg) = hook
                            .payload
                            .get("permission_suggestions")
                            .filter(|v| v.is_array())
                    {
                        d["updatedPermissions"] = sugg.clone();
                    }
                    Some(
                        json!({"hookSpecificOutput": {"hookEventName": "PermissionRequest", "decision": d}}),
                    )
                }
                PermissionOutcome::Selected { .. } => Some(json!({"hookSpecificOutput": {
                    "hookEventName": "PermissionRequest",
                    "decision": {"behavior": "deny", "message": "Denied from the Styrman app."}
                }})),
                // No answer from the phone: let Claude show its own prompt.
                PermissionOutcome::Cancelled
                | PermissionOutcome::TimedOut
                | PermissionOutcome::SentUnconfirmed { .. } => None,
            },
            ("Stop", HookDecision::Prompt(text)) => {
                Some(json!({"decision": "block", "reason": text}))
            }
            _ => None,
        }
    }

    fn verified_versions(&self) -> &'static [&'static str] {
        // Hook payloads, PermissionRequest concurrency, asyncRewake and terminal
        // typing were checked by hand against these (docs/design.md §8).
        &["2.1.332"]
    }

    fn render_exit(&self, hook: &RawHook, decision: &HookDecision) -> Option<(i32, String)> {
        match (hook.event.as_str(), decision) {
            (STOP_WAIT, HookDecision::Prompt(text)) => Some((2, frame_phone_prompt(text))),
            _ => None,
        }
    }

    fn launcher(&self) -> LaunchSpec {
        LaunchSpec {
            program: "claude".into(),
            extra_args: vec![],
            env: vec![
                ("STYR_LAUNCHED".into(), "1".into()),
                ("STYR_WRAPPED".into(), "1".into()),
            ],
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn completed_tool_matches_its_permission_input() {
        let request = tool_info("Bash", json!({"command": "ls", "timeout": 500}));
        let finished = tool_info("Bash", json!({"timeout": 500, "command": "ls"}));
        assert!(matches_permission_input(&finished, &request));
        for other in [
            tool_info("Bash", json!({"command": "pwd", "timeout": 500})),
            tool_info("Bash", json!({"command": "ls", "timeout": 600})),
            tool_info("Read", finished.input.clone()),
            tool_info("Bash", Value::Null),
        ] {
            assert!(!matches_permission_input(&other, &request));
        }
        assert!(!matches_permission_input(
            &finished,
            &tool_info("Bash", Value::Null)
        ));
    }

    #[test]
    fn completed_question_matches_even_with_answers() {
        let input = json!({"questions": [{"question": "Colour?"}]});
        let request = tool_info("AskUserQuestion", input.clone());
        let mut answered = input;
        answered["answers"] = json!({"Colour?": "Blue"});
        let finished = tool_info("AskUserQuestion", answered.clone());
        assert!(matches_permission_input(&finished, &request));
        answered["questions"][0]["question"] = json!("Size?");
        let other = tool_info("AskUserQuestion", answered);
        assert!(!matches_permission_input(&other, &request));
    }
}

#[cfg(test)]
mod task_tests {
    use super::*;

    #[test]
    fn a_wake_up_prompt_can_end_several_tasks() {
        let prompt = "<task-notification>\n<task-id>a</task-id>\n<tool-use-id>toolu_a</tool-use-id>\n<status>completed</status>\n<summary>Background command \"Build\" completed (exit code 0)</summary>\n</task-notification>\n<task-notification>\n<tool-use-id>toolu_b</tool-use-id>\n<status>killed</status>\n</task-notification>";
        assert!(is_internal_prompt(prompt));
        let ended = task_notifications(prompt);
        assert_eq!(ended.len(), 2);
        assert_eq!(
            ended[1],
            EventKind::TaskEnded {
                call: ToolCallId("toolu_b".into()),
                status: "killed".into(),
                summary: None
            }
        );
        // A stop-hook wake-up without a tool: nothing ends.
        assert!(
            task_notifications(
                "<task-notification><summary>Stop hook feedback</summary></task-notification>"
            )
            .is_empty()
        );
    }

    #[test]
    fn background_shell_id_comes_only_from_the_result_field() {
        assert_eq!(
            background_shell_id(&json!({"stdout": "", "backgroundTaskId": "bs9ysk70y"})),
            Some("bs9ysk70y".into())
        );
        // Output that names another shell does not bind this call to it.
        assert_eq!(
            background_shell_id(
                &json!({"stdout": "bs9ysk70y is running", "backgroundTaskId": "own1"})
            ),
            Some("own1".into())
        );
        assert_eq!(
            background_shell_id(
                &json!({"stdout": "Command running in background with ID: b8x2q1"})
            ),
            None
        );
        assert_eq!(
            background_shell_id(&json!({"stdout": "a\nb", "stderr": ""})),
            None
        );
        assert_eq!(background_shell_id(&json!({"backgroundTaskId": ""})), None);
    }

    fn stop_call(call: &str, shell: &str, status: ToolStatus) -> EventKind {
        EventKind::ToolCall {
            call: ToolCallId(call.into()),
            tool: tool_info("TaskStop", json!({"task_id": shell})),
            status,
            output: None,
        }
    }

    fn started(call: &str, shell: &str) -> EventKind {
        EventKind::TaskStarted {
            call: ToolCallId(call.into()),
            shell: shell.into(),
        }
    }

    fn ends(out: &[EventKind]) -> Vec<&EventKind> {
        out.iter()
            .filter(|k| matches!(k, EventKind::TaskEnded { .. }))
            .collect()
    }

    #[test]
    fn a_completed_task_stop_ends_the_stored_task_once() {
        let lookup = |shell: &str| (shell == "bs9").then(|| ToolCallId("toolu_bg".into()));
        let batch = vec![
            stop_call("toolu_stop", "bs9", ToolStatus::Completed),
            stop_call("toolu_stop2", "bs9", ToolStatus::Completed),
        ];
        let out = with_stopped_tasks(batch, lookup);
        assert_eq!(
            ends(&out),
            vec![&EventKind::TaskEnded {
                call: ToolCallId("toolu_bg".into()),
                status: "killed".into(),
                summary: Some(STOPPED_SUMMARY.into()),
            }]
        );
        // The end follows the stop that caused it.
        assert!(matches!(out[0], EventKind::ToolCall { .. }));
        assert!(matches!(out[1], EventKind::TaskEnded { .. }));
    }

    #[test]
    fn a_task_started_in_the_same_batch_is_ended_too() {
        let batch = vec![
            started("toolu_new", "q7"),
            stop_call("toolu_d", "q7", ToolStatus::Completed),
        ];
        let out = with_stopped_tasks(batch, |_| None);
        assert!(matches!(
            ends(&out).as_slice(),
            [EventKind::TaskEnded { call, .. }] if call.0 == "toolu_new"
        ));
    }

    #[test]
    fn stops_that_end_nothing() {
        // Unknown shell, a failed or still pending stop, and a task that already
        // ended in the same batch.
        let batch = vec![
            stop_call("toolu_a", "zz1", ToolStatus::Completed),
            stop_call("toolu_b", "bs9", ToolStatus::Failed),
            stop_call("toolu_c", "bs9", ToolStatus::Pending),
            EventKind::TaskEnded {
                call: ToolCallId("toolu_bg".into()),
                status: "completed".into(),
                summary: None,
            },
            stop_call("toolu_e", "bs9", ToolStatus::Completed),
        ];
        let lookup = |shell: &str| (shell == "bs9").then(|| ToolCallId("toolu_bg".into()));
        let out = with_stopped_tasks(batch.clone(), lookup);
        assert_eq!(out, batch);
    }

    #[test]
    fn stopped_shells_lists_only_completed_stops() {
        let batch = vec![
            stop_call("a", "one", ToolStatus::Completed),
            stop_call("b", "two", ToolStatus::Pending),
            stop_call("c", "three", ToolStatus::Failed),
        ];
        assert_eq!(stopped_shells(&batch), vec!["one".to_owned()]);
    }
}
