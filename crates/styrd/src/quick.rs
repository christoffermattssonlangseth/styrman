//! Answering an approval from the notification, without opening the app.
//!
//! The push itself carries no command (only "Claude · repo needs your approval" and
//! the request id). The phone's notification extension then asks this Mac directly,
//! over the tailnet, what the request is (`GET /v1/permission/{session}/{request}`), shows
//! it with Allow/Deny, and the answer comes back as `POST` to the same path. Both
//! need the device's bearer token, like the WebSocket.

use crate::daemon::Daemon;
use crate::permissions::{COMMIT_RECEIPT_TIMEOUT, CommitReceipt};
use serde::{Deserialize, Serialize};
use styr_core::event::{EventKind, PermissionOption, ToolKind};
use styr_core::ids::{DeviceId, RequestId, SessionId};

#[derive(Debug, Serialize)]
pub struct PermissionDetails {
    pub open: bool,
    pub agent: String,
    pub repo: String,
    /// One line for the notification: the command for shell tools, else the tool's title.
    pub text: String,
    pub options: Vec<PermissionOption>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub questions: Option<serde_json::Value>,
}

/// A session in a few words, for a notification the phone rewrites when it arrives
/// (`GET /v1/brief/{session}`, over the tailnet: the push itself stays generic).
#[derive(Debug, Serialize, PartialEq)]
pub struct SessionBrief {
    pub agent: String,
    pub repo: String,
    /// Which session: your latest message to it, first line (slash commands skipped).
    pub asked: Option<String>,
    /// What it's doing or last said, first line.
    pub line: Option<String>,
    pub status: styr_core::SessionStatus,
    /// Whether a message from the phone can reach it (it runs through Styrman): the
    /// notification offers Reply only then.
    pub accepts_prompts: bool,
    /// The options its latest answer ends with (a `Next:` list), as buttons on the
    /// notification.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub next_steps: Vec<String>,
    /// The finished turn (its `TurnEnded` seq) those options belong to. A phone attaches
    /// buttons to a notification only when this is the turn the notification names, and
    /// sends it back so the Mac can refuse a stale choice. Older Macs omit it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_steps_turn: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub answer: Option<String>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub answer_truncated: bool,
}

/// Everything the app's safe screen lists (`GET /v1/safe`): shared sessions, newest
/// first, with what each is asking. Small on purpose: no history (the last reply
/// comes from `/v1/brief`), so it works when the full app can't.
#[derive(Debug, Serialize)]
pub struct SafeSnapshot {
    pub sessions: Vec<SafeSession>,
    /// Sessions left out to keep this small (none that is asking something).
    #[serde(skip_serializing_if = "is_zero")]
    pub omitted: usize,
}

fn is_zero(n: &usize) -> bool {
    *n == 0
}

#[derive(Debug, Serialize)]
pub struct SafeSession {
    pub id: SessionId,
    pub agent: String,
    pub repo: String,
    /// The name you gave it, else its title.
    pub name: Option<String>,
    pub status: styr_core::SessionStatus,
    pub accepts_prompts: bool,
    pub requests: Vec<SafeRequest>,
}

#[derive(Debug, Serialize)]
pub struct SafeRequest {
    pub id: RequestId,
    /// As in `PermissionDetails`.
    pub text: String,
    /// The tool's input, for requests whose one line leaves things out.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    /// Something was cut or left out: the phone then doesn't offer to allow it.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub truncated: bool,
    pub options: Vec<PermissionOption>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub questions: Option<serde_json::Value>,
}

/// Bounds on what the safe screen gets (the app applies the same ones when it
/// reads an older daemon over the WebSocket). Text is counted in characters.
const SAFE_TEXT_CHARS: usize = 8_000;
const SAFE_QUESTIONS_BYTES: usize = 16_000;
const SAFE_LABEL_CHARS: usize = 200;
const SAFE_OPTIONS: usize = 8;
/// Once requests have used this much, the rest are shown as a short stub.
const SAFE_TOTAL_CHARS: usize = 120_000;
const SAFE_STUB_CHARS: usize = 300;
const SAFE_REQUESTS: usize = 100;
const SAFE_SESSIONS: usize = 100;

