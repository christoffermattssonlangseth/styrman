//! Local IPC between `styr` (CLI and hook helper) and `styrd` over a Unix socket.
//!
//! Framing: one request per connection. The client writes one JSON line; the daemon
//! answers with one JSON line and closes. A blocking hook simply gets its answer late.
//! The client is synchronous std code so the hook helper stays tiny and every failure
//! mode (no socket, refused, timeout, EOF) is easy to turn into a fail-open no-op.

use crate::event::{Event, EventKind, EventSource, TimestampMs};
use crate::ids::{AgentKind, NativeSessionRef, RequestId, SessionId};
use crate::status::SessionStatus;
use serde::{Deserialize, Serialize};
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::Duration;

pub const PROTOCOL_VERSION: u32 = 1;
pub const DEFAULT_DECK_SHARE_PORT: u16 = 4722;
pub const MAX_DECK_SHARE_MS: i64 = 30 * 24 * 60 * 60 * 1000;

/// One section of a team page: decks from `source`, shown under `label`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BoardGroup {
    pub source: String,
    pub label: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeckShare {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token: Option<String>,
    pub deck_id: String,
    pub created_ms: i64,
    pub expires_ms: i64,
    pub revoked: bool,
}

/// Upper bound for one framed message (hook payloads can carry large tool output).
pub const MAX_FRAME_BYTES: usize = 16 * 1024 * 1024;
/// Upper bound for the decoded bytes in a live terminal input message.
pub const MAX_TERMINAL_INPUT_BYTES: usize = 64 * 1024;

/// How a phone prompt is typed: bracketed paste for multi-line text (so newlines
/// don't submit early), then Enter. Codex gets every prompt as a paste: it takes a
/// fast run of typed keys for a paste of its own, and an Enter in one for a new
/// line, so a typed prompt stayed in its box unsent (and the next one joined it).
pub fn prompt_keystrokes(text: &str, codex: bool) -> (Vec<u8>, Vec<u8>) {
    let body = if codex || text.contains('\n') {
        format!("\x1b[200~{text}\x1b[201~").into_bytes()
    } else {
        text.as_bytes().to_vec()
    };
    (body, b"\r".to_vec())
}

