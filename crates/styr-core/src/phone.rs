//! The phone protocol: JSON text frames over `GET /v1/ws`
//! (`Authorization: Bearer <device token>`), plus `POST /v1/pair`.
//!
//! Flow: the server sends `hello` and a `sessions` snapshot; the client
//! `subscribe`s to a session with the last seq it has (0 for none), receives the
//! missing history as `events` pages and a `subscribed` marker, then live `event`s.
//! Clients sending `Styr-Session-Enrichment: 1` receive `sessions_core` in
//! place of the first `sessions` and optional fields in `sessions_enriched`.
//! `session_updated` / `session_removed` keep the list current without polling.
//! Only shared sessions are ever visible here.

use crate::Command;
use crate::event::{Event, TimestampMs};
use crate::ids::{AgentKind, RequestId, SessionId};
use crate::ipc::{CheckoutPeer, SessionSummary};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// "1": send current and subsequent owner-only daemon health warnings.
pub const DAEMON_HEALTH_HEADER: &str = "styr-daemon-health";
/// "1": the phone wants `ServerMsg::MacWatch` after hello.
pub const MAC_WATCH_HEADER: &str = "styr-mac-watch";
pub const PHONE_PROTOCOL: u32 = 1;
/// WebSocket upgrade header. A value of "1" opts into staged initial snapshots.
pub const SESSION_ENRICHMENT_HEADER: &str = "styr-session-enrichment";
/// A value of "1" opts into durable prompt status replies and live handoff updates.
pub const PROMPT_RECEIPTS_HEADER: &str = "styr-prompt-receipts";
/// The app can show a terminal keyboard alongside an unreadable menu.
pub const TERMINAL_FALLBACK_KEYS_HEADER: &str = "styr-terminal-fallback-keys";
/// The app sends `request_shown` when it displays a request, so the Mac can
/// send the push after all if it doesn't.
pub const REQUEST_SHOWN_HEADER: &str = "styr-request-shown";
/// "1": this socket only tries a route, while the app races two of them. The
/// Mac answers `RouteProbeMsg::RouteReady` once the token is accepted and does
/// nothing else on it (no hello, no presence, no subscriptions) until the app
/// sends `RouteProbeMsg::ClaimRoute`; then it is a normal connection and hello
/// follows. An unclaimed probe is closed after a few seconds. A Mac that
/// doesn't know the header sends hello at once, as it always has; the app only
/// races routes to a Mac whose hello said `route_probes_supported`.
/// "handoff": keep the previous route until the app confirms receiving hello.
/// Requires `route_handoff_supported`.
pub const ROUTE_PROBE_HEADER: &str = "styr-route-probe";
/// The client can finish connecting before the session and approval snapshot.
pub const FAST_HELLO_HEADER: &str = "styr-fast-hello";
/// Default TCP port of the phone API.
pub const DEFAULT_PORT: u16 = 4719;
/// The local-network fallback (TLS with a self-signed certificate the phone pins).
pub const LAN_PORT: u16 = 4720;
/// URL scheme of pairing links: `styrman://pair?url=…&code=…&name=…`.
pub const PAIR_SCHEME: &str = "styrman";

/// Which finished check runs a phone hears about.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChecksNotify {
    /// Runs in a Lead, or in a session a Lead started.
    #[default]
    Lead,
    All,
    Off,
}

impl ChecksNotify {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Lead => "lead",
            Self::All => "all",
            Self::Off => "off",
        }
    }

    pub fn parse(s: &str) -> Self {
        match s {
            "all" => Self::All,
            "off" => Self::Off,
            _ => Self::Lead,
        }
    }

    pub fn wants(self, lead_run: bool) -> bool {
        match self {
            Self::Lead => lead_run,
            Self::All => true,
            Self::Off => false,
        }
    }
}

/// Changes to requests while a paired device was away.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CatchUpItems {
    pub answered: Vec<CatchUpAnswer>,
    pub expired: Vec<CatchUpExpiry>,
    pub waiting: Vec<CatchUpWait>,
}

/// Totals before trimming the lists for the phone.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CatchUpCounts {
    pub answered: usize,
    pub expired: usize,
    pub waiting: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CatchUpAnswer {
    pub session: SessionId,
    pub request: RequestId,
    pub title: String,
    pub decision: String,
    pub by: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CatchUpExpiry {
    pub session: SessionId,
    pub request: RequestId,
    pub title: String,
    pub reason: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CatchUpWait {
    pub session: SessionId,
    pub title: String,
    pub since_ms: TimestampMs,
    pub question: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub terminal: bool,
}

/// A model the phone can switch a session to (`ServerMsg::Models`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModelChoice {
    /// What the agent takes (`--model <id>`).
    pub id: String,
    pub label: String,
    /// Reasoning efforts this model takes; empty: none to choose.
    #[serde(default)]
    pub efforts: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Rule {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revision: Option<i64>,
    pub scope: String,
    pub text: String,
    pub updated_ms: i64,
}

/// A finished answer the owner cleared with Done: the session's `spoke_ms` when
/// they did. It hides that turn only.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DoneMark {
    pub session: SessionId,
    pub turn_ms: i64,
    #[serde(default)]
    pub marked_ms: i64,
    /// The failed checks run that was showing when it was cleared.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failed_run: Option<String>,
}

/// A shared note (what rules became): background every agent working in its
/// scope is given at its start. Agents propose notes; the user adds them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Note {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revision: Option<i64>,
    pub id: i64,
    /// Empty: everywhere. Otherwise an absolute folder (a repo's root).
    pub scope: String,
    pub text: String,
    /// Who added (or proposed) it, in words: "you", a person in team mode, or an
    /// agent ("Claude", "Codex", "agy").
    pub by: String,
    /// The agent that proposed it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<AgentKind>,
    /// The session that proposed it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<SessionId>,
    pub created_ms: i64,
    pub updated_ms: i64,
    /// Pinned notes come first.
    #[serde(default)]
    pub pinned: bool,
    /// An agent's proposal waiting for the user: given to no agent yet.
    #[serde(default)]
    pub proposed: bool,
}

/// A person's best run of the sailing game (behind the boat over a chat) on the
/// board of a team-mode workspace.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SailEntry {
    /// 1 for the best.
    pub rank: u32,
    /// The person's id.
    pub person: String,
    pub name: String,
    /// Nautical miles, at the game's playful scale.
    pub miles: f64,
    pub coins: u32,
    /// When that run ended.
    pub at_ms: i64,
    /// The asking phone's person.
    #[serde(default)]
    pub me: bool,
}

/// A personal "always allow" rule (Approvals that learn): permission requests of
/// `kind` whose key is `key`, made in the git repo at `repo`, are answered "allow
/// once" by styrd. Only the user makes one (from a suggestion), and can remove it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AllowRule {
    pub id: i64,
    /// The repo's root folder.
    pub repo: String,
    pub repo_name: String,
    /// The tool kind (`execute`, `edit`, …; see `ToolKind`).
    pub kind: String,
    /// A command prefix (`cargo test`), `edit-in-repo`, or a tool name.
    pub key: String,
    /// In words (Markdown): "`cargo test`", "edits inside styrman", "`WebFetch`".
    pub label: String,
    pub created_ms: i64,
    /// Also apply in verified linked worktrees of `repo`.
    #[serde(default)]
    pub worktrees: bool,
}

/// The user allowed the same kind of request in a repo often and never denied
/// it: offer to make it an `AllowRule`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AllowSuggestion {
    pub repo: String,
    pub repo_name: String,
    pub kind: String,
    pub key: String,
    pub label: String,
    /// How many times it was allowed.
    pub count: u32,
}

/// "Always for this repo" on an open approval card: the always-allow rule one
/// tap would make (`AnswerAlways` with the card's allow-once option).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AlwaysRuleOffer {
    /// The repo's root folder (the main checkout when asked from a linked worktree).
    pub repo: String,
    pub repo_name: String,
    pub kind: String,
    pub key: String,
    pub label: String,
    /// The rule covers the repo's linked worktrees (helpers work in their own).
    #[serde(default)]
    pub worktrees: bool,
}

