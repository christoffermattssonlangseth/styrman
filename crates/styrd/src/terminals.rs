//! Agents running inside `styr <agent>`'s terminal wrapper.
//!
//! The wrapper holds an `AttachTerminal` request open and gets back one action:
//! - **type a prompt** from the phone into the agent's prompt box (it then looks
//!   exactly like typed input; the agent's `UserPromptSubmit`/`PreInvocation` for it
//!   is recognised and attributed to the phone);
//! - **select an option** in the agent's own permission menu, which the wrapper read
//!   off the screen and reported with `TerminalPrompt` (agy has no permission hook).
//!
//! Safety: prompts are never typed while a permission menu is open or after the
//! session ended; the wrapper also waits while the user is halfway through a line,
//! and only selects an option if the same menu is still on screen.

use styr_core::audit::AuditEntry;
use crate::daemon::{Daemon, ResolutionWrite};
use crate::prompts::QueuedPrompt;
use crate::quick::PermissionAnswer;
use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use styr_core::SessionStatus;
use styr_core::event::{
    EventKind, OptionKind, PermissionDecision, PermissionOption, PermissionOutcome, Resolver,
    ToolInfo, ToolKind,
};
use styr_core::ids::AgentKind;
use styr_core::ids::{DeviceId, NativeSessionRef, RequestId, SessionId};
use styr_core::ipc::{
    SessionUpdate, TerminalMenuAnswer, TerminalMenuOutcome, TerminalPrompt,
    WRAPPER_LEVEL_LIVE_TERMINAL, WRAPPER_LEVEL_MENU_OUTCOME, WRAPPER_LEVEL_MENU_RECHECK,
};
use tokio::sync::oneshot;

/// A wrapper that hasn't re-attached for this long is considered gone.
const LIVE_GRACE: Duration = Duration::from_secs(15);
const MENU_RECHECK_AFTER: Duration = Duration::from_secs(12);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TerminalAction {
    Type(String),
    Select(usize),
    AnswerMenu {
        menu_id: Option<RequestId>,
        attempt: RequestId,
        answer: TerminalMenuAnswer,
        expires_at_ms: i64,
    },
    /// Switch the agent's permission mode.
    Mode(String),
    /// Quit the agent.
    End,
    /// Title the terminal's tab.
    Title(String),
    /// Stop the current turn (Esc).
    Interrupt,
    /// Press keys (names from `styr_core::ipc::key_bytes`).
    PressKeys(Vec<String>),
    /// Send the screen for a while (a phone is watching).
    WatchScreen,
    CheckMenu,
    TerminalInput(String),
    TerminalResize {
        cols: u16,
        rows: u16,
    },
    Restart(Restart),
}

/// Restart the agent with another model or effort (see `Daemon::set_model`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Restart {
    pub resume: String,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub mode: Option<String>,
}

/// Permission modes the phone may ask for (Claude's names).
pub const MODES: [&str; 5] = [
    "default",
    "acceptEdits",
    "plan",
    "auto",
    "bypassPermissions",
];

/// A menu the phone just answered: kept briefly so its redraws are not new questions.
#[derive(Debug, Clone)]
struct AnsweredMenu {
    menu_id: RequestId,
    prompt: TerminalPrompt,
    at: Instant,
}

impl AnsweredMenu {
    /// The same menu again: its id, or (for a trust question, which Claude redraws
    /// while it moves on, so the wrapper may give the redraw a new id) the same words.
    fn is_redraw_of(&self, id: &RequestId, p: &TerminalPrompt) -> bool {
        self.at.elapsed() < ANSWERED_MENU_GRACE
            && (&self.menu_id == id
                || is_trust_question(p)
                    && self.prompt.title == p.title
                    && self.prompt.detail == p.detail
                    && self.prompt.options == p.options)
    }
}

/// An on-screen permission menu turned into a permission request.
#[derive(Debug, Clone)]
struct ScreenPermission {
    request: RequestId,
    menu_id: Option<RequestId>,
    session: SessionId,
    prompt: TerminalPrompt,
    options: Vec<PermissionOption>,
    mapping_readable: bool,
    confirmed_at: Instant,
    checked_at: Option<Instant>,
    /// An answer has been accepted from the phone, even if it is still in flight.
    answer_submitted: Option<RequestId>,
    /// When the wrapper last said it left the screen. A readable menu is closed
    /// only if it stays gone a few seconds: Codex redraws its box, and an older
    /// wrapper reports "gone" (then an unreadable glimpse) while it does.
    gone_since: Option<std::time::Instant>,
}

impl ScreenPermission {
    fn answer_for(&self, index: usize) -> Option<TerminalMenuAnswer> {
        let option = self.options.get(index)?;
        if !self.mapping_readable || self.prompt.options.get(index) != Some(&option.label) {
            return None;
        }
        if self.prompt.keys.is_empty() {
            return Some(TerminalMenuAnswer::Select { index });
        }
        self.prompt
            .keys
            .get(index)
            .filter(|key| styr_core::ipc::key_bytes(key).is_some())
            .cloned()
            .map(|key| TerminalMenuAnswer::Key { key })
    }
}

struct PendingMenuOutcome {
    permission: ScreenPermission,
    saved: SavedMenuAnswer,
    dispatched: bool,
    reply: Option<oneshot::Sender<anyhow::Result<PermissionAnswer>>>,
}

/// How long the screen may keep drawing a menu the phone answered.
const ANSWERED_MENU_GRACE: Duration = Duration::from_secs(5);

pub(crate) const FALLBACK_KEYS: [(&str, &str); 6] = [
    ("esc", "Esc"),
    ("up", "↑"),
    ("down", "↓"),
    ("left", "←"),
    ("right", "→"),
    ("enter", "Enter"),
];

pub(crate) fn is_fallback_key(option: &str) -> bool {
    option.starts_with("key-")
}

const MENU_ANSWER_PREFIX: &str = "terminal_menu_answer:";

#[derive(Clone, serde::Deserialize, serde::Serialize)]
pub(crate) struct SavedMenuAnswer {
    launch: String,
    pub session: SessionId,
    pub request: RequestId,
    option: PermissionOption,
    device: DeviceId,
    audit: Option<AuditEntry>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    decided_by: Option<PermissionDecision>,
    pub(crate) confirmed: bool,
    #[serde(default)]
    interactive: bool,
    #[serde(default)]
    menu_id: Option<RequestId>,
    #[serde(default)]
    expires_at_ms: i64,
    /// A restart dropped the phone's wait before the journaled deadline.
    #[serde(default)]
    abandoned: bool,
    /// Confirmed after the timeout, within the grace window.
    #[serde(default)]
    late: bool,
}

impl SavedMenuAnswer {
    fn outcome(&self) -> PermissionOutcome {
        PermissionOutcome::Selected {
            option: self.option.id.clone(),
            kind: self.option.kind,
        }
    }
}

pub(crate) fn saved_menu_answers(store: &crate::store::Store) -> Vec<(RequestId, SavedMenuAnswer)> {
    let rows = match store.meta_with_prefix(MENU_ANSWER_PREFIX) {
        Ok(rows) => rows,
        Err(error) => {
            tracing::warn!(%error, "could not read saved terminal answers");
            return vec![];
        }
    };
    rows.into_iter()
        .filter_map(|(key, value)| match serde_json::from_str(&value) {
            Ok(answer) => Some((RequestId::from(&key[MENU_ANSWER_PREFIX.len()..]), answer)),
            Err(error) => {
                tracing::warn!(%key, %error, "could not read saved terminal answer");
                None
            }
        })
        .collect()
}

pub(crate) fn forget_menu_answers(
    store: &mut crate::store::Store,
    session: &SessionId,
) -> anyhow::Result<()> {
    for (attempt, answer) in saved_menu_answers(store) {
        if &answer.session == session {
            store.delete_meta(&format!("{MENU_ANSWER_PREFIX}{attempt}"))?;
        }
    }
    Ok(())
}

/// How long a readable menu must stay gone before its card closes.
pub const MENU_GONE_AFTER: std::time::Duration = std::time::Duration::from_secs(8);
/// Return an unconfirmed answer before the notification action's HTTP timeout.
const MENU_ANSWER_TIMEOUT: Duration = Duration::from_secs(7);
/// A "sent" this soon after the timeout still corrects a card that closed
/// without an answer: the menu left the screen because of the phone's keys.
const MENU_LATE_SENT_GRACE: Duration = Duration::from_secs(30);
/// Keep an expired handoff available to reconcile a delayed wrapper report.
const MENU_OUTCOME_RETENTION: Duration = Duration::from_secs(300);

#[derive(Default)]
pub struct Terminals {
    inner: Mutex<Inner>,
    /// Order menu changes and answers through publication of their permission events.
    menu_gate: Mutex<()>,
    /// Prevent delivery while the daemon persists and moves a cold-cache queue.
    pub(crate) delivery_gate: Mutex<()>,
}

#[derive(Default)]
struct Inner {
    /// Session → the launch (wrapper) it runs in.
    launch_of: HashMap<SessionId, String>,
    /// Launch → its open AttachTerminal request.
    attached: HashMap<String, oneshot::Sender<TerminalAction>>,
    last_seen: HashMap<String, Instant>,
    /// Last attach or delivered End for a wrapper a phone is replacing.
    closing: HashMap<String, Instant>,
    /// Prompts waiting for a safe moment, per session.
    queue: HashMap<SessionId, VecDeque<QueuedPrompt>>,
    /// Typed into the terminal, not yet reported back by the agent.
    typed: HashMap<SessionId, VecDeque<QueuedPrompt>>,
    /// Sessions showing the agent's own dialog in the terminal (a permission or
    /// question the phone didn't answer in time): nothing is typed until it's closed.
    /// With a deadline once answered from the phone (the dialog closes a moment
    /// later); without one while it waits or after it timed out.
    dialog: HashMap<SessionId, Option<Instant>>,
    /// Menu answers not yet handed to the wrapper, with the request they answer.
    menu_answers: HashMap<String, (RequestId, TerminalAction)>,
    /// Attempt ID → outcome, including dispatched answers for menus that have gone.
    menu_outcomes: HashMap<RequestId, PendingMenuOutcome>,
    recovering_menu_answers: HashMap<RequestId, SavedMenuAnswer>,
    /// Mode changes not yet handed to the wrapper, per launch.
    mode_sets: HashMap<String, String>,
    /// Tab titles not yet handed to the wrapper, per launch.
    titles: HashMap<String, String>,
    /// Launches asked to quit, not yet told.
    ends: std::collections::HashSet<String>,
    /// Launches asked to stop their turn, not yet told.
    interrupts: std::collections::HashSet<String>,
    /// Keys from the phone not yet handed to the wrapper, per launch, in order.
    keys: HashMap<String, Vec<String>>,
    /// Launches asked for their screen, not yet told.
    screens: std::collections::HashSet<String>,
    /// Live terminal input and resize requests, in phone message order.
    live_actions: HashMap<String, VecDeque<TerminalAction>>,
    /// The permission mode the agent shows, per launch.
    modes: HashMap<String, String>,
    /// The permission menu currently on screen, per launch.
    on_screen: HashMap<String, ScreenPermission>,
    /// The menu (by the wrapper's menu id) the phone just answered, per launch: the
    /// screen still shows it for a moment, and that is not a new question.
    answered_menus: HashMap<String, AnsweredMenu>,
    /// A picker whose layout cannot safely be offered as a permission card.
    blocked_without_card: HashMap<String, Instant>,
    /// The screen is gone or its answer was handed off, but SQLite rejected the outcome.
    failed_screen_closes: HashMap<SessionId, std::collections::HashSet<RequestId>>,
    menu_checks: std::collections::HashSet<String>,
    /// The last tool the agent announced, per session (to describe a menu).
    last_tool: HashMap<SessionId, ToolInfo>,
    /// Launch → (agent, canonical folder, first seen), as the wrapper reported them.
    wrappers: HashMap<String, (styr_core::ids::AgentKind, std::path::PathBuf, Instant)>,
    /// What each wrapper understands (`styr_core::ipc::WRAPPER_LEVEL` when it attached).
    levels: HashMap<String, u32>,
    /// Restarts not yet handed to the wrapper, per launch.
    restarts: HashMap<String, Restart>,
    /// Launches restarting for the phone: their agent's end and new start are one
    /// session going on, not an end.
    restarting: HashMap<String, Instant>,
    /// The model and effort the phone last restarted a launch with.
    chosen: HashMap<String, (Option<String>, Option<String>)>,
}

impl Inner {
    fn menu_blocks(&self, session: &SessionId) -> bool {
        self.launch_of.get(session).is_some_and(|launch| {
            self.on_screen.contains_key(launch) || self.blocked_without_card.contains_key(launch)
        }) || self.dialog.get(session).is_some_and(|until| {
            until.is_none_or(|until| until > Instant::now())
        })
    }

    fn menu_answer_queued(&self, launch: &str, id: &RequestId) -> bool {
        matches!(self.menu_answers.get(launch), Some((_, TerminalAction::AnswerMenu { attempt, .. })) if attempt == id)
    }

    fn drop_queued_menu_answer(&mut self, launch: &str) {
        if let Some((_, TerminalAction::AnswerMenu { attempt, .. })) =
            self.menu_answers.remove(launch)
        {
            self.menu_outcomes.remove(&attempt);
        }
    }

    fn awaiting_menu_outcome(&self, request: &RequestId) -> bool {
        self.menu_outcomes
            .values()
            .any(|pending| &pending.permission.request == request)
    }

    /// The wrapper's `AttachTerminal` is open right now. One whose wrapper went
    /// away (the agent quit, the terminal closed) leaves a closed sender behind:
    /// that isn't a live wrapper.
    fn held_open(&self, launch: &str) -> bool {
        self.attached.get(launch).is_some_and(|tx| !tx.is_closed())
    }
}

fn canon(p: &std::path::Path) -> std::path::PathBuf {
    std::fs::canonicalize(p).unwrap_or_else(|_| p.to_owned())
}

/// What a menu read off the screen is about, when the agent didn't announce the tool:
/// the `$ command` line if there is one (Codex), else the first line that isn't
/// "Environment: …" / "Reason: …".
/// A screen showing the dialog a readable menu came from: a telling line of the
/// menu's text (its reason, its command) is on it.
/// Compared with runs of whitespace as one space: the terminal wraps a long
/// command over several lines.
fn same_dialog(menu_detail: &str, screen_lines: &str) -> bool {
    let flat = |s: &str| s.split_whitespace().collect::<Vec<_>>().join(" ");
    let screen = flat(screen_lines);
    let exact = |line: &str| screen_lines.lines().any(|other| flat(other) == line);
    menu_detail
        .lines()
        .map(flat)
        .any(|l| !l.is_empty() && (exact(&l) || l.chars().count() >= 12 && screen.contains(&l)))
}

/// The tool name of an agent's "do you trust this folder?" question.
pub const TRUST_FOLDER: &str = "trust_folder";

/// The agent asks whether to trust the folder it was started in (before any
/// hook runs: answering no makes it quit).
pub fn is_trust_question(p: &styr_core::ipc::TerminalPrompt) -> bool {
    let t = p.title.to_lowercase();
    t.contains("trust")
        && (t.contains("folder") || t.contains("director") || t.contains("project"))
        && p.options.iter().any(|o| o.to_lowercase().contains("trust"))
}

pub fn menu_tool(p: &styr_core::ipc::TerminalPrompt) -> ToolInfo {
    if is_trust_question(p) {
        let folder = p.detail.trim();
        return ToolInfo {
            name: TRUST_FOLDER.into(),
            kind: ToolKind::Other,
            title: if folder.is_empty() {
                "Trust this folder".into()
            } else {
                format!("Trust the folder {folder}")
            },
            input: serde_json::json!({ "folder": folder }),
            locations: vec![],
        };
    }
    let lines: Vec<&str> = p
        .detail
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    // Codex's file edits: "Destination:" then the path, hard-wrapped over lines.
    if let Some(i) = lines.iter().position(|l| l.starts_with("Destination:")) {
        let mut path = lines[i]
            .trim_start_matches("Destination:")
            .trim()
            .to_owned();
        for l in &lines[i + 1..] {
            if l.contains(": ") || l.starts_with("$ ") {
                break;
            }
            path.push_str(l);
        }
        if !path.is_empty() {
            let name = path.rsplit('/').next().unwrap_or(&path).to_owned();
            return ToolInfo {
                name: "edit".into(),
                kind: ToolKind::Edit,
                title: format!("Edit {name}"),
                input: serde_json::json!({"path": path}),
                locations: vec![path.into()],
            };
        }
    }
    if let Some(i) = lines.iter().position(|l| l.starts_with("$ ")) {
        // The command is the "$ " line plus whatever wrapped below it (the options
        // aren't part of the detail).
        let mut cmd = lines[i].trim_start_matches("$ ").to_owned();
        for l in &lines[i + 1..] {
            if !(cmd.ends_with('/') || cmd.ends_with('-') && !cmd.ends_with(" -")) {
                cmd.push(' ');
            }
            cmd.push_str(l);
        }
        return ToolInfo {
            name: "command".into(),
            kind: ToolKind::Execute,
            title: format!("Run `{cmd}`"),
            input: serde_json::json!({"command": cmd}),
            locations: vec![],
        };
    }
    let title = lines
        .iter()
        .find(|l| !l.starts_with("Environment:") && !l.starts_with("Reason:"))
        .or(lines.first())
        .map_or_else(|| p.title.clone(), |l| (*l).to_owned());
    ToolInfo {
        name: "permission".into(),
        kind: ToolKind::Other,
        title,
        input: serde_json::Value::Null,
        locations: vec![],
    }
}