/// Cut `text` to `max` characters; true if it was longer.
fn clip(text: &mut String, max: usize) -> bool {
    let Some((at, _)) = text.char_indices().nth(max) else {
        return false;
    };
    text.truncate(at);
    true
}

/// One request within the bounds, and what it counts towards the total.
fn safe_request(
    id: RequestId,
    d: PermissionDetails,
    input: &serde_json::Value,
    spent: usize,
) -> anyhow::Result<(SafeRequest, usize)> {
    let stub = spent >= SAFE_TOTAL_CHARS;
    let max = if stub { SAFE_STUB_CHARS } else { SAFE_TEXT_CHARS };
    let mut text = d.text;
    let mut truncated = clip(&mut text, max);
    let questions_absent = d.questions.is_none();
    let mut questions = d.questions;
    let mut questions_len = 0;
    if let Some(q) = &questions {
        questions_len = serde_json::to_string(q)?.len();
        if stub || questions_len > SAFE_QUESTIONS_BYTES {
            questions = None;
            questions_len = 0;
            truncated = true;
        }
    }
    // Questions are already there in full.
    let mut detail = (questions_absent && !input.is_null() && !stub)
        .then(|| serde_json::to_string_pretty(input))
        .transpose()?;
    if let Some(detail) = &mut detail {
        truncated |= clip(detail, SAFE_TEXT_CHARS);
    }
    truncated |= stub && !input.is_null();
    let mut options = d.options;
    options.truncate(SAFE_OPTIONS);
    for option in &mut options {
        truncated |= clip(&mut option.label, SAFE_LABEL_CHARS);
    }
    let size = text.len() + questions_len + detail.as_ref().map_or(0, String::len);
    Ok((
        SafeRequest {
            id,
            text,
            detail,
            truncated,
            options,
            questions,
        },
        size,
    ))
}

/// The trailing `Next:` list of an answer: a `Next:` header (markdown heading or
/// emphasis allowed) then 1 to 3 bullets of at most 120 characters, and nothing
/// after them. Anything else: none. (Same rules as the app's `NextSteps.split`.)
pub(crate) fn next_steps(text: &str) -> Vec<String> {
    fn bullet(line: &str) -> Option<&str> {
        for b in ["- ", "* ", "• ", "-\t", "*\t", "•\t"] {
            if let Some(rest) = line.strip_prefix(b) {
                return Some(rest.trim());
            }
        }
        let digits = line.bytes().take_while(u8::is_ascii_digit).count();
        let rest = &line[digits..];
        if digits > 0 {
            for b in [". ", ") ", ".\t", ")\t"] {
                if let Some(r) = rest.strip_prefix(b) {
                    return Some(r.trim());
                }
            }
        }
        None
    }
    fn header(line: &str) -> bool {
        let s: String = line
            .trim_start_matches('#')
            .chars()
            .filter(|c| *c != '*' && *c != '_')
            .collect();
        s.trim().eq_ignore_ascii_case("next:")
    }
    let mut steps = Vec::new();
    for line in text.lines().rev().map(str::trim) {
        if line.is_empty() {
            continue;
        }
        if let Some(item) = bullet(line) {
            if item.is_empty() || item.chars().count() > 120 || steps.len() == 3 {
                return Vec::new();
            }
            steps.push(item.to_owned());
            continue;
        }
        if header(line) && !steps.is_empty() {
            steps.reverse();
            return steps;
        }
        return Vec::new();
    }
    Vec::new()
}

/// One line, at most `max` characters.
fn one_line(text: &str, max: usize) -> Option<String> {
    let line = text.lines().map(str::trim).find(|l| !l.is_empty())?;
    let mut out: String = line.chars().take(max).collect();
    if line.chars().count() > max {
        out.push('…');
    }
    Some(out)
}

/// Shown on the phone when an old next-step button is tapped after the session moved on.
pub const STALE_NEXT_STEP: &str =
    "that suggestion is out of date: the session has moved on. Open the latest reply to choose again.";

#[derive(Debug, Deserialize)]
pub struct AnswerBody {
    pub option: String,
}