/// "Don't ask me this again": the owner's answer to an agent's multiple-choice
/// question, kept per repo. A new session there asking the same question with
/// the same options is answered with it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedAnswer {
    pub id: i64,
    /// The repo's root folder (linked worktrees share their main checkout's).
    pub repo: String,
    pub repo_name: String,
    /// The question as it was asked.
    pub question: String,
    /// The chosen option (several joined with ", ").
    pub answer: String,
    pub created_ms: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Idea {
    pub id: String,
    pub folder: String,
    pub text: String,
    pub created_ms: i64,
    /// Set by styrd when an explore night tried it: "tried 9 Dec, branch ready".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tried: Option<String>,
}

/// The goal of a piece of work, in the user's words: kept per lead session, with a
/// revision, and the revision each agent of the work was last sent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Brief {
    /// The lead session (its helpers belong to the same work).
    pub session: SessionId,
    pub text: String,
    pub rev: u32,
    pub updated_ms: i64,
    /// The size selected when this Goal Brief was created.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size: Option<crate::size::TaskSize>,
    /// Session → the revision last sent to it.
    #[serde(default)]
    pub sent: std::collections::BTreeMap<SessionId, u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub adoption: Option<BriefAdoption>,
    /// Present on daemons that support goal budgets, even for an unlimited goal.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub goal_budget: Option<GoalBudget>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub prior_leads: Vec<SessionId>,
    /// What the goal's helpers may do without asking, once the owner allows it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub permit: Option<GoalPermit>,
}

/// One approval for a whole goal: helpers edit and commit in their own worktree and
/// run `checks` without asking each time. Everything else still asks.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GoalPermit {
    /// Names this very proposal, so an answer can't land on a later one.
    pub id: String,
    pub state: GoalPermitState,
    /// Command prefixes (`cargo test`).
    #[serde(default)]
    pub checks: Vec<String>,
    pub proposed_ms: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decided_ms: Option<i64>,
    /// How many requests it answered.
    #[serde(default)]
    pub answered: u32,
    /// The latest of them, newest first.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub recent: Vec<GoalPermitAnswer>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GoalPermitState {
    Proposed,
    Granted,
    Declined,
    Revoked,
    /// The goal finished or changed, or its lead ended.
    Ended,
    #[serde(other)]
    Unknown,
}

impl GoalPermitState {
    /// Waiting for the owner, or in force.
    pub fn is_open(self) -> bool {
        matches!(self, Self::Proposed | Self::Granted)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GoalPermitAnswer {
    pub session: SessionId,
    pub at_ms: i64,
    pub action: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct GoalBudget {
    pub limit_cents: Option<i64>,
    pub reserve_percent: u8,
}

impl GoalBudget {
    pub const DEFAULT_RESERVE_PERCENT: u8 = 20;
}

#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BriefAdoption {
    #[serde(default)]
    pub resend_supported: bool,
    pub picked_up: std::collections::BTreeMap<SessionId, u32>,
    pub answered: std::collections::BTreeMap<SessionId, u32>,
    /// Old goal texts still needed for a member's diff.
    pub previous_text: std::collections::BTreeMap<String, String>,
}

#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BriefResendResult {
    pub queued: u32,
    /// Members counted in `queued` that were working when the prompt was queued.
    pub waiting: u32,
    pub awaiting_pickup: u32,
    pub skipped: Vec<BriefResendSkip>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BriefResendSkip {
    pub member: SessionId,
    pub reason: String,
}

/// What one shared session did while the user was away (`ServerMsg::Digest`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DigestItem {
    pub session: SessionId,
    pub turns: u32,
    /// File paths edited, deduplicated, at most 20.
    #[serde(default)]
    pub edits: Vec<String>,
    pub commands: u32,
    /// The latest answer since `since_ms`, at most ~600 chars.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_answer: Option<String>,
    pub last_ms: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskState {
    Queued,
    Assigned,
    Done,
    Failed,
    Cancelled,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Task {
    pub id: String,
    pub folder: String,
    pub text: String,
    pub state: TaskState,
    pub assignee: Option<SessionId>,
    pub created_by: String,
    pub created_ms: i64,
    pub assigned_ms: Option<i64>,
    pub finished_ms: Option<i64>,
    pub result: Option<String>,
    /// Order within its folder's queue (lower first).
    #[serde(default)]
    pub position: i64,
}

/// The kinds of alert a phone can set a level for (`SetPushLevels`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum AlertKind {
    /// Permissions, questions and team administration requests.
    Approvals,
    /// Failed turns, sessions out of budget, stopped goals, usage decisions.
    Failures,
    /// A turn finished and the session waits for you.
    Finished,
    /// A session was shared.
    Shared,
    Jobs,
    Nights,
    /// Tasks, card decks and hand-offs.
    Tasks,
    /// How a usage decision turned out.
    Usage,
    /// Agent versions checked after an update.
    Updates,
    /// The morning brief.
    Brief,
}

impl AlertKind {
    pub const ALL: [Self; 10] = [
        Self::Approvals,
        Self::Failures,
        Self::Finished,
        Self::Shared,
        Self::Jobs,
        Self::Nights,
        Self::Tasks,
        Self::Usage,
        Self::Updates,
        Self::Brief,
    ];

    /// Its key in `levels`.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Approvals => "approvals",
            Self::Failures => "failures",
            Self::Finished => "finished",
            Self::Shared => "shared",
            Self::Jobs => "jobs",
            Self::Nights => "nights",
            Self::Tasks => "tasks",
            Self::Usage => "usage",
            Self::Updates => "updates",
            Self::Brief => "brief",
        }
    }
}

/// When a kind of alert is pushed. A level this version doesn't know is `Now`, so
/// nothing is held back by mistake.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PushLevel {
    RoundUp,
    Never,
    #[default]
    #[serde(other)]
    Now,
}

/// Push provider used by the paired phone.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PushPlatform {
    #[default]
    Apns,
    Fcm,
}

impl PushPlatform {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Apns => "apns",
            Self::Fcm => "fcm",
        }
    }

    pub fn valid_fcm_token(token: &str) -> bool {
        (1..=4096).contains(&token.len()) && token.bytes().all(|c| c.is_ascii_graphic())
    }
}