/// Map a menu label onto ACP's option kinds.
pub fn option_kind(label: &str) -> OptionKind {
    let l = label.to_lowercase();
    let lasting = [
        "always",
        "don't ask",
        "persist to",
        "in this conversation",
        "this session",
    ];
    // Codex's "Hooks need review": "Review hooks" only opens a screen answered in the
    // terminal; agy's "Write-in" opens a text field. No one-tap answer picks them.
    if l.starts_with("review ") || l == "back" || l.starts_with("write-in") {
        return OptionKind::Other;
    }
    if l.contains("without trusting") {
        return OptionKind::RejectOnce;
    }
    if l.starts_with("no") || l.contains("cancel") || l.contains("deny") || l.contains("reject") {
        // "No, and always deny … (Persist to …)" leaves a rule behind.
        return if lasting.iter().any(|w| l.contains(w)) {
            OptionKind::RejectAlways
        } else {
            OptionKind::RejectOnce
        };
    }
    // agy's "Yes, and tell agy what to do next" opens a text field the phone can't type into.
    if l.contains(" tell ") {
        return OptionKind::Other;
    }
    // Trusting a folder or hook, a rule kept, or Auto mode for the session: lasting.
    if l.starts_with("trust ")
        || l.contains("trust this")
        || l.contains("until you exit")
        || l.contains("auto mode")
        || lasting.iter().any(|w| l.contains(w))
    {
        return OptionKind::AllowAlways;
    }
    const YES: [&str; 8] = [
        "yes", "allow", "approve", "accept", "proceed", "continue", "run", "ok",
    ];
    if YES.iter().any(|w| l.starts_with(w)) {
        OptionKind::AllowOnce
    } else {
        // A choice that neither allows nor denies ("Select login method", …).
        OptionKind::Other
    }
}

impl Terminals {
    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|p| p.into_inner())
    }

    pub fn link(&self, session: &SessionId, launch: &str) {
        let mut g = self.lock();
        g.launch_of.insert(session.clone(), launch.to_owned());
        g.last_seen
            .entry(launch.to_owned())
            .or_insert_with(Instant::now);
    }

    /// Associate a fresh launch before it starts polling or sending hooks.
    pub fn link_pending(&self, session: &SessionId, launch: &str) {
        let mut g = self.lock();
        g.launch_of.insert(session.clone(), launch.to_owned());
        g.dialog.remove(session);
        g.typed.remove(session);
    }

    pub fn unlink_pending(&self, session: &SessionId, launch: &str) -> bool {
        let mut g = self.lock();
        if !g.last_seen.contains_key(launch)
            && g.launch_of.get(session).is_some_and(|l| l == launch)
        {
            g.launch_of.remove(session);
            return true;
        }
        false
    }

    /// The terminal's wrapper is attached now or was very recently.
    pub(crate) fn launch_is_live(&self, launch: &str) -> bool {
        let g = self.lock();
        g.held_open(launch)
            || g.last_seen
                .get(launch)
                .is_some_and(|t| t.elapsed() < LIVE_GRACE)
    }

    /// As if the terminal had been gone for longer than the grace period.
    #[cfg(test)]
    pub(crate) fn expire_launch(&self, launch: &str) {
        self.lock().last_seen.remove(launch);
    }

    pub fn note_tool(&self, session: &SessionId, tool: &ToolInfo) {
        self.lock().last_tool.insert(session.clone(), tool.clone());
    }

    /// The session runs in a wrapper that is attached now or was very recently.
    pub fn is_live(&self, session: &SessionId) -> bool {
        let g = self.lock();
        g.launch_of.get(session).is_some_and(|l| {
            g.held_open(l) || g.last_seen.get(l).is_some_and(|t| t.elapsed() < LIVE_GRACE)
        })
    }

    /// The session's wrapper was linked but hasn't been attached for `after`: its
    /// terminal closed or its agent quit (e.g. to update, or at its folder-trust
    /// question) before reporting a pid.
    pub fn wrapper_gone_for(&self, session: &SessionId, after: Duration) -> bool {
        let g = self.lock();
        g.launch_of.get(session).is_some_and(|l| {
            !g.held_open(l) && g.last_seen.get(l).is_some_and(|t| t.elapsed() >= after)
        })
    }

    pub fn enqueue(&self, session: &SessionId, p: QueuedPrompt) -> usize {
        let mut g = self.lock();
        let q = g.queue.entry(session.clone()).or_default();
        crate::prompts::enqueue_prompt(q, p)
    }

    /// Take a queued prompt back (the wrapper is gone; deliver another way).
    pub fn take_queued(&self, session: &SessionId) -> Option<QueuedPrompt> {
        let _delivery = self.delivery_gate.lock().unwrap_or_else(|p| p.into_inner());
        crate::prompts::take_batch(self.lock().queue.get_mut(session)?)
    }

    /// Record which actions a wrapper understands (sent with every attach).
    pub fn note_level(&self, launch: &str, level: u32) -> bool {
        let mut g = self.lock();
        let previous = g
            .levels
            .insert(launch.to_owned(), level)
            .unwrap_or_default();
        if level < 5 {
            g.live_actions.remove(launch);
        }
        level != previous
    }

    /// Which actions `launch` understands: 0 if it's from before levels were sent.
    pub fn level_of(&self, launch: &str) -> u32 {
        self.lock().levels.get(launch).copied().unwrap_or(0)
    }

    /// Record what a wrapper runs and where (sent with every attach).
    pub fn note_wrapper(
        &self,
        launch: &str,
        agent: styr_core::ids::AgentKind,
        cwd: &std::path::Path,
    ) {
        let mut g = self.lock();
        g.wrappers
            .entry(launch.to_owned())
            .or_insert_with(|| (agent, canon(cwd), Instant::now()));
    }

    fn launch_live(g: &Inner, launch: &str) -> bool {
        g.held_open(launch)
            || g.last_seen
                .get(launch)
                .is_some_and(|t| t.elapsed() < LIVE_GRACE)
    }

    /// Whether `launch` is a live wrapper of `agent` in `cwd`.
    pub fn wrapper_in(
        &self,
        launch: &str,
        agent: styr_core::ids::AgentKind,
        cwd: &std::path::Path,
    ) -> bool {
        let g = self.lock();
        Self::launch_live(&g, launch)
            && g.wrappers
                .get(launch)
                .is_some_and(|(a, c, _)| *a == agent && *c == canon(cwd))
    }

    /// Live wrappers of `agent` in `cwd`, newest first.
    pub fn live_wrappers_in(
        &self,
        agent: styr_core::ids::AgentKind,
        cwd: &std::path::Path,
    ) -> Vec<String> {
        let g = self.lock();
        let cwd = canon(cwd);
        let mut v: Vec<(&String, Instant)> = g
            .wrappers
            .iter()
            .filter(|(l, (a, c, _))| *a == agent && *c == cwd && Self::launch_live(&g, l))
            .map(|(l, (_, _, t))| (l, *t))
            .collect();
        v.sort_by_key(|x| std::cmp::Reverse(x.1));
        v.into_iter().map(|(l, _)| l.clone()).collect()
    }

    /// The launch a session is linked to.
    pub fn launch_of(&self, session: &SessionId) -> Option<String> {
        self.lock().launch_of.get(session).cloned()
    }

    pub fn attach(&self, launch: &str) -> oneshot::Receiver<TerminalAction> {
        let (tx, rx) = oneshot::channel();
        let mut g = self.lock();
        g.last_seen.insert(launch.to_owned(), Instant::now());
        if let Some(at) = g.closing.get_mut(launch) {
            *at = Instant::now();
        }
        // A pending menu answer goes out before a mode change.
        if g.ends.remove(launch) {
            let _ = tx.send(TerminalAction::End);
        } else if let Some(t) = g.titles.remove(launch) {
            let _ = tx.send(TerminalAction::Title(t));
        } else if let Some(r) = g.restarts.remove(launch) {
            let _ = tx.send(TerminalAction::Restart(r));
        } else if g.interrupts.remove(launch) {
            let _ = tx.send(TerminalAction::Interrupt);
        } else if let Some(k) = g.keys.remove(launch) {
            let _ = tx.send(TerminalAction::PressKeys(k));
        } else if g.screens.remove(launch) {
            let _ = tx.send(TerminalAction::WatchScreen);
        } else if let Some(action) = g.live_actions.get_mut(launch).and_then(VecDeque::pop_front) {
            if g.live_actions[launch].is_empty() {
                g.live_actions.remove(launch);
            }
            let _ = tx.send(action);
        } else if let Some(action) = g.menu_answers.remove(launch).and_then(|(r, action)| {
            // Only into the menu it answers: never a later one.
            g.on_screen
                .get(launch)
                .is_some_and(|p| p.request == r)
                .then_some(action)
        }) {
            let _ = tx.send(action);
        } else if g.menu_checks.remove(launch) {
            let _ = tx.send(match g.levels.get(launch).copied().unwrap_or_default() {
                WRAPPER_LEVEL_MENU_RECHECK.. => TerminalAction::CheckMenu,
                1.. => TerminalAction::WatchScreen,
                _ => return rx,
            });
        } else if let Some(m) = g.mode_sets.remove(launch) {
            let _ = tx.send(TerminalAction::Mode(m));
        } else {
            g.attached.insert(launch.to_owned(), tx);
        }
        rx
    }

    /// Sessions linked to a launch.
    pub fn sessions_of(&self, launch: &str) -> Vec<SessionId> {
        self.lock()
            .launch_of
            .iter()
            .filter(|(_, l)| l.as_str() == launch)
            .map(|(s, _)| s.clone())
            .collect()
    }

    /// Hand the next queued prompt to the session's wrapper if one is attached and
    /// no permission menu is on screen.
    /// The agent showed its own dialog in `session`'s terminal.
    pub fn dialog_shown(&self, session: &SessionId) {
        self.lock().dialog.insert(session.clone(), None);
    }

    /// Answered from the phone: the agent closes its dialog within moments.
    pub fn dialog_closing(&self, session: &SessionId, within: Duration) {
        self.lock()
            .dialog
            .insert(session.clone(), Some(Instant::now() + within));
    }

    /// The agent moved on (its next hook came): the dialog is gone.
    pub fn dialog_closed(&self, session: &SessionId) {
        self.lock().dialog.remove(session);
    }

    #[cfg(test)]
    pub fn try_deliver(&self, session: &SessionId, pipeline_idle: bool) -> bool {
        let _delivery = self.delivery_gate.lock().unwrap_or_else(|p| p.into_inner());
        self.try_deliver_locked(session, pipeline_idle, pipeline_idle, None, |_| {})
    }

    pub(crate) fn try_deliver_locked(
        &self,
        session: &SessionId,
        pipeline_idle: bool,
        resend_idle: bool,
        mut store: Option<&mut crate::store::Store>,
        handed_off: impl FnOnce(&QueuedPrompt),
    ) -> bool {
        let mut g = self.lock();
        match g.dialog.get(session) {
            Some(Some(until)) if *until <= Instant::now() => {
                g.dialog.remove(session);
            }
            Some(_) => return false,
            None => {}
        }
        let Some(launch) = g.launch_of.get(session).cloned() else {
            return false;
        };
        if g.closing.contains_key(&launch) || !g.held_open(&launch) || g.menu_blocks(session) {
            return false;
        }
        if let (Some(store), Some(queue)) = (store.as_deref(), g.queue.get_mut(session)) {
            queue.retain(|prompt| store.goal_still_waiting(session, prompt));
        }
        if g.queue
            .get(session)
            .and_then(|q| q.front())
            .is_some_and(|p| {
                (p.is_brief_resend() && !resend_idle)
                    || (!pipeline_idle && p.device.as_str() == crate::daemon::pipeline::DEVICE)
            })
        {
            return false;
        }
        let Some(mut p) = g.queue.get_mut(session).and_then(|q| {
            if pipeline_idle {
                crate::prompts::take_batch(q)
            } else {
                q.pop_front()
            }
        }) else {
            return false;
        };
        // A prompt from an older daemon, or from a device whose role changed
        // while it waited, still crosses the text-only boundary here.
        if let Some(store) = store.as_deref()
            && crate::prompts::has_terminal_controls(&p.text)
        {
            let mut parts = p.into_parts();
            for part in &mut parts {
                if crate::prompts::has_terminal_controls(&part.text)
                    && Daemon::requires_text_prompt(store, &part.device).unwrap_or(true)
                {
                    crate::prompts::strip_terminal_controls(&mut part.text);
                    if part.text.trim().is_empty() {
                        part.text = "[Terminal controls removed from this prompt]".into();
                    }
                }
            }
            p = QueuedPrompt::combine(parts);
        }
        let batch = match store
            .as_mut()
            .map(|store| store.mark_prompt_dispatch(session, "terminal", &p))
            .transpose()
        {
            Ok(batch) => batch.flatten(),
            Err(error) => {
                tracing::warn!(%session, %error, "could not record terminal prompt offer");
                let q = g.queue.entry(session.clone()).or_default();
                for part in p.into_parts().into_iter().rev() {
                    if part.key.as_deref().is_none_or(|key| {
                        store
                            .as_ref()
                            .unwrap()
                            .waiting_key(session, key)
                            .unwrap_or(true)
                    }) {
                        q.push_front(part);
                    }
                }
                return false;
            }
        };
        let tx = g.attached.remove(&launch).expect("checked");
        g.last_seen.insert(launch, Instant::now());
        match tx.send(TerminalAction::Type(p.text.clone())) {
            Ok(()) => {
                handed_off(&p);
                if batch.is_none() {
                    g.typed.entry(session.clone()).or_default().push_back(p);
                }
                true
            }
            Err(_) => {
                if let Some(batch) = batch
                    && let Err(error) = store.unwrap().undo_prompt_dispatch(session, &batch)
                {
                    tracing::warn!(%session, %error, "could not restore prompt after terminal send failed");
                    // The durable marker still prevents automatic replay.
                    return true;
                }
                let q = g.queue.entry(session.clone()).or_default();
                for part in p.into_parts().into_iter().rev() {
                    q.push_front(part);
                }
                false
            }
        }
    }

    fn offer_menu_answer(g: &mut Inner, launch: &str, request: &RequestId, action: TerminalAction) {
        // Busy with it, not gone: it stays live until it attaches again.
        g.last_seen.insert(launch.to_owned(), Instant::now());
        let action = match g.attached.remove(launch) {
            Some(tx) => match tx.send(action) {
                Ok(()) => return,
                Err(action) => action,
            },
            None => action,
        };
        g.menu_answers
            .insert(launch.to_owned(), (request.clone(), action));
    }

    /// Release the menu and any answer that has yet to reach the wrapper.
    /// A dispatched answer still has a durable outcome to reconcile.
    pub(crate) fn release_screen_request(&self, session: &SessionId, request: &RequestId) -> bool {
        let mut g = self.lock();
        let launch = g.on_screen.iter().find_map(|(launch, p)| {
            (&p.session == session && &p.request == request).then(|| launch.clone())
        });
        if let Some(launch) = &launch {
            if let Some(answered) = g.on_screen.remove(launch)
                && answered.answer_submitted.is_some()
                && let Some(menu_id) = answered.menu_id
            {
                g.answered_menus.insert(
                    launch.clone(),
                    AnsweredMenu {
                        menu_id,
                        prompt: answered.prompt,
                        at: Instant::now(),
                    },
                );
            }
            g.menu_checks.remove(launch);
        }
        let mut failed = false;
        if let Some(requests) = g.failed_screen_closes.get_mut(session) {
            failed = requests.remove(request);
            if requests.is_empty() {
                g.failed_screen_closes.remove(session);
            }
        }
        let queued = g
            .menu_answers
            .iter()
            .find_map(|(launch, (r, _))| (r == request).then(|| launch.clone()));
        if let Some(launch) = queued {
            g.drop_queued_menu_answer(&launch);
        }
        g.menu_outcomes
            .retain(|_, pending| &pending.permission.request != request || pending.dispatched);
        launch.is_some() || failed
    }

    pub(crate) fn note_failed_screen_close(&self, session: &SessionId, request: &RequestId) {
        self.lock()
            .failed_screen_closes
            .entry(session.clone())
            .or_default()
            .insert(request.clone());
    }

    pub(crate) fn delivery_status(
        &self,
        session: &SessionId,
        tracker: &styr_core::status::StatusTracker,
    ) -> SessionStatus {
        if tracker.status() != SessionStatus::NeedsApproval {
            return tracker.status();
        }
        let g = self.lock();
        let Some(failed) = g.failed_screen_closes.get(session) else {
            return tracker.status();
        };
        let mut tracker = tracker.clone();
        for request in failed {
            tracker.apply(&EventKind::PermissionResolved {
                request: request.clone(),
                outcome: PermissionOutcome::Cancelled,
                by: Resolver::Daemon,
                decided_by: None,
            });
        }
        tracker.status()
    }

    /// Check once as soon as the agent moves on, then retry after twelve
    /// seconds without a fresh confirmation while its output keeps arriving.
    pub(crate) fn note_menu_activity(&self, session: &SessionId) {
        let mut g = self.lock();
        let Some(launch) = g.launch_of.get(session).cloned() else {
            return;
        };
        let level = g.levels.get(&launch).copied().unwrap_or_default();
        let now = Instant::now();
        if let Some(screen) = g
            .on_screen
            .get_mut(&launch)
            .filter(|p| &p.session == session)
        {
            if screen.checked_at.is_some_and(|checked| {
                now.duration_since(checked.max(screen.confirmed_at)) < MENU_RECHECK_AFTER
            }) {
                return;
            }
            screen.checked_at = Some(now);
        } else if let Some(last) = g.blocked_without_card.get_mut(&launch) {
            if now.duration_since(*last) < MENU_RECHECK_AFTER {
                return;
            }
            *last = now;
        } else {
            return;
        }
        let action = match level {
            WRAPPER_LEVEL_MENU_RECHECK.. => TerminalAction::CheckMenu,
            1.. => TerminalAction::WatchScreen,
            _ => return,
        };
        if !g
            .attached
            .remove(&launch)
            .is_some_and(|tx| tx.send(action).is_ok())
        {
            g.menu_checks.insert(launch);
        }
    }

    pub(crate) fn menu_blocks(&self, session: &SessionId) -> bool {
        self.lock().menu_blocks(session)
    }

    /// Ask the wrapper to switch its agent's permission mode.
    pub fn set_mode(&self, launch: &str, mode: &str) {
        let mut g = self.lock();
        g.last_seen.insert(launch.to_owned(), Instant::now());
        match g.attached.remove(launch) {
            Some(tx) => {
                if tx.send(TerminalAction::Mode(mode.to_owned())).is_err() {
                    g.mode_sets.insert(launch.to_owned(), mode.to_owned());
                }
            }
            None => {
                g.mode_sets.insert(launch.to_owned(), mode.to_owned());
            }
        }
    }

    /// Ask the wrapper to title its tab.
    pub fn set_title(&self, launch: &str, title: &str) {
        let mut g = self.lock();
        let sent = g
            .attached
            .remove(launch)
            .map(|tx| tx.send(TerminalAction::Title(title.to_owned())));
        if !matches!(sent, Some(Ok(()))) {
            g.titles.insert(launch.to_owned(), title.to_owned());
        }
    }

    /// Ask the wrapper for its screen (for the next 20 s).
    pub fn watch_screen(&self, launch: &str) {
        let mut g = self.lock();
        g.last_seen.insert(launch.to_owned(), Instant::now());
        let sent = g
            .attached
            .remove(launch)
            .is_some_and(|tx| tx.send(TerminalAction::WatchScreen).is_ok());
        if !sent {
            g.screens.insert(launch.to_owned());
        }
    }

    /// Ask the wrapper to restart its agent (another model or effort).
    pub fn restart(&self, launch: &str, r: Restart) {
        let mut g = self.lock();
        g.last_seen.insert(launch.to_owned(), Instant::now());
        g.chosen
            .insert(launch.to_owned(), (r.model.clone(), r.effort.clone()));
        g.restarting.insert(launch.to_owned(), Instant::now());
        if let Some(tx) = g.attached.remove(launch) {
            if let Err(TerminalAction::Restart(r)) = tx.send(TerminalAction::Restart(r)) {
                g.restarts.insert(launch.to_owned(), r);
            }
        } else {
            g.restarts.insert(launch.to_owned(), r);
        }
    }

    /// Whether `launch` is restarting for the phone (asked for within the last minute).
    pub fn restarting(&self, launch: &str) -> bool {
        self.lock()
            .restarting
            .get(launch)
            .is_some_and(|at| at.elapsed() < Duration::from_secs(60))
    }

    /// The restarted agent is up again.
    pub fn restarted(&self, launch: &str) {
        self.lock().restarting.remove(launch);
    }

    /// The model and effort `launch` was started with (a sized start).
    pub fn set_chosen(&self, launch: &str, model: Option<String>, effort: Option<String>) {
        self.lock()
            .chosen
            .insert(launch.to_owned(), (model, effort));
    }

    /// The model and effort the phone last chose for `launch`.
    pub fn chosen(&self, launch: &str) -> (Option<String>, Option<String>) {
        self.lock().chosen.get(launch).cloned().unwrap_or_default()
    }

    /// Ask the wrapper to stop its agent's current turn.
    pub fn interrupt(&self, launch: &str) {
        let mut g = self.lock();
        g.last_seen.insert(launch.to_owned(), Instant::now());
        let sent = g
            .attached
            .remove(launch)
            .is_some_and(|tx| tx.send(TerminalAction::Interrupt).is_ok());
        if !sent {
            g.interrupts.insert(launch.to_owned());
        }
    }

    /// Press keys in the wrapper's terminal (from the phone).
    pub fn press_keys(&self, launch: &str, keys: Vec<String>) {
        let mut g = self.lock();
        g.last_seen.insert(launch.to_owned(), Instant::now());
        let keys = match g.attached.remove(launch) {
            Some(tx) => match tx.send(TerminalAction::PressKeys(keys)) {
                Ok(()) => return,
                Err(TerminalAction::PressKeys(k)) => k,
                Err(_) => return,
            },
            None => keys,
        };
        g.keys.entry(launch.to_owned()).or_default().extend(keys);
    }

    /// Deliver live terminal input or a resize, or queue it until the wrapper polls.
    pub fn live_action(&self, launch: &str, action: TerminalAction) -> anyhow::Result<()> {
        let mut g = self.lock();
        anyhow::ensure!(
            g.levels.get(launch).copied().unwrap_or_default() >= WRAPPER_LEVEL_LIVE_TERMINAL,
            "This session was started before Styrman was updated. Start it again to use the live terminal."
        );
        let action = match g.attached.remove(launch) {
            Some(tx) => match tx.send(action) {
                Ok(()) => return Ok(()),
                Err(action) => action,
            },
            None => action,
        };
        let queue = g.live_actions.entry(launch.to_owned()).or_default();
        anyhow::ensure!(queue.len() < 64, "The live terminal is busy. Try again.");
        queue.push_back(action);
        Ok(())
    }

    /// Hand off one queued prompt as live terminal input. The durable claim
    /// keeps normal delivery, Recall and repeated taps from sending it twice.
    pub(crate) fn type_queued_prompt_now(
        &self,
        session: &SessionId,
        mut prompt: QueuedPrompt,
        confirmed_menu: bool,
        agent: AgentKind,
        store: &mut crate::store::Store,
    ) -> anyhow::Result<QueuedPrompt> {
        use anyhow::Context;
        use base64::{Engine, engine::general_purpose::STANDARD};

        let mut g = self.lock();
        let launch = g
            .launch_of
            .get(session)
            .cloned()
            .context("No live terminal for this session.")?;
        anyhow::ensure!(
            g.levels.get(&launch).copied().unwrap_or_default() >= WRAPPER_LEVEL_LIVE_TERMINAL
                && !g.closing.contains_key(&launch)
                && g.held_open(&launch),
            "The live terminal is busy or unavailable. Try again."
        );
        anyhow::ensure!(
            confirmed_menu || !g.menu_blocks(session),
            "A menu is open in the terminal. Type anyway?"
        );
        crate::prompts::strip_terminal_controls(&mut prompt.text);
        anyhow::ensure!(
            !prompt.text.trim().is_empty(),
            "This prompt has no text to type."
        );
        let (mut bytes, enter) =
            styr_core::ipc::prompt_keystrokes(&prompt.text, agent == AgentKind::Codex);
        bytes.extend(enter);
        anyhow::ensure!(
            bytes.len() <= styr_core::ipc::MAX_TERMINAL_INPUT_BYTES,
            "Terminal input exceeds 64 KiB."
        );
        let batch = store
            .mark_prompt_dispatch(session, "terminal", &prompt)?
            .context("That prompt is no longer waiting.")?;
        let tx = g.attached.remove(&launch).expect("checked terminal");
        if tx
            .send(TerminalAction::TerminalInput(STANDARD.encode(bytes)))
            .is_err()
        {
            store.undo_prompt_dispatch(session, &batch)?;
            anyhow::bail!("The live terminal disconnected. Try again.");
        }
        g.last_seen.insert(launch, Instant::now());
        Ok(prompt)
    }

    /// Ask the wrapper to quit its agent.
    pub fn end(&self, launch: &str) {
        Self::send_end(&mut self.lock(), launch);
    }

    /// `end`, but only if the wrapper is there to take it now: an end that waits for
    /// the wrapper could reach an agent that has gone back to work. False if not.
    pub(crate) fn end_if_attached(&self, launch: &str) -> bool {
        let mut g = self.lock();
        let sent = g
            .attached
            .remove(launch)
            .is_some_and(|tx| tx.send(TerminalAction::End).is_ok());
        if sent {
            g.last_seen.insert(launch.to_owned(), Instant::now());
            g.drop_queued_menu_answer(launch);
            g.mode_sets.remove(launch);
            g.live_actions.remove(launch);
        }
        sent
    }

    pub fn end_for_reopen(&self, launch: &str) -> anyhow::Result<()> {
        let mut g = self.lock();
        anyhow::ensure!(
            !g.closing.contains_key(launch),
            "Its terminal is already restarting."
        );
        anyhow::ensure!(
            Self::launch_live(&g, launch),
            "Its terminal is no longer running."
        );
        anyhow::ensure!(
            !g.restarting
                .get(launch)
                .is_some_and(|at| at.elapsed() < Duration::from_secs(60)),
            "Its terminal is already restarting."
        );
        g.closing.insert(launch.to_owned(), Instant::now());
        Self::send_end(&mut g, launch);
        Ok(())
    }

    pub fn stopped_for_reopen(&self, launch: &str, quiet: Duration) -> bool {
        let g = self.lock();
        !g.ends.contains(launch)
            && !g.attached.get(launch).is_some_and(|tx| !tx.is_closed())
            && g.closing
                .get(launch)
                .is_some_and(|at| at.elapsed() >= quiet)
    }

    pub fn finish_reopen(&self, launch: &str) {
        let mut g = self.lock();
        g.closing.remove(launch);
        g.ends.remove(launch);
    }

    fn send_end(g: &mut Inner, launch: &str) {
        g.last_seen.insert(launch.to_owned(), Instant::now());
        g.drop_queued_menu_answer(launch);
        g.mode_sets.remove(launch);
        g.live_actions.remove(launch);
        let sent = g
            .attached
            .remove(launch)
            .is_some_and(|tx| tx.send(TerminalAction::End).is_ok());
        if !sent {
            g.ends.insert(launch.to_owned());
        }
    }

    /// The wrapper read a (new) mode off the screen; true if it changed.
    pub fn note_mode(&self, launch: &str, mode: Option<String>) -> bool {
        let mut g = self.lock();
        match mode {
            Some(m) => g.modes.insert(launch.to_owned(), m.clone()).as_ref() != Some(&m),
            None => g.modes.remove(launch).is_some(),
        }
    }

    pub fn mode_of(&self, session: &SessionId) -> Option<String> {
        let g = self.lock();
        g.launch_of
            .get(session)
            .and_then(|l| g.modes.get(l))
            .cloned()
    }

    /// If `text` is a prompt we typed for the phone, who sent it.
    /// The phone prompt typed into `session` that came back as `text`: the same
    /// words, or (a long paste the agent wrapped in tags) contained in it.
    pub fn claim_typed(&self, session: &SessionId, text: &str) -> Option<QueuedPrompt> {
        let mut g = self.lock();
        let q = g.typed.get_mut(session)?;
        let index = q
            .iter()
            .position(|p| terminal_offer_matches(p, text, false))
            .or_else(|| q.iter().position(|p| terminal_offer_matches(p, text, true)))?;
        q.remove(index)
    }

    /// The session turned out not to run in its terminal: drop the link and hand
    /// back the prompts that were waiting to be typed for it.
    pub fn unlink(&self, session: &SessionId) -> Vec<QueuedPrompt> {
        let mut g = self.lock();
        g.launch_of.remove(session);
        g.queue.remove(session).map(Vec::from).unwrap_or_default()
    }

    pub fn remove_prompt(&self, session: &SessionId, id: &str) {
        let mut g = self.lock();
        if let Some(queue) = g.queue.get_mut(session) {
            queue.retain(|p| p.id.as_deref() != Some(id));
        }
    }

    pub(crate) fn has_typed_prompt(&self, session: &SessionId) -> bool {
        self.lock()
            .typed
            .get(session)
            .is_some_and(|q| !q.is_empty())
    }

    pub fn has_pending_prompt(&self, session: &SessionId) -> bool {
        let g = self.lock();
        g.queue.get(session).is_some_and(|q| !q.is_empty())
            || g.typed.get(session).is_some_and(|q| !q.is_empty())
    }

    /// Drop the prompts waiting to be typed for it (no longer shared).
    pub fn clear_queue(&self, session: &SessionId) {
        let mut g = self.lock();
        g.queue.remove(session);
        g.typed.remove(session);
    }

    /// What's waiting to be typed for it, left in place.
    pub fn queued(&self, session: &SessionId) -> Vec<QueuedPrompt> {
        self.lock()
            .queue
            .get(session)
            .map(|q| q.iter().cloned().collect())
            .unwrap_or_default()
    }

    pub fn forget(&self, session: &SessionId) {
        let request = {
            let g = self.lock();
            g.launch_of
                .get(session)
                .and_then(|launch| g.on_screen.get(launch))
                .filter(|screen| &screen.session == session)
                .map(|screen| screen.request.clone())
        };
        if let Some(request) = request {
            self.release_screen_request(session, &request);
        }
        let mut g = self.lock();
        if let Some(launch) = g.launch_of.remove(session)
            && !g.launch_of.values().any(|other| other == &launch)
        {
            g.menu_checks.remove(&launch);
            g.blocked_without_card.remove(&launch);
        }
        g.dialog.remove(session);
        g.failed_screen_closes.remove(session);
        g.queue.remove(session);
        g.typed.remove(session);
        g.last_tool.remove(session);
        g.recovering_menu_answers
            .retain(|_, answer| &answer.session != session);
    }
}