/// The terminal actions a wrapper understands, sent with every `AttachTerminal`.
/// 1: stop a turn (`Response::Interrupt`) and show the screen (`Response::WatchScreen`).
/// 2: restart with another model or effort (`Response::Restart`).
/// 3: title its terminal tab (`Response::SetTitle`).
/// 4: press keys the phone sends (`Response::PressKeys`).
/// 5: a live terminal for the app (`Request::TerminalFrame`, `Response::TerminalInput`, `Response::TerminalResize`).
/// 6: menu answers bound to a screen identity, with a delivery outcome.
/// 7: recheck the current screen without opening a live terminal view.
pub const WRAPPER_LEVEL: u32 = WRAPPER_LEVEL_MENU_RECHECK;
pub const WRAPPER_LEVEL_MENU_RECHECK: u32 = 7;
pub const WRAPPER_LEVEL_MENU_OUTCOME: u32 = 6;
pub const WRAPPER_LEVEL_LIVE_TERMINAL: u32 = 5;
/// Below this a wrapper lacks Stop or Terminal: the phone says to restart it.
pub const WRAPPER_LEVEL_FULL: u32 = 2;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum Request {
    Workload {
        action: crate::workload::WorkloadAction,
    },
    /// `styr recover`: the latest recovery report (after an unclean stop).
    Recovery,
    /// `styr machine`: how strained this Mac is, and why.
    Machine,
    /// `styr turn`: a place in the workload queue for one command run outside the daemon.
    Turn {
        action: crate::workload::TurnAction,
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
    /// The personal always-allow rules (`Response::AllowRules`).
    AllowRules,
    /// Remove an always-allow rule by its id.
    DeleteAllowRule {
        id: i64,
    },
    SetAllowRuleWorktrees {
        id: i64,
        on: bool,
    },
    SetLearnApprovals {
        on: bool,
    },
    /// The saved question answers (`Response::SavedAnswers`).
    SavedAnswers,
    /// Forget a saved question answer by its id.
    ForgetSavedAnswer {
        id: i64,
    },
    RulesFor {
        cwd: PathBuf,
    },
    SetRule {
        scope: String,
        text: String,
    },
    SetAutoFresh {
        session: SessionId,
        enabled: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        state_folder: Option<std::path::PathBuf>,
    },
    /// Owner only: whether sessions without their own setting hand off when context gets full.
    SetAutoFreshDefault {
        enabled: bool,
    },
    FreshSession {
        session: SessionId,
    },
    ConfirmFresh {
        session: SessionId,
        replacement: SessionId,
    },
    LongSessionConfig {
        #[serde(default)]
        set: Option<(String, String)>,
    },
    /// This Mac's quiet hours: read them, or set `22:00-08:00` / `off` (owner only).
    QuietHours {
        #[serde(default)]
        set: Option<String>,
    },
    HandoffNote {
        session: SessionId,
    },
    ListHandoffs {
        cwd: std::path::PathBuf,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        area: Option<String>,
    },
    Review {
        cwd: PathBuf,
        target: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        launch_id: Option<String>,
    },
    ReviewConfig {
        #[serde(default)]
        large_lines: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        on_apply: Option<bool>,
    },
    ContextPack {
        cwd: std::path::PathBuf,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        area: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        launch_id: Option<String>,
    },
    /// The notes (and proposals) that apply in `cwd` (`Response::Notes`).
    NotesFor {
        cwd: PathBuf,
    },
    /// Add a note: in `scope` (a folder stands for its repo), or everywhere when empty.
    AddNote {
        scope: String,
        text: String,
        #[serde(default)]
        pinned: bool,
    },
    /// Delete a note, or dismiss a proposal.
    RemoveNote {
        id: i64,
    },
    /// An agent suggests a note for its repo; the user approves it on the phone.
    /// The session as for `ShowFile`: this terminal's, or `session`.
    ProposeNote {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        launch_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        session: Option<String>,
        text: String,
    },
    IdeasFor {
        cwd: PathBuf,
    },
    SaveIdea {
        idea: crate::phone::Idea,
    },
    CompleteIdea {
        cwd: PathBuf,
        idea: String,
    },
    ListTasks,
    /// `styr work`: the caller's own session's work items (the owner may name any
    /// session, or list all of them).
    Work {
        action: crate::work::WorkAction,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        session: Option<SessionId>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        launch_id: Option<String>,
    },
    SetPipelinePaused {
        paused: bool,
    },
    AddTask {
        folder: String,
        text: String,
        launch_id: Option<String>,
    },
    FinishTask {
        id: String,
        failed: bool,
        result: Option<String>,
        launch_id: Option<String>,
    },
    SetWorker {
        session: Option<SessionId>,
        launch_id: Option<String>,
        on: bool,
    },
    Hello,
    /// Owner only: exit so that launchd starts styrd again (`styr service restart`
    /// from a shell that can't reach launchd). Refused if launchd wouldn't.
    RestartDaemon,
    ListSessions {
        #[serde(default)]
        include_unshared: bool,
    },
    ListCheckoutSessions {
        #[serde(default)]
        include_unshared: bool,
    },
    ListRepos {
        since_ms: TimestampMs,
    },
    StartLead {
        agent: AgentKind,
        cwd: PathBuf,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        name: Option<String>,
        /// Legacy field. The daemon constructs the Lead playbook.
        prompt: String,
        cmux_workspace: Option<String>,
        force: bool,
        /// Replace the live Lead: it writes a handoff note and is stopped after its
        /// turn; the new Lead is told where the note is. Without it a live Lead is returned.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        replace: bool,
        /// With `replace`: the Lead the owner saw and agreed to replace. A different
        /// live Lead (another device replaced it meanwhile) refuses instead.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        replaces: Option<SessionId>,
    },
    /// Append already-normalized events (protocol adapters, tests, the fake agent).
    Ingest {
        session: SessionUpdate,
        source: EventSource,
        events: Vec<EventKind>,
    },
    SetSharing {
        native: NativeSessionRef,
        shared: bool,
    },
    Events {
        session: SessionId,
        #[serde(default)]
        since_seq: u64,
        #[serde(default = "default_limit")]
        limit: u32,
    },
    /// One hook invocation forwarded by `styr hook`. Answered with `HookReply`,
    /// possibly after a long wait (permission from the phone).
    Hook {
        hook: crate::adapter::RawHook,
    },
    /// Start pairing a phone: a one-time code plus the URLs the phone can reach.
    CreatePairing,
    ListDevices,
    /// Which paired devices may see this Mac's screen (`styr config
    /// screen-glance`): `device` (the end of its id) sets that one, owner only.
    ScreenGlanceAccess {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        device: Option<String>,
        #[serde(default)]
        on: bool,
    },
    RevokeDevice {
        id: String,
    },
    /// Reload `apns.json` + key after `styr push setup`.
    PushReload,
    PushStatus,
    /// Send a test notification to every phone with a push token.
    PushTest,
    /// Held open by `styr <agent>`'s terminal wrapper: answered with `TypePrompt`
    /// when a phone prompt should be typed into that terminal.
    AttachTerminal {
        launch_id: String,
        /// The wrapper's agent and folder. Codex may run hooks in a shared background
        /// server whose environment names another terminal; the daemon then matches
        /// the hook to the live wrapper in its folder.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        agent: Option<AgentKind>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cwd: Option<std::path::PathBuf>,
        /// What the wrapper understands ([`WRAPPER_LEVEL`]); 0 for wrappers from
        /// before it was sent. A wrapper started before an update keeps running the
        /// old code, so the daemon must not hand it actions it would ignore.
        #[serde(default)]
        level: u32,
    },
    /// From a terminal wrapper: the agent's own permission menu appeared (`Some`)
    /// or went away (`None`).
    TerminalPrompt {
        launch_id: String,
        prompt: Option<TerminalPrompt>,
        /// Identifies this appearance of a menu, independently of its text.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        menu_id: Option<RequestId>,
        /// A picker is visible but its layout is too ambiguous for a card.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        blocked_without_card: bool,
    },
    /// What happened to one `AnswerTerminalMenu` action.
    TerminalMenuOutcome {
        launch_id: String,
        attempt: RequestId,
        outcome: TerminalMenuOutcome,
    },
    /// From a terminal wrapper: its screen, while a phone watches it.
    TerminalScreen {
        launch_id: String,
        text: String,
        cols: u16,
    },
    /// A base64-encoded ANSI snapshot or diff, while a phone watches.
    TerminalFrame {
        launch_id: String,
        data: String,
        full: bool,
        cols: u16,
        rows: u16,
    },
    /// From a terminal wrapper: the reply its agent is writing, read off the screen.
    TerminalPreview {
        launch_id: String,
        text: Option<String>,
        /// Its status line (absent from older wrappers).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        status: Option<crate::phone::WorkStatus>,
    },
    /// From a terminal wrapper: the permission mode its agent shows changed.
    TerminalMode {
        launch_id: String,
        mode: Option<String>,
    },
    /// Last sample of the running daemon’s own resources.
    Health,
    /// Everything `styr doctor` / `styr setup` need to know about the daemon.
    Diagnostics,
    /// Record that an agent version passed `styr doctor --live`.
    MarkVerified {
        agent: AgentKind,
        version: String,
    },
    /// The result of a live check of one agent (`styr doctor --live --agent <a>`);
    /// a passing one marks the version verified.
    AgentChecked {
        agent: AgentKind,
        check: AgentCheck,
    },
    /// Versions, checks and recent updates of every agent (`styr agents`).
    Agents,
    /// Each agent's budget: usage windows and limit messages (`styr usage`).
    Budget,
    UsageHistory,
    UsageSessions {
        days: u32,
    },
    UsageQueue,
    DecideStart {
        id: String,
        choice: crate::usage::StartChoice,
    },
    UsageConfig {
        set: Option<(String, u32)>,
    },
    /// Replace the keep-free rule (floors and expiry) in one write; none removes it.
    UsageKeep {
        rule: Option<crate::budget::FreeRule>,
    },
    GoalBudgetConfig {
        edit: Option<GoalBudgetEdit>,
    },
    AdoptGoal {
        launch_id: String,
        size: crate::size::TaskSize,
        limit_cents: Option<i64>,
    },
    /// Ask the owner for the goal's permit (`styr goal permit`), or end it.
    GoalPermit {
        launch_id: String,
        #[serde(default)]
        checks: Vec<String>,
        #[serde(default)]
        end: bool,
    },
    /// `styr answer`: the caller's Lead answers a question its helper asked, or
    /// (`owner`) passes it on to the owner.
    LeadAnswer {
        session: SessionId,
        /// The offer's id, as the question named it: an answer meant for an
        /// earlier question never lands on a newer one.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        offer: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        answer: Option<String>,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        owner: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        launch_id: Option<String>,
    },
    /// `styr lead wait`: the caller's own Lead session (the owner may name one).
    LeadWait {
        action: crate::lead_wait::LeadWaitAction,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        session: Option<SessionId>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        launch_id: Option<String>,
    },
    /// The Lead's end-of-goal report (`styr goal report`), answered with `Ok`.
    GoalReport {
        launch_id: String,
        report: crate::goal_report::GoalReportDraft,
    },
    /// Continue a session's work with another agent in its folder (`styr handoff`);
    /// `to: None` picks the agent with the most room.
    Handoff {
        session: SessionId,
        #[serde(default)]
        to: Option<AgentKind>,
    },
    /// The installed, verified agent with the most room (`styr new auto`).
    PickAgent,
    PickAgentWithProbe,
    /// Turn the automatic check of new agent versions on, off or loud.
    SetAgentWatch {
        mode: AgentWatchMode,
    },
    /// Read or set automatic sharing for agents started directly by a shared session.
    AutoHelpers {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        enabled: Option<bool>,
    },
    /// The morning brief since `since_ms` (default: since a phone last opened it,
    /// or 16 hours) (`styr brief`).
    MorningBrief {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        since_ms: Option<i64>,
        /// Ask the daemon for private mail when the socket peer is a local human.
        #[serde(default)]
        include_mail: bool,
    },
    Mail {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        launch_id: Option<String>,
        request: crate::mail::MailRequest,
    },
    /// The time of the daily morning-brief push: `Some("08:00")` or `Some("off")`
    /// sets it, `None` only reads it (answered with `BriefTime`).
    BriefTime {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        time: Option<String>,
    },
    /// The owner's own name for decks with reviewers (`styr config my-name`):
    /// `Some(name)` or `Some("off")` sets it, `None` only reads it.
    MyName {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        name: Option<String>,
    },
    /// The public address deck links use (`styr config share-url`):
    /// `Some(url)` or `Some("off")` sets it, `None` only reads it.
    ShareUrl {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        url: Option<String>,
    },
    /// Delete sessions and their history.
    ForgetSessions {
        ids: Vec<SessionId>,
    },
    /// Name a session, as the phone's Rename does (empty: its own title again).
    RenameSession {
        session: SessionId,
        name: String,
    },
    /// Read or change the calling session's finished-turn notifications.
    NotifyReplies {
        #[serde(default)]
        session: Option<SessionId>,
        #[serde(default)]
        launch_id: Option<String>,
        #[serde(default)]
        on: Option<bool>,
    },
    /// Quit these sessions' agents, as the phone's End does.
    EndSessions {
        ids: Vec<SessionId>,
    },
    /// Queue a prompt for a shared session, as if sent from a phone (CLI, tests).
    SendPrompt {
        session: SessionId,
        text: String,
    },
    /// Queue a prompt from an agent in a Styrman terminal (`styr send`).
    SendPeerPrompt {
        session: SessionId,
        text: String,
        launch_id: String,
    },
    /// Shared sessions an agent can talk to (`styr peers`). `launch_id`: the asking
    /// terminal, left out of the list.
    Peers {
        #[serde(default)]
        launch_id: Option<String>,
    },
    /// Send a message to another shared session (`styr ask`); with `wait_secs`, wait
    /// that long for its reply.
    Ask {
        #[serde(default)]
        launch_id: Option<String>,
        to: String,
        text: String,
        #[serde(default)]
        wait_secs: Option<u64>,
        /// The cmux workspace `styr ask` ran in: a helper it has to start opens
        /// as a tab there, beside the agent that asked.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cmux_workspace: Option<String>,
        /// Used when the agent has to be started for this (see `StartSession`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        size: Option<crate::size::SizeAsk>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        model: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        effort: Option<String>,
    },
    /// Answer an open permission or question as the phone would (`styr doctor
    /// --live`, tests). The local socket is the user's own, like the terminal.
    AnswerPermission {
        session: SessionId,
        request: crate::ids::RequestId,
        option: String,
    },
    /// Press keys in a session's terminal as the phone would (tests).
    PressKeys {
        session: SessionId,
        keys: Vec<String>,
    },
    /// Show a file on the phone, in the session `launch_id` (or `session`) belongs
    /// to (`styr show`).
    ShowFile {
        #[serde(default)]
        launch_id: Option<String>,
        #[serde(default)]
        session: Option<String>,
        path: std::path::PathBuf,
        #[serde(default)]
        caption: Option<String>,
        /// The command that made the file (`styr show --command`), kept with the result.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        command: Option<String>,
        /// The files it was made from (`styr show --input`).
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        inputs: Vec<std::path::PathBuf>,
    },
    /// The checks run after turns in the repository holding `folder` (`styr
    /// checks`): show them, run them now, or turn them on/off there. A run from
    /// a `styr` terminal (`launch_id`) shows in that session's conversation.
    Checks {
        folder: std::path::PathBuf,
        action: crate::checks::ChecksAction,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        launch_id: Option<String>,
    },
    /// A check run the session's agent did itself (`styr check`, `styr turn --
    /// scripts/check`) finished: show it in the session and tell the owner.
    CheckVerdict {
        folder: std::path::PathBuf,
        passed: bool,
        /// [`crate::checks::Verdict::text`].
        summary: String,
        started_ms: i64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tests_passed: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tests_failed: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        launch_id: Option<String>,
    },
    /// Rehearse a batch (`styr rehearse`): merge `items` in order onto a
    /// temporary checkout of `base` (default: the checkout's branch) in the
    /// repository holding `folder`, run the base's checks there once, and reply
    /// with the result. A run from a `styr` terminal shows in its conversation.
    Rehearse {
        folder: std::path::PathBuf,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        base: Option<String>,
        items: Vec<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        launch_id: Option<String>,
    },
    /// A past rehearsal, its verdict worked out again (`styr rehearse --status`).
    RehearsalStatus {
        run: String,
        /// An agent's own launch: it may read only its own session's rehearsals.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        launch_id: Option<String>,
    },
    /// Results (files agents showed, with what made them), newest first, in a
    /// folder (or below it) and/or from a session (`styr results`).
    ListResults {
        #[serde(default)]
        folder: Option<String>,
        #[serde(default)]
        session: Option<String>,
    },
    /// One result with all its versions (`styr results show`).
    GetResult {
        id: String,
    },
    /// Approve a version of a result (the latest if none) as `by` (`styr results approve`).
    ApproveResult {
        id: String,
        #[serde(default)]
        version: Option<u32>,
        by: String,
    },
    /// The night shift goal list. `launch_id` identifies a Lead reporting back.
    NightShift {
        shift: crate::nightshift::ShiftRequest,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        launch_id: Option<String>,
    },
    /// Night runs (`styr night …`), see docs/night-runs.md.
    Night {
        night: crate::night::NightRequest,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        folder: Option<PathBuf>,
    },
    /// Recurring jobs (`styr jobs …`), see docs/jobs.md.
    Forms { forms: crate::forms::FormsRequest },
    Jobs {
        jobs: crate::jobs::JobsRequest,
    },
    /// Post a folder-backed human task (`styr task`).
    HumanTaskCreate {
        folder: std::path::PathBuf,
        options: crate::task::TaskOptions,
        labels: crate::deck::DeckLabels,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        launch_id: Option<String>,
    },
    HumanTaskCancel {
        id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        launch_id: Option<String>,
    },
    /// Return an agent's open task to it for revision, with a reason (owner only).
    HumanTaskReturn {
        id: String,
        reason: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        launch_id: Option<String>,
    },
    HumanTaskRouting {
        enabled: Option<bool>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        launch_id: Option<String>,
    },
    HumanTaskStatus {
        id: String,
    },
    /// `styr task wait` in the posting session showed why the task was returned,
    /// so the session needs no prompt about it. Older CLIs never send this.
    HumanTaskReturnRead {
        id: String,
    },
    HumanTaskQueue {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        closed: Option<usize>,
    },
    HumanTaskClaim {
        id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        launch_id: Option<String>,
    },
    HumanTaskUnclaim {
        id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        launch_id: Option<String>,
    },
    HumanTaskHandoff {
        id: String,
        to: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        note: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        launch_id: Option<String>,
    },
    TaskTokenCreate {
        name: String,
        launch_id: Option<String>,
    },
    TaskTokenList {
        launch_id: Option<String>,
    },
    TaskTokenRevoke {
        name: String,
        launch_id: Option<String>,
    },
    /// Open a card deck from a folder with `items.json` (`styr deck`).
    DeckCreate {
        folder: std::path::PathBuf,
        labels: crate::deck::DeckLabels,
    },
    DeckStatus {
        id: String,
    },
    DeckList,
    DeckCancel {
        id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        launch_id: Option<String>,
    },
    DeckShare {
        id: String,
        expires_ms: i64,
    },
    DeckUnshare {
        id: String,
    },
    DeckShares,
    /// A team page link (`styr deck board`): every deck whose source is one of
    /// `groups`' sources, grouped under their labels. Answered with `DeckShared`
    /// (its `deck_id` is `"board"`).
    DeckBoardShare {
        title: String,
        groups: Vec<BoardGroup>,
        expires_ms: i64,
        /// `"haga"`: HagaViewer's look. `None`: the usual one.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        theme: Option<String>,
    },
    /// The size → model table (`styr config sizes`); with `set`, change one cell
    /// first; with `reset`, put an agent (or, with `reset_all`, every agent) back
    /// to the defaults. Answered with `Sizes`.
    Sizes {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        set: Option<SizeEdit>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reset: Option<AgentKind>,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        reset_all: bool,
    },
    /// How sized runs went, per repo and size (`styr config sizes --stats`).
    SizeStats,
    Routing {
        #[serde(default)]
        set: Option<(crate::routing::WorkKind, AgentKind, String, String)>,
        #[serde(default)]
        reset: bool,
        #[serde(default)]
        bias: Option<crate::routing::SizeBias>,
    },
    /// Register with a push relay (`styr push relay <url>`).
    PushRelay {
        url: String,
    },
    Branch {
        session: SessionId,
        action: crate::branches::BranchAction,
    },
    StartWorktreeSession {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        ladder_minutes: Option<u32>,
        agent: AgentKind,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        auto_agent: bool,
        cwd: std::path::PathBuf,
        prompt: Option<String>,
        base: Option<String>,
        cmux_workspace: Option<String>,
        launch_id: Option<String>,
        /// The task's size (`--size`): picks the model and effort from the size
        /// table; `model`/`effort` given by name win over it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        size: Option<crate::size::SizeAsk>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        model: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        effort: Option<String>,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        wait_ok: bool,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        terminal: bool,
        /// `--allow-api-billing`: start Claude even if it is signed in to an API
        /// account.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        allow_api_billing: bool,
    },
    /// Start `agent` in `cwd` in a new cmux tab, shared with the phone (`styr new`).
    StartSession {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        area: Option<String>,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        read_only: bool,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        pack: bool,
        agent: AgentKind,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        auto_agent: bool,
        cwd: std::path::PathBuf,
        #[serde(default)]
        prompt: Option<String>,
        /// The cmux workspace `styr new` ran in (an agent starting another): the new
        /// agent opens as a tab there instead of in a workspace of its own.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cmux_workspace: Option<String>,
        /// The terminal `styr new` ran in (`STYR_LAUNCH_ID`): an agent starting a
        /// helper, which phones then show under that agent's session.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        launch_id: Option<String>,
        /// The task's size (`--size`): picks the model and effort from the size
        /// table; `model`/`effort` given by name win over it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        size: Option<crate::size::SizeAsk>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        model: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        effort: Option<String>,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        wait_ok: bool,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        terminal: bool,
        /// `--allow-api-billing`: start Claude even if it is signed in to an API
        /// account.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        allow_api_billing: bool,
    },
    /// `/styr` caught by a `styr <agent>` terminal wrapper (Codex rejects unknown
    /// slash commands before any hook sees them).
    ShareLaunch {
        launch_id: String,
        shared: bool,
        /// With these, a terminal whose agent has no session yet (Codex creates it
        /// with the first prompt) gets a placeholder on the phone right away.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        agent: Option<AgentKind>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cwd: Option<std::path::PathBuf>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        agent_pid: Option<u32>,
    },
    Audit {
        since_ms: i64,
        limit: usize,
        person: Option<String>,
    },
    /// Start pairing a phone and link it to `person` (id or name) when redeemed.
    CreatePairingFor {
        person: String,
    },
    /// `styr pair --app <app> --dir <dir>`: a one-time code for another app
    /// (docs/apps.md), owner only. Without `challenge` the code needs no verifier.
    CreateAppPairing {
        app: String,
        dir: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        challenge: Option<String>,
    },
    ListPeople,
    AddPerson {
        name: String,
        role: String,
    },
    SetPersonRole {
        person: String,
        role: String,
    },
    RemovePerson {
        person: String,
    },
    LinkDevice {
        device: String,
        person: String,
    },
    GetTeamMode,
    SetTeamMode {
        mode: String,
    },
    /// May team approvers open terminals of their own? `None` only asks.
    /// Answered with `TeamShell`. (Owners always may; others never.)
    TeamShell {
        allow: Option<bool>,
    },
    ListWorkspaces,
    AddWorkspace {
        path: std::path::PathBuf,
        name: Option<String>,
    },
    RemoveWorkspace {
        workspace: String,
    },
    SetWorkspacePerson {
        workspace: String,
        person: String,
        approver: bool,
        remove: bool,
    },
    SetWorkspaceAllow {
        workspace: String,
        prefix: String,
        remove: bool,
    },
    ListWorkspaceRules {
        workspace: String,
    },
    AddWorkspaceRule {
        workspace: String,
        tool_kind: String,
        #[serde(default)]
        prefix: Option<String>,
        level: crate::team::ApprovalLevel,
        #[serde(default)]
        allow_shell_chaining: bool,
    },
    RemoveWorkspaceRule {
        workspace: String,
        rule_id: String,
    },
    AddPersonWithEmail {
        name: String,
        role: String,
        email: String,
    },
    GetSignInConfig,
    SetSignInProvider {
        provider: String,
        client_id: Option<String>,
        allow_personal: Option<bool>,
        trusted_tenants: Vec<String>,
    },
    SetPersonIdentity {
        person: String,
        provider: String,
        subject: String,
    },
    ExportCheckpoint {
        session: SessionId,
    },
    ImportCheckpoint {
        request: crate::resume::ImportResume,
    },
}

fn default_limit() -> u32 {
    500
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "result", rename_all = "snake_case")]
pub enum Response {
    Workload {
        workload: crate::workload::Workload,
    },
    Recovery {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        report: Option<crate::recovery::RecoveryReport>,
    },
    /// `None` when the machine watchdog is off.
    Machine {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        machine: Option<Box<crate::machine::MachineHealth>>,
    },
    Turn {
        turn: crate::workload::TurnStatus,
    },
    NotifyReplies {
        on: bool,
    },
    TaskTokenCreated {
        token: String,
        signing_key: String,
    },
    TaskTokens {
        names: Vec<String>,
    },
    Projects {
        projects: Vec<crate::project::Project>,
    },
    Branch {
        review: crate::branches::BranchResult,
    },
    Checks {
        report: crate::checks::ChecksReport,
    },
    Rehearsal {
        run: crate::checks::ChecksRun,
    },
    HumanTaskRouting {
        enabled: bool,
    },
    HumanTask {
        task: crate::task::TaskSummary,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        answers_path: Option<PathBuf>,
    },
    HumanTaskQueue {
        tasks: Vec<crate::task::TaskSummary>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        next_closed_before: Option<String>,
    },
    HumanTaskClaim {
        claim: crate::team::InboxClaim,
    },
    HumanTaskUnclaimed {
        cleared: bool,
    },
    Deck {
        deck: crate::deck::DeckSummary,
    },
    Decks {
        decks: Vec<crate::deck::DeckSummary>,
    },
    DeckShared {
        share: DeckShare,
        port: u16,
        /// The full link, on the sharing device when it's set up.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        url: Option<String>,
    },
    DeckShares {
        shares: Vec<DeckShare>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        port: Option<u16>,
    },
    Rules {
        text: Option<String>,
    },
    FreshQueued,
    FreshStarted {
        replacement: SessionId,
    },
    LongSessionConfig {
        text: String,
    },
    QuietHours {
        text: String,
    },
    ContextText {
        text: String,
    },
    Notes {
        notes: Vec<crate::phone::Note>,
    },
    AllowRules {
        rules: Vec<crate::phone::AllowRule>,
        enabled: bool,
    },
    SavedAnswers {
        answers: Vec<crate::phone::SavedAnswer>,
    },
    ResultList {
        results: Vec<crate::results::ResultSummary>,
    },
    ResultDetail {
        detail: crate::results::ResultDetail,
    },
    NightShift {
        shift: crate::nightshift::ShiftStatus,
    },
    Night {
        night: crate::night::NightResponse,
    },
    Forms { forms: crate::forms::FormsResponse },
    Jobs {
        jobs: crate::jobs::JobsResponse,
    },
    Ideas {
        ideas: Vec<crate::phone::Idea>,
    },
    Tasks {
        tasks: Vec<crate::phone::Task>,
        paused: bool,
    },
    TaskAdded {
        id: String,
    },
    WorkItems {
        items: Vec<crate::work::WorkItem>,
    },
    Hello {
        protocol: u32,
        daemon_version: String,
        pid: u32,
    },
    /// This process stops now; the restarted one answers with another pid.
    DaemonRestarting {
        pid: u32,
    },
    Sessions {
        sessions: Vec<SessionSummary>,
    },
    CheckoutSessions {
        checkouts: Vec<CheckoutGroup>,
    },
    Repos {
        repos: Vec<RepoDigest>,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        truncated: bool,
    },
    LeadAlreadyLive {
        session: SessionId,
    },
    Ingested {
        session: SessionId,
        seqs: Vec<u64>,
    },
    Events {
        events: Vec<Event>,
    },
    /// What `styr hook` prints on stdout (`None`: print nothing, exit 0).
    HookReply {
        stdout: Option<serde_json::Value>,
        /// Non-zero only on the adapter's explicit request (e.g. 2 to wake Claude
        /// from an `asyncRewake` hook); absent means exit 0.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        exit: Option<HookExit>,
    },
    Pairing {
        code: String,
        expires_ms: TimestampMs,
        /// Phone-API WebSocket URLs, Tailscale first.
        urls: Vec<String>,
        host: String,
    },
    Devices {
        devices: Vec<DeviceInfo>,
    },
    /// An app pairing code (`Request::CreateAppPairing`).
    AppPairing {
        app: String,
        code: String,
        expires_ms: TimestampMs,
        /// The app-API base URL (MagicDNS first).
        mac_url: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pin: Option<String>,
        dir: String,
        dir_display: String,
        host: String,
    },
    ScreenGlanceAccess {
        devices: Vec<ScreenGlanceDevice>,
    },
    PushStatus {
        configured: bool,
        details: bool,
        /// Names of paired phones that registered for notifications.
        devices_with_token: Vec<String>,
        /// Notifications go through this relay (no own APNs key).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        relay: Option<String>,
    },
    PushResults {
        /// (device id, outcome)
        results: Vec<(String, String)>,
    },
    Health {
        health: DaemonHealth,
    },
    Diagnostics {
        daemon_version: String,
        pid: u32,
        api_urls: Vec<String>,
        /// The local-network fallback (`wss://`), when Tailscale is down.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        lan_urls: Vec<String>,
        push_configured: bool,
        devices: Vec<DeviceInfo>,
        agents: Vec<AgentVersionInfo>,
        warnings: Vec<String>,
    },
    MorningBrief {
        brief: crate::morning::MorningBrief,
    },
    Mail {
        reply: crate::mail::MailReply,
    },
    /// The daily morning-brief push time (`"08:00"`), or `None`: off.
    BriefTime {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        time: Option<String>,
    },
    /// The owner's name for decks with reviewers, or `None`: not set.
    MyName {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        name: Option<String>,
    },
    /// The public address deck links use, or `None`: the sharing device's.
    ShareUrl {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        url: Option<String>,
    },
    Budget {
        budget: crate::budget::Budget,
    },
    UsageHistory {
        averages: Vec<crate::usage::UsageAverage>,
    },
    UsageSessions {
        sessions: Vec<crate::usage::SessionUsage>,
    },
    UsageQueue {
        starts: Vec<crate::usage::QueuedStart>,
    },
    QueuedStart {
        start: crate::usage::QueuedStart,
    },
    ReviewConfig {
        large_lines: u64,
        #[serde(default)]
        on_apply: bool,
    },
    UsageConfig {
        settings: crate::budget::UsageSettings,
    },
    GoalBudgetConfig {
        defaults: GoalBudgetDefaults,
    },
    GoalAdopted {
        revision: u32,
        budget: crate::phone::GoalBudget,
    },
    GoalPermit {
        permit: Option<crate::phone::GoalPermit>,
    },
    LeadWait {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        wait: Option<crate::lead_wait::LeadWait>,
    },
    /// What happened to a `LeadAnswer`, in a line for the Lead.
    LeadAnswered {
        message: String,
    },
    HandedOff {
        session: SessionId,
        agent: AgentKind,
        why: String,
    },
    Picked {
        agent: AgentKind,
        why: String,
    },
    Sizes {
        table: crate::size::SizeTable,
    },
    Routing {
        routing: crate::routing::RoutingTable,
        sizes: crate::size::SizeTable,
    },
    SizeStats {
        stats: Vec<crate::size::SizeStat>,
    },
    Agents {
        agents: Vec<AgentVersionInfo>,
        updates: Vec<AgentUpdate>,
        watch: AgentWatchMode,
        /// The agent being checked right now, if any.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        checking: Option<AgentKind>,
    },
    AutoHelpers {
        enabled: bool,
    },
    TypePrompt {
        text: String,
    },
    /// Answer the menu on screen: move to option `index` (0-based) and press Enter.
    SelectOption {
        index: usize,
    },
    /// Version 6 wrappers check the current screen before applying the answer.
    AnswerTerminalMenu {
        menu_id: RequestId,
        attempt: RequestId,
        answer: TerminalMenuAnswer,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        expires_at_ms: Option<TimestampMs>,
    },
    /// Switch the agent's permission mode (see `Command::SetMode`).
    SetMode {
        mode: String,
    },
    /// Quit the agent; close the tab if the phone opened it (see `Command::EndSession`).
    EndSession,
    /// Title the terminal's tab (see `Command::Rename`); empty: let the agent title it.
    SetTitle {
        title: String,
    },
    /// Stop the agent's current turn (Esc in its terminal; see `Command::Interrupt`).
    Interrupt,
    /// Press these keys in the agent's terminal (see `Command::PressKeys`).
    PressKeys {
        keys: Vec<String>,
    },
    /// Send the screen for the next 20 s (a phone is watching).
    WatchScreen,
    CheckTerminalMenu,
    /// Base64-encoded raw bytes to write to the PTY.
    TerminalInput {
        data: String,
    },
    /// Resize the PTY for the phone, or restore its local size with (0, 0).
    TerminalResize {
        cols: u16,
        rows: u16,
    },
    /// Quit the agent and start it again in the same terminal, resuming conversation
    /// `resume` with this model and effort (see `Command::SetModel`). `mode`: Claude's
    /// permission mode to keep.
    Restart {
        resume: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        model: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        effort: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        mode: Option<String>,
    },
    PromptAccepted {
        /// False: queued until the agent next stops.
        delivered: bool,
    },
    Ok,
    SessionStarting {
        session: SessionId,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        substitution: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        agent: Option<AgentKind>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        routing_reason: Option<String>,
    },
    Peers {
        /// The asking terminal's own session, if any.
        me: Option<SessionId>,
        sessions: Vec<SessionSummary>,
    },
    AskReply {
        reply: Option<String>,
        timed_out: bool,
    },
    /// How many sessions changed; 0 means it applies to the terminal's first session.
    LaunchShared {
        sessions: usize,
    },
    Error {
        message: String,
    },
    Audit {
        entries: Vec<crate::audit::AuditEntry>,
    },
    People {
        people: Vec<PersonInfo>,
    },
    PersonAdded {
        person: PersonInfo,
    },
    TeamMode {
        mode: String,
    },
    TeamShell {
        allow: bool,
    },
    Workspaces {
        workspaces: Vec<WorkspaceInfo>,
    },
    WorkspaceRules {
        rules: Vec<crate::team::WorkspaceApprovalRule>,
    },
    PairingSignIn {
        code: String,
        expires_ms: i64,
        urls: Vec<String>,
        host: String,
    },
    SignInConfig {
        config: crate::team::SignInConfig,
    },
    Checkpoint {
        checkpoint: crate::resume::Checkpoint,
    },
    Resumed {
        resumed: crate::resume::Resumed,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceInfo {
    pub id: String,
    pub name: String,
    pub path: std::path::PathBuf,
    pub created_ms: i64,
    pub people: Vec<WorkspacePersonInfo>,
    pub allow: Vec<String>,
    #[serde(default)]
    pub rules: Vec<crate::team::WorkspaceApprovalRule>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspacePersonInfo {
    pub id: String,
    pub name: String,
    pub role: String,
    pub approver: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PersonInfo {
    pub id: String,
    pub name: String,
    pub role: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub email: Option<String>,
    #[serde(default)]
    pub devices: Vec<String>,
}

/// Initial budget for goals adopted in Lead goal mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct GoalBudgetDefaults {
    pub small_cents: i64,
    pub medium_cents: i64,
    pub large_cents: i64,
    pub reserve_percent: u8,
}

impl Default for GoalBudgetDefaults {
    fn default() -> Self {
        Self {
            small_cents: 200,
            medium_cents: 800,
            large_cents: 2000,
            reserve_percent: 25,
        }
    }
}

impl GoalBudgetDefaults {
    pub fn limit(self, size: crate::size::TaskSize) -> i64 {
        match size {
            crate::size::TaskSize::Small => self.small_cents,
            crate::size::TaskSize::Medium => self.medium_cents,
            crate::size::TaskSize::Large => self.large_cents,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GoalBudgetEdit {
    Limit {
        size: crate::size::TaskSize,
        cents: i64,
    },
    Reserve(u8),
    Reset,
}

/// One cell of the size table to change (`styr config size <agent> <size> <model> [effort]`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SizeEdit {
    pub agent: AgentKind,
    pub size: crate::size::TaskSize,
    /// "default": the agent's own.
    pub model: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
}

/// Metadata an adapter learned about a session; `None` fields leave stored values alone.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct SessionUpdate {
    pub native: Option<NativeSessionRef>,
    pub cwd: Option<PathBuf>,
    pub transcript_path: Option<PathBuf>,
    pub model: Option<String>,
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_pid: Option<u32>,
    /// The `styr <agent>` terminal wrapper the session runs in.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub launch_id: Option<String>,
}

impl SessionUpdate {
    pub fn for_native(native: NativeSessionRef) -> Self {
        Self {
            native: Some(native),
            ..Default::default()
        }
    }
}

/// A bounded Styrman-owned escalation, shared by both attempt sessions.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LadderHistory {
    pub stuck_minutes: u32,
    pub steps: Vec<LadderStep>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LadderStep {
    pub session: SessionId,
    pub agent: AgentKind,
    pub choice: crate::size::SizeChoice,
    pub reason: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree: Option<std::path::PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outcome: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finished_ms: Option<TimestampMs>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token_usage: Option<crate::usage::TokenUsage>,
}

impl LadderHistory {
    pub fn label(&self) -> Option<String> {
        let [first, second] = self.steps.as_slice() else {
            return None;
        };
        let describe = |step: &LadderStep| {
            crate::size::SizeEntry {
                model: step.choice.model.clone(),
                effort: step.choice.effort.clone(),
            }
            .describe()
        };
        Some(format!(
            "escalated from {} → {}: {}",
            describe(first),
            describe(second),
            second.reason
        ))
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionSummary {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
    pub id: SessionId,
    pub agent: AgentKind,
    pub native_id: String,
    pub cwd: Option<PathBuf>,
    pub title: Option<String>,
    pub model: Option<String>,
    pub shared: bool,
    #[serde(default)]
    pub worker: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub notify_replies: bool,
    pub status: SessionStatus,
    /// Other live sessions waiting, directly or indirectly, for this session.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub waiting_on: Vec<SessionId>,
    /// Advisory activity scoped to the phone receiving this summary.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checkout_activity: Option<CheckoutActivity>,
    /// A live session in another worktree is editing some of the same lines.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub edit_overlap: bool,
    pub created_ms: TimestampMs,
    pub updated_ms: TimestampMs,
    pub last_seq: u64,
    /// When the agent last answered or asked something; the phone lists by it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spoke_ms: Option<TimestampMs>,
    /// Runs inside `styr <agent>`'s terminal wrapper right now.
    #[serde(default)]
    pub in_terminal_wrapper: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub can_type_now: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub terminal_menu_open: bool,
    /// Prompts from the phone can reach it (wrapper, or Claude's hook route).
    #[serde(default)]
    pub accepts_prompts: bool,
    /// One line on what it's doing or last said ("Run `cargo test`", the reply's first line).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub activity: Option<String>,
    /// The agent's permission mode as its terminal shows it ("default", "acceptEdits",
    /// "plan", "auto", "bypassPermissions"); known only inside `styr <agent>`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<String>,
    /// The session that started this one to ask it something (`styr ask`): it's
    /// that session's helper.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub helper_of: Option<SessionId>,
    /// An agent in another folder that sent this session its latest prompt (`styr
    /// ask` by id): it answers that agent but stays where it is, not filed under it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub asked_by: Option<SessionId>,
    /// The name the user gave it (`Command::Rename`), shown in place of its title.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<SessionRole>,
    /// The reasoning effort chosen from the phone, if any (else the agent's default).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
    /// Its wrapper was started before Styrman was updated and lacks newer actions
    /// (stop, terminal): starting the session again brings them.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub outdated: bool,
    /// Its running terminal wrapper predates the current wrapper level.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub behind: bool,
    /// The agent's program was replaced or moved after this session's process
    /// started (an upgrade): its tool calls may fail until it restarts.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub agent_updated: bool,
    /// The agent said it hit its usage limit: until when, and what it said.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub out_of_budget: Option<crate::budget::BudgetOut>,
    /// The project's checks after its latest turn that changed the repository.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checks: Option<crate::checks::ChecksBrief>,
    /// The receiving phone owns this session and can suggest investigating its checks.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub viewer_owns_session: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub own_branch: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub own_branch_repo: Option<String>,
    /// The size it was started with, the model and effort that gave, and why.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size: Option<crate::size::SizeChoice>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub form_title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token_usage: Option<crate::usage::TokenUsage>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ladder: Option<LadderHistory>,
    /// Idle long-session warning, cache decision or pending replacement.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub long_session: Option<crate::usage::LongSession>,
    /// Explicit per-session opt-in, carried to a fresh replacement.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub auto_fresh: bool,
    /// An agent started this session: it always hands off, and the setting can't be turned off.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub auto_fresh_locked: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fresh_state_folder: Option<PathBuf>,
    /// The Lead answered this session's question; the owner can undo it until then.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lead_answer: Option<crate::lead_answer::LeadAnswerShown>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionRole {
    Lead,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepoDigest {
    pub root: Option<PathBuf>,
    pub git: bool,
    pub needs_you: bool,
    pub updated_ms: TimestampMs,
    pub sessions: Vec<RepoSession>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepoSession {
    pub id: SessionId,
    pub agent: AgentKind,
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<SessionRole>,
    pub status: SessionStatus,
    pub updated_ms: TimestampMs,
    pub cwd: Option<PathBuf>,
    pub worktree: Option<PathBuf>,
    pub branch: Option<String>,
    pub helper_of: Option<SessionId>,
    pub approvals: RepoApprovals,
    pub last_reply: Option<String>,
    pub checks: Option<crate::checks::ChecksBrief>,
}

#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepoApprovals {
    pub count: usize,
    pub newest_title: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckoutPeer {
    pub id: SessionId,
    pub agent: AgentKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckoutActivity {
    pub cwd: PathBuf,
    pub peers: Vec<CheckoutPeer>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CheckoutGroup {
    pub root: Option<PathBuf>,
    pub working: usize,
    pub sessions: Vec<SessionSummary>,
}

/// An exit code plus stderr text for `styr hook` to finish with.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HookExit {
    pub code: i32,
    pub stderr: String,
}

/// What `styr hook` should do: print `stdout` (if any), then exit as told (default 0).
#[derive(Debug, Clone, PartialEq, Default)]
pub struct HookOutput {
    pub stdout: Option<serde_json::Value>,
    pub exit: Option<HookExit>,
}

/// The keys a phone may press in an agent's terminal, to answer what Styrman can't
/// read for it: names → bytes. Nothing that types text or edits a line.
pub fn key_bytes(name: &str) -> Option<&'static [u8]> {
    Some(match name {
        "up" => b"\x1b[A",
        "down" => b"\x1b[B",
        "right" => b"\x1b[C",
        "left" => b"\x1b[D",
        "enter" => b"\r",
        "esc" => b"\x1b",
        "tab" => b"\t",
        "space" => b" ",
        "y" => b"y",
        "n" => b"n",
        // Codex's hook review: "t trust" for the hook on screen.
        "t" => b"t",
        "r" => b"r",
        "q" => b"q",
        "delete" => b"\x7f",
        "1" => b"1",
        "2" => b"2",
        "3" => b"3",
        "4" => b"4",
        "5" => b"5",
        "6" => b"6",
        "7" => b"7",
        "8" => b"8",
        "9" => b"9",
        _ => return None,
    })
}

/// The title of a "waiting in the terminal" report: something on the agent's screen
/// waits for an answer that Styrman can't read as a menu (no options).
pub const WAITING_IN_TERMINAL: &str = "Waiting for you in the terminal";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum TerminalMenuAnswer {
    Select { index: usize },
    Key { key: String },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TerminalMenuOutcome {
    Sent,
    StaleMenu,
    Failed,
}

/// A permission menu read off the agent's screen by a terminal wrapper.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct TerminalPrompt {
    /// The question, e.g. "Run this command?".
    pub title: String,
    /// What it's about, e.g. the command line.
    pub detail: String,
    /// Option labels in order, e.g. "Yes, run command", …, "No, cancel".
    pub options: Vec<String>,
    /// The highlighted option.
    pub selected: usize,
    /// When set, the key (a `key_bytes` name) that answers with each option, for a
    /// screen answered by keys rather than by picking from a list (Codex's
    /// one-hook review: `t` trusts, Esc goes back).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub keys: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AgentVersionInfo {
    pub agent: AgentKind,
    /// Most recently seen version.
    pub version: String,
    pub verified: bool,
    /// The most recent live check of this agent (any version).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_check: Option<AgentCheck>,
}

/// Numeric readings stay in their native units (bytes or counts).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DaemonHealth {
    pub sampled_ms: TimestampMs,
    pub level: HealthLevel,
    pub metrics: std::collections::BTreeMap<String, HealthMetric>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HealthLevel {
    Ok,
    Near,
    Over,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HealthMetric {
    pub level: HealthLevel,
    /// None when the probe failed. A missing WAL, by contrast, measures zero bytes.
    pub value: Option<u64>,
    pub limit: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    pub message: String,
}

/// One live check of an agent version (`styr doctor --live --agent <a>`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentCheck {
    pub version: String,
    pub at_ms: i64,
    pub ok: bool,
    /// What failed, in plain words ("approvals may need the terminal: its menu didn't read").
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub failures: Vec<String>,
    /// Started by styrd on its own after the version changed.
    #[serde(default)]
    pub automatic: bool,
}

/// An agent seen at a new version.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentUpdate {
    pub agent: AgentKind,
    pub from: String,
    pub to: String,
    pub at_ms: i64,
}

/// Whether styrd checks a new agent version on its own (`styr config agent-watch`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentWatchMode {
    /// Check new versions; push only when a check fails.
    #[default]
    On,
    /// Check new versions and push every result, passing ones too.
    All,
    /// Don't check on its own (the warning still shows).
    Off,
}

impl AgentWatchMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::On => "on",
            Self::All => "all",
            Self::Off => "off",
        }
    }
}

impl std::str::FromStr for AgentWatchMode {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "on" => Ok(Self::On),
            "all" => Ok(Self::All),
            "off" => Ok(Self::Off),
            other => Err(format!("'{other}': use on, all or off")),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DeviceInfo {
    pub id: String,
    pub name: String,
    pub created_ms: TimestampMs,
    pub last_seen_ms: Option<TimestampMs>,
    pub revoked: bool,
}

/// An active paired device and whether it may see this Mac's screen.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScreenGlanceDevice {
    pub id: String,
    pub name: String,
    pub allowed: bool,
}

#[derive(Debug, thiserror::Error)]
pub enum IpcError {
    #[error("daemon not running (socket {0})")]
    NotRunning(PathBuf),
    #[error("io: {0}")]
    ConnectDenied(std::io::Error),
    #[error("protocol: daemon closed the connection")]
    Closed,
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
    #[error("protocol: {0}")]
    Protocol(String),
    #[error("daemon: {0}")]
    Remote(String),
}

impl IpcError {
    pub fn is_not_running(&self) -> bool {
        matches!(self, Self::NotRunning(_))
    }
}

#[derive(Debug, Clone)]
pub struct Client {
    socket: PathBuf,
    timeout: Option<Duration>,
}

impl Client {
    pub fn new(socket: impl Into<PathBuf>) -> Self {
        Self {
            socket: socket.into(),
            timeout: Some(Duration::from_secs(5)),
        }
    }

    /// `None` waits forever (used by blocking hooks, which have their own agent-side timeout).
    pub fn with_timeout(mut self, timeout: Option<Duration>) -> Self {
        self.timeout = timeout;
        self
    }

    pub fn socket(&self) -> &Path {
        &self.socket
    }

    pub fn call(&self, req: &Request) -> Result<Response, IpcError> {
        let stream = UnixStream::connect(&self.socket).map_err(|e| match e.kind() {
            std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused => {
                IpcError::NotRunning(self.socket.clone())
            }
            std::io::ErrorKind::PermissionDenied => IpcError::ConnectDenied(e),
            _ => IpcError::Io(e),
        })?;
        stream.set_read_timeout(self.timeout)?;
        stream.set_write_timeout(self.timeout)?;
        let mut line = serde_json::to_vec(req).map_err(|e| IpcError::Protocol(e.to_string()))?;
        line.push(b'\n');
        (&stream).write_all(&line)?;
        let mut reader = BufReader::new(&stream).take(MAX_FRAME_BYTES as u64);
        let mut buf = String::new();
        if reader.read_line(&mut buf)? == 0 {
            return Err(IpcError::Closed);
        }
        match serde_json::from_str(&buf).map_err(|e| IpcError::Protocol(e.to_string()))? {
            Response::Error { message } => Err(IpcError::Remote(message)),
            r => Ok(r),
        }
    }
}

use std::io::Read as _;

/// Forward one hook to the daemon and return what the hook should print.
///
/// The caller treats every `Err` as "print nothing, exit 0": that is the fail-open
/// contract that keeps agents unaffected when styrd is down or misbehaves.
pub fn forward_hook(
    client: &Client,
    hook: crate::adapter::RawHook,
) -> Result<HookOutput, IpcError> {
    match client.call(&Request::Hook { hook })? {
        Response::HookReply { stdout, exit } => Ok(HookOutput { stdout, exit }),
        other => Err(IpcError::Protocol(format!("unexpected reply {other:?}"))),
    }
}