/// A reply typed into a notification (`POST /v1/prompt/{session}`).
#[derive(Debug, Deserialize)]
pub struct PromptBody {
    pub text: String,
    /// A next-step button's turn (the `turn-<seq>` of its notification): the reply is only
    /// sent while that turn is still the session's latest, and only once. Older apps
    /// send none and are not checked.
    #[serde(default)]
    pub turn: Option<u64>,
}

#[derive(Debug)]
pub struct PermissionAnswer {
    pub confirmed: bool,
    pub suggestion: Option<styr_core::phone::AllowSuggestion>,
}

impl Daemon {
    /// The open (or closed) request `request` of shared session `session`.
    pub fn permission_details(
        &self,
        session: &SessionId,
        request: &RequestId,
    ) -> anyhow::Result<Option<PermissionDetails>> {
        let Some(s) = self.summary(session)?.filter(|s| s.shared) else {
            return Ok(None);
        };
        let Some((tool, mut options)) = self.permission_record(session, request)? else {
            return Ok(None);
        };
        options.retain(|option| !crate::terminals::is_fallback_key(&option.id));
        let text = if tool.kind == ToolKind::Execute {
            ["command", "CommandLine", "Command"]
                .into_iter()
                .find_map(|key| tool.input[key].as_str())
                .unwrap_or(&tool.title)
                .to_owned()
        } else {
            tool.title.clone()
        };
        let questions = (tool.name == "AskUserQuestion")
            .then(|| tool.input.get("questions").cloned())
            .flatten();
        Ok(Some(PermissionDetails {
            open: self.is_open_request(session, request),
            agent: crate::peers::agent_label(s.agent).to_owned(),
            repo: s
                .cwd
                .as_ref()
                .and_then(|p| p.file_name())
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| "session".into()),
            text,
            options,
            questions,
        }))
    }

    /// What the safe screen lists (see `SafeSnapshot`).
    pub fn safe_snapshot(&self) -> anyhow::Result<SafeSnapshot> {
        let mut summaries = self.summaries(false)?;
        summaries.retain(|s| s.shared);
        // Those asking something first, so the bounds cut the others.
        summaries.sort_by_key(|s| {
            (
                s.status != styr_core::SessionStatus::NeedsApproval,
                std::cmp::Reverse(s.updated_ms),
            )
        });
        let mut sessions = Vec::new();
        let (mut spent, mut count, mut omitted) = (0, 0, 0);
        for s in summaries {
            let mut requests = Vec::new();
            for id in self.open_request_ids(&s.id) {
                if count == SAFE_REQUESTS {
                    break;
                }
                let Some(d) = self.permission_details(&s.id, &id)? else {
                    continue;
                };
                let Some((tool, _)) = self.permission_record(&s.id, &id)? else {
                    continue;
                };
                let (request, size) = safe_request(id, d, &tool.input, spent)?;
                spent += size;
                count += 1;
                requests.push(request);
            }
            if requests.is_empty() && sessions.len() >= SAFE_SESSIONS {
                omitted += 1;
                continue;
            }
            let mut repo = s
                .cwd
                .as_ref()
                .and_then(|p| p.file_name())
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| "session".into());
            clip(&mut repo, SAFE_LABEL_CHARS);
            let mut name = s.name.or(s.title);
            if let Some(name) = &mut name {
                clip(name, SAFE_LABEL_CHARS);
            }
            sessions.push(SafeSession {
                agent: crate::peers::agent_label(s.agent).to_owned(),
                repo,
                name,
                status: s.status,
                accepts_prompts: s.accepts_prompts,
                requests,
                id: s.id,
            });
        }
        Ok(SafeSnapshot { sessions, omitted })
    }

    /// A shared session in a few words (see `SessionBrief`).
    pub fn session_brief(
        &self,
        session: &SessionId,
        expanded: bool,
        turn: Option<u64>,
    ) -> anyhow::Result<Option<SessionBrief>> {
        let Some(s) = self.summary(session)?.filter(|s| s.shared) else {
            return Ok(None);
        };
        let end = turn.filter(|_| expanded).unwrap_or(s.last_seq);
        let mut events = self.events(session, end.saturating_sub(400), 400)?;
        events.retain(|event| event.seq <= end);
        if turn.is_some()
            && expanded
            && !events
                .last()
                .is_some_and(|e| e.seq == end && matches!(e.kind, EventKind::TurnEnded { .. }))
        {
            return Ok(None);
        }
        let asked = events.iter().rev().find_map(|e| match &e.kind {
            EventKind::UserMessage { text, .. } if !text.trim_start().starts_with('/') => {
                one_line(text, 80)
            }
            _ => None,
        });
        // Its latest answer, for the options it ends with: only once it's waiting.
        let mut answer: Option<String> = None;
        let mut answer_turn: Option<u64> = None;
        if expanded || s.status == styr_core::SessionStatus::Waiting {
            for e in &events {
                match &e.kind {
                    EventKind::UserMessage { .. } => {
                        answer = None;
                        answer_turn = None;
                    }
                    EventKind::AssistantMessage { text, mode, .. } => {
                        answer = Some(match (mode, answer.take()) {
                            (styr_core::event::TextMode::Delta, Some(prev)) => prev + text,
                            _ => text.clone(),
                        })
                    }
                    EventKind::TurnEnded {
                        last_message: Some(m),
                        ..
                    } => {
                        answer = Some(m.clone());
                        answer_turn = Some(e.seq);
                    }
                    EventKind::TurnEnded { .. } => answer_turn = Some(e.seq),
                    _ => {}
                }
            }
        }
        let cwd = s.cwd.as_ref().map(|p| p.to_string_lossy().into_owned());
        let line = s.activity.as_deref().and_then(|a| {
            let a = match &cwd {
                Some(c) => a.replace(&format!("{}/", c.trim_end_matches('/')), ""),
                None => a.to_owned(),
            };
            one_line(&a, 160)
        });
        let next_steps = answer.as_deref().map(next_steps).unwrap_or_default();
        let next_steps_turn = answer_turn.filter(|_| !next_steps.is_empty());
        let mut answer = answer.filter(|_| expanded);
        let mut answer_truncated = false;
        if let Some(text) = &mut answer
            && let Some((at, _)) = text.char_indices().nth(64_000)
        {
            text.truncate(at);
            answer_truncated = true;
        }
        Ok(Some(SessionBrief {
            agent: crate::peers::agent_label(s.agent).to_owned(),
            repo: s
                .cwd
                .as_ref()
                .and_then(|p| p.file_name())
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| "session".into()),
            asked,
            line,
            status: s.status,
            accepts_prompts: s.accepts_prompts,
            next_steps,
            next_steps_turn,
            answer,
            answer_truncated,
        }))
    }

    /// Answer a permission request for `device`: the terminal menu if the agent shows one,
    /// else the hook broker. Shared sessions only. The answer is counted (see
    /// `learn`): an allow that earns it brings the offer to always allow it.
    pub async fn answer_permission(
        self: &std::sync::Arc<Self>,
        session: &SessionId,
        request: &RequestId,
        option: &str,
        device: DeviceId,
    ) -> Result<Option<styr_core::phone::AllowSuggestion>, String> {
        self.answer_permission_with_audit(session, request, option, device, None)
            .await
            .map(|answer| answer.suggestion)
    }

    pub(crate) async fn answer_permission_with_audit(
        self: &std::sync::Arc<Self>,
        session: &SessionId,
        request: &RequestId,
        option: &str,
        device: DeviceId,
        audit: Option<styr_core::audit::AuditEntry>,
    ) -> Result<PermissionAnswer, String> {
        self.answer_permission_as(session, request, option, device, audit, false)
            .await
    }

    pub(crate) async fn answer_permission_from_mac(
        self: &std::sync::Arc<Self>,
        session: &SessionId,
        request: &RequestId,
        option: &str,
    ) -> Result<PermissionAnswer, String> {
        self.answer_permission_as(session, request, option, "mac".into(), None, true)
            .await
    }

    async fn answer_permission_as(
        self: &std::sync::Arc<Self>,
        session: &SessionId,
        request: &RequestId,
        option: &str,
        device: DeviceId,
        audit: Option<styr_core::audit::AuditEntry>,
        local: bool,
    ) -> Result<PermissionAnswer, String> {
        let result = self
            .answer_permission_checked(session, request, option, device.clone(), audit, local)
            .await;
        if let Err(reason) = &result {
            // Every refused answer says why, here and (as an error) on the phone.
            let kind = if styr_core::event::answers_of(option).is_some() {
                "question answer"
            } else {
                "option"
            };
            tracing::warn!(%session, %request, device = %device.as_str(), kind, "permission answer rejected: {reason}");
        }
        result
    }

    async fn answer_permission_checked(
        self: &std::sync::Arc<Self>,
        session: &SessionId,
        request: &RequestId,
        option: &str,
        device: DeviceId,
        audit: Option<styr_core::audit::AuditEntry>,
        local: bool,
    ) -> Result<PermissionAnswer, String> {
        let visible = self
            .summary(session)
            .map_err(|e| format!("{e:#}"))?
            .is_some_and(|s| s.shared);
        if !visible {
            return Err(format!("unknown session {session}"));
        }
        if !self.request_open(session, request) {
            return Err("that request was already answered or closed".into());
        }
        let audit = self
            .prepare_permission_audit(device.as_str(), local, session, request, option, audit)
            .map_err(|error| error.to_string())?;
        if let Some(r) = self
            .resolve_screen_permission(
                session,
                request,
                option,
                device.clone(),
                true,
                audit.clone(),
                None,
            )
            .await
        {
            return r.map_err(|e| format!("{e:#}"));
        }
        let mut receipt = self.broker
            .resolve_with_receipt(session, request, option, device, audit)
            .map_err(|e| match e {
                crate::permissions::ResolveError::NotPending =>
                    "that request is no longer waiting for an answer from Styrman. Check the agent's terminal.".into(),
                crate::permissions::ResolveError::BadOption(bad)
                    if bad.starts_with(styr_core::event::ANSWER_OPTION) =>
                {
                    "that question answer was empty or malformed, pick an option or type an answer".into()
                }
                other => other.to_string(),
            })?;
        match tokio::time::timeout(COMMIT_RECEIPT_TIMEOUT, &mut receipt).await {
            Ok(Ok(CommitReceipt::Committed)) => {}
            Ok(Ok(CommitReceipt::WriteFailed)) => {
                return Err(
                    "Styrman couldn't save that answer. Check the agent's terminal.".into(),
                );
            }
            Ok(Ok(CommitReceipt::Closed) | Err(_)) => {
                return Err("that request was already answered or closed".into());
            }
            Err(_) => {
                // The broker already accepted the answer. Count it if the hook
                // commits later, without holding the caller's response open.
                let daemon = std::sync::Arc::downgrade(self);
                let session = session.clone();
                let request = request.clone();
                let option = option.to_owned();
                tokio::spawn(async move {
                    if matches!(receipt.await, Ok(CommitReceipt::Committed))
                        && let Some(daemon) = daemon.upgrade()
                    {
                        daemon.note_permission_answer(&session, &request, &option);
                    }
                });
                return Ok(PermissionAnswer {
                    confirmed: false,
                    suggestion: None,
                });
            }
        }
        Ok(PermissionAnswer {
            confirmed: true,
            suggestion: self.note_permission_answer(session, request, option),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::next_steps;

    #[test]
    fn a_trailing_next_list_is_the_options() {
        let text =
            "Done: the cache works.\n\n**Next:**\n- Have Codex review the change\n2. Ship it\n\n";
        assert_eq!(
            next_steps(text),
            ["Have Codex review the change", "Ship it"]
        );
        assert_eq!(next_steps("### Next:\n* One"), ["One"]);
    }

    #[test]
    fn anything_else_has_none() {
        // Not at the end, no header, too many, too long, no bullets.
        assert!(next_steps("Next:\n- a\n\nThen more text.").is_empty());
        assert!(next_steps("Options:\n- a\n- b").is_empty());
        assert!(next_steps("Next:\n- a\n- b\n- c\n- d").is_empty());
        assert!(next_steps(&format!("Next:\n- {}", "x".repeat(121))).is_empty());
        assert!(next_steps("Next:").is_empty());
        assert!(next_steps("").is_empty());
    }
}