pub(crate) fn terminal_offer_matches(prompt: &QueuedPrompt, echo: &str, wrapped: bool) -> bool {
    if wrapped && prompt.members().iter().any(|part| part.app) {
        return false;
    }
    let words = |t: &str| t.split_whitespace().collect::<Vec<_>>().join(" ");
    let expected = words(&prompt.text);
    let echo = words(echo);
    if wrapped {
        prompt.text.len() >= 40 && echo.contains(&expected)
    } else {
        expected == echo
    }
}

fn native_of(s: &styr_core::ipc::SessionSummary) -> SessionUpdate {
    SessionUpdate::for_native(NativeSessionRef::new(s.agent, s.native_id.clone()))
}

impl Daemon {
    /// Type the next queued phone prompt into the session's terminal, if it's safe now.
    pub fn pump_terminal(&self, session: &SessionId) -> bool {
        if self.circles_paused(session) {
            return false;
        }
        let Some((native, status)) = self.pump_state(session) else {
            return false;
        };
        if !matches!(
            status,
            SessionStatus::Waiting | SessionStatus::Working | SessionStatus::Error
        ) {
            return false;
        }
        // Claude's placeholder must acquire a native session before it takes its
        // first message. Codex and agy start their native sessions with that message.
        let started = !native.native_id.starts_with("launch:")
            || matches!(native.agent, AgentKind::Codex | AgentKind::Antigravity);
        // A terminal can come back after an idle cache expired. The send path
        // already holds the prompt gate; other pumps check newly reachable queues.
        if status == SessionStatus::Waiting
            && !self.terminals.queued(session).is_empty()
            && let Ok(_gate) = self.prompt_gate.try_lock()
        {
            self.hold_queued_cache_locked(session, true);
        }
        let typed =
            started && self.deliver_terminal_prompt(session, status == SessionStatus::Waiting);
        if typed {
            tracing::info!(%session, "typing a phone prompt into the terminal");
            self.schedule_prompt_review(session);
        }
        typed
    }

    /// Long-poll from a wrapper: resolves with the next thing to do in its terminal.
    pub async fn attach_terminal(
        self: &Arc<Self>,
        launch: &str,
        level_changed: bool,
    ) -> Option<TerminalAction> {
        let was_live: Vec<(SessionId, bool)> = self
            .terminals
            .sessions_of(launch)
            .into_iter()
            .map(|s| {
                let live = self.terminals.is_live(&s);
                (s, live)
            })
            .collect();
        let rx = self.terminals.attach(launch);
        for (s, live) in was_live {
            if !live || level_changed {
                self.notify_session_changed(&s);
            }
            if !live {
                self.wake_pipeline();
            }
            if !self.terminals.queued(&s).is_empty() {
                self.hold_queued_cache(&s, true);
            }
            self.pump_terminal(&s);
        }
        let action = rx.await.ok()?;
        if let TerminalAction::AnswerMenu {
            menu_id,
            attempt,
            answer,
            expires_at_ms,
            ..
        } = &action
        {
            let _menu = self
                .terminals
                .menu_gate
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            let (saved, supported) = {
                let g = self.terminals.lock();
                let pending = g.menu_outcomes.get(attempt)?;
                let current = g.on_screen.get(launch).is_some_and(|p| {
                    p.request == pending.permission.request
                        && p.menu_id == *menu_id
                        && p.gone_since.is_none()
                        && p.options
                            .iter()
                            .position(|o| o.id == pending.saved.option.id)
                            .and_then(|index| p.answer_for(index))
                            .as_ref()
                            == Some(answer)
                        && g.launch_of
                            .get(&p.session)
                            .is_some_and(|current| current == launch)
                });
                let supported =
                    g.levels.get(launch).copied().unwrap_or_default() >= WRAPPER_LEVEL_MENU_OUTCOME;
                (
                    (current && styr_core::event::now_ms() < *expires_at_ms)
                        .then(|| pending.saved.clone()),
                    supported,
                )
            };
            let Some(saved) = saved else {
                self.fail_menu_answer(
                    launch,
                    attempt,
                    anyhow::anyhow!("The terminal menu changed before your answer could be sent."),
                );
                return None;
            };
            if !supported {
                if menu_id.is_some() || !saved.interactive {
                    self.fail_menu_answer(
                        launch,
                        attempt,
                        anyhow::anyhow!("The wrapper can't confirm this menu answer."),
                    );
                    return None;
                }
                // Old wrappers accept the original actions but have no outcome
                // report. Record the handoff while the request is still open.
                if let Some(pending) = self.terminals.lock().menu_outcomes.get_mut(attempt) {
                    pending.dispatched = true;
                }
                let result = self.persist_menu_resolution(
                    &saved.session,
                    &saved.request,
                    PermissionOutcome::SentUnconfirmed {
                        option: saved.option.id,
                    },
                    Resolver::Phone(saved.device),
                    ResolutionWrite::default(),
                );
                match result {
                    Ok(true) => {
                        if let Some(pending) = self.terminals.lock().menu_outcomes.remove(attempt)
                            && let Some(reply) = pending.reply
                        {
                            let _ = reply.send(Ok(PermissionAnswer {
                                confirmed: false,
                                suggestion: None,
                            }));
                        }
                        return Some(match answer {
                            TerminalMenuAnswer::Select { index } => TerminalAction::Select(*index),
                            TerminalMenuAnswer::Key { key } => {
                                TerminalAction::PressKeys(vec![key.clone()])
                            }
                        });
                    }
                    Ok(false) => self.fail_menu_answer(
                        launch,
                        attempt,
                        anyhow::anyhow!("that menu is gone or its session is no longer shared"),
                    ),
                    Err(error) => self.fail_menu_answer(launch, attempt, error),
                }
                return None;
            }
            let key = format!("{MENU_ANSWER_PREFIX}{attempt}");
            let result = if menu_id.is_some() {
                self.save_menu_dispatch(&key, &saved)
            } else {
                Err(anyhow::anyhow!(
                    "Styrman couldn't identify that menu. Use the agent's terminal."
                ))
            };
            if let Err(error) = result {
                self.fail_menu_answer(launch, attempt, error);
                return None;
            }
            if let Some(pending) = self.terminals.lock().menu_outcomes.get_mut(attempt) {
                pending.dispatched = true;
            }
        }
        Some(action)
    }

