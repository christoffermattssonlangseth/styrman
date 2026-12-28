//! The normalized event model. Every adapter translates its agent's native signals
//! (hooks, JSON-RPC notifications, transcript lines, PTY output) into these events.
//! They are persisted in SQLite and streamed to the phone, so their JSON shape is a
//! public, versioned contract (see `tests/wire_shape.rs`).

use crate::ids::*;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

/// Milliseconds since the Unix epoch.
pub type TimestampMs = i64;

pub fn now_ms() -> TimestampMs {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// A persisted, sequenced event.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Event {
    pub session: SessionId,
    /// Per-session, monotonic, daemon-assigned, starting at 1. The phone resumes with `since_seq`.
    pub seq: u64,
    pub at_ms: TimestampMs,
    pub source: EventSource,
    /// This pickup was matched to the originating app's exact prompt id.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub app_prompt_read: bool,
    pub kind: EventKind,
}

/// A repeat has no added words and no changes in context. No earlier
/// command or path leaves the daemon.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct CommandComparison {
    pub new_command_tokens: Vec<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub command_folder_changed: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub command_flags_removed: bool,
}

/// Where the daemon learned about an event.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EventSource {
    Hook,
    Protocol,
    Transcript,
    Pty,
    Daemon,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum EventKind {
    SessionStarted {
        agent: AgentKind,
        native: NativeSessionRef,
        cwd: Option<PathBuf>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        workspace_roots: Vec<PathBuf>,
        model: Option<String>,
        title: Option<String>,
        start: StartKind,
    },
    SessionEnded {
        reason: Option<String>,
    },
    SharingChanged {
        shared: bool,
    },

    TurnStarted {
        turn: Option<TurnId>,
    },
    UserMessage {
        text: String,
        origin: Origin,
        /// The phone's id for a message it sent, so it can tell which of its
        /// messages this is without comparing text (which agents may rewrap).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        prompt_id: Option<String>,
    },
    AssistantMessage {
        message: MessageId,
        text: String,
        mode: TextMode,
    },
    Reasoning {
        message: MessageId,
        text: String,
        mode: TextMode,
    },
    Plan {
        entries: Vec<PlanEntry>,
    },

    /// Emitted on every status change of a tool call; the latest one per `call` wins.
    ToolCall {
        call: ToolCallId,
        tool: ToolInfo,
        status: ToolStatus,
        output: Option<ToolOutput>,
    },

    PermissionRequested {
        request: RequestId,
        call: Option<ToolCallId>,
        tool: ToolInfo,
        reason: Option<String>,
        options: Vec<PermissionOption>,
        expires_at_ms: Option<TimestampMs>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        decided_by: Option<PermissionDecision>,
        /// Display only. Flattened to preserve the original new_command_tokens key.
        #[serde(default, flatten)]
        command_comparison: Option<CommandComparison>,
    },
    PermissionResolved {
        request: RequestId,
        outcome: PermissionOutcome,
        by: Resolver,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        decided_by: Option<PermissionDecision>,
    },

    TurnEnded {
        turn: Option<TurnId>,
        reason: TurnEndReason,
        last_message: Option<String>,
    },
    Notice {
        level: Level,
        text: String,
    },
    /// The agent showed you a file (`styr show`): a figure, a screenshot, a PDF.
    /// styrd keeps a copy; the phone fetches it with `GET /v1/file/{session}/{file}`.
    FileShared {
        /// The copy's name in the session's folder.
        file: String,
        /// The original file name.
        name: String,
        mime: String,
        bytes: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        caption: Option<String>,
    },
    /// A tool call left running in the background (a shell command, an agent)
    /// finished: Claude Code's `<task-notification>`.
    TaskEnded {
        call: ToolCallId,
        /// `completed`, `failed`, `killed`, …
        status: String,
        summary: Option<String>,
    },
    /// A shell command left running in the background, with the task id Claude
    /// Code gave it (what `TaskStop` names). styrd ends the task when that stop runs.
    TaskStarted {
        call: ToolCallId,
        shell: String,
    },
    Error {
        message: String,
        fatal: bool,
    },
    /// styrd ran the project's checks after a turn that changed the repository
    /// ("Done, checked"). Emitted when a run starts and when it ends; the latest
    /// one per `run` wins. The output: `GET /v1/checks/{session}/{run}`.
    Checks {
        #[serde(flatten)]
        brief: crate::checks::ChecksBrief,
    },
    /// A check run the agent started itself (`styr check`, `scripts/check`). Its
    /// own type so that older apps skip it: they would offer output it hasn't got.
    AgentChecks {
        #[serde(flatten)]
        brief: crate::checks::ChecksBrief,
    },
    /// The Lead's one-screen report of a finished goal (`styr goal report`).
    GoalReport {
        #[serde(flatten)]
        report: Box<crate::goal_report::GoalReport>,
    },
    /// What changed about a filed goal report: later checks, or its decision
    /// was answered or closed. `checks` and `removals` are the current values.
    GoalReportUpdate {
        report_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        checks: Option<crate::checks::ChecksBrief>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        removals: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        answer: Option<String>,
        /// The decision can no longer be taken (the goal changed).
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        closed: bool,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PermissionDecision {
    pub kind: PermissionDecisionKind,
    pub text: String,
    pub scope: PermissionDecisionScope,
    pub scope_name: String,
    /// The workspace at decision time, even if the session has since moved.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_id: Option<String>,
    pub change_at: String,
    pub changed_by: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub destination: Option<PermissionDecisionDestination>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PermissionDecisionKind {
    WorkspaceRule,
    LearnedApproval,
    PolicyMode,
    NightGuard,
    NightPlan,
    GoalPermit,
    /// A question answered from the owner's saved answer.
    SavedAnswer,
    /// The Lead answered its helper's question (`styr answer`).
    LeadAnswer,
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PermissionDecisionScope {
    Repo,
    Workspace,
    Personal,
    Team,
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PermissionDecisionDestination {
    AlwaysAllow,
    WorkspaceRules,
    SavedAnswers,
    #[serde(other)]
    Unknown,
}

impl EventKind {
    /// Short machine name of the variant (`"tool_call"`, …), for logs and SQL.
    pub fn name(&self) -> &'static str {
        match self {
            Self::SessionStarted { .. } => "session_started",
            Self::SessionEnded { .. } => "session_ended",
            Self::SharingChanged { .. } => "sharing_changed",
            Self::TurnStarted { .. } => "turn_started",
            Self::UserMessage { .. } => "user_message",
            Self::AssistantMessage { .. } => "assistant_message",
            Self::Reasoning { .. } => "reasoning",
            Self::Plan { .. } => "plan",
            Self::ToolCall { .. } => "tool_call",
            Self::PermissionRequested { .. } => "permission_requested",
            Self::PermissionResolved { .. } => "permission_resolved",
            Self::TurnEnded { .. } => "turn_ended",
            Self::Notice { .. } => "notice",
            Self::FileShared { .. } => "file_shared",
            Self::TaskEnded { .. } => "task_ended",
            Self::TaskStarted { .. } => "task_started",
            Self::Error { .. } => "error",
            Self::Checks { .. } => "checks",
            Self::AgentChecks { .. } => "agent_checks",
            Self::GoalReport { .. } => "goal_report",
            Self::GoalReportUpdate { .. } => "goal_report_update",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StartKind {
    New,
    Resume,
    Fork,
    Clear,
    Compact,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "from", content = "device", rename_all = "snake_case")]
pub enum Origin {
    Terminal,
    Remote(DeviceId),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TextMode {
    /// Append to the message with the same id.
    Delta,
    /// Replace the message with the same id (authoritative).
    Final,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanEntry {
    pub content: String,
    pub status: PlanStatus,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PlanStatus {
    Pending,
    InProgress,
    Completed,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolInfo {
    /// The agent's own tool name: `Bash`, `run_command`, `commandExecution`, ….
    pub name: String,
    pub kind: ToolKind,
    /// One-line human summary: "Run `cargo test`", "Edit src/main.rs".
    pub title: String,
    /// Raw arguments as the agent gave them.
    pub input: serde_json::Value,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub locations: Vec<PathBuf>,
}

/// Tool categories, aligned with ACP's `ToolKind` plus `Mcp`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolKind {
    Read,
    Edit,
    Delete,
    Move,
    Search,
    Execute,
    Think,
    Fetch,
    Mcp,
    Other,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolStatus {
    Pending,
    Running,
    Completed,
    Failed,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ToolOutput {
    Text { text: String, truncated: bool },
    Diff { path: PathBuf, diff: String },
    Json { value: serde_json::Value },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PermissionOption {
    /// Adapter-defined id echoed back in `Command::ResolvePermission`.
    pub id: String,
    pub kind: OptionKind,
    pub label: String,
}

/// ACP's permission option kinds; Claude and Codex decisions map onto these.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OptionKind {
    AllowOnce,
    AllowAlways,
    RejectOnce,
    RejectAlways,
    /// Neither allows nor denies: a step in the agent's own menu, such as Codex's
    /// "Review hooks". The phone shows it by its label and never as a one-tap approve.
    Other,
}

/// The daemon's approval card for an independently queued helper launch.
pub const GOAL_RESERVE_TOOL: &str = "Goal review reserve";

/// The option a question (Claude's AskUserQuestion) offers: the phone answers it
/// with `answer:` followed by a JSON object of question → chosen label(s).
pub const ANSWER_OPTION: &str = "answer";

/// The answers in an `answer:{…}` option, if it is one.
pub fn answers_of(option: &str) -> Option<serde_json::Map<String, serde_json::Value>> {
    let json = option.strip_prefix(ANSWER_OPTION)?.strip_prefix(':')?;
    match serde_json::from_str(json).ok()? {
        serde_json::Value::Object(m) if !m.is_empty() => Some(m),
        _ => None,
    }
}

impl OptionKind {
    pub fn is_allow(self) -> bool {
        matches!(self, Self::AllowOnce | Self::AllowAlways)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum PermissionOutcome {
    Selected {
        option: String,
        kind: OptionKind,
    },
    /// Handed to a terminal wrapper that cannot report whether the input applied.
    SentUnconfirmed {
        option: String,
    },
    /// Withdrawn: answered in the terminal, turn ended, hook gave up, daemon restarted.
    Cancelled,
    TimedOut,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "by", content = "device", rename_all = "snake_case")]
pub enum Resolver {
    Phone(DeviceId),
    Terminal,
    OtherClient,
    Daemon,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TurnEndReason {
    EndTurn,
    Interrupted,
    Failed,
    MaxSteps,
    Refusal,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Level {
    Info,
    Warning,
}