/// Control frames for a route opened with `ROUTE_PROBE_HEADER`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum RouteProbeMsg {
    /// Mac → phone: the token was accepted over this route.
    RouteReady,
    /// Phone → Mac: this route won; serve it as the phone's connection.
    ClaimRoute,
    /// Phone → Mac: hello arrived on a handoff route. Retire the older route.
    ConfirmRoute,
    /// Mac → phone, then the probe closes: the device is no longer paired
    /// (revoked while the probe waited). The app stops, as on a 401.
    RouteRefused,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ClientMsg {
    /// The app has an open request on screen (only if `hello` says
    /// `request_shown_supported`). Without it the Mac pushes the alert anyway.
    RequestShown {
        session: SessionId,
        id: crate::ids::RequestId,
    },
    /// Which build the app runs and how its connection has been since its last
    /// report (only if `hello` says `build_health_supported`): for `styr builds`.
    /// Sent after hello, and again when the app goes to the background or comes back.
    AppHealth {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        build: Option<crate::builds::AppBuild>,
        /// The app is in the foreground. A connection that ends while it is counts as a drop.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        foreground: Option<bool>,
        /// The first connection since the app started.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        launch: bool,
        /// How long the app, in the foreground, was without this Mac before this connection.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reconnect_ms: Option<u64>,
        /// Pings that got no answer in time since the last report.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        heartbeat_misses: Option<u32>,
        /// Starts of this build that ended before the app had settled.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        launch_failures: Option<u32>,
    },
    WorkloadSubscribe,
    WorkloadUnsubscribe,
    /// Put away the "went quiet" card (`ServerMsg::QuietReport`).
    DismissQuietReport {
        id: String,
    },
    /// Put away the Recovery card (`ServerMsg::Recovery`). Owner only.
    DismissRecovery {
        id: String,
    },
    /// Resume an interrupted session from the Recovery card in a new terminal (the
    /// same conversation). Owner only; answered with `SessionStarting` or `Error`.
    ResumeRecovered {
        session: SessionId,
    },
    /// Let the Mac `id` report to this one (`ServerMsg::MacWatchGrant`).
    CreateMacWatch {
        id: String,
        host: String,
    },
    /// Report this Mac's heartbeats to the Mac that issued the grant.
    AddMacWatcher {
        grant: crate::quiet::MacWatchGrant,
    },
    /// Stop watching, and stop reporting to, the Mac `id`.
    ForgetMacWatch {
        id: String,
    },
    /// Get `work_overview` now and whenever it changes (only if `hello` says
    /// `work_overview_supported`).
    WorkOverviewSubscribe,
    WorkOverviewUnsubscribe,
    /// The owner confirms (or takes back) a Work item's manual condition. Only
    /// sent for items that carry conditions.
    WorkConfirm {
        session: SessionId,
        item: String,
        condition: String,
        #[serde(default)]
        undo: bool,
        /// The item's commit as the phone showed it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        commit: Option<String>,
    },
    WorkloadMoveFirst {
        id: String,
    },
    WorkloadCancel {
        id: String,
    },
    WorkloadPause {
        paused: bool,
    },
    /// Start a waiting item now, even in quiet hours.
    WorkloadRunNow {
        id: String,
    },
    /// Stop a running item that looks stuck.
    WorkloadStop {
        id: String,
    },
    /// Keep waiting for a run flagged as stuck: it is not flagged again.
    WorkloadKeepWaiting {
        id: String,
    },
    /// End these helpers, which the owner just confirmed: only the ones that are
    /// still idle with nothing uncommitted. Answered with `MachineDone`.
    MachineEndIdleHelpers {
        sessions: Vec<SessionId>,
    },
    /// Shut down these simulators: only the ones no build uses. Answered with
    /// `MachineDone`.
    MachineShutdownSimulators {
        simulators: Vec<String>,
    },
    RecallPrompt {
        session: SessionId,
        id: String,
    },
    Projects,
    AddProject {
        path: String,
        #[serde(default)]
        name: Option<String>,
    },
    RenameProject {
        id: String,
        name: String,
    },
    RemoveProject {
        id: String,
    },
    MoveProject {
        id: String,
        to: usize,
    },
    Forms { id: String, request: crate::forms::PhoneFormRequest },
    ListSessions,
    GetUsage,
    GetUsageQueue,
    /// Estimated spend per day, per model and per session (answered with `UsageReport`).
    GetUsageReport {
        /// Minutes east of UTC, so days start at the phone's midnight.
        #[serde(default)]
        tz_offset_minutes: i32,
    },
    /// The routing rules and bias (answered with `Routing`).
    GetRouting,
    /// Edit one rule (`model`/`effort` "default": the agent's own); answered with `Routing`.
    SetRoutingRule {
        kind: crate::routing::WorkKind,
        agent: AgentKind,
        model: String,
        effort: String,
    },
    SetRoutingBias {
        bias: crate::routing::SizeBias,
    },
    /// Drop every edited rule, keeping the bias.
    ResetRouting,
    DecideStart {
        id: String,
        choice: crate::usage::StartChoice,
    },
    GetRules,
    SetRule {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        revision: Option<i64>,
        scope: String,
        text: String,
    },
    /// The size → model table (answered with `Sizes`).
    GetSizes,
    /// Change one cell (`model` "default": the agent's own); answered with `Sizes`.
    SetSize {
        agent: AgentKind,
        size: crate::size::TaskSize,
        model: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        effort: Option<String>,
    },
    /// Put one agent's sizes (or, with none, every agent's) back to the defaults.
    ResetSizes {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        agent: Option<AgentKind>,
    },
    /// Every note and pending proposal (answered with `Notes`).
    GetNotes,
    /// Every "Done" mark on this Mac (answered with `DoneMarks`).
    GetDone,
    /// Clear a finished answer from the Inbox: `turn_ms` is the session's `spoke_ms`
    /// when the answer was seen. Only that turn is cleared; a later reply, question
    /// or failed check shows again. Every device gets the new `DoneMarks`.
    MarkDone {
        session: SessionId,
        turn_ms: i64,
        /// The failed checks run showing when it was cleared: a different failed run
        /// shows the answer again.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        failed_run: Option<String>,
    },
    /// Take a Done mark back (Undo). With `turn_ms`, only that turn's mark is removed:
    /// another device's newer mark stays.
    UndoDone {
        session: SessionId,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        turn_ms: Option<i64>,
    },
    /// A note in `scope` (empty: everywhere; a folder stands for its repo).
    AddNote {
        scope: String,
        text: String,
        #[serde(default)]
        pinned: bool,
    },
    EditNote {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        revision: Option<i64>,
        id: i64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        text: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pinned: Option<bool>,
    },
    DeleteNote {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        revision: Option<i64>,
        id: i64,
    },
    /// Add an agent's proposal, as it is or with `text` instead.
    AcceptNote {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        revision: Option<i64>,
        id: i64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        text: Option<String>,
    },
    DismissNote {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        revision: Option<i64>,
        id: i64,
    },
    /// Suggest a note (team members, who can't add one): an owner or approver decides.
    ProposeNote {
        scope: String,
        text: String,
    },
    /// The sailing game's board for the workspace `session` is in (answered with
    /// `SailBoard`).
    GetSailBoard {
        session: SessionId,
    },
    /// A finished run of the sailing game, played from `session`'s chat: kept on
    /// its workspace's board (answered with the board).
    PostSailRun {
        session: SessionId,
        miles: f64,
        coins: u32,
    },
    /// Recurring jobs and their runs (docs/jobs.md), answered with `Jobs`. `repo`:
    /// a folder inside one repository, or every repository the phone may see.
    GetJobs {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        repo: Option<String>,
    },
    /// Start a run of `job` now (answered with `Jobs`).
    RunJobNow {
        repo: String,
        job: String,
    },
    /// Pause (or, `paused: false`, resume) a job's schedule or watch (answered with `Jobs`).
    PauseJob {
        repo: String,
        job: String,
        paused: bool,
    },
    /// Approve a ready or failed run: fast-forward its base, or keep its branch
    /// (answered with `JobRunReviewed`).
    ApproveJobRun {
        run: String,
    },
    /// Discard a run: its worktree and branch go (answered with `JobRunReviewed`).
    DiscardJobRun {
        run: String,
    },
    /// A run's branch against its base (answered with `JobRunDiff`).
    GetJobRunDiff {
        run: String,
    },
    /// Accept a repository's new or changed jobs file, the version with
    /// `sha256` (answered with `Jobs`).
    AcceptJobsFile {
        repo: String,
        sha256: String,
    },
    /// Measure a run's branch again and rerun its checks, e.g. after it moved
    /// (answered with `JobRunRechecked`).
    RecheckJobRun {
        run: String,
    },
    GetIdeas,
    SaveIdea {
        idea: Idea,
    },
    DeleteIdea {
        id: String,
    },
    GetBriefs,
    /// Take the decision of a goal report: `choice` is sent to the Lead once,
    /// only while that report is the newest one of the unchanged goal.
    AnswerGoalReport {
        session: SessionId,
        report_id: String,
        choice: String,
    },
    /// A new revision of the goal of the work `session` leads, sent to `send_to`.
    SetBrief {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        revision: Option<u32>,
        session: SessionId,
        text: String,
        #[serde(default)]
        send_to: Vec<SessionId>,
    },
    /// Queue the current goal for its lagging members.
    ResendBrief {
        session: SessionId,
    },
    SetGoalBudget {
        session: SessionId,
        #[serde(default)]
        limit_cents: Option<i64>,
        #[serde(default)]
        reserve_percent: Option<u8>,
    },
    /// Allow the goal's proposed permit, or decline or revoke it.
    SetGoalPermit {
        session: SessionId,
        permit: String,
        allow: bool,
    },
    /// What shared sessions did since `since_ms` (answered with `Digest`).
    GetDigest {
        since_ms: i64,
    },
    /// The morning brief (answered with `MorningBrief`); without `since_ms`, since
    /// this phone last marked it seen, or 16 hours.
    GetMorningBrief {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        since_ms: Option<i64>,
    },
    /// This phone has read the morning brief: the next one starts from now.
    MarkBriefSeen {
        /// Night shift goals the app showed.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        shift: Vec<String>,
    },
    /// The personal always-allow rules (answered with `AllowRules`).
    GetAllowRules,
    /// Make a suggestion an always-allow rule.
    AddAllowRule {
        repo: String,
        kind: String,
        key: String,
        #[serde(default)]
        worktrees: bool,
    },
    DeleteAllowRule {
        id: i64,
    },
    SetAllowRuleWorktrees {
        id: i64,
        on: bool,
    },
    /// What "Always for this repo" would do for an open request (only if `hello`
    /// says `saved_answers_supported`; answered with `AlwaysOffer`).
    GetAlwaysOffer {
        session: SessionId,
        request: crate::ids::RequestId,
    },
    /// One page of the saved question answers, newest first (answered with
    /// `SavedAnswers`). `before`: the previous page's `next`.
    GetSavedAnswers {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        before: Option<i64>,
    },
    /// Answer an open request (as `Command::ResolvePermission` does) with "Always
    /// for this repo" on. Once the answer is accepted, the Mac makes the request's
    /// always-allow rule (an approval answered with its allow-once option) or
    /// keeps the answer (a question). `picked`: the questions answered by picking
    /// offered options; a typed answer is never kept. A refused answer keeps
    /// nothing.
    AnswerAlways {
        session: SessionId,
        request: crate::ids::RequestId,
        option: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        picked: Vec<String>,
    },
    /// Answered with `SavedAnswersForgotten`.
    ForgetSavedAnswer {
        id: i64,
    },
    /// "Undo" on a question answered from a saved answer: forget the answers that
    /// request used. The agent already has its answer. Answered with
    /// `SavedAnswersForgotten`.
    UndoSavedAnswer {
        session: SessionId,
        request: crate::ids::RequestId,
    },
    /// "Not now": don't offer this one again for a while.
    SnoozeAllowSuggestion {
        repo: String,
        kind: String,
        key: String,
    },
    /// Turn always-allow rules (and suggestions) on or off everywhere.
    SetLearnApprovals {
        on: bool,
    },
    ListTasks,
    AddTask {
        folder: String,
        text: String,
    },
    UpdateTask {
        id: String,
        text: Option<String>,
        position: Option<i64>,
    },
    CancelTask {
        id: String,
    },
    RequeueTask {
        id: String,
    },
    SetPipelinePaused {
        paused: bool,
    },
    SetNotifyReplies {
        session: SessionId,
        on: bool,
    },
    SetWorker {
        session: SessionId,
        on: bool,
    },
    /// Compare what the phone holds for these subscribed sessions with the Mac
    /// (answered with `LiveHeads`; `live_check_supported` in `Hello`). Events
    /// the Mac hasn't sent this connection yet go out ahead of the answer.
    CheckLive {
        sessions: Vec<SessionId>,
    },
    Subscribe {
        session: SessionId,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        prompt_ids: Vec<String>,
        #[serde(default)]
        since_seq: u64,
        /// A positive count requests a newest window from a cold cursor. Zero
        /// opts into interleaved replay from an existing cursor.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tail: Option<u32>,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        background: bool,
    },
    GetHistoryPage {
        session: SessionId,
        before_seq: u64,
        limit: u32,
    },
    Unsubscribe {
        session: SessionId,
    },
    Command {
        session: SessionId,
        command: Command,
    },
    /// The app's push token. The environment is used only for APNs.
    RegisterPush {
        token: String,
        env: String,
        #[serde(default)]
        platform: PushPlatform,
    },
    /// Which notifications this phone wants: none (`on` false), or approvals and
    /// errors only (`finished` false), or also finished turns and new sessions.
    SetNotifications {
        on: bool,
        finished: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reminder_minutes: Option<u32>,
        /// "Notify when checks finish"; absent keeps what the phone had.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        checks: Option<ChecksNotify>,
    },
    /// This phone's push levels, answered with `PushPlan`.
    GetPushPlan,
    /// Replace this phone's push levels and round-up times. A level only narrows what
    /// `SetNotifications` lets through; a kind left out is `Now`. Answered with `PushPlan`.
    SetPushLevels {
        /// By `AlertKind::as_str`; unknown kinds are ignored.
        #[serde(default)]
        levels: BTreeMap<String, PushLevel>,
        /// When round-ups go out, "HH:MM" by this Mac's clock.
        #[serde(default)]
        times: Vec<String>,
    },
    /// Hold ordinary finished turns for `minutes`, then push one count of those still
    /// waiting. 0 ends a running bundle now. Answered with `PushPlan`.
    BundleFinishes {
        minutes: u32,
    },
    /// A Live Activity push token: `kind` "update" (the running activity's) or "start"
    /// (push-to-start). No token clears it.
    RegisterActivityToken {
        kind: String,
        #[serde(default)]
        token: Option<String>,
    },
    /// Folders for the new-session picker (default: the home directory).
    ListFolders {
        #[serde(default)]
        path: Option<String>,
    },
    /// Make a folder `name` inside `parent` (both inside the home directory); the
    /// answer is the new folder's listing.
    CreateFolder {
        parent: String,
        name: String,
    },
    /// The session folder's uncommitted git changes (answered with `Changes`).
    GetChanges {
        session: SessionId,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        review: bool,
        /// Prepare a snapshot (empty string), or mark a previously returned snapshot.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        mark_reviewed: Option<String>,
    },
    /// The models this session's agent can be switched to (answered with `Models`).
    GetModels {
        session: SessionId,
    },
    /// Commit everything in the session's folder with `message` (skipped if empty),
    /// then push if `push`. Answered with `Committed` and fresh `Changes`, or `Error`.
    Commit {
        session: SessionId,
        #[serde(default)]
        message: String,
        #[serde(default)]
        push: bool,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        review: bool,
    },
    /// Show me this session's terminal for the next 20 s (sent again to keep it up):
    /// the screen comes as `ServerMsg::Screen`. Only for sessions in `styr <agent>`.
    WatchScreen {
        session: SessionId,
    },
    /// Hand a waiting app prompt directly to the live terminal keyboard.
    TypePromptNow {
        session: SessionId,
        id: String,
        #[serde(default)]
        confirmed_menu: bool,
    },
    /// Send base64-encoded raw input to the live terminal.
    TerminalInput {
        session: SessionId,
        data: String,
    },
    /// Size the live terminal for the phone. (0, 0) releases the size override.
    TerminalResize {
        session: SessionId,
        cols: u16,
        rows: u16,
    },
    /// Your own terminal: open a login shell on this machine (not an agent session;
    /// never shared, never in the session list). In `session`'s folder, else in
    /// `cwd`, else in the home folder. Answered with `ShellOpened`, then `ShellFrame`s.
    /// Owner only (team mode: approvers too when the owner allows it).
    OpenShell {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        session: Option<SessionId>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cwd: Option<String>,
        #[serde(default)]
        cols: u16,
        #[serde(default)]
        rows: u16,
        /// Opt in to reusing an idle shell, excluding terminals already in use
        /// by the requesting client's other views. Absent means always start fresh.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reuse_except: Option<Vec<String>>,
    },
    /// Your open terminals on this machine (`Shells`).
    ListShells,
    /// Show this terminal again (after a reconnect): a whole `ShellFrame` follows.
    AttachShell {
        shell: String,
    },
    /// Base64-encoded keystrokes for a terminal. Never logged.
    ShellInput {
        shell: String,
        data: String,
    },
    ShellResize {
        shell: String,
        cols: u16,
        rows: u16,
    },
    /// Close the terminal (hangs up its shell and what runs in it).
    CloseShell {
        shell: String,
    },
    /// Reopen the same conversation in a fresh terminal wrapper.
    ReopenSession {
        session: SessionId,
    },
    SetAutoFresh {
        session: SessionId,
        enabled: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        state_folder: Option<std::path::PathBuf>,
    },
    FreshSession {
        session: SessionId,
    },
    /// Default for sessions with no setting of their own (daemon meta `auto_fresh.default`).
    SetAutoFreshDefault {
        enabled: bool,
    },
    GetAutoFreshDefault,
    /// "Kapten answers helper questions" (daemon meta `lead_answers`, default off).
    SetLeadAnswers {
        enabled: bool,
    },
    GetLeadAnswers,
    /// Take back the Lead's answer before the helper got it: the question waits
    /// for the owner again.
    UndoLeadAnswer {
        session: SessionId,
        id: String,
    },
    /// One still picture of this Mac's screen, for the owner. Answered with
    /// `ScreenGlance`.
    RequestScreenGlance {
        request_id: String,
    },
    /// Get `ship` now and whenever it changes, until unsubscribed (only if `hello`
    /// says `ship_supported`).
    ShipSubscribe,
    ShipUnsubscribe,
    /// Accept `repo`'s ship.toml, as shown (`sha256`).
    AcceptShip {
        repo: String,
        sha256: String,
    },
    /// Ship these items at these commits, by the recipe `sha256`, onto
    /// `base_commit`. Refused if any of it changed since the card was sent.
    StartShip {
        repo: String,
        sha256: String,
        base_commit: String,
        items: Vec<crate::ship::ShipPick>,
    },
    /// The owner put things right after a failed undo: the worktree and branch
    /// kept for it can go, and `repo` can ship again.
    ClearShip {
        repo: String,
        run: String,
    },
    /// Hide the long-session warning until the context grows 20 points further.
    DismissLongSession {
        session: SessionId,
    },
    ConfirmFresh {
        session: SessionId,
        replacement: SessionId,
    },
    DecideCache {
        session: SessionId,
        offer: String,
        fresh: bool,
    },
    /// Continue the session's work with another agent in its folder ("Continue
    /// with Codex" on the out-of-budget banner); no `to`: the one with most room.
    Handoff {
        session: SessionId,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        to: Option<AgentKind>,
    },
    /// Start `agent` in `cwd` in a new cmux tab on the Mac, shared with the phone.
    StartSession {
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        worktree: bool,
        agent: AgentKind,
        cwd: String,
        #[serde(default)]
        prompt: Option<String>,
        /// Also start this agent in `cwd` with the same first message, both in one
        /// goal brief (its text the first message), to compare their answers.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        compare: Option<AgentKind>,
        /// Make the first message the new session's goal brief.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        goal: bool,
        /// The task's size: the agent starts with the model and effort the size
        /// table gives (the session's `size` says which, and why).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        size: Option<crate::size::SizeAsk>,
        /// A model (and effort) by name: wins over the size.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        model: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        effort: Option<String>,
        /// Start Claude even if it is signed in to an API account (pay per
        /// token) rather than the subscription.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        allow_api_billing: bool,
    },
    /// Start or return the Lead on this Mac. The default agent is Claude.
    StartLead {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        agent: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        name: Option<String>,
        /// Replace the live Lead (it writes a handoff note and is stopped) instead of returning it.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        replace: bool,
        /// With `replace`: the Lead the owner agreed to replace (see the IPC request).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        replaces: Option<String>,
    },
    /// Advisory launch preview for a folder, correlated by the client's id.
    GetCheckoutPeers {
        id: String,
        cwd: String,
    },
    GetSessionBranches,
    ReviewSessionBranch {
        session: SessionId,
        action: crate::branches::BranchAction,
    },
    /// List per-turn git checkpoints recorded for `session`.
    GetCheckpoints {
        session: SessionId,
    },
    /// Preview the diff and side effects of reverting `session`'s folder to before turn `seq`.
    PreviewRevert {
        session: SessionId,
        seq: u64,
    },
    /// Restore `session`'s folder to the checkpoint taken before turn `seq`.
    RevertTurn {
        session: SessionId,
        seq: u64,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        review: bool,
    },
    /// The owner allowed another app (a `styrman://pair-app` link) to run agents in
    /// `dir`: owner only. Answered with `app_pairing_code`, or an `error` with id
    /// `app-pairing`. `dir` is absolute or starts with `~/` (the daemon expands it
    /// against its own home); `challenge` is base64url(SHA-256(verifier)).
    ApproveAppPairing {
        app: String,
        dir: String,
        challenge: String,
        /// The link's `callback`: must be the one allowed for `app`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        callback: Option<String>,
    },
    /// The owner refused another app's pairing request (a `styrman://pair-app` link):
    /// owner only. Audited, and answered with `app_pairing_refused` (its `callback_url`
    /// is the app's callback with `error=refused`), or an `error` with id `app-pairing`.
    /// No code is made.
    DenyAppPairing {
        app: String,
        dir: String,
        challenge: String,
        /// The link's `callback`: must be the one allowed for `app`, when given.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        callback: Option<String>,
    },
    /// The apps paired with this Mac, for the device list: owner only. Answered with
    /// `apps`, or an `error` with id `apps`.
    ListApps,
    /// Revoke a paired app (`PairedApp::id`): owner only. Its token and sockets stop
    /// working at once. Answered like `list_apps`.
    RevokeApp {
        id: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FolderEntry {
    pub name: String,
    pub path: String,
    /// Has a `.git` folder.
    #[serde(default)]
    pub is_repo: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FolderListing {
    pub path: String,
    /// `None` at the home directory (the top of what can be browsed).
    pub parent: Option<String>,
    pub home: String,
    pub entries: Vec<FolderEntry>,
    /// Folders recent sessions ran in, newest first.
    pub recent: Vec<String>,
    /// Agents that can be started (set up on the Mac).
    pub agents: Vec<AgentKind>,
    /// Files directly in `path` (names; hidden ones left out), to see what's there.
    #[serde(default)]
    pub files: Vec<String>,
    /// More files than listed.
    #[serde(default)]
    pub more_files: bool,
    /// The checked-out branch, when `path` is a git repository.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub git_branch: Option<String>,
}

/// Read-only quota information exported by KarvMac. Everything past `windows`
/// came later: optional, so older Karvs and phones keep working.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UsageProvider {
    pub id: String,
    pub estimated: bool,
    pub observed_at_ms: i64,
    pub windows: Vec<UsageWindow>,
    /// "Max 5x", "Pro".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan_name: Option<String>,
    /// Where Karv read it ("Claude Code CLI").
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    /// "Live from Claude OAuth API".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status_note: Option<String>,
    /// Daily activity, oldest first.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub history: Vec<UsagePoint>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UsagePoint {
    pub at_ms: i64,
    pub used_fraction: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UsageWindow {
    pub title: String,
    pub used_fraction: f64,
    pub resets_at_ms: i64,
    pub rolling: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subtitle: Option<String>,
    /// "5/100 prompts in last 5h".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail_text: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window_seconds: Option<f64>,
    /// Against an even pace, as Karv reckons it; none for rolling windows.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pace: Option<UsagePace>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UsagePace {
    /// "under", "on" or "over".
    pub state: String,
    /// Elapsed share minus used share: positive is reserve.
    pub reserve: f64,
    pub reserve_seconds: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exhausts_at_ms: Option<i64>,
}

/// A pending card's original event in session history. Its details can also be
/// fetched from `GET /v1/permission/{session}/{request}`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingRequest {
    pub session: SessionId,
    pub request: RequestId,
    pub seq: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionEnrichment {
    pub id: SessionId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub own_branch: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub own_branch_repo: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size: Option<crate::size::SizeChoice>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub form_title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token_usage: Option<crate::usage::TokenUsage>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ladder: Option<crate::ipc::LadderHistory>,
}

impl From<SessionSummary> for SessionEnrichment {
    fn from(summary: SessionSummary) -> Self {
        Self {
            id: summary.id,
            own_branch: summary.own_branch,
            own_branch_repo: summary.own_branch_repo,
            size: summary.size,
            form_title: summary.form_title,
            token_usage: summary.token_usage,
            ladder: summary.ladder,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PromptReview {
    pub batch: String,
    pub text: String,
    pub prompt_ids: Vec<String>,
    #[serde(default)]
    pub includes_anonymous: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum PromptStatus {
    Queued {
        position: u32,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        at_ms: Option<TimestampMs>,
        recallable: bool,
    },
    Handed {
        at_ms: TimestampMs,
    },
    Gone,
}

/// Where a subscribed session stands on the Mac.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LiveHead {
    pub session: SessionId,
    pub last_seq: u64,
    /// Open permissions and questions, as of the session's latest event.
    #[serde(default)]
    pub open_requests: Vec<PendingRequest>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ServerMsg {
    /// This Mac's part in Macs watching each other (owner's phones that ask with
    /// `MAC_WATCH_HEADER`).
    MacWatch {
        id: String,
        /// It has a way to push, so it can watch.
        #[serde(default)]
        can_push: bool,
        /// Macs whose heartbeats it accepts.
        #[serde(default)]
        watches: Vec<String>,
        /// Macs it reports to.
        #[serde(default)]
        watchers: Vec<String>,
    },
    MacWatchGrant {
        grant: crate::quiet::MacWatchGrant,
    },
    /// What happened to the agents working when this Mac stopped answering.
    /// Sent to the owner's phones; `None` takes the card away.
    QuietReport {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        report: Option<crate::quiet::QuietReport>,
    },
    /// What was interrupted when this Mac (or Styrman) stopped without shutting
    /// down. Sent to the owner's phones; `None` takes the card away.
    Recovery {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        report: Option<crate::recovery::RecoveryReport>,
    },
    Workload {
        #[serde(flatten)]
        workload: crate::workload::Workload,
    },
    /// How the Mac is doing: to the owner's phones when its level changes, and
    /// with every sample while they show the workload.
    Machine {
        machine: Box<crate::machine::MachineHealth>,
    },
    /// What came of `MachineEndIdleHelpers` or `MachineShutdownSimulators`.
    MachineDone {
        ok: bool,
        message: String,
    },
    Projects {
        projects: Vec<crate::project::Project>,
    },
    Forms { id: String, reply: crate::forms::FormsResponse },
    SessionBranches {
        branches: Vec<crate::branches::SessionBranch>,
    },
    UsageQueue {
        starts: Vec<crate::usage::QueuedStart>,
    },
    UsageReport {
        report: crate::usage::UsageReport,
    },
    Routing {
        routing: crate::routing::RoutingView,
    },
    StartQueued {
        start: crate::usage::QueuedStart,
    },
    SessionBranchReviewed {
        result: crate::branches::BranchResult,
    },
    Rules {
        rules: Vec<Rule>,
    },
    /// The size → model table, on `GetSizes`, `SetSize` and `ResetSizes`.
    Sizes {
        table: crate::size::SizeTable,
    },
    /// Every Done mark, sent on `GetDone` and whenever one changes.
    DoneMarks {
        marks: Vec<DoneMark>,
    },
    /// Every note and pending proposal, sent on `GetNotes` and whenever they change.
    Notes {
        notes: Vec<Note>,
    },
    /// The sailing game's board for `session`'s workspace: each person's best run,
    /// the top ten. `workspace` is None (and the board empty) outside team mode,
    /// outside any workspace, or for someone who can't see the workspace: then
    /// the game keeps only the phone's own best.
    SailBoard {
        session: SessionId,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        workspace: Option<String>,
        #[serde(default)]
        entries: Vec<SailEntry>,
        /// The asking person's place, also when it is below the top ten.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        place: Option<u32>,
    },
    /// Recurring jobs and their latest runs (newest first), on `GetJobs` and,
    /// for every repository the phone may see, whenever a job or run changes.
    Jobs {
        jobs: Vec<crate::jobs::JobInfo>,
        runs: Vec<crate::jobs::JobRun>,
        #[serde(default)]
        errors: Vec<crate::jobs::JobsFileError>,
        /// Jobs files waiting for someone to accept them: nothing in them runs.
        #[serde(default)]
        pending: Vec<crate::jobs::JobsFilePending>,
    },
    /// A run measured and checked again, and what came of it in words.
    JobRunRechecked {
        run: Box<crate::jobs::JobRun>,
        message: String,
    },
    /// An approved or discarded run, and what happened in words.
    JobRunReviewed {
        run: Box<crate::jobs::JobRun>,
        message: String,
    },
    /// A run's branch against its base commit: a unified diff (cut past 400 KB,
    /// `truncated`) and `git diff --stat`.
    JobRunDiff {
        run: String,
        branch: String,
        base: String,
        stat: String,
        diff: String,
        #[serde(default)]
        truncated: bool,
    },
    /// Reply to `RequestScreenGlance`.
    ScreenGlance {
        request_id: String,
        ok: bool,
        /// Fetch once, soon: `GET /v1/file/screen-glance/{image}` (a JPEG).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        image: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<String>,
    },
    /// The receiving phone's push levels (reply to `GetPushPlan`, `SetPushLevels` and
    /// `BundleFinishes`). Kinds that aren't listed are `Now`.
    PushPlan {
        #[serde(default)]
        levels: BTreeMap<String, PushLevel>,
        #[serde(default)]
        times: Vec<String>,
        /// Finished turns are being bundled until then.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        bundle_until_ms: Option<TimestampMs>,
    },
    /// Reply to `GetLeadAnswers` and after `SetLeadAnswers`.
    LeadAnswers {
        enabled: bool,
        /// This device may change it (owner only).
        #[serde(default)]
        can_edit: bool,
    },
    /// Reply to `GetAutoFreshDefault` and after `SetAutoFreshDefault`.
    AutoFreshDefault {
        enabled: bool,
        /// Where long sessions warn and hand off (the daemon's long-session setting).
        context_percent: f64,
        /// This device may change the default (owner only).
        #[serde(default)]
        can_edit: bool,
    },
    AllowRules {
        rules: Vec<AllowRule>,
        /// Whether rules answer requests and suggestions are offered.
        enabled: bool,
    },
    /// Reply to `GetAlwaysOffer`. Neither set: the card has no "Always for this repo".
    AlwaysOffer {
        session: SessionId,
        request: crate::ids::RequestId,
        /// An approval: the rule it would make.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        rule: Option<AlwaysRuleOffer>,
        /// A question whose answer can be kept (`AnswerAlways`).
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        answer: bool,
        /// The repo's name, for the question's label.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        repo_name: Option<String>,
    },
    /// Reply to `GetSavedAnswers`: one page, newest first, long texts shortened.
    SavedAnswers {
        answers: Vec<SavedAnswer>,
        /// More to fetch: `GetSavedAnswers { before: next }`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        next: Option<i64>,
    },
    /// Reply to `ForgetSavedAnswer` and `UndoSavedAnswer`: these are gone.
    SavedAnswersForgotten {
        ids: Vec<i64>,
        /// The question card whose Undo this answers.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        request: Option<crate::ids::RequestId>,
    },
    /// After the phone allowed `request`: offer to always allow it.
    AllowSuggestion {
        session: SessionId,
        request: crate::ids::RequestId,
        suggestion: AllowSuggestion,
    },
    Ideas {
        ideas: Vec<Idea>,
    },
    Briefs {
        briefs: Vec<Brief>,
    },
    BriefResent {
        session: SessionId,
        result: BriefResendResult,
    },
    Digest {
        since_ms: i64,
        items: Vec<DigestItem>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        tasks: Vec<crate::task::TaskSummary>,
    },
    CatchUp {
        since_ms: TimestampMs,
        until_ms: TimestampMs,
        items: CatchUpItems,
        counts: CatchUpCounts,
        /// Historical counts are lower bounds if the resolution scan reached its budget.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        history_limited: bool,
    },
    MorningBrief {
        brief: crate::morning::MorningBrief,
    },
    Tasks {
        tasks: Vec<Task>,
        paused: bool,
    },
    /// The people-task queue (`GET /v1/tasks`) may have changed: refetch it.
    /// `ids` is for a future per-phone filtered push; the daemon sends none,
    /// so a phone never learns the id of a task it may not see.
    TasksChanged {
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        ids: Vec<String>,
    },
    ClaimsChanged,
    /// Replaces the settings banner. Empty on recovery.
    DaemonHealth {
        warnings: Vec<String>,
    },
    Hello {
        protocol: u32,
        daemon_version: String,
        device_id: String,
        host: String,
        /// Things the user should know (e.g. an unverified agent version).
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        warnings: Vec<String>,
        #[serde(default)]
        usage_supported: bool,
        /// Other ways to reach this Mac when Tailscale is down: `wss://` URLs on
        /// the local network, served with the certificate whose SHA-256 is `lan_cert`.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        lan_urls: Vec<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        lan_cert: Option<String>,
        /// The phone API by this Mac's Tailscale address, for when the paired name doesn't
        /// resolve to it (public DNS can answer a `*.ts.net` name with other addresses).
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        tailscale_urls: Vec<String>,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        resume_supported: bool,
        /// This device may open its own terminal here (`OpenShell`).
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        shell_supported: bool,
        #[serde(default)]
        projects_supported: bool,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        checkout_peers_supported: bool,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        notify_replies_supported: bool,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        history_windows_supported: bool,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        prompt_recall_supported: bool,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        type_now_supported: bool,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        workload_supported: bool,
        /// `work_overview_subscribe` is understood.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        work_overview_supported: bool,
        /// `request_shown` is understood.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        request_shown_supported: bool,
        /// `get_always_offer` and the saved-answer messages are understood.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        saved_answers_supported: bool,
        /// `CheckLive` is answered.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        live_check_supported: bool,
        /// `get_push_plan`, `set_push_levels` and `bundle_finishes` are understood.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        push_levels_supported: bool,
        /// `ship_subscribe` is understood, and this device may ship.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        ship_supported: bool,
        /// `ROUTE_PROBE_HEADER` is understood: the app may race routes to this Mac.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        route_probes_supported: bool,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        route_handoff_supported: bool,
        /// `app_health` is understood.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        build_health_supported: bool,
        /// Identifies a qualifying gap, including one with no reportable items.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        catch_up_since_ms: Option<TimestampMs>,
        /// Open permissions and questions in shared sessions. This snapshot does
        /// not advance a session's history cursor.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        pending_requests: Vec<PendingRequest>,
    },
    Sessions {
        sessions: Vec<SessionSummary>,
    },
    /// Initial rows for clients that opt in during the WebSocket handshake.
    SessionsCore {
        sessions: Vec<SessionSummary>,
    },
    /// Optional fields for rows the phone already has. When present, checkout
    /// is the current activity map, including an empty map to clear old activity.
    SessionsEnriched {
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        sessions: Vec<SessionEnrichment>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        checkout: Option<BTreeMap<SessionId, crate::ipc::CheckoutActivity>>,
    },
    SessionUpdated {
        session: SessionSummary,
    },
    SessionRemoved {
        id: SessionId,
    },
    CheckoutPeers {
        id: String,
        peers: Vec<CheckoutPeer>,
    },
    /// A page of history (oldest first) in answer to `subscribe`.
    Events {
        session: SessionId,
        events: Vec<Event>,
    },
    /// Ordered frames at a fixed head. Events before the window are original
    /// open permission requests; they don't change the older-history cursor.
    /// The final frame also acknowledges the subscription.
    HistoryWindow {
        session: SessionId,
        window_from_seq: u64,
        last_seq: u64,
        events: Vec<Event>,
        complete: bool,
    },
    /// One oldest-first frame covering [next_before_seq, before_seq).
    HistoryPage {
        session: SessionId,
        before_seq: u64,
        next_before_seq: u64,
        events: Vec<Event>,
    },
    /// Answers `CheckLive`. Sessions this connection isn't subscribed to, or
    /// whose history is still on its way, are left out.
    LiveHeads {
        heads: Vec<LiveHead>,
    },
    /// History is complete up to `last_seq`; live `event`s follow.
    Subscribed {
        session: SessionId,
        last_seq: u64,
        /// The session's open permissions and questions as of `last_seq`.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        pending_requests: Vec<PendingRequest>,
    },
    Event {
        event: Event,
    },
    /// A prompt from the phone was handed to the agent (typed into its terminal,
    /// or given to its waiting hook); the agent may still queue it while busy.
    PromptDelivered {
        session: SessionId,
        text: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        at_ms: Option<TimestampMs>,
    },
    /// The features a subscribed session is working on (its Work strip), sent on
    /// subscribe when there are any (before `subscribed` or `history_window`) and
    /// whenever they change. Replaces the previous list; an empty list means none.
    /// Old apps ignore it.
    WorkItems {
        session: SessionId,
        #[serde(default)]
        items: Vec<crate::work::WorkItem>,
        /// What a Lead waits for before Styrman wakes it, while it waits.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        wait: Option<crate::lead_wait::LeadWait>,
    },
    /// The Work list across sessions, jobs and nights (`work_overview_subscribe`):
    /// sent at once and whenever it changes; each one replaces the last.
    WorkOverview {
        #[serde(flatten)]
        overview: crate::work::WorkOverview,
    },
    /// What is ready to ship, by repository (`ship_subscribe`): sent at once and
    /// whenever it changes; each one replaces the last.
    Ship {
        #[serde(default)]
        repos: Vec<crate::ship::ShipRepo>,
    },
    /// Possibly dispatched prompts for a subscribed session. Replaces its previous list.
    PromptReviews {
        session: SessionId,
        reviews: Vec<PromptReview>,
    },
    /// A prompt from the phone is waiting until the agent next stops.
    PromptQueued {
        session: SessionId,
        text: String,
        position: u32,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        at_ms: Option<TimestampMs>,
    },
    PromptRecalled {
        session: SessionId,
        id: String,
        recalled: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        retryable: bool,
    },
    PromptStatus {
        session: SessionId,
        id: String,
        #[serde(flatten)]
        status: PromptStatus,
    },
    Error {
        message: String,
        /// The prompt this is about (its `send_prompt` id), if any.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<String>,
    },
    Usage {
        providers: Vec<UsageProvider>,
        /// Every source per agent (Karv, Codex's logs, limit messages); newer daemons.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        budget: Option<crate::budget::Budget>,
        /// The weekly pace sentence data, the gear and the keep-free rule; newer daemons.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pace: Option<crate::budget::PaceView>,
    },
    Folders {
        listing: FolderListing,
    },
    /// A session started from the phone; it opens as soon as the agent runs.
    SessionStarting {
        session: SessionId,
    },
    /// A session folder's uncommitted changes, as a unified diff (new files as
    /// additions). `truncated`: it was too long and was cut.
    Changes {
        session: SessionId,
        #[serde(default)]
        branch: Option<String>,
        diff: String,
        #[serde(default)]
        truncated: bool,
        /// Commits not yet pushed; absent when the branch has no upstream.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        ahead: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        review: Option<ChangesReview>,
    },
    /// What a session's agent can be switched to (`Command::SetModel`).
    Models {
        session: SessionId,
        models: Vec<ModelChoice>,
    },
    /// A `Commit` went through: the new commit ("abc1234 Subject"), and whether it
    /// was pushed.
    Committed {
        session: SessionId,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        commit: Option<String>,
        pushed: bool,
    },
    /// The session's terminal as it looks now (plain text, `cols` wide), while a
    /// phone watches it (`ClientMsg::WatchScreen`). Never stored.
    Screen {
        session: SessionId,
        text: String,
        cols: u16,
    },
    /// A base64-encoded ANSI snapshot or diff for the live terminal. Never stored.
    TerminalFrame {
        session: SessionId,
        data: String,
        full: bool,
        cols: u16,
        rows: u16,
    },
    /// A terminal opened with `OpenShell`.
    ShellOpened {
        shell: ShellInfo,
    },
    Shells {
        shells: Vec<ShellInfo>,
    },
    /// Base64-encoded ANSI: the whole screen (`full`) or what changed. Never stored.
    ShellFrame {
        shell: String,
        data: String,
        full: bool,
        cols: u16,
        rows: u16,
    },
    /// The shell exited, or was closed (`code`: its exit status, if it had one).
    ShellClosed {
        shell: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        code: Option<i32>,
    },
    /// The reply the agent is writing right now, as its terminal shows it (only to
    /// phones viewing the session; never stored). `None`: no reply in progress.
    Preview {
        session: SessionId,
        #[serde(default)]
        text: Option<String>,
        /// The agent's status line while it works (absent from older daemons).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        status: Option<WorkStatus>,
    },
    /// Per-turn git checkpoints for `session`, newest first.
    Checkpoints {
        session: SessionId,
        checkpoints: Vec<CheckpointInfo>,
    },
    /// Diff and honesty warnings for reverting to `seq`.
    RevertPreview(RevertPreview),
    /// Confirmed revert to `seq`, plus `undo_seq` (the "before revert" checkpoint) to undo it.
    Reverted {
        session: SessionId,
        seq: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        undo_seq: Option<u64>,
    },
    /// The one-time code for an allowed app pairing (2 minutes, single use).
    /// Open `callback_url` (the app's callback with `code`, `mac`, `pin`, `dir`).
    AppPairingCode {
        app: String,
        code: String,
        /// This Mac's app-API base URL (MagicDNS when known), e.g. `http://mac.tail.ts.net:4719`.
        mac_url: String,
        /// SHA-256 of the local-network certificate, when there is one.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pin: Option<String>,
        /// The canonical folder the token will be bound to.
        dir: String,
        /// The folder for people (`~/Lunta Agent`).
        dir_display: String,
        callback_url: String,
        expires_ms: TimestampMs,
        host: String,
    },
    /// The owner refused an app pairing (`ClientMsg::DenyAppPairing`). Open
    /// `callback_url` (the app's callback with `error=refused`) so the app stops waiting.
    AppPairingRefused {
        app: String,
        callback_url: String,
    },
    /// The apps paired with this Mac (`ClientMsg::ListApps`, `RevokeApp`).
    Apps {
        apps: Vec<PairedApp>,
    },
}

/// Another app with an active token (docs/apps.md), as a device list shows it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PairedApp {
    pub id: String,
    /// "Lunta (app) · ~/Lunta Agent".
    pub name: String,
    pub created_ms: TimestampMs,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_seen_ms: Option<TimestampMs>,
}

/// Review data for an owner viewing a session's Changes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChangesReview {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub snapshot: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub since: Option<ChangesSinceReview>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub checks_stale: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChangesSinceReview {
    pub at_ms: TimestampMs,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commit: Option<String>,
    pub diff: String,
    #[serde(default)]
    pub truncated: bool,
}

/// One per-turn working-tree checkpoint stored under `refs/styrman/checkpoints/<session>/<seq>`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckpointInfo {
    pub seq: u64,
    pub at_ms: crate::event::TimestampMs,
    pub label: String,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub before_revert: bool,
    #[serde(default)]
    pub files: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub too_big: Option<String>,
}

/// Preview of reverting a folder to a turn checkpoint.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RevertPreview {
    pub session: SessionId,
    pub seq: u64,
    pub label: String,
    pub at_ms: crate::event::TimestampMs,
    pub diff: String,
    #[serde(default)]
    pub truncated: bool,
    /// Later turns of this session that will also be undone.
    #[serde(default)]
    pub later_turns: Vec<String>,
    /// Other sessions in the same repo that recorded checkpoints since this turn.
    #[serde(default)]
    pub other_sessions: Vec<String>,
}

/// What an agent's status line says while it works, as its terminal shows it:
/// `✻ Crunching… (1m 3s · ↓ 2.1k tokens · thinking)`, `• Working (3s • esc to interrupt)`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkStatus {
    /// "Crunching…"
    pub label: String,
    /// How long the turn has run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub elapsed_secs: Option<u64>,
    /// "↓ 74.0k tokens"
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tokens: Option<String>,
    /// Thinking right now.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub thinking: bool,
    /// Anything else it says: "running PreToolUse hooks… 2/3", "thought for 3s".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub struct PairRequest {
    pub code: String,
    pub device_name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id_token: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PairResponse {
    pub device_id: String,
    /// Opaque bearer token; store it in the Keychain. Shown exactly once.
    pub token: String,
    pub host: String,
}

/// Build a pairing link for the QR code.
pub fn pair_link(ws_url: &str, code: &str, host: &str) -> String {
    format!(
        "{PAIR_SCHEME}://pair?v={PHONE_PROTOCOL}&url={}&code={}&name={}",
        pct(ws_url),
        pct(code),
        pct(host)
    )
}

/// Percent-encode everything but RFC 3986 unreserved characters.
pub(crate) fn pct(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// A terminal of your own on this machine (`ClientMsg::OpenShell`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShellInfo {
    pub id: String,
    /// The folder it started in.
    pub cwd: String,
    /// The shell's name (`zsh`, `bash`).
    pub name: String,
    pub opened_ms: i64,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn push_registration_defaults_to_apns_and_round_trips_fcm() {
        let legacy = serde_json::json!({"type": "register_push", "token": "abc", "env": "sandbox"});
        assert!(matches!(
            serde_json::from_value::<ClientMsg>(legacy).unwrap(),
            ClientMsg::RegisterPush {
                platform: PushPlatform::Apns,
                ..
            }
        ));
        let fcm = serde_json::json!({
            "type": "register_push", "token": "Token:Ab-C_d", "env": "production", "platform": "fcm"
        });
        let parsed = serde_json::from_value::<ClientMsg>(fcm.clone()).unwrap();
        assert!(matches!(
            parsed,
            ClientMsg::RegisterPush {
                platform: PushPlatform::Fcm,
                ..
            }
        ));
        assert_eq!(serde_json::to_value(parsed).unwrap(), fcm);
    }

    #[test]
    fn link_is_url_safe() {
        assert_eq!(
            pair_link("ws://100.1.2.3:4719", "AB CD", "Mac mini"),
            "styrman://pair?v=1&url=ws%3A%2F%2F100.1.2.3%3A4719&code=AB%20CD&name=Mac%20mini"
        );
    }

    #[test]
    fn notification_settings_from_the_phone() {
        let m: ClientMsg =
            serde_json::from_str(r#"{"type":"set_notifications","on":true,"finished":false}"#)
                .unwrap();
        assert!(matches!(
            m,
            ClientMsg::SetNotifications {
                on: true,
                finished: false,
                reminder_minutes: None,
                checks: None,
            }
        ));
    }

    #[test]
    fn commit_shapes() {
        let m: ClientMsg = serde_json::from_str(
            r#"{"type":"commit","session":"S","message":"Fix it","push":true}"#,
        )
        .unwrap();
        assert_eq!(
            m,
            ClientMsg::Commit {
                session: "S".into(),
                message: "Fix it".into(),
                push: true,
                review: false,
            }
        );
        let push_only: ClientMsg =
            serde_json::from_str(r#"{"type":"commit","session":"S","push":true}"#).unwrap();
        assert!(
            matches!(push_only, ClientMsg::Commit { message, push: true, .. } if message.is_empty())
        );
        assert_eq!(
            serde_json::to_value(ServerMsg::Committed {
                session: "S".into(),
                commit: Some("abc Fix".into()),
                pushed: false
            })
            .unwrap(),
            serde_json::json!({"type": "committed", "session": "S", "commit": "abc Fix", "pushed": false})
        );
    }

    #[test]
    fn client_msg_shapes() {
        let m: ClientMsg = serde_json::from_str(r#"{"type":"subscribe","session":"S"}"#).unwrap();
        assert_eq!(
            m,
            ClientMsg::Subscribe {
                session: "S".into(),
                prompt_ids: vec![],
                since_seq: 0,
                tail: None,
                background: false,
            }
        );
        let m: ClientMsg = serde_json::from_str(
            r#"{"type":"command","session":"S","command":{"type":"resolve_permission","request":"r1","option":"allow"}}"#,
        )
        .unwrap();
        assert_eq!(
            m,
            ClientMsg::Command {
                session: "S".into(),
                command: Command::ResolvePermission {
                    request: "r1".into(),
                    option: "allow".into()
                }
            }
        );
        let m: ClientMsg = serde_json::from_str(r#"{"type":"list_sessions"}"#).unwrap();
        assert_eq!(m, ClientMsg::ListSessions);
        assert_eq!(
            serde_json::to_value(ServerMsg::SessionRemoved { id: "S".into() }).unwrap(),
            serde_json::json!({"type": "session_removed", "id": "S"})
        );
    }

    #[test]
    fn digest_shapes() {
        let m: ClientMsg =
            serde_json::from_str(r#"{"type":"get_digest","since_ms":1700000000000}"#).unwrap();
        assert_eq!(
            m,
            ClientMsg::GetDigest {
                since_ms: 1_700_000_000_000
            }
        );
        let msg = ServerMsg::Digest {
            since_ms: 1_700_000_000_000,
            tasks: vec![],
            items: vec![DigestItem {
                session: "s1".into(),
                turns: 3,
                edits: vec!["src/main.rs".into()],
                commands: 2,
                last_answer: Some("Done.".into()),
                last_ms: 1_700_000_005_000,
            }],
        };
        assert_eq!(
            serde_json::to_value(msg).unwrap(),
            serde_json::json!({
                "type": "digest",
                "since_ms": 1_700_000_000_000i64,
                "items": [{
                    "session": "s1",
                    "turns": 3,
                    "edits": ["src/main.rs"],
                    "commands": 2,
                    "last_answer": "Done.",
                    "last_ms": 1_700_000_005_000i64
                }]
            })
        );
    }
}