    /// A wrapper saw the agent's permission menu appear (`Some`) or go away (`None`).
    /// `Ok(true)`: a readable menu was reported gone; call `menu_still_gone`
    /// after `MENU_GONE_AFTER` to close its card if it hasn't come back.
    pub fn terminal_prompt(
        self: &Arc<Self>,
        launch: &str,
        prompt: Option<TerminalPrompt>,
        menu_id: Option<RequestId>,
    ) -> anyhow::Result<bool> {
        self.terminal_prompt_report(launch, prompt, menu_id, false)
    }

    pub(crate) fn terminal_prompt_report(
        self: &Arc<Self>,
        launch: &str,
        prompt: Option<TerminalPrompt>,
        menu_id: Option<RequestId>,
        blocked_without_card: bool,
    ) -> anyhow::Result<bool> {
        let _menu = self
            .terminals
            .menu_gate
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        if blocked_without_card {
            let (changed, previous) = {
                let mut g = self.terminals.lock();
                g.menu_checks.remove(launch);
                let changed = g
                    .blocked_without_card
                    .insert(launch.to_owned(), Instant::now())
                    .is_none();
                (changed, g.on_screen.get(launch).cloned())
            };
            if let Some(previous) = previous {
                self.dismiss_screen_permission(&previous);
            }
            if changed {
                for session in self.terminals.sessions_of(launch) {
                    self.notify_session_changed(&session);
                }
            }
            return Ok(false);
        }
        if prompt.is_some()
            && self
                .terminals
                .lock()
                .recovering_menu_answers
                .values()
                .any(|answer| answer.launch == launch && answer.menu_id == menu_id)
        {
            return Ok(false); // The original answer is already known to have reached this menu.
        }
        // The menu the phone just answered is still drawn for a moment. Same menu id
        // (it never left the screen) within the grace: not a second question. A menu that
        // left and came back has a new id, and one still there after the grace is asked again.
        {
            let mut g = self.terminals.lock();
            match (&prompt, &menu_id) {
                // A redraw may clear the menu for a moment: keep what was answered
                // until the grace is over.
                (None, _) => {
                    g.answered_menus
                        .retain(|l, a| l != launch || a.at.elapsed() < ANSWERED_MENU_GRACE);
                }
                (Some(p), Some(id)) => {
                    if g.answered_menus
                        .get(launch)
                        .is_some_and(|answered| answered.is_redraw_of(id, p))
                    {
                        return Ok(false);
                    }
                }
                (Some(_), None) => {}
            }
        }
        // Legacy reports may include a screen that our parser can read in row
        // order. Hook labels alone still cannot establish a terminal mapping.
        let prompt = prompt.map(|p| {
            if menu_id.is_some() || !p.options.is_empty() {
                return p;
            }
            let agent = self
                .terminals
                .sessions_of(launch)
                .iter()
                .find_map(|s| self.summary(s).ok().flatten().map(|s| s.agent));
            match agent {
                Some(AgentKind::Codex) => {
                    styr_core::codex_menu::detect_codex_prompt(&p.detail).unwrap_or(p)
                }
                Some(AgentKind::Antigravity) => {
                    styr_core::agy_menu::detect_agy_prompt(&p.detail).unwrap_or(p)
                }
                _ => p,
            }
        });
        let previous = {
            let mut g = self.terminals.lock();
            g.menu_checks.remove(launch);
            g.on_screen.get(launch).cloned()
        };
        match (prompt, previous) {
            // Same menu (maybe the highlight moved, or a long list scrolled so it
            // shows fewer or more of its options): nothing new. A new card each time
            // would swap under the user's finger.
            (Some(p), Some(prev))
                if prev.menu_id == menu_id
                    && prev.prompt.title == p.title
                    && prev.prompt.detail == p.detail
                    && prev.prompt.keys == p.keys
                    && (prev.prompt.options == p.options
                        || !p.options.is_empty()
                            && !prev.prompt.options.is_empty()
                            && (prev.prompt.options.starts_with(&p.options)
                                || p.options.starts_with(&prev.prompt.options))) =>
            {
                if let Some(e) = self.terminals.lock().on_screen.get_mut(launch) {
                    e.prompt = p;
                    e.gone_since = None;
                    e.confirmed_at = Instant::now();
                    e.mapping_readable = !e.prompt.options.is_empty();
                }
            }
            // A glimpse of the same dialog it couldn't read (an older terminal reader
            // misses the options when the list scrolls): the readable card stays, or
            // the two would swap every few seconds under the user's finger.
            // The same for an unreadable dialog whose text changes between reports
            // (a timer, a spinner): one card, not a new one every 5 s.
            (Some(p), Some(prev))
                if p.options.is_empty()
                    && (prev.menu_id == menu_id || prev.gone_since.is_some())
                    && same_dialog(&prev.prompt.detail, &p.detail) =>
            {
                if let Some(e) = self.terminals.lock().on_screen.get_mut(launch) {
                    e.mapping_readable = false;
                    e.confirmed_at = Instant::now();
                    if prev.prompt.options.is_empty() {
                        e.prompt = p;
                    }
                }
            }
            // "Waiting in the terminal" while Claude's own question or approval is
            // also on the phone: that card covers it. Its next report (every 5 s)
            // shows it if that one goes unanswered.
            (Some(p), None)
                if p.options.is_empty()
                    && self.terminals.sessions_of(launch).iter().any(|s| {
                        self.summary(s)
                            .ok()
                            .flatten()
                            .is_some_and(|s| s.status == SessionStatus::NeedsApproval)
                            && self.broker.has_pending(s)
                    }) => {}
            (Some(p), prev) => {
                // The most recently active shared session in this wrapper.
                let Some(summary) = self
                    .terminals
                    .sessions_of(launch)
                    .into_iter()
                    .filter_map(|s| self.summary(&s).ok().flatten())
                    .filter(|s| s.shared)
                    .max_by_key(|s| s.updated_ms)
                else {
                    return Ok(false);
                };
                // What the menu itself says it's about ("$ command", "Destination:")
                // wins: the last tool the agent announced can be an older one, and an
                // approval card must never show a different command than the one asked about.
                let from_screen = menu_tool(&p);
                let tool = if p.options.is_empty() {
                    // A dialog Styrman can't read: the phone shows the screen's text
                    // and offers its terminal, with keys, to answer it.
                    ToolInfo {
                        name: "terminal".into(),
                        kind: ToolKind::Other,
                        title: styr_core::ipc::WAITING_IN_TERMINAL.into(),
                        input: serde_json::json!({ "screen": p.detail }),
                        locations: vec![],
                    }
                } else if from_screen.kind != ToolKind::Other
                    || summary.agent == AgentKind::Claude
                    || self.mode() == crate::policy::Mode::Team
                    // A night's session: only what the screen itself says (the
                    // night refuses what it can't read), never an older tool.
                    || self.explore.session(&summary.id).is_some()
                {
                    from_screen
                } else {
                    self.terminals
                        .lock()
                        .last_tool
                        .get(&summary.id)
                        .cloned()
                        .unwrap_or(from_screen)
                };
                let options: Vec<PermissionOption> = p
                    .options
                    .iter()
                    .enumerate()
                    .map(|(i, label)| PermissionOption {
                        id: format!("opt-{i}"),
                        kind: option_kind(label),
                        label: label.clone(),
                    })
                    .collect();
                let request = RequestId::generate();
                self.terminals.lock().on_screen.insert(
                    launch.to_owned(),
                    ScreenPermission {
                        request: request.clone(),
                        menu_id,
                        session: summary.id.clone(),
                        prompt: p.clone(),
                        options: options.clone(),
                        mapping_readable: !p.options.is_empty(),
                        confirmed_at: Instant::now(),
                        checked_at: None,
                        answer_submitted: None,
                        gone_since: None,
                    },
                );
                if let Some(prev) = prev {
                    self.dismiss_screen_permission(&prev);
                }
                tracing::info!(session = %summary.id, title = %p.title, "permission menu on screen");
                let recorded = self.ingest_screen_request(
                    &summary.id,
                    &native_of(&summary),
                    EventKind::PermissionRequested {
                        request: request.clone(),
                        call: None,
                        tool,
                        reason: (!p.options.is_empty()).then(|| p.title.clone()),
                        options,
                        expires_at_ms: None,
                        decided_by: None,
                        command_comparison: None,
                    },
                );
                if !matches!(recorded, Ok(true)) {
                    self.terminals.release_screen_request(&summary.id, &request);
                    self.pump_terminal(&summary.id);
                }
                recorded?;
            }
            // Only Codex redraws its box (and an older wrapper misreads it meanwhile);
            // other agents' menus close as soon as they leave the screen.
            (None, Some(prev))
                if !prev.prompt.options.is_empty()
                    && prev.answer_submitted.is_none()
                    && prev.checked_at.is_none()
                    && self.request_open(&prev.session, &prev.request)
                    && self
                        .summary(&prev.session)
                        .ok()
                        .flatten()
                        .is_some_and(|s| s.agent == styr_core::ids::AgentKind::Codex) =>
            {
                if let Some(e) = self.terminals.lock().on_screen.get_mut(launch) {
                    if e.gone_since.is_none() {
                        e.gone_since = Some(std::time::Instant::now());
                        return Ok(true);
                    }
                }
            }
            (None, Some(prev)) => {
                self.dismiss_screen_permission(&prev);
            }
            (None, None) => {}
        }
        let picker_gone = self
            .terminals
            .lock()
            .blocked_without_card
            .remove(launch)
            .is_some();
        if picker_gone {
            for session in self.terminals.sessions_of(launch) {
                self.notify_session_changed(&session);
                self.pump_terminal(&session);
            }
        }
        Ok(false)
    }

    /// Before wrappers could recheck menus directly, they already knew how to
    /// return a screen snapshot. Only use it after agent activity asked for one.
    pub(crate) fn recheck_legacy_terminal_menu(self: &Arc<Self>, launch: &str, text: &str) {
        let _menu = self
            .terminals
            .menu_gate
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let Some(screen) = ({
            let g = self.terminals.lock();
            (g.levels.get(launch).copied().unwrap_or_default() < WRAPPER_LEVEL_MENU_RECHECK)
                .then(|| {
                    g.on_screen
                        .get(launch)
                        .filter(|p| p.checked_at.is_some())
                        .cloned()
                })
                .flatten()
        }) else {
            return;
        };
        // Codex can redraw with neither its footer nor a complete menu visible.
        // Its command (or comparable dialog text on older wrappers) is evidence
        // that this snapshot still belongs to the same menu.
        if styr_core::terminal_menu::waiting_dialog(text).is_some()
            || styr_core::codex_menu::detect_codex_prompt(text).is_some()
            || styr_core::agy_menu::detect_agy_prompt(text).is_some()
            || same_dialog(&screen.prompt.detail, text)
        {
            if let Some(current) = self.terminals.lock().on_screen.get_mut(launch) {
                current.confirmed_at = Instant::now();
            }
            return;
        }
        self.dismiss_screen_permission(&screen);
    }

    /// A readable menu reported gone `MENU_GONE_AFTER` ago: close its card if it
    /// didn't come back meanwhile.
    pub fn menu_still_gone(self: &Arc<Self>, launch: &str) {
        let _menu = self
            .terminals
            .menu_gate
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let prev = self.terminals.lock().on_screen.get(launch).cloned();
        let Some(prev) = prev else { return };
        if !prev
            .gone_since
            .is_some_and(|t| t.elapsed() >= MENU_GONE_AFTER - std::time::Duration::from_millis(200))
        {
            return;
        }
        self.dismiss_screen_permission(&prev);
    }

    fn dismiss_screen_permission(self: &Arc<Self>, p: &ScreenPermission) {
        let dispatched = self
            .terminals
            .lock()
            .menu_outcomes
            .values()
            .any(|answer| answer.dispatched && answer.permission.request == p.request);
        if dispatched {
            self.terminals
                .release_screen_request(&p.session, &p.request);
            self.notify_session_changed(&p.session);
            self.pump_terminal(&p.session);
        } else if self.close_screen_permission(p, Resolver::Terminal).is_err() {
            // The queue is already released. Retry the history write independently.
            let daemon = Arc::downgrade(self);
            let p = p.clone();
            if let Ok(runtime) = tokio::runtime::Handle::try_current() {
                runtime.spawn(async move {
                    for _ in 0..3 {
                        tokio::time::sleep(Duration::from_secs(1)).await;
                        let Some(daemon) = daemon.upgrade() else {
                            return;
                        };
                        if daemon
                            .close_screen_permission(&p, Resolver::Terminal)
                            .is_ok()
                        {
                            return;
                        }
                    }
                });
            }
        }
    }

    fn close_screen_permission(&self, p: &ScreenPermission, by: Resolver) -> anyhow::Result<()> {
        self.persist_menu_resolution(
            &p.session,
            &p.request,
            PermissionOutcome::Cancelled,
            by,
            ResolutionWrite::default(),
        )?;
        Ok(())
    }

    /// Send an on-screen menu answer and wait for confirmation when supported.
    /// `None` if `request` isn't an on-screen menu.
    pub async fn resolve_screen_permission(
        self: &Arc<Self>,
        session: &SessionId,
        request: &RequestId,
        option: &str,
        device: DeviceId,
        interactive: bool,
        audit: Option<AuditEntry>,
        decided_by: Option<PermissionDecision>,
    ) -> Option<anyhow::Result<PermissionAnswer>> {
        if is_fallback_key(option) {
            return Some(Err(anyhow::anyhow!(
                "Use the agent's terminal controls to press that key."
            )));
        }
        let (attempt, reply) = {
            let _menu = self
                .terminals
                .menu_gate
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            let open = self.request_open(session, request);
            if interactive {
                let tool = self
                    .terminals
                    .lock()
                    .on_screen
                    .values()
                    .find(|p| &p.request == request && &p.session == session)
                    .map(|p| menu_tool(&p.prompt))?;
                if let Err(error) = self.authorize_screen_answer(&device, session, &tool) {
                    return Some(Err(error));
                }
            }
            let mut g = self.terminals.lock();
            let (l, p) = g
                .on_screen
                .iter_mut()
                .find(|(_, p)| &p.request == request && &p.session == session)?;
            if p.answer_submitted.is_some() || !open || p.gone_since.is_some() {
                return Some(Err(anyhow::anyhow!(
                    "that menu is gone or already has an answer"
                )));
            }
            if !p.mapping_readable {
                return Some(Err(anyhow::anyhow!(
                    "Styrman can't verify that option. Use the agent's terminal."
                )));
            }
            let Some(index) = p.options.iter().position(|o| o.id == option) else {
                return Some(Err(anyhow::anyhow!(
                    "'{option}' is not an option of that request"
                )));
            };
            let Some(answer) = p.answer_for(index) else {
                return Some(Err(anyhow::anyhow!(
                    "Styrman can't verify that option. Use the agent's terminal."
                )));
            };
            let option = p.options[index].clone();
            let attempt = RequestId::generate();
            let (launch, perm) = (l.clone(), p.clone());
            let menu_id = perm.menu_id.clone();
            g.on_screen
                .get_mut(&launch)
                .expect("current menu")
                .answer_submitted = Some(attempt.clone());
            let (send, reply) = oneshot::channel();
            let expires_at_ms = styr_core::event::now_ms() + MENU_ANSWER_TIMEOUT.as_millis() as i64;
            g.menu_outcomes.insert(
                attempt.clone(),
                PendingMenuOutcome {
                    permission: perm,
                    dispatched: false,
                    saved: SavedMenuAnswer {
                        launch: launch.clone(),
                        session: session.clone(),
                        request: request.clone(),
                        option,
                        device,
                        audit,
                        decided_by,
                        confirmed: false,
                        interactive,
                        menu_id: menu_id.clone(),
                        expires_at_ms,
                        abandoned: false,
                        late: false,
                    },
                    reply: Some(send),
                },
            );
            Terminals::offer_menu_answer(
                &mut g,
                &launch,
                request,
                TerminalAction::AnswerMenu {
                    menu_id,
                    attempt: attempt.clone(),
                    answer,
                    expires_at_ms,
                },
            );
            (attempt, reply)
        };
        let daemon = Arc::downgrade(self);
        tokio::spawn(async move {
            tokio::time::sleep(MENU_ANSWER_TIMEOUT).await;
            if let Some(daemon) = daemon.upgrade() {
                daemon.expire_menu_answer(&attempt);
            }
        });
        Some(reply.await.unwrap_or_else(|_| {
            Err(anyhow::anyhow!(
                "The terminal menu closed before your answer was confirmed."
            ))
        }))
    }

    fn expire_menu_answer(self: &Arc<Self>, attempt: &RequestId) {
        let _menu = self
            .terminals
            .menu_gate
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let mut g = self.terminals.lock();
        let Some(pending) = g.menu_outcomes.get_mut(attempt) else {
            return;
        };
        if pending.saved.confirmed {
            if let Some(reply) = pending.reply.take() {
                let _ = reply.send(Err(anyhow::anyhow!(
                    "The terminal sent your answer. Styrman is still saving it."
                )));
            }
            return;
        }
        let retire_at = pending.dispatched.then_some(pending.saved.expires_at_ms);
        let message = if retire_at.is_some() {
            "The terminal didn't confirm your answer. Check whether it took effect before trying again."
        } else {
            "The terminal didn't confirm your answer. Try again if the menu is still open."
        };
        let launch = pending.saved.launch.clone();
        if g.menu_answer_queued(&launch, attempt) {
            g.menu_answers.remove(&launch);
        }
        drop(g);
        self.fail_menu_answer(&launch, attempt, anyhow::anyhow!(message));
        if let Some(expires_at_ms) = retire_at {
            self.retire_menu_dispatch(attempt.clone(), expires_at_ms);
        }
    }

    fn fail_menu_answer(&self, launch: &str, attempt: &RequestId, error: anyhow::Error) {
        let pending = self.terminals.lock().menu_outcomes.remove(attempt);
        if let Some(pending) = pending {
            self.release_menu_answer(launch, &pending.permission, attempt);
            if let Some(reply) = pending.reply {
                let _ = reply.send(Err(error));
            }
        }
    }

    /// The request can be retried while its menu is still visible. If it has
    /// gone, wait for the other dispatched attempts before closing its card.
    fn release_menu_answer(&self, launch: &str, perm: &ScreenPermission, attempt: &RequestId) {
        let mut g = self.terminals.lock();
        if let Some(p) = g
            .on_screen
            .get_mut(launch)
            .filter(|p| p.request == perm.request)
        {
            if p.answer_submitted.as_ref() == Some(attempt) {
                p.answer_submitted = None;
            }
        } else if !g.awaiting_menu_outcome(&perm.request) {
            drop(g);
            // Styrman closed the vanished menu after the dispatch failed.
            if let Err(error) = self.close_screen_permission(perm, Resolver::Daemon) {
                tracing::warn!(%error, request = %perm.request, "could not close terminal menu");
            }
        }
    }

    pub fn finish_menu_answer(
        self: &Arc<Self>,
        launch: &str,
        attempt: &RequestId,
        outcome: TerminalMenuOutcome,
    ) -> anyhow::Result<()> {
        let _menu = self
            .terminals
            .menu_gate
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let key = format!("{MENU_ANSWER_PREFIX}{attempt}");
        let Some(mut saved) = self.saved_menu_answer(&key)?.filter(|s| s.launch == launch) else {
            return Ok(());
        };
        if !saved.confirmed && outcome != TerminalMenuOutcome::Sent {
            self.drop_menu_dispatch(&key)?;
            let message = if outcome == TerminalMenuOutcome::StaleMenu {
                "The terminal menu changed before your answer was sent."
            } else {
                "The terminal couldn't apply your answer. Try again or answer in the terminal."
            };
            self.fail_menu_answer(launch, attempt, anyhow::anyhow!(message));
            return Ok(());
        }
        let first_confirmation = !saved.confirmed;
        if first_confirmation {
            saved.confirmed = true;
            // The wrapper says "sent" only if it wrote before any key typed in
            // the terminal (otherwise the menu is stale), so the phone answered.
            // Judged from the journal alone: a restart or a timeout task that
            // hasn't run yet must not change the answer.
            let now = styr_core::event::now_ms();
            let grace = MENU_LATE_SENT_GRACE.as_millis() as i64;
            saved.late = (saved.abandoned || now >= saved.expires_at_ms)
                && now <= saved.expires_at_ms.saturating_add(grace);
            if let Some(audit) = &mut saved.audit {
                audit.at_ms = styr_core::event::now_ms();
            }
            // Journal the observed PTY write before touching the resolution.
            if !self.save_menu_confirmation(&key, &saved)? {
                return Ok(());
            }
            if let Some(pending) = self.terminals.lock().menu_outcomes.get_mut(attempt) {
                pending.saved.confirmed = true;
            }
        }
        let recorded = match self.persist_menu_resolution(
            &saved.session,
            &saved.request,
            saved.outcome(),
            Resolver::Phone(saved.device),
            ResolutionWrite::menu(saved.audit.as_ref(), &key, saved.decided_by).late(saved.late),
        ) {
            Ok(recorded) => recorded,
            Err(error) => {
                if first_confirmation {
                    self.retry_menu_confirmation(launch.to_owned(), attempt.clone());
                }
                return Err(error);
            }
        };
        let suggestion = if saved.interactive && recorded {
            self.note_permission_answer(&saved.session, &saved.request, &saved.option.id)
        } else {
            None
        };
        let pending = {
            let mut g = self.terminals.lock();
            g.recovering_menu_answers.remove(attempt);
            g.menu_outcomes.remove(attempt)
        };
        if let Some(pending) = pending {
            if let Some(reply) = pending.reply {
                let result = if recorded {
                    Ok(PermissionAnswer {
                        confirmed: true,
                        suggestion,
                    })
                } else {
                    Err(anyhow::anyhow!(
                        "The terminal sent your answer after the request closed. Check the agent's terminal."
                    ))
                };
                let _ = reply.send(result);
            }
        }
        Ok(())
    }

    pub(crate) fn recover_menu_answers(
        self: &Arc<Self>,
        answers: Vec<(RequestId, SavedMenuAnswer)>,
    ) {
        for (attempt, mut answer) in answers {
            if !answer.confirmed {
                answer.abandoned = true;
                let key = format!("{MENU_ANSWER_PREFIX}{attempt}");
                if let Err(error) = self.save_menu_confirmation(&key, &answer) {
                    tracing::warn!(%error, %attempt, "could not mark terminal handoff abandoned");
                }
                self.retire_menu_dispatch(attempt, answer.expires_at_ms);
            } else if let Err(error) =
                self.finish_menu_answer(&answer.launch, &attempt, TerminalMenuOutcome::Sent)
            {
                tracing::warn!(%error, %attempt, "could not recover terminal confirmation");
                let launch = answer.launch.clone();
                self.terminals
                    .lock()
                    .recovering_menu_answers
                    .insert(attempt.clone(), answer);
                self.retry_menu_confirmation(launch, attempt);
            }
        }
    }

    fn retry_menu_confirmation(self: &Arc<Self>, launch: String, attempt: RequestId) {
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let daemon = Arc::downgrade(self);
        runtime.spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_secs(1)).await;
                let Some(daemon) = daemon.upgrade() else {
                    break;
                };
                match daemon.finish_menu_answer(&launch, &attempt, TerminalMenuOutcome::Sent) {
                    Ok(()) => break,
                    Err(error) => tracing::warn!(%error, %attempt, "retrying menu confirmation"),
                }
            }
        });
    }

    fn retire_menu_dispatch(self: &Arc<Self>, attempt: RequestId, expires_at_ms: i64) {
        let retention = MENU_OUTCOME_RETENTION.as_millis() as i64;
        let remaining = expires_at_ms
            .saturating_add(retention)
            .saturating_sub(styr_core::event::now_ms())
            .min(retention + MENU_ANSWER_TIMEOUT.as_millis() as i64);
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            let daemon = Arc::downgrade(self);
            let deadline =
                tokio::time::Instant::now() + Duration::from_millis(remaining.max(0) as u64);
            runtime.spawn(async move {
                tokio::time::sleep_until(deadline).await;
                if let Some(daemon) = daemon.upgrade() {
                    daemon.prune_menu_dispatch(&attempt);
                }
            });
        } else if remaining <= 0 {
            self.prune_menu_dispatch(&attempt);
        }
    }

    fn prune_menu_dispatch(&self, attempt: &RequestId) {
        let _menu = self
            .terminals
            .menu_gate
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let key = format!("{MENU_ANSWER_PREFIX}{attempt}");
        let result = self.saved_menu_answer(&key).and_then(|answer| {
            if answer.is_some_and(|answer| !answer.confirmed) {
                self.drop_menu_dispatch(&key)?;
            }
            Ok(())
        });
        if let Err(error) = result {
            tracing::warn!(%error, %attempt, "could not retire unconfirmed terminal handoff");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use styr_core::event::EventSource;

    /// A linked terminal that went away for good counts as gone; an attached
    /// one, or a session without a terminal, doesn't.
    #[test]
    fn an_unreadable_glimpse_of_the_same_dialog_is_the_same_dialog() {
        let menu = "Reason: Allow creating the requested local commit?\n$ git commit a.py -m 'x'";
        let screen = "  Would you like to run the following command?\n\n  Reason: Allow creating the requested local commit?\n\n  $ git commit a.py -m 'x'\n\u{2193}\n  Press enter to confirm";
        assert!(super::same_dialog(menu, screen));
        // The command on one line in the menu, wrapped on the screen.
        let wrapped = "  $ git -c user.name=me -c\n  user.email=me@x.org commit\n  a.py b.py\n\u{203a} 1. Yes, proceed (y)";
        assert!(super::same_dialog(
            "$ git -c user.name=me -c user.email=me@x.org commit a.py b.py",
            wrapped
        ));
        assert!(!super::same_dialog(
            menu,
            "  Reason: Something else entirely here\n  Press enter"
        ));
    }

    #[test]
    fn a_terminal_that_went_away_is_gone() {
        let t = Terminals::default();
        let s = SessionId::from("S");
        assert!(
            !t.wrapper_gone_for(&s, Duration::ZERO),
            "no terminal: not for this check"
        );
        t.link(&s, "L");
        assert!(
            !t.wrapper_gone_for(&s, Duration::from_secs(60)),
            "just linked"
        );
        assert!(
            t.wrapper_gone_for(&s, Duration::ZERO),
            "detached past the limit"
        );
        let rx = t.attach("L");
        assert!(!t.wrapper_gone_for(&s, Duration::ZERO), "attached now");
        assert!(t.is_live(&s));
        // Its process exits (the agent quit at its folder-trust question, say):
        // the open request is dropped, and that isn't a live wrapper any more.
        drop(rx);
        assert!(
            t.wrapper_gone_for(&s, Duration::ZERO),
            "its request went away"
        );
        assert!(
            !t.wrapper_gone_for(&s, Duration::from_secs(60)),
            "within the grace"
        );
    }

    /// A name given while the wrapper is busy waits for its next attach.
    #[test]
    fn a_title_waits_for_the_wrapper() {
        let t = Terminals::default();
        t.set_title("L", "Mouse figures");
        let mut rx = t.attach("L");
        assert_eq!(
            rx.try_recv().ok(),
            Some(TerminalAction::Title("Mouse figures".into()))
        );
        // Attached and waiting: it goes straight out.
        let mut rx = t.attach("L");
        t.set_title("L", "");
        assert_eq!(
            rx.try_recv().ok(),
            Some(TerminalAction::Title(String::new()))
        );
    }

    fn p(t: &str) -> QueuedPrompt {
        QueuedPrompt::new(t, "phone".into(), Some(format!("id-{t}")))
    }

    #[test]
    fn deliver_then_claim() {
        let t = Terminals::default();
        let s = SessionId::from("S");
        t.link(&s, "L");
        assert!(t.is_live(&s), "freshly linked counts as live");
        t.enqueue(&s, p("one"));
        assert!(!t.try_deliver(&s, true), "no wrapper attached yet");
        let mut rx = t.attach("L");
        assert!(t.try_deliver(&s, true));
        assert_eq!(rx.try_recv().unwrap(), TerminalAction::Type("one".into()));
        let got = t.claim_typed(&s, "  one ").unwrap();
        assert_eq!(
            (got.device, got.id),
            (DeviceId::from("phone"), Some("id-one".into()))
        );
        assert_eq!(t.claim_typed(&s, "one"), None, "claimed once");
    }

    #[test]
    fn idle_terminal_batches_queued_prompts_and_keeps_each_id() {
        let t = Terminals::default();
        let s = SessionId::from("S");
        t.link(&s, "L");
        t.enqueue(&s, p("first"));
        t.enqueue(&s, p("second"));
        let mut rx = t.attach("L");
        assert!(t.try_deliver(&s, true));
        assert_eq!(
            rx.try_recv().unwrap(),
            TerminalAction::Type("first\n\nsecond".into())
        );
        let typed = t.claim_typed(&s, "first\n\nsecond").unwrap();
        assert_eq!(typed.parts, vec![p("first"), p("second")]);
        assert!(t.queued(&s).is_empty());
    }

    #[test]
    fn a_long_paste_comes_back_wrapped_and_is_still_ours() {
        let t = Terminals::default();
        let s = SessionId::from("S");
        t.link(&s, "L");
        let long = "Task: build a state-level, evidence-graded cell-type atlas.\n\nWhy. About 700 analyses.";
        t.enqueue(&s, p(long));
        let _rx = t.attach("L");
        assert!(t.try_deliver(&s, true));
        let wrapped =
            format!("<pasted_content id=\"2487\">\n{long}\n</pasted_content id=\"2487\">");
        assert_eq!(
            t.claim_typed(&s, &wrapped).and_then(|p| p.id),
            Some(format!("id-{long}"))
        );
        // A short one must match exactly: "ok" is in every other message.
        let t = Terminals::default();
        t.link(&s, "L");
        t.enqueue(&s, p("ok"));
        let _rx = t.attach("L");
        assert!(t.try_deliver(&s, true));
        assert_eq!(t.claim_typed(&s, "ok, and also this"), None);
    }

    #[test]
    fn nothing_is_typed_into_the_agents_own_dialog() {
        let t = Terminals::default();
        let s = SessionId::from("S");
        t.link(&s, "L");
        let _rx = t.attach("L");
        t.dialog_shown(&s);
        t.enqueue(&s, p("Sorry just go"));
        assert!(
            !t.try_deliver(&s, true),
            "the dialog would take it as its answer"
        );
        t.dialog_closing(&s, Duration::from_millis(50));
        assert!(!t.try_deliver(&s, true), "it's still closing");
        std::thread::sleep(Duration::from_millis(80));
        assert!(t.try_deliver(&s, true), "closed by now");
    }

    #[test]
    fn a_vanished_wrapper_keeps_the_prompt() {
        let t = Terminals::default();
        let s = SessionId::from("S");
        t.link(&s, "L");
        drop(t.attach("L"));
        t.enqueue(&s, p("x"));
        assert!(!t.try_deliver(&s, true));
        assert_eq!(t.take_queued(&s), Some(p("x")));
    }

    fn on_screen(t: &Terminals, launch: &str, request: &RequestId) {
        t.lock().on_screen.insert(
            launch.to_owned(),
            ScreenPermission {
                request: request.clone(),
                menu_id: None,
                session: SessionId::from("S"),
                prompt: TerminalPrompt {
                    title: "Run?".into(),
                    detail: String::new(),
                    options: vec!["Yes".into(), "No".into()],
                    selected: 0,
                    keys: Vec::new(),
                },
                options: vec![],
                mapping_readable: false,
                confirmed_at: Instant::now(),
                checked_at: None,
                answer_submitted: None,
                gone_since: None,
            },
        );
    }

    #[test]
    fn a_waiting_selection_never_lands_in_another_menu() {
        let t = Terminals::default();
        let first = RequestId::generate();
        on_screen(&t, "L", &first);
        Terminals::offer_menu_answer(
            &mut t.lock(),
            "L",
            &first,
            TerminalAction::PressKeys(vec!["enter".into()]),
        );
        // The menu goes away before the wrapper comes back: the answer goes with it.
        t.release_screen_request(&SessionId::from("S"), &first);
        assert!(t.lock().menu_answers.is_empty());

        // Replaced by another menu while the answer waits: not selected in the new one.
        on_screen(&t, "L", &first);
        Terminals::offer_menu_answer(
            &mut t.lock(),
            "L",
            &first,
            TerminalAction::PressKeys(vec!["enter".into()]),
        );
        let second = RequestId::generate();
        on_screen(&t, "L", &second);
        let mut rx = t.attach("L");
        assert!(rx.try_recv().is_err(), "nothing sent");
        assert!(t.lock().menu_answers.is_empty());
    }

    #[test]
    fn a_selection_waits_for_the_wrapper() {
        let t = Terminals::default();
        let r = RequestId::generate();
        on_screen(&t, "L", &r);
        Terminals::offer_menu_answer(
            &mut t.lock(),
            "L",
            &r,
            TerminalAction::PressKeys(vec!["down".into()]),
        );
        let mut rx = t.attach("L");
        assert_eq!(
            rx.try_recv().unwrap(),
            TerminalAction::PressKeys(vec!["down".into()])
        );

        // A mode change waits for the wrapper too, after any menu answer.
        t.set_mode("L", "plan");
        let mut rx = t.attach("L");
        assert_eq!(rx.try_recv().unwrap(), TerminalAction::Mode("plan".into()));
        assert!(t.note_mode("L", Some("plan".into())));
        assert!(!t.note_mode("L", Some("plan".into())), "unchanged");

        // Quitting goes before anything else still waiting.
        t.set_mode("L", "auto");
        t.end("L");
        let mut rx = t.attach("L");
        assert_eq!(rx.try_recv().unwrap(), TerminalAction::End);
        assert!(
            t.lock().mode_sets.is_empty(),
            "a mode change after quitting is dropped"
        );
    }

    fn shown(d: &Daemon, launch: &str) -> (RequestId, Vec<String>) {
        let g = d.terminals.lock();
        let p = &g.on_screen[launch];
        (
            p.request.clone(),
            p.options.iter().map(|o| o.label.clone()).collect(),
        )
    }

    fn menu(detail: &str) -> TerminalPrompt {
        TerminalPrompt {
            title: "Waiting".into(),
            detail: detail.into(),
            options: vec![],
            selected: 0,
            keys: Vec::new(),
        }
    }

    #[test]
    fn recorded_claude_computer_use_menu_has_arrow_choices() {
        let screen = include_str!("../tests/fixtures/claude-computer-use-menu.txt");
        use styr_core::terminal_menu::claude_arrow_prompt;
        let parse = |screen: &str| {
            let lines: Vec<_> = screen.lines().collect();
            claude_arrow_prompt(&lines).unwrap()
        };
        let prompt = parse(screen);
        assert_eq!(prompt.title, "Turn on computer use?");
        assert_eq!(prompt.options, ["Not now", "Turn off", "Turn on"]);
        assert_eq!(prompt.selected, 0);
        let moved = screen
            .replace("  ❯ Not now", "    Not now")
            .replace("    Turn off", "  ❯ Turn off");
        let changed = parse(&moved);
        assert_eq!(changed.selected, 1);
        assert_eq!(changed.options, prompt.options);
        assert_eq!(changed.detail, prompt.detail);

        let d = Daemon::open(crate::store::Store::open_in_memory().unwrap(), vec![]).unwrap();
        let session = d
            .set_sharing(&NativeSessionRef::new(AgentKind::Claude, "cl"), true)
            .unwrap();
        d.terminals.link(&session, "L");
        d.terminal_prompt("L", Some(prompt), Some(RequestId::generate()))
            .unwrap();
        assert_eq!(shown(&d, "L").1, ["Not now", "Turn off", "Turn on"]);
        assert_eq!(
            d.terminals.lock().on_screen["L"].answer_for(2),
            Some(TerminalMenuAnswer::Select { index: 2 })
        );
    }

    #[tokio::test]
    async fn activity_retries_a_menu_check_after_missing_a_screen_confirmation() {
        let d = Daemon::open(crate::store::Store::open_in_memory().unwrap(), vec![]).unwrap();
        let (_, session, _) = report_run_menu(&d);
        d.terminals.note_level("L", WRAPPER_LEVEL_MENU_RECHECK);
        d.terminals.note_menu_activity(&session);
        assert_eq!(
            d.attach_terminal("L", false).await,
            Some(TerminalAction::CheckMenu)
        );
        {
            let mut g = d.terminals.lock();
            let screen = g.on_screen.get_mut("L").unwrap();
            screen.confirmed_at -= MENU_RECHECK_AFTER;
            screen.checked_at = screen.checked_at.map(|at| at - MENU_RECHECK_AFTER);
        }
        let mut attached = d.terminals.attach("L");
        d.terminals.note_menu_activity(&session);
        assert_eq!(attached.try_recv().unwrap(), TerminalAction::CheckMenu);
    }

    #[tokio::test(start_paused = true)]
    async fn failed_menu_resolution_releases_screen_and_pumps_the_queue() {
        let home = tempfile::tempdir().unwrap();
        let db = home.path().join("test.sqlite");
        let d = Daemon::open(crate::store::Store::open(&db).unwrap(), vec![]).unwrap();
        let session = d
            .set_sharing(&NativeSessionRef::new(AgentKind::Claude, "cl"), true)
            .unwrap();
        d.terminals.link(&session, "L");
        d.terminal_prompt("L", Some(menu("Unknown question\nEnter to select")), None)
            .unwrap();
        let (request, _) = shown(&d, "L");
        d.terminals
            .enqueue(&session, p("queued before storage failed"));
        let mut attached = d.terminals.attach("L");
        let conn = rusqlite::Connection::open(&db).unwrap();
        conn.execute_batch(
            "CREATE TRIGGER reject_menu_close BEFORE INSERT ON events
            WHEN NEW.kind = 'permission_resolved'
            BEGIN SELECT RAISE(ABORT, 'fixture write failure'); END;",
        )
        .unwrap();

        d.terminal_prompt("L", None, None).unwrap();
        assert!(!d.terminals.menu_blocks(&session));
        assert!(resolution_events(&d, &session, &request).is_empty());
        assert_eq!(
            attached.try_recv().unwrap(),
            TerminalAction::Type("queued before storage failed".into())
        );

        conn.execute_batch("DROP TRIGGER reject_menu_close")
            .unwrap();
        tokio::time::sleep(Duration::from_secs(2)).await;
        assert_eq!(
            resolution_events(&d, &session, &request),
            [PermissionOutcome::Cancelled]
        );
    }

    #[test]
    fn ambiguous_picker_blocks_delivery_without_raising_a_permission_card() {
        let d = Daemon::open(crate::store::Store::open_in_memory().unwrap(), vec![]).unwrap();
        let native = NativeSessionRef::new(AgentKind::Claude, "picker");
        let session = d.set_sharing(&native, true).unwrap();
        d.terminals.link(&session, "L");
        d.terminal_prompt_report("L", None, None, true).unwrap();
        assert!(d.session_view(&native).unwrap().open_requests.is_empty());
        assert!(d.terminals.menu_blocks(&session));

        d.terminals.enqueue(&session, p("queued in the picker"));
        let mut attached = d.terminals.attach("L");
        assert!(!d.pump_terminal(&session));
        assert!(attached.try_recv().is_err());

        d.terminal_prompt_report("L", None, None, false).unwrap();
        assert!(!d.terminals.menu_blocks(&session));
        assert_eq!(
            attached.try_recv().unwrap(),
            TerminalAction::Type("queued in the picker".into())
        );
    }

    #[tokio::test]
    async fn legacy_wrapper_snapshot_closes_a_menu_after_activity() {
        let d = Daemon::open(crate::store::Store::open_in_memory().unwrap(), vec![]).unwrap();
        let (_, session, request) = report_run_menu(&d);
        d.terminals.note_level("L", WRAPPER_LEVEL_MENU_OUTCOME);
        d.terminals.note_menu_activity(&session);
        assert_eq!(
            d.attach_terminal("L", false).await,
            Some(TerminalAction::WatchScreen)
        );
        assert!(d.request_open(&session, &request));
        d.recheck_legacy_terminal_menu("L", "Working…\n");
        assert!(!d.request_open(&session, &request));
        assert!(!d.terminals.menu_blocks(&session));
    }

    /// The unreadable menu's text changes every report (a timer): one card, not a
    /// new one (and a cancelled one) every 5 s.
    #[test]
    fn an_unreadable_menu_with_changing_text_stays_one_card() {
        let d = Daemon::open(crate::store::Store::open_in_memory().unwrap(), vec![]).unwrap();
        let native = NativeSessionRef::new(styr_core::ids::AgentKind::Claude, "cl");
        let sid = d.set_sharing(&native, true).unwrap();
        d.terminals.link(&sid, "L");
        d.terminal_prompt(
            "L",
            Some(menu("Which colour should the boat be?\n(12s)")),
            None,
        )
        .unwrap();
        let (first, _) = shown(&d, "L");
        for secs in [17, 22, 27] {
            let text = format!("Which colour should the boat be?\n({secs}s)");
            d.terminal_prompt("L", Some(menu(&text)), None).unwrap();
            assert_eq!(shown(&d, "L").0, first);
        }
    }

    #[tokio::test]
    async fn a_dropped_question_with_reordered_labels_requires_the_terminal() {
        let d = Daemon::open(crate::store::Store::open_in_memory().unwrap(), vec![]).unwrap();
        let native = NativeSessionRef::new(styr_core::ids::AgentKind::Claude, "cl");
        let sid = d.set_sharing(&native, true).unwrap();
        d.terminals.link(&sid, "L");
        let tool = ToolInfo {
            name: "AskUserQuestion".into(),
            kind: ToolKind::Other,
            title: "Asks".into(),
            input: serde_json::json!({"questions": [{"question": "Colour?",
                "options": [{"label": "Red"}, {"label": "Blue"}]}]}),
            locations: vec![],
        };
        d.terminals.note_tool(&sid, &tool);
        d.terminal_prompt(
            "L",
            Some(menu("Colour?\n1. Blue\n2. Red\n3. Chat about this")),
            None,
        )
        .unwrap();
        let (request, labels) = shown(&d, "L");
        assert!(labels.is_empty());
        let r = d
            .resolve_screen_permission(&sid, &request, "opt-1", "phone".into(), false, None, None)
            .await;
        assert!(
            r.unwrap()
                .unwrap_err()
                .to_string()
                .contains("agent's terminal")
        );
        let mut rx = d.terminals.attach("L");
        assert!(rx.try_recv().is_err());
        assert!(resolution_events(&d, &sid, &request).is_empty());
    }

    #[tokio::test]
    async fn a_menu_is_answered_once() {
        let d = Daemon::open(crate::store::Store::open_in_memory().unwrap(), vec![]).unwrap();
        let (_, session, request) = report_run_menu(&d);
        let first = d.answer_permission(&session, &request, "opt-0", "phone".into());
        tokio::pin!(first);
        assert!(futures_util::poll!(&mut first).is_pending());
        assert!(
            d.answer_permission(&session, &request, "opt-1", "watch".into())
                .await
                .is_err()
        );
        let Some(TerminalAction::AnswerMenu {
            attempt, answer, ..
        }) = d.attach_terminal("L", false).await
        else {
            panic!("expected the first answer");
        };
        assert_eq!(answer, TerminalMenuAnswer::Select { index: 0 });
        d.finish_menu_answer("L", &attempt, TerminalMenuOutcome::Sent)
            .unwrap();
        assert!(first.await.is_ok());
        let mut rx = d.terminals.attach("L");
        assert!(rx.try_recv().is_err(), "no second keypress");
    }

    #[tokio::test]
    async fn legacy_wrappers_keep_readable_menu_answers_unconfirmed_and_skip_learning() {
        use crate::daemon::learn::{decision_key, repo_root};
        use crate::store::Store;

        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("test.sqlite");
        let store = Store::open(&db_path).unwrap();
        let d = Daemon::open(Store::open(&db_path).unwrap(), vec![]).unwrap();
        let mut update =
            SessionUpdate::for_native(NativeSessionRef::new(AgentKind::Codex, "legacy"));
        update.cwd = Some(dir.path().into());
        let (session, _) = d
            .ingest(
                &update,
                EventSource::Daemon,
                vec![EventKind::SharingChanged { shared: true }],
            )
            .unwrap();
        d.terminals.link(&session, "L");
        for level in [0, 4, 5] {
            d.terminals.note_level("L", level);
            for keyed in [false, true] {
                let prompt = TerminalPrompt {
                    title: "Run?".into(),
                    detail: format!("$ cargo test fixture_{level}_{keyed}"),
                    options: vec!["Yes, proceed".into(), "No, cancel".into()],
                    selected: 1,
                    keys: if keyed {
                        vec!["y".into(), "esc".into()]
                    } else {
                        vec![]
                    },
                };
                let repo = repo_root(dir.path());
                let (kind, key) = decision_key(&menu_tool(&prompt), &repo).unwrap();
                d.terminal_prompt("L", Some(prompt), None).unwrap();
                let (request, labels) = shown(&d, "L");
                assert_eq!(labels, ["Yes, proceed", "No, cancel"]);
                let answer = d.answer_permission(&session, &request, "opt-0", "phone".into());
                tokio::pin!(answer);
                assert!(futures_util::poll!(&mut answer).is_pending());
                assert!(resolution_events(&d, &session, &request).is_empty());
                let expected = if keyed {
                    styr_core::ipc::Response::PressKeys {
                        keys: vec!["y".into()],
                    }
                } else {
                    styr_core::ipc::Response::SelectOption { index: 0 }
                };
                assert_eq!(
                    d.handle(styr_core::ipc::Request::AttachTerminal {
                        launch_id: "L".into(),
                        agent: None,
                        cwd: None,
                        level,
                    })
                    .await,
                    expected
                );
                assert!(answer.await.unwrap().is_none());
                assert_eq!(
                    resolution_events(&d, &session, &request),
                    [PermissionOutcome::SentUnconfirmed {
                        option: "opt-0".into()
                    }]
                );
                assert!(
                    store
                        .decision_counts(&repo.to_string_lossy(), &kind, &key)
                        .unwrap()
                        .is_none()
                );
                assert!(
                    d.answer_permission(&session, &request, "opt-1", "watch".into())
                        .await
                        .is_err()
                );
            }
        }
    }

    #[tokio::test]
    async fn legacy_screen_text_can_supply_an_ordered_menu() {
        let d = Daemon::open(crate::store::Store::open_in_memory().unwrap(), vec![]).unwrap();
        let native = NativeSessionRef::new(AgentKind::Codex, "legacy-screen");
        let session = d.set_sharing(&native, true).unwrap();
        d.terminals.link(&session, "L");
        d.terminals.note_level("L", 5);
        d.terminal_prompt("L", Some(menu(
            "Would you like to run the following command?\n\n  $ touch fixture.txt\n\n› 1. Yes, proceed (y)\n  2. No, and tell Codex what to do differently (esc)\n\n  Press enter to confirm or esc to cancel",
        )), None).unwrap();
        let (request, labels) = shown(&d, "L");
        assert_eq!(labels.len(), 2);
        let answer = d.answer_permission(&session, &request, "opt-1", "phone".into());
        tokio::pin!(answer);
        assert!(futures_util::poll!(&mut answer).is_pending());
        assert_eq!(
            d.attach_terminal("L", false).await,
            Some(TerminalAction::Select(1))
        );
        assert!(answer.await.is_ok());
        assert_eq!(
            resolution_events(&d, &session, &request),
            [PermissionOutcome::SentUnconfirmed {
                option: "opt-1".into()
            }]
        );
    }

    #[tokio::test]
    async fn a_replaced_menu_drops_its_queued_literal_key() {
        let d = Daemon::open(crate::store::Store::open_in_memory().unwrap(), vec![]).unwrap();
        let native = NativeSessionRef::new(AgentKind::Codex, "codex");
        let session = d.set_sharing(&native, true).unwrap();
        d.terminals.link(&session, "L");
        d.terminals.note_level("L", WRAPPER_LEVEL_MENU_OUTCOME);
        let prompt = TerminalPrompt {
            title: "Trust this hook?".into(),
            detail: "PreToolUse hook: first".into(),
            options: vec!["Trust this hook".into(), "Back".into()],
            selected: 0,
            keys: vec!["t".into(), "esc".into()],
        };
        d.terminal_prompt("L", Some(prompt.clone()), Some(RequestId::generate()))
            .unwrap();
        let first = shown(&d, "L").0;
        let answer = d.answer_permission(&session, &first, "opt-0", "phone".into());
        tokio::pin!(answer);
        assert!(futures_util::poll!(&mut answer).is_pending());
        assert!(d.request_open(&session, &first));

        d.terminal_prompt("L", None, None).unwrap();
        let next_menu = RequestId::generate();
        d.terminal_prompt(
            "L",
            Some(TerminalPrompt {
                detail: "PreToolUse hook: second".into(),
                ..prompt
            }),
            Some(next_menu.clone()),
        )
        .unwrap();
        let second = shown(&d, "L").0;
        assert_ne!(first, second);
        assert!(answer.await.unwrap_err().contains("menu closed"));
        assert!(!d.request_open(&session, &first));
        assert!(d.request_open(&session, &second));

        assert!(
            d.terminals.lock().menu_answers.is_empty(),
            "A's key must not reach B"
        );
        let answer = d.answer_permission(&session, &second, "opt-1", "phone".into());
        tokio::pin!(answer);
        assert!(futures_util::poll!(&mut answer).is_pending());
        let TerminalAction::AnswerMenu {
            menu_id,
            attempt,
            answer: action,
            ..
        } = d.attach_terminal("L", false).await.unwrap()
        else {
            panic!("expected B's answer");
        };
        assert_eq!(menu_id, Some(next_menu));
        assert_eq!(action, TerminalMenuAnswer::Key { key: "esc".into() });
        d.finish_menu_answer("L", &attempt, TerminalMenuOutcome::Sent)
            .unwrap();
        assert!(answer.await.is_ok());
    }

    #[tokio::test]
    async fn agy_indexed_menu_answers_are_recorded_and_learned_only_when_sent() {
        use crate::daemon::learn::{decision_key, repo_root};
        use crate::store::Store;

        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("test.sqlite");
        let store = Store::open(&db_path).unwrap();
        let d = Daemon::open(Store::open(&db_path).unwrap(), vec![]).unwrap();
        let mut update =
            SessionUpdate::for_native(NativeSessionRef::new(AgentKind::Antigravity, "agy"));
        update.cwd = Some(dir.path().into());
        let (session, _) = d
            .ingest(
                &update,
                EventSource::Daemon,
                vec![EventKind::SharingChanged { shared: true }],
            )
            .unwrap();
        d.terminals.link(&session, "L");
        d.terminals.note_level("L", WRAPPER_LEVEL_MENU_OUTCOME);
        let prompt = TerminalPrompt {
            title: "Run?".into(),
            detail: "$ cargo test".into(),
            options: vec!["Yes, proceed".into(), "No, cancel".into()],
            selected: 1,
            keys: vec![],
        };
        let repo = repo_root(dir.path());
        let (kind, key) = decision_key(&menu_tool(&prompt), &repo).unwrap();
        let counts = || {
            store
                .decision_counts(&repo.to_string_lossy(), &kind, &key)
                .unwrap()
        };
        let menu_id = RequestId::generate();
        d.terminal_prompt("L", Some(prompt), Some(menu_id.clone()))
            .unwrap();
        let request = shown(&d, "L").0;
        for outcome in [
            TerminalMenuOutcome::Failed,
            TerminalMenuOutcome::StaleMenu,
            TerminalMenuOutcome::Sent,
        ] {
            let answer = d.answer_permission(&session, &request, "opt-0", "phone".into());
            tokio::pin!(answer);
            assert!(futures_util::poll!(&mut answer).is_pending());
            let TerminalAction::AnswerMenu {
                menu_id: actual,
                attempt,
                answer: action,
                ..
            } = d.attach_terminal("L", false).await.unwrap()
            else {
                panic!("expected an indexed menu answer");
            };
            assert_eq!(actual.as_ref(), Some(&menu_id));
            assert_eq!(action, TerminalMenuAnswer::Select { index: 0 });
            assert!(d.request_open(&session, &request));
            assert!(counts().is_none());
            // A retry of the outcome report cannot record or learn the same answer twice.
            for _ in 0..2 {
                d.finish_menu_answer("L", &attempt, outcome).unwrap();
            }
            let sent = outcome == TerminalMenuOutcome::Sent;
            assert_eq!(answer.await.is_ok(), sent);
            assert_eq!(d.request_open(&session, &request), !sent);
            let resolutions: Vec<_> = d
                .events(&session, 0, 100)
                .unwrap()
                .into_iter()
                .filter_map(|e| match e.kind {
                    EventKind::PermissionResolved {
                        request: id,
                        outcome,
                        by,
                        ..
                    } if id == request => Some((outcome, by)),
                    _ => None,
                })
                .collect();
            assert_eq!(
                resolutions,
                if sent {
                    vec![(
                        PermissionOutcome::Selected {
                            option: "opt-0".into(),
                            kind: OptionKind::AllowOnce,
                        },
                        Resolver::Phone("phone".into()),
                    )]
                } else {
                    vec![]
                }
            );
            assert_eq!(counts().map(|counts| counts.allows), sent.then_some(1));
        }
    }

    fn report_run_menu(d: &Arc<Daemon>) -> (NativeSessionRef, SessionId, RequestId) {
        let native = NativeSessionRef::new(AgentKind::Codex, "codex");
        let session = d.set_sharing(&native, true).unwrap();
        d.terminals.link(&session, "L");
        d.terminals.note_level("L", WRAPPER_LEVEL_MENU_OUTCOME);
        d.terminal_prompt(
            "L",
            Some(TerminalPrompt {
                title: "Run?".into(),
                detail: "$ cargo test".into(),
                options: vec!["Yes, proceed".into(), "No, cancel".into()],
                selected: 0,
                keys: vec![],
            }),
            Some(RequestId::generate()),
        )
        .unwrap();
        (native, session, shown(d, "L").0)
    }

    fn resolution_events(
        d: &Daemon,
        session: &SessionId,
        id: &RequestId,
    ) -> Vec<PermissionOutcome> {
        d.events(session, 0, 100)
            .unwrap()
            .into_iter()
            .filter_map(|ev| match ev.kind {
                EventKind::PermissionResolved {
                    request, outcome, ..
                } if &request == id => Some(outcome),
                _ => None,
            })
            .collect()
    }

    #[tokio::test]
    async fn a_menu_the_phone_answered_is_not_asked_again_while_it_is_still_drawn() {
        let d = Daemon::open(crate::store::Store::open_in_memory().unwrap(), vec![]).unwrap();
        let (_, session, request) = report_run_menu(&d);
        let (prompt, menu_id) = {
            let g = d.terminals.lock();
            (g.on_screen["L"].prompt.clone(), g.on_screen["L"].menu_id.clone())
        };
        let answer = d.answer_permission(&session, &request, "opt-0", "phone".into());
        tokio::pin!(answer);
        assert!(futures_util::poll!(&mut answer).is_pending());
        let TerminalAction::AnswerMenu { attempt, .. } =
            d.attach_terminal("L", false).await.unwrap()
        else {
            panic!("expected the answer");
        };
        d.finish_menu_answer("L", &attempt, TerminalMenuOutcome::Sent)
            .unwrap();
        assert!(answer.await.is_ok());
        assert!(!d.terminals.lock().on_screen.contains_key("L"));

        // The screen still draws the menu (same id): no second card.
        d.terminal_prompt("L", Some(prompt.clone()), menu_id.clone())
            .unwrap();
        assert!(!d.terminals.lock().on_screen.contains_key("L"));
        // The agent clears and redraws the menu at once: not a new question either
        // for an ordinary menu (same id) ...
        d.terminal_prompt("L", None, None).unwrap();
        d.terminal_prompt("L", Some(prompt.clone()), menu_id.clone())
            .unwrap();
        assert!(!d.terminals.lock().on_screen.contains_key("L"));
        // ... while a different menu is a new card.
        let mut other = prompt.clone();
        other.detail = "$ rm -rf build".into();
        d.terminal_prompt("L", Some(other), Some(RequestId::generate()))
            .unwrap();
        assert!(d.terminals.lock().on_screen.contains_key("L"));
    }

    #[tokio::test]
    async fn a_redrawn_trust_question_with_a_new_id_is_not_asked_twice() {
        let d = Daemon::open(crate::store::Store::open_in_memory().unwrap(), vec![]).unwrap();
        let native = NativeSessionRef::new(AgentKind::Claude, "claude");
        let session = d.set_sharing(&native, true).unwrap();
        d.terminals.link(&session, "L");
        d.terminals.note_level("L", WRAPPER_LEVEL_MENU_OUTCOME);
        let trust = TerminalPrompt {
            title: "Do you trust this folder?".into(),
            detail: "/Users/me/x".into(),
            options: vec!["No, exit".into(), "Yes, I trust this folder".into()],
            selected: 1,
            keys: vec![],
        };
        d.terminal_prompt("L", Some(trust.clone()), Some(RequestId::generate()))
            .unwrap();
        let request = shown(&d, "L").0;
        let answer = d.answer_permission(&session, &request, "opt-1", "phone".into());
        tokio::pin!(answer);
        assert!(futures_util::poll!(&mut answer).is_pending());
        let TerminalAction::AnswerMenu { attempt, .. } =
            d.attach_terminal("L", false).await.unwrap()
        else {
            panic!("expected the answer");
        };
        d.finish_menu_answer("L", &attempt, TerminalMenuOutcome::Sent)
            .unwrap();
        assert!(answer.await.is_ok());
        // Cleared for a moment, drawn again under a new id: the same question.
        d.terminal_prompt("L", None, None).unwrap();
        d.terminal_prompt("L", Some(trust), Some(RequestId::generate()))
            .unwrap();
        assert!(!d.terminals.lock().on_screen.contains_key("L"));
    }

    #[tokio::test]
    async fn an_answered_menu_still_there_after_the_grace_is_asked_again() {
        let d = Daemon::open(crate::store::Store::open_in_memory().unwrap(), vec![]).unwrap();
        let (_, session, request) = report_run_menu(&d);
        let (prompt, menu_id) = {
            let g = d.terminals.lock();
            (g.on_screen["L"].prompt.clone(), g.on_screen["L"].menu_id.clone())
        };
        let answer = d.answer_permission(&session, &request, "opt-0", "phone".into());
        tokio::pin!(answer);
        assert!(futures_util::poll!(&mut answer).is_pending());
        let TerminalAction::AnswerMenu { attempt, .. } =
            d.attach_terminal("L", false).await.unwrap()
        else {
            panic!("expected the answer");
        };
        d.finish_menu_answer("L", &attempt, TerminalMenuOutcome::Sent)
            .unwrap();
        assert!(answer.await.is_ok());
        // The key never took: after the grace the menu is asked about again.
        if let Some(answered) = d.terminals.lock().answered_menus.get_mut("L") {
            answered.at = Instant::now() - ANSWERED_MENU_GRACE - Duration::from_secs(1);
        }
        d.terminal_prompt("L", Some(prompt), menu_id).unwrap();
        assert!(d.terminals.lock().on_screen.contains_key("L"));
    }

    #[tokio::test(start_paused = true)]
    async fn a_queued_answer_can_be_retried_after_its_confirmation_times_out() {
        let d = Daemon::open(crate::store::Store::open_in_memory().unwrap(), vec![]).unwrap();
        let (_, session, request) = report_run_menu(&d);
        let first = d
            .answer_permission(&session, &request, "opt-0", "phone".into())
            .await;
        assert!(first.unwrap_err().contains("didn't confirm"));
        assert!(d.request_open(&session, &request));
        assert!(
            d.terminals.lock().menu_answers.is_empty(),
            "the expired answer was dropped"
        );

        let second = d.answer_permission(&session, &request, "opt-1", "phone".into());
        tokio::pin!(second);
        assert!(futures_util::poll!(&mut second).is_pending());
        let TerminalAction::AnswerMenu {
            attempt, answer, ..
        } = d.attach_terminal("L", false).await.unwrap()
        else {
            panic!("expected retry");
        };
        assert_eq!(answer, TerminalMenuAnswer::Select { index: 1 });
        d.finish_menu_answer("L", &attempt, TerminalMenuOutcome::Sent)
            .unwrap();
        assert!(second.await.is_ok());
    }

    #[tokio::test]
    async fn a_queued_answer_cannot_attach_after_turn_end_or_unsharing() {
        for unshare in [false, true] {
            let d = Daemon::open(crate::store::Store::open_in_memory().unwrap(), vec![]).unwrap();
            let (native, session, request) = report_run_menu(&d);
            let answer = d.answer_permission(&session, &request, "opt-0", "phone".into());
            tokio::pin!(answer);
            assert!(futures_util::poll!(&mut answer).is_pending());
            if unshare {
                d.terminals.note_level("L", 5);
                d.set_sharing(&native, false).unwrap();
            } else {
                d.ingest(
                    &SessionUpdate::for_native(native),
                    EventSource::Hook,
                    vec![EventKind::TurnEnded {
                        turn: None,
                        reason: styr_core::event::TurnEndReason::Interrupted,
                        last_message: None,
                    }],
                )
                .unwrap();
            }
            assert!(d.terminals.lock().menu_answers.is_empty());
            assert!(answer.await.is_err());
            assert!(!d.request_open(&session, &request));
            assert_eq!(
                resolution_events(&d, &session, &request),
                [PermissionOutcome::Cancelled]
            );
        }
    }

    #[tokio::test]
    async fn events_review_a_still_visible_menu_gets_a_new_request_after_resharing() {
        for identified in [false, true] {
            let d = Daemon::open(crate::store::Store::open_in_memory().unwrap(), vec![]).unwrap();
            let (native, session, _) = report_run_menu(&d);
            let prompt = d.terminals.lock().on_screen["L"].prompt.clone();
            let menu_id = identified.then(RequestId::generate);
            d.terminal_prompt("L", Some(prompt.clone()), menu_id.clone())
                .unwrap();
            let first = shown(&d, "L").0;

            d.set_sharing(&native, false).unwrap();
            d.terminal_prompt("L", Some(prompt.clone()), menu_id.clone())
                .unwrap();
            assert!(!d.terminals.lock().on_screen.contains_key("L"));
            assert_eq!(
                resolution_events(&d, &session, &first),
                [PermissionOutcome::Cancelled]
            );
            d.set_sharing(&native, true).unwrap();
            d.terminal_prompt("L", Some(prompt.clone()), menu_id.clone())
                .unwrap();
            let new = shown(&d, "L").0;
            assert_ne!(first, new);
            assert!(d.request_open(&session, &new));
            assert!(
                d.answer_permission(&session, &first, "opt-0", "phone".into())
                    .await
                    .is_err()
            );
            d.terminal_prompt("L", Some(prompt), menu_id).unwrap();
            assert_eq!(shown(&d, "L").0, new);
        }
    }

    #[tokio::test]
    async fn an_identical_menu_with_a_new_id_rejects_delayed_taps_on_the_old_request() {
        let d = Daemon::open(crate::store::Store::open_in_memory().unwrap(), vec![]).unwrap();
        let (_, session, request) = report_run_menu(&d);
        let prompt = d.terminals.lock().on_screen["L"].prompt.clone();
        assert!(d.terminal_prompt("L", None, None).unwrap());
        let new_id = RequestId::generate();
        d.terminal_prompt("L", Some(prompt), Some(new_id.clone()))
            .unwrap();
        let (replacement, _) = shown(&d, "L");
        assert_ne!(replacement, request);
        assert!(
            d.answer_permission(&session, &request, "opt-0", "phone".into())
                .await
                .is_err()
        );
        assert_eq!(
            resolution_events(&d, &session, &request),
            [PermissionOutcome::Cancelled]
        );

        let answer = d.answer_permission(&session, &replacement, "opt-1", "phone".into());
        tokio::pin!(answer);
        assert!(futures_util::poll!(&mut answer).is_pending());
        let Some(TerminalAction::AnswerMenu {
            menu_id,
            attempt,
            answer: action,
            ..
        }) = d.attach_terminal("L", false).await
        else {
            panic!("expected an answer to the new request");
        };
        assert_eq!(menu_id, Some(new_id));
        assert_eq!(action, TerminalMenuAnswer::Select { index: 1 });
        d.finish_menu_answer("L", &attempt, TerminalMenuOutcome::Sent)
            .unwrap();
        assert!(answer.await.is_ok());
    }

    #[tokio::test]
    async fn a_short_unreadable_glimpse_keeps_the_card_without_authorizing_input() {
        let d = Daemon::open(crate::store::Store::open_in_memory().unwrap(), vec![]).unwrap();
        let (_, session, _) = report_run_menu(&d);
        let mut prompt = d.terminals.lock().on_screen["L"].prompt.clone();
        prompt.detail = "$ ls".into();
        let id = RequestId::generate();
        d.terminal_prompt("L", Some(prompt.clone()), Some(id.clone()))
            .unwrap();
        let (request, _) = shown(&d, "L");
        assert!(d.terminal_prompt("L", None, None).unwrap());
        d.terminal_prompt(
            "L",
            Some(menu("Run?\n $ ls\n ↓")),
            Some(RequestId::generate()),
        )
        .unwrap();
        assert_eq!(shown(&d, "L").0, request);
        assert!(
            d.answer_permission(&session, &request, "opt-0", "phone".into())
                .await
                .is_err()
        );
        d.terminal_prompt("L", Some(prompt), Some(id)).unwrap();
        assert_eq!(shown(&d, "L").0, request);
    }

    #[tokio::test]
    async fn an_observed_close_drops_the_queued_key_for_a_legacy_menu() {
        let d = Daemon::open(crate::store::Store::open_in_memory().unwrap(), vec![]).unwrap();
        let (_, session, _) = report_run_menu(&d);
        d.terminals.note_level("L", 5);
        let prompt = TerminalPrompt {
            title: "Trust this hook?".into(),
            detail: "PreToolUse hook: first".into(),
            options: vec!["Trust this hook".into(), "Back".into()],
            selected: 0,
            keys: vec!["t".into(), "esc".into()],
        };
        d.terminal_prompt("L", Some(prompt.clone()), None).unwrap();
        let (request, _) = shown(&d, "L");
        let answer = d.answer_permission(&session, &request, "opt-0", "phone".into());
        tokio::pin!(answer);
        assert!(futures_util::poll!(&mut answer).is_pending());
        assert!(!d.terminal_prompt("L", None, None).unwrap());
        d.terminal_prompt("L", Some(prompt), None).unwrap();
        assert_ne!(shown(&d, "L").0, request);
        assert!(answer.await.is_err());
        assert!(d.terminals.lock().menu_answers.is_empty());
    }

    #[tokio::test]
    async fn a_modern_menu_answer_cannot_be_downgraded_at_attach() {
        let d = Daemon::open(crate::store::Store::open_in_memory().unwrap(), vec![]).unwrap();
        let (_, session, request) = report_run_menu(&d);
        let answer = d.answer_permission(&session, &request, "opt-0", "phone".into());
        tokio::pin!(answer);
        assert!(futures_util::poll!(&mut answer).is_pending());
        d.terminals.note_level("L", 5);
        assert!(d.attach_terminal("L", false).await.is_none());
        assert!(answer.await.is_err());
        assert!(d.request_open(&session, &request));
        assert!(resolution_events(&d, &session, &request).is_empty());
    }

    #[tokio::test]
    async fn a_confirmed_codex_menu_releases_queued_prompts_when_it_disappears() {
        let d = Daemon::open(crate::store::Store::open_in_memory().unwrap(), vec![]).unwrap();
        let (_, session, request) = report_run_menu(&d);
        let answer = d.answer_permission(&session, &request, "opt-0", "phone".into());
        tokio::pin!(answer);
        assert!(futures_util::poll!(&mut answer).is_pending());
        let Some(TerminalAction::AnswerMenu { attempt, .. }) = d.attach_terminal("L", false).await
        else {
            panic!("expected an answer");
        };
        d.terminals.enqueue(&session, p("queued prompt"));
        d.finish_menu_answer("L", &attempt, TerminalMenuOutcome::Sent)
            .unwrap();
        assert!(answer.await.is_ok());
        assert!(
            !d.terminal_prompt("L", None, None).unwrap(),
            "a confirmed menu skips grace"
        );
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(1), d.attach_terminal("L", false))
                .await
                .unwrap(),
            Some(TerminalAction::Type("queued prompt".into())),
        );
    }

    #[tokio::test]
    async fn a_claude_folder_change_retires_the_queued_answer_before_poll() {
        let d = Daemon::open(crate::store::Store::open_in_memory().unwrap(), vec![]).unwrap();
        let native = NativeSessionRef::new(AgentKind::Claude, "claude");
        let session = d.set_sharing(&native, true).unwrap();
        d.terminals.link(&session, "L");
        d.terminals.note_level("L", WRAPPER_LEVEL_MENU_OUTCOME);
        let first = TerminalPrompt {
            title: "Do you trust this folder?".into(),
            detail: "/Users/me/x".into(),
            options: vec!["Yes, proceed".into(), "No, exit".into()],
            selected: 0,
            keys: vec![],
        };
        d.terminal_prompt("L", Some(first.clone()), Some(RequestId::generate()))
            .unwrap();
        let (request, _) = shown(&d, "L");
        let answer = d.answer_permission(&session, &request, "opt-0", "phone".into());
        tokio::pin!(answer);
        assert!(futures_util::poll!(&mut answer).is_pending());
        d.terminal_prompt(
            "L",
            Some(TerminalPrompt {
                detail: "/Users/me/y".into(),
                ..first
            }),
            Some(RequestId::generate()),
        )
        .unwrap();
        assert_ne!(shown(&d, "L").0, request);
        assert!(answer.await.is_err());
        assert_eq!(
            resolution_events(&d, &session, &request),
            [PermissionOutcome::Cancelled]
        );
        let mut wrapper = d.terminals.attach("L");
        assert!(wrapper.try_recv().is_err());
    }

    #[tokio::test(start_paused = true)]
    async fn a_lost_outcome_can_reconcile_the_original_write_after_the_old_deadline() {
        let d = Daemon::open(crate::store::Store::open_in_memory().unwrap(), vec![]).unwrap();
        let (_, session, request) = report_run_menu(&d);
        let answer = d.answer_permission(&session, &request, "opt-0", "phone".into());
        tokio::pin!(answer);
        assert!(futures_util::poll!(&mut answer).is_pending());
        let Some(TerminalAction::AnswerMenu { attempt, .. }) = d.attach_terminal("L", false).await
        else {
            panic!("expected a dispatched answer");
        };
        assert!(
            answer
                .await
                .unwrap_err()
                .contains("Check whether it took effect")
        );
        tokio::time::advance(Duration::from_secs(30)).await;
        assert!(d.request_open(&session, &request));
        d.finish_menu_answer("other launch", &attempt, TerminalMenuOutcome::Sent)
            .unwrap();
        assert!(resolution_events(&d, &session, &request).is_empty());
        for _ in 0..2 {
            d.finish_menu_answer("L", &attempt, TerminalMenuOutcome::Sent)
                .unwrap();
        }
        assert!(
            matches!(resolution_events(&d, &session, &request).as_slice(),
            [PermissionOutcome::Selected { option, .. }] if option == "opt-0")
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_lost_attach_reply_releases_the_card_and_retires_its_dispatch() {
        let d = Daemon::open(crate::store::Store::open_in_memory().unwrap(), vec![]).unwrap();
        let (_, session, request) = report_run_menu(&d);
        let first = d.answer_permission(&session, &request, "opt-0", "phone".into());
        tokio::pin!(first);
        assert!(futures_util::poll!(&mut first).is_pending());
        let Some(TerminalAction::AnswerMenu { attempt: lost, .. }) =
            d.attach_terminal("L", false).await
        else {
            panic!("expected the reply that gets lost");
        };
        assert!(first.await.is_err());
        let retry = d.answer_permission(&session, &request, "opt-1", "watch".into());
        tokio::pin!(retry);
        assert!(futures_util::poll!(&mut retry).is_pending());
        let Some(TerminalAction::AnswerMenu { attempt, .. }) = d.attach_terminal("L", false).await
        else {
            panic!("expected a new handoff");
        };
        assert_ne!(attempt, lost);
        d.finish_menu_answer("L", &attempt, TerminalMenuOutcome::Sent)
            .unwrap();
        assert!(retry.await.is_ok());
        tokio::time::advance(MENU_OUTCOME_RETENTION + MENU_ANSWER_TIMEOUT).await;
        tokio::task::yield_now().await;
        assert!(
            d.saved_menu_answer(&format!("{MENU_ANSWER_PREFIX}{lost}"))
                .unwrap()
                .is_none()
        );
    }

    #[tokio::test]
    async fn a_late_menu_confirmation_is_kept_after_dismissal_but_never_resolves_twice() {
        for turn_ended in [false, true] {
            let d = Daemon::open(crate::store::Store::open_in_memory().unwrap(), vec![]).unwrap();
            let (native, session, request) = report_run_menu(&d);
            let answer = d.answer_permission(&session, &request, "opt-0", "phone".into());
            tokio::pin!(answer);
            assert!(futures_util::poll!(&mut answer).is_pending());
            let TerminalAction::AnswerMenu { attempt, .. } =
                d.attach_terminal("L", false).await.unwrap()
            else {
                panic!("expected menu answer");
            };
            assert!(d.request_open(&session, &request));
            d.terminal_prompt("L", None, None).unwrap();
            assert!(resolution_events(&d, &session, &request).is_empty());
            if turn_ended {
                d.ingest(
                    &SessionUpdate::for_native(native),
                    EventSource::Hook,
                    vec![EventKind::TurnEnded {
                        turn: None,
                        reason: styr_core::event::TurnEndReason::Interrupted,
                        last_message: None,
                    }],
                )
                .unwrap();
            }
            d.finish_menu_answer("L", &attempt, TerminalMenuOutcome::Sent)
                .unwrap();
            let resolutions = resolution_events(&d, &session, &request);
            assert_eq!(resolutions.len(), 1);
            assert_eq!(resolutions[0] == PermissionOutcome::Cancelled, turn_ended);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_confirmed_menu_answer_retries_persistence_after_the_phone_leaves() {
        use styr_core::audit::AuditKind;
        use crate::store::Store;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.sqlite");
        let d = Daemon::open(Store::open(&path).unwrap(), vec![]).unwrap();
        let conn = rusqlite::Connection::open(&path).unwrap();
        let (_, session, request) = report_run_menu(&d);
        let audit = AuditEntry::new(AuditKind::Deny, "opt-1")
            .device("phone")
            .person("owner")
            .session(session.to_string());
        {
            let answer = d.answer_permission_with_audit(
                &session,
                &request,
                "opt-1",
                "phone".into(),
                Some(audit),
            );
            tokio::pin!(answer);
            assert!(futures_util::poll!(&mut answer).is_pending());
        }
        let TerminalAction::AnswerMenu { attempt, .. } =
            d.attach_terminal("L", false).await.unwrap()
        else {
            panic!("expected menu answer");
        };
        conn.execute_batch("CREATE TRIGGER reject_selection BEFORE INSERT ON events
            WHEN NEW.kind = 'permission_resolved' AND json_extract(NEW.body, '$.outcome.outcome') = 'selected'
            BEGIN SELECT RAISE(ABORT, 'fixture write failure'); END;").unwrap();
        assert!(
            d.finish_menu_answer("L", &attempt, TerminalMenuOutcome::Sent)
                .is_err()
        );
        assert!(d.request_open(&session, &request));
        let reader = Store::open(&path).unwrap();
        assert!(
            reader
                .audit_entries(0, 10, Some("owner"))
                .unwrap()
                .is_empty()
        );
        conn.execute_batch("DROP TRIGGER reject_selection").unwrap();
        // The daemon retries the saved confirmation without another wrapper report.
        tokio::time::sleep(Duration::from_secs(2)).await;
        assert!(!d.request_open(&session, &request));
        d.finish_menu_answer("L", &attempt, TerminalMenuOutcome::Sent)
            .unwrap();
        let audits = reader.audit_entries(0, 10, Some("owner")).unwrap();
        assert_eq!(audits.len(), 1);
        assert_eq!(audits[0].kind, AuditKind::Deny);
        assert_eq!(audits[0].device_id.as_deref(), Some("phone"));
        assert!(
            matches!(resolution_events(&d, &session, &request).as_slice(), [PermissionOutcome::Selected { option, .. }] if option == "opt-1")
        );
    }

    #[tokio::test(start_paused = true)]
    async fn startup_retries_a_failed_confirmation_through_claim_clear_and_learning() {
        use crate::daemon::learn::{decision_key, repo_root};
        use crate::store::Store;
        use styr_core::audit::AuditKind;
        use styr_core::team::ClaimKind;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.sqlite");
        let open = || Daemon::open(Store::open(&path).unwrap(), vec![]).unwrap();
        let d = open();
        let conn = rusqlite::Connection::open(&path).unwrap();
        let (native, session, request) = report_run_menu(&d);
        let mut update = SessionUpdate::for_native(native);
        update.cwd = Some(dir.path().into());
        d.ingest(&update, EventSource::Daemon, vec![]).unwrap();
        let repo = repo_root(dir.path());
        let tool = menu_tool(&d.terminals.lock().on_screen["L"].prompt);
        let (kind, key) = decision_key(&tool, &repo).unwrap();
        let reader = Store::open(&path).unwrap();
        reader
            .upsert_claim(
                ClaimKind::Session,
                session.as_str(),
                "owner",
                "Owner",
                styr_core::event::now_ms(),
                None,
            )
            .unwrap();
        let audit = AuditEntry::new(AuditKind::Deny, "opt-1").person("owner");
        {
            let answer = d.answer_permission_with_audit(
                &session,
                &request,
                "opt-1",
                "phone".into(),
                Some(audit),
            );
            tokio::pin!(answer);
            assert!(futures_util::poll!(&mut answer).is_pending());
        }
        let Some(TerminalAction::AnswerMenu { attempt, .. }) = d.attach_terminal("L", false).await
        else {
            panic!("expected a dispatched answer");
        };
        conn.execute_batch("CREATE TRIGGER reject_selection BEFORE INSERT ON events
            WHEN NEW.kind = 'permission_resolved' AND json_extract(NEW.body, '$.outcome.outcome') = 'selected'
            BEGIN SELECT RAISE(ABORT, 'fixture write failure'); END;").unwrap();
        assert!(
            d.finish_menu_answer("L", &attempt, TerminalMenuOutcome::Sent)
                .is_err()
        );
        assert!(resolution_events(&d, &session, &request).is_empty());
        drop(d);
        // A bad journal row and a still-failing selection must not prevent startup.
        conn.execute(
            "INSERT INTO meta(key, value) VALUES (?1, 'invalid')",
            [format!("{MENU_ANSWER_PREFIX}invalid")],
        )
        .unwrap();
        let d = open();
        assert!(d.request_open(&session, &request));
        assert!(resolution_events(&d, &session, &request).is_empty());
        assert!(
            reader
                .get_claim(ClaimKind::Session, session.as_str())
                .unwrap()
                .is_some()
        );
        assert!(
            reader
                .decision_counts(&repo.to_string_lossy(), &kind, &key)
                .unwrap()
                .is_none()
        );
        conn.execute_batch("DROP TRIGGER reject_selection").unwrap();
        tokio::time::sleep(Duration::from_secs(2)).await;
        assert!(!d.request_open(&session, &request));
        d.finish_menu_answer("L", &attempt, TerminalMenuOutcome::Sent)
            .unwrap();
        assert!(
            matches!(resolution_events(&d, &session, &request).as_slice(),
            [PermissionOutcome::Selected { option, .. }] if option == "opt-1")
        );
        assert_eq!(reader.audit_entries(0, 10, Some("owner")).unwrap().len(), 1);
        assert!(
            reader
                .get_claim(ClaimKind::Session, session.as_str())
                .unwrap()
                .is_none()
        );
        assert_eq!(
            reader
                .decision_counts(&repo.to_string_lossy(), &kind, &key)
                .unwrap()
                .unwrap()
                .denies,
            1
        );
    }

    #[tokio::test]
    async fn a_modern_wrappers_unreadable_claude_question_offers_the_terminal() {
        let d = Daemon::open(crate::store::Store::open_in_memory().unwrap(), vec![]).unwrap();
        let session = d
            .set_sharing(&NativeSessionRef::new(AgentKind::Claude, "cl"), true)
            .unwrap();
        d.terminals.link(&session, "L");
        d.terminals.note_tool(&session, &ToolInfo {
            name: "AskUserQuestion".into(),
            kind: ToolKind::Other,
            title: "Colour?".into(),
            input: serde_json::json!({"questions": [{"options": [{"label": "Red"}, {"label": "Blue"}]}]}),
            locations: vec![],
        });
        d.terminal_prompt(
            "L",
            Some(menu("Colour?\n1. Red\n2. Blue")),
            Some(RequestId::generate()),
        )
        .unwrap();
        let (request, options) = shown(&d, "L");
        assert!(options.is_empty());
        let (tool, _) = d.permission_record(&session, &request).unwrap().unwrap();
        assert_eq!(tool.name, "terminal");
        assert!(d.request_open(&session, &request));
    }

    #[test]
    fn option_kinds_from_labels() {
        assert_eq!(option_kind("Yes, run command"), OptionKind::AllowOnce);
        assert_eq!(
            option_kind(
                "Yes, and always allow in this conversation for commands that start with 'touch'"
            ),
            OptionKind::AllowAlways
        );
        assert_eq!(option_kind("No, cancel"), OptionKind::RejectOnce);
        // Codex's hook menu offers no plain allow, so no one-tap approve picks "Review hooks".
        assert_eq!(option_kind("Review hooks"), OptionKind::Other);
        assert_eq!(option_kind("Back"), OptionKind::Other);
        assert_eq!(option_kind("Trust this hook"), OptionKind::AllowAlways);
        assert_eq!(
            option_kind("Trust all and continue"),
            OptionKind::AllowAlways
        );
        assert_eq!(
            option_kind("Continue without trusting (hooks won't run)"),
            OptionKind::RejectOnce
        );
        // agy's labels (from its program): lasting grants are not "allow once".
        assert_eq!(
            option_kind("Yes, I trust this folder"),
            OptionKind::AllowAlways
        );
        assert_eq!(
            option_kind("Yes, grant permission for git (Persist to settings.json)"),
            OptionKind::AllowAlways
        );
        assert_eq!(
            option_kind("Yes, grant permission for git in this conversation"),
            OptionKind::AllowAlways
        );
        assert_eq!(
            option_kind(
                "Yes, and use Auto mode until you exit (auto-approve edits and safe commands)"
            ),
            OptionKind::AllowAlways
        );
        assert_eq!(
            option_kind("Yes, and tell agy what to do next"),
            OptionKind::Other
        );
        assert_eq!(option_kind("Write-in..."), OptionKind::Other);
        assert_eq!(option_kind("Google account"), OptionKind::Other);
        assert_eq!(
            option_kind("No, and always deny git (Persist to settings.json)"),
            OptionKind::RejectAlways
        );
        // Codex's "No" declines and goes back to its input box: still a plain no.
        assert_eq!(
            option_kind("No, and tell Codex what to do differently (esc)"),
            OptionKind::RejectOnce
        );
        assert_eq!(option_kind("Yes, proceed (y)"), OptionKind::AllowOnce);
    }

    /// A dispatched answer to a fresh menu, on a store that can be reopened.
    async fn dispatched(
        path: &std::path::Path,
    ) -> (
        Arc<Daemon>,
        NativeSessionRef,
        SessionId,
        RequestId,
        RequestId,
    ) {
        let d = Daemon::open(crate::store::Store::open(path).unwrap(), vec![]).unwrap();
        let (native, session, request) = report_run_menu(&d);
        {
            let answer = d.answer_permission(&session, &request, "opt-0", "phone".into());
            tokio::pin!(answer);
            assert!(futures_util::poll!(&mut answer).is_pending());
        }
        let Some(TerminalAction::AnswerMenu { attempt, .. }) = d.attach_terminal("L", false).await
        else {
            panic!("expected a dispatched answer");
        };
        (d, native, session, request, attempt)
    }

    /// Move the journaled deadline to `ago_ms` before now.
    fn expired(d: &Daemon, attempt: &RequestId, ago_ms: i64) {
        let key = format!("{MENU_ANSWER_PREFIX}{attempt}");
        let mut saved = d.saved_menu_answer(&key).unwrap().unwrap();
        saved.expires_at_ms = styr_core::event::now_ms() - ago_ms;
        assert!(d.save_menu_confirmation(&key, &saved).unwrap());
    }

    fn turn_interrupted(d: &Daemon, native: &NativeSessionRef) {
        d.ingest(
            &SessionUpdate::for_native(native.clone()),
            EventSource::Hook,
            vec![EventKind::TurnEnded {
                turn: None,
                reason: styr_core::event::TurnEndReason::Interrupted,
                last_message: None,
            }],
        )
        .unwrap();
    }

    fn answered_by_phone(outcomes: &[PermissionOutcome]) -> bool {
        matches!(outcomes,
            [PermissionOutcome::Cancelled, PermissionOutcome::Selected { option, .. }]
            if option == "opt-0")
    }

    #[tokio::test(start_paused = true)]
    async fn a_late_sent_is_judged_by_the_journaled_deadline_across_a_restart() {
        // (restart, how long past the deadline, corrected)
        for (restart, past_ms, corrected) in [
            (true, None, true),
            (true, Some(1_000), true),
            (true, Some(40_000), false),
            // The timeout task hasn't run: the attempt is still pending.
            (false, Some(1_000), true),
            (false, Some(40_000), false),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("test.sqlite");
            let (mut d, native, session, request, attempt) = dispatched(&path).await;
            if let Some(past_ms) = past_ms {
                expired(&d, &attempt, past_ms);
            }
            if restart {
                drop(d);
                d = Daemon::open(crate::store::Store::open(&path).unwrap(), vec![]).unwrap();
            } else {
                d.terminal_prompt("L", None, None).unwrap();
                turn_interrupted(&d, &native);
            }
            assert_eq!(
                resolution_events(&d, &session, &request),
                [PermissionOutcome::Cancelled]
            );
            d.finish_menu_answer("L", &attempt, TerminalMenuOutcome::Sent)
                .unwrap();
            let outcomes = resolution_events(&d, &session, &request);
            assert_eq!(
                answered_by_phone(&outcomes),
                corrected,
                "restart={restart} past={past_ms:?}: {outcomes:?}"
            );
            assert_eq!(outcomes.len(), 1 + usize::from(corrected));
        }
    }

    #[tokio::test(start_paused = true)]
    async fn unsharing_ends_a_cards_correction_even_after_resharing() {
        use styr_core::audit::{AuditEntry, AuditKind};
        for report_while_unshared in [true, false] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("test.sqlite");
            let d = Daemon::open(crate::store::Store::open(&path).unwrap(), vec![]).unwrap();
            let (native, session, request) = report_run_menu(&d);
            {
                let answer = d.answer_permission_with_audit(
                    &session,
                    &request,
                    "opt-0",
                    "phone".into(),
                    Some(AuditEntry::new(AuditKind::Approve, "opt-0").person("owner")),
                );
                tokio::pin!(answer);
                assert!(futures_util::poll!(&mut answer).is_pending());
            }
            let Some(TerminalAction::AnswerMenu { attempt, .. }) =
                d.attach_terminal("L", false).await
            else {
                panic!("expected a dispatched answer");
            };
            expired(&d, &attempt, 1_000);
            let share = |shared| {
                d.ingest(
                    &SessionUpdate::for_native(native.clone()),
                    EventSource::Daemon,
                    vec![EventKind::SharingChanged { shared }],
                )
                .unwrap();
            };
            let report = || {
                d.finish_menu_answer("L", &attempt, TerminalMenuOutcome::Sent)
                    .unwrap();
            };
            share(false);
            if report_while_unshared {
                report();
                share(true);
            } else {
                share(true);
                report();
            }
            assert_eq!(
                resolution_events(&d, &session, &request),
                [PermissionOutcome::Cancelled]
            );
            let reader = crate::store::Store::open(&path).unwrap();
            assert_eq!(reader.audit_entries(0, 10, Some("owner")).unwrap().len(), 1);
        }
    }
}

#[cfg(test)]
mod menu_tool_tests {
    use super::*;

    #[test]
    fn a_codex_menu_is_titled_by_its_command() {
        let p = styr_core::ipc::TerminalPrompt {
            title: "Would you like to run the following command?".into(),
            detail: "Environment: local\nReason: Do you want to allow creating x?\n$ touch x.txt"
                .into(),
            options: vec!["Yes, proceed".into(), "No".into()],
            selected: 0,
            keys: Vec::new(),
        };
        let t = menu_tool(&p);
        assert_eq!(
            (t.kind, t.title.as_str()),
            (ToolKind::Execute, "Run `touch x.txt`")
        );
        let hooks = styr_core::ipc::TerminalPrompt {
            title: "Hooks need review".into(),
            detail: "6 hooks are new or changed.".into(),
            options: vec![],
            selected: 0,
            keys: Vec::new(),
        };
        assert_eq!(menu_tool(&hooks).title, "6 hooks are new or changed.");
        // A file edit, with the destination path wrapped like on a real 100-column screen.
        let edits = styr_core::ipc::TerminalPrompt {
            title: "Would you like to make the following edits?".into(),
            detail: "Description: Apply proposed file edits\nDestination:\n/private/tmp/w/637c37c2/scr\natchpad/cap/notes.txt".into(),
            options: vec!["Yes, proceed".into(), "No".into()],
            selected: 0,
            keys: Vec::new(),
        };
        let t = menu_tool(&edits);
        assert_eq!(
            (t.kind, t.title.as_str()),
            (ToolKind::Edit, "Edit notes.txt")
        );
        assert_eq!(
            t.input["path"],
            "/private/tmp/w/637c37c2/scratchpad/cap/notes.txt"
        );
    }
}
