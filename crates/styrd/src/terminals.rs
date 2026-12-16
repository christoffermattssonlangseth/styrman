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

use crate::daemon::Daemon;
use crate::prompts::QueuedPrompt;
use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use styr_core::SessionStatus;
use styr_core::event::{
    EventKind, EventSource, OptionKind, PermissionOption, PermissionOutcome, Resolver, ToolInfo,
    ToolKind,
};
use styr_core::ids::AgentKind;
use styr_core::ids::{DeviceId, NativeSessionRef, RequestId, SessionId};
use styr_core::ipc::{SessionUpdate, TerminalPrompt};
use tokio::sync::oneshot;

/// A wrapper that hasn't re-attached for this long is considered gone.
const LIVE_GRACE: Duration = Duration::from_secs(15);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TerminalAction {
    Type(String),
    Select(usize),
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

/// An on-screen permission menu turned into a permission request.
#[derive(Debug, Clone)]
struct ScreenPermission {
    request: RequestId,
    session: SessionId,
    prompt: TerminalPrompt,
    options: Vec<PermissionOption>,
    /// The phone already answered it (one answer only, even if two arrive).
    answered: bool,
    /// When the wrapper last said it left the screen. A readable menu is closed
    /// only if it stays gone a few seconds: Codex redraws its box, and an older
    /// wrapper reports "gone" (then an unreadable glimpse) while it does.
    gone_since: Option<std::time::Instant>,
}

/// How long a readable menu must stay gone before its card closes.
pub const MENU_GONE_AFTER: std::time::Duration = std::time::Duration::from_secs(8);

#[derive(Default)]
pub struct Terminals {
    inner: Mutex<Inner>,
    /// Prevent delivery while the daemon persists and moves a cold-cache queue.
    pub(crate) delivery_gate: Mutex<()>,
    pub(crate) saver: crate::prompts::QueueSaver,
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
    /// Menu selections not yet handed to the wrapper, per launch, with the request
    /// (on-screen menu) they answer: dropped if that menu is no longer on screen.
    selects: HashMap<String, (RequestId, usize)>,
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
    /// The last tool the agent announced, per session (to describe a menu).
    last_tool: HashMap<SessionId, ToolInfo>,
    /// The last AskUserQuestion the agent announced, per session: if Claude drops
    /// its hook, the menu on screen still has these options.
    last_question: HashMap<SessionId, ToolInfo>,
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
fn same_dialog(menu_detail: &str, screen: &str) -> bool {
    let flat = |s: &str| s.split_whitespace().collect::<Vec<_>>().join(" ");
    let screen = flat(screen);
    menu_detail
        .lines()
        .map(flat)
        .filter(|l| l.chars().count() >= 12)
        .any(|l| screen.contains(&l))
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

    pub fn note_tool(&self, session: &SessionId, tool: &ToolInfo) {
        let mut g = self.lock();
        if tool.name == "AskUserQuestion" {
            g.last_question.insert(session.clone(), tool.clone());
        }
        g.last_tool.insert(session.clone(), tool.clone());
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
        q.push_back(p);
        let n = q.len();
        self.saver.save(session, "terminal", g.queue.get(session));
        n
    }

    /// Take a queued prompt back (the wrapper is gone; deliver another way).
    pub fn take_queued(&self, session: &SessionId) -> Option<QueuedPrompt> {
        let _delivery = self.delivery_gate.lock().unwrap_or_else(|p| p.into_inner());
        let mut g = self.lock();
        let p = crate::prompts::take_batch(g.queue.get_mut(session)?)?;
        self.saver.save(session, "terminal", g.queue.get(session));
        Some(p)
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
        // A pending menu selection goes out first, then a mode change.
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
        } else if let Some(i) = g.selects.remove(launch).and_then(|(r, i)| {
            // Only into the menu it answers: never a later one.
            g.on_screen
                .get(launch)
                .is_some_and(|p| p.request == r)
                .then_some(i)
        }) {
            let _ = tx.send(TerminalAction::Select(i));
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

    pub fn try_deliver(&self, session: &SessionId, pipeline_idle: bool) -> bool {
        let _delivery = self.delivery_gate.lock().unwrap_or_else(|p| p.into_inner());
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
        if g.closing.contains_key(&launch)
            || !g.held_open(&launch)
            || g.on_screen.contains_key(&launch)
        {
            return false;
        }
        if !pipeline_idle
            && g.queue
                .get(session)
                .and_then(|q| q.front())
                .is_some_and(|p| p.device.as_str() == crate::daemon::pipeline::DEVICE)
        {
            return false;
        }
        let Some(p) = g.queue.get_mut(session).and_then(|q| {
            if pipeline_idle { crate::prompts::take_batch(q) } else { q.pop_front() }
        }) else {
            return false;
        };
        let tx = g.attached.remove(&launch).expect("checked");
        g.last_seen.insert(launch, Instant::now());
        match tx.send(TerminalAction::Type(p.text.clone())) {
            Ok(()) => {
                g.typed.entry(session.clone()).or_default().push_back(p);
                self.saver.save(session, "terminal", g.queue.get(session));
                true
            }
            Err(_) => {
                let q = g.queue.entry(session.clone()).or_default();
                for p in p.into_parts().into_iter().rev() { q.push_front(p); }
                false
            }
        }
    }

    fn select(&self, launch: &str, request: &RequestId, index: usize) {
        let mut g = self.lock();
        // Busy with it, not gone: it stays live until it attaches again.
        g.last_seen.insert(launch.to_owned(), Instant::now());
        let sent = g
            .attached
            .remove(launch)
            .is_some_and(|tx| tx.send(TerminalAction::Select(index)).is_ok());
        if !sent {
            g.selects
                .insert(launch.to_owned(), (request.clone(), index));
        }
    }

    /// The menu `request` left the screen: drop its on-screen entry and any answer
    /// to it still waiting for the wrapper.
    fn menu_gone(&self, launch: &str, request: &RequestId) {
        let mut g = self.lock();
        if g.on_screen
            .get(launch)
            .is_some_and(|p| &p.request == request)
        {
            g.on_screen.remove(launch);
        }
        if g.selects.get(launch).is_some_and(|(r, _)| r == request) {
            g.selects.remove(launch);
        }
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
            g.levels.get(launch).copied().unwrap_or_default() >= 5,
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

    /// Ask the wrapper to quit its agent.
    pub fn end(&self, launch: &str) {
        Self::send_end(&mut self.lock(), launch);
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
        g.selects.remove(launch);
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
        // The agent may hand back the text with its spacing changed.
        let words = |t: &str| t.split_whitespace().collect::<Vec<_>>().join(" ");
        let got = words(text);
        let i = q.iter().position(|p| words(&p.text) == got).or_else(|| {
            q.iter()
                .position(|p| p.text.len() >= 40 && got.contains(&words(&p.text)))
        })?;
        q.remove(i)
    }

    /// The session turned out not to run in its terminal: drop the link and hand
    /// back the prompts that were waiting to be typed for it.
    pub fn unlink(&self, session: &SessionId) -> Vec<QueuedPrompt> {
        let mut g = self.lock();
        g.launch_of.remove(session);
        g.typed.remove(session);
        let back = g.queue.remove(session).map(Vec::from).unwrap_or_default();
        self.saver.save(session, "terminal", None);
        back
    }

    pub fn remove_prompt(&self, session: &SessionId, id: &str) {
        let mut g = self.lock();
        if let Some(queue) = g.queue.get_mut(session) {
            let before = queue.len();
            queue.retain(|p| p.id.as_deref() != Some(id));
            if queue.len() != before {
                self.saver.save(session, "terminal", Some(queue));
            }
        }
    }

    pub(crate) fn has_typed_prompt(&self, session: &SessionId) -> bool {
        self.lock().typed.get(session).is_some_and(|q| !q.is_empty())
    }

    pub fn has_pending_prompt(&self, session: &SessionId) -> bool {
        let g = self.lock();
        g.queue.get(session).is_some_and(|q| !q.is_empty())
            || g.typed.get(session).is_some_and(|q| !q.is_empty())
    }

    /// Drop the prompts waiting to be typed for it (no longer shared).
    pub fn clear_queue(&self, session: &SessionId) {
        if self.lock().queue.remove(session).is_some() {
            self.saver.save(session, "terminal", None);
        }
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
        let mut g = self.lock();
        if let Some(l) = g.launch_of.remove(session) {
            g.on_screen.remove(&l);
        }
        if g.queue.remove(session).is_some() {
            self.saver.save(session, "terminal", None);
        }
        g.typed.remove(session);
        g.last_tool.remove(session);
        g.last_question.remove(session);
    }
}

fn native_of(s: &styr_core::ipc::SessionSummary) -> SessionUpdate {
    SessionUpdate::for_native(NativeSessionRef::new(s.agent, s.native_id.clone()))
}

impl Daemon {
    /// Type the next queued phone prompt into the session's terminal, if it's safe now.
    pub fn pump_terminal(&self, session: &SessionId) -> bool {
        let (native, status) = {
            let g = self.lock();
            if !g.shared_sessions.contains_key(session) {
                return false;
            }
            let Some(record) = g.store.session(session).ok().flatten() else {
                return false;
            };
            let status = g
                .trackers
                .get(session)
                .map_or(SessionStatus::Waiting, |t| t.status());
            (record.native, status)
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
        let typed = started
            && self
                .terminals
                .try_deliver(session, status == SessionStatus::Waiting);
        if typed {
            tracing::info!(%session, "typing a phone prompt into the terminal");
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
        rx.await.ok()
    }

    /// A wrapper saw the agent's permission menu appear (`Some`) or go away (`None`).
    /// `Ok(true)`: a readable menu was reported gone; call `menu_still_gone`
    /// after `MENU_GONE_AFTER` to close its card if it hasn't come back.
    pub fn terminal_prompt(
        &self,
        launch: &str,
        prompt: Option<TerminalPrompt>,
    ) -> anyhow::Result<bool> {
        // A Codex or agy dialog the wrapper couldn't read (an older `styr` misses the
        // options when the list scrolls, or agy's long options wrap at column 0): read
        // the screen it sent once more here, so the phone gets Allow and Deny rather
        // than "open the terminal".
        let prompt = prompt.map(|p| {
            if !p.options.is_empty() {
                return p;
            }
            match self.agent_of(launch) {
                Some(AgentKind::Codex) => {
                    styr_core::codex_menu::detect_codex_prompt(&p.detail).unwrap_or(p)
                }
                Some(AgentKind::Antigravity) => {
                    styr_core::agy_menu::detect_agy_prompt(&p.detail).unwrap_or(p)
                }
                _ => p,
            }
        });
        // Claude's own question whose hook went away: the menu on screen holds the
        // options the question had, so offer them as buttons (answered by selecting).
        let prompt = prompt.map(|mut p| {
            if p.options.is_empty()
                && let Some(labels) = self.question_options_on(launch, &p.detail)
            {
                p.options = labels;
            }
            p
        });
        let previous = self.terminals.lock().on_screen.get(launch).cloned();
        if prompt.is_some()
            && let Some(e) = self.terminals.lock().on_screen.get_mut(launch)
        {
            e.gone_since = None;
        }
        match (prompt, previous) {
            // Same menu (maybe the highlight moved, or a long list scrolled so it
            // shows fewer or more of its options): nothing new. A new card each time
            // would swap under the user's finger.
            (Some(p), Some(prev))
                if prev.prompt.detail == p.detail
                    && (prev.prompt.options == p.options
                        || !p.options.is_empty()
                            && !prev.prompt.options.is_empty()
                            && (prev.prompt.options.starts_with(&p.options)
                                || p.options.starts_with(&prev.prompt.options))) =>
            {
                // Same menu (maybe the highlight moved): nothing new.
                if let Some(e) = self.terminals.lock().on_screen.get_mut(launch) {
                    e.prompt = p;
                }
            }
            // A glimpse of the same dialog it couldn't read (an older terminal reader
            // misses the options when the list scrolls): the readable card stays, or
            // the two would swap every few seconds under the user's finger.
            // The same for an unreadable dialog whose text changes between reports
            // (a timer, a spinner): one card, not a new one every 5 s.
            (Some(p), Some(prev))
                if p.options.is_empty() && same_dialog(&prev.prompt.detail, &p.detail) =>
            {
                if prev.prompt.options.is_empty()
                    && let Some(e) = self.terminals.lock().on_screen.get_mut(launch)
                {
                    e.prompt = p;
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
                if let Some(prev) = prev {
                    self.terminals.menu_gone(launch, &prev.request);
                    self.close_screen_permission(&prev);
                }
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
                        session: summary.id.clone(),
                        prompt: p.clone(),
                        options: options.clone(),
                        answered: false,
                        gone_since: None,
                    },
                );
                tracing::info!(session = %summary.id, title = %p.title, "permission menu on screen");
                self.ingest(
                    &native_of(&summary),
                    EventSource::Pty,
                    vec![EventKind::PermissionRequested {
                        request,
                        call: None,
                        tool,
                        reason: (!p.options.is_empty()).then(|| p.title.clone()),
                        options,
                        expires_at_ms: None,
                    }],
                )?;
            }
            // Only Codex redraws its box (and an older wrapper misreads it meanwhile);
            // other agents' menus close as soon as they leave the screen.
            (None, Some(prev))
                if !prev.answered
                    && !prev.prompt.options.is_empty()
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
                self.terminals.menu_gone(launch, &prev.request);
                self.close_screen_permission(&prev);
                // Typing may be safe again.
                self.pump_terminal(&prev.session);
            }
            (None, None) => {}
        }
        Ok(false)
    }

    /// The options of the session's last AskUserQuestion, when it has one question
    /// and every option's label is on `screen`.
    fn question_options_on(&self, launch: &str, screen: &str) -> Option<Vec<String>> {
        let flat = |s: &str| s.split_whitespace().collect::<Vec<_>>().join(" ");
        let screen = flat(screen);
        let sessions = self.terminals.sessions_of(launch);
        let g = self.terminals.lock();
        sessions.iter().find_map(|s| {
            // Its own question still waits on the phone: that card covers the menu.
            if self.broker.has_pending(s) {
                return None;
            }
            let tool = g.last_question.get(s)?;
            let qs = tool.input.get("questions")?.as_array()?;
            if qs.len() != 1 || qs[0].get("multiSelect").and_then(|m| m.as_bool()) == Some(true) {
                return None;
            }
            let labels: Vec<String> = qs[0]
                .get("options")?
                .as_array()?
                .iter()
                .filter_map(|o| o.get("label")?.as_str().map(str::to_owned))
                .collect();
            (!labels.is_empty() && labels.iter().all(|l| screen.contains(&flat(l)))).then_some(labels)
        })
    }

    /// The agent running in this terminal, from the first session it has.
    fn agent_of(&self, launch: &str) -> Option<AgentKind> {
        self.terminals
            .sessions_of(launch)
            .iter()
            .find_map(|s| self.summary(s).ok().flatten().map(|s| s.agent))
    }

    /// A readable menu reported gone `MENU_GONE_AFTER` ago: close its card if it
    /// didn't come back meanwhile.
    pub fn menu_still_gone(&self, launch: &str) {
        let prev = self.terminals.lock().on_screen.get(launch).cloned();
        let Some(prev) = prev else { return };
        if !prev
            .gone_since
            .is_some_and(|t| t.elapsed() >= MENU_GONE_AFTER - std::time::Duration::from_millis(200))
        {
            return;
        }
        self.terminals.menu_gone(launch, &prev.request);
        self.close_screen_permission(&prev);
        self.pump_terminal(&prev.session);
    }

    /// The menu left the screen: if nobody answered on the phone, the terminal did.
    fn close_screen_permission(&self, p: &ScreenPermission) {
        let Ok(Some(s)) = self.summary(&p.session) else {
            return;
        };
        if s.status != SessionStatus::NeedsApproval {
            return; // already resolved (the phone answered)
        }
        let _ = self.ingest(
            &native_of(&s),
            EventSource::Pty,
            vec![EventKind::PermissionResolved {
                request: p.request.clone(),
                outcome: PermissionOutcome::Cancelled,
                by: Resolver::Terminal,
            }],
        );
    }

    /// The phone answered an on-screen menu: select that option in the terminal.
    /// `None` if `request` isn't an on-screen menu.
    pub fn resolve_screen_permission(
        &self,
        session: &SessionId,
        request: &RequestId,
        option: &str,
        device: DeviceId,
    ) -> Option<anyhow::Result<()>> {
        // Resolved already (by the terminal, or the menu was replaced)?
        let open = self.request_open(session, request);
        let (launch, perm, index) = {
            let mut g = self.terminals.lock();
            let (l, p) = g
                .on_screen
                .iter_mut()
                .find(|(_, p)| &p.request == request && &p.session == session)?;
            if p.answered || !open {
                // A second answer (notification action and app): one keypress only.
                return Some(Err(anyhow::anyhow!("that request was already answered")));
            }
            let Some(index) = p.options.iter().position(|o| o.id == option) else {
                return Some(Err(anyhow::anyhow!(
                    "'{option}' is not an option of that request"
                )));
            };
            // Kept on screen (no typing into an open menu) but answered.
            p.answered = true;
            (l.clone(), p.clone(), index)
        };
        // A screen answered by keys (Codex's one-hook review) gets its key; a list,
        // its option picked.
        match perm.prompt.keys.get(index) {
            Some(key) => {
                tracing::info!(%session, %request, key, "pressing a menu's key for the phone");
                self.terminals.press_keys(&launch, vec![key.clone()]);
            }
            None => {
                self.terminals.select(&launch, request, index);
                tracing::info!(%session, %request, index, "selecting a menu option for the phone");
            }
        }
        let Ok(Some(s)) = self.summary(session) else {
            return Some(Ok(()));
        };
        Some(
            self.ingest(
                &native_of(&s),
                EventSource::Pty,
                vec![EventKind::PermissionResolved {
                    request: request.clone(),
                    outcome: PermissionOutcome::Selected {
                        option: option.to_owned(),
                        kind: perm.options[index].kind,
                    },
                    by: Resolver::Phone(device),
                }],
            )
            .map(|_| ()),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
        QueuedPrompt {
            parts: vec![],
            text: t.into(),
            device: "phone".into(),
            id: Some(format!("id-{t}")),
        }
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
        assert_eq!(rx.try_recv().unwrap(), TerminalAction::Type("first\n\nsecond".into()));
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
                session: SessionId::from("S"),
                prompt: TerminalPrompt {
                    title: "Run?".into(),
                    detail: String::new(),
                    options: vec!["Yes".into(), "No".into()],
                    selected: 0,
                    keys: Vec::new(),
                },
                options: vec![],
                answered: false,
                gone_since: None,
            },
        );
    }

    #[test]
    fn a_waiting_selection_never_lands_in_another_menu() {
        let t = Terminals::default();
        let first = RequestId::generate();
        on_screen(&t, "L", &first);
        t.select("L", &first, 0);
        // The menu goes away before the wrapper comes back: the answer goes with it.
        t.menu_gone("L", &first);
        assert!(t.lock().selects.is_empty());

        // Replaced by another menu while the answer waits: not selected in the new one.
        on_screen(&t, "L", &first);
        t.select("L", &first, 0);
        let second = RequestId::generate();
        on_screen(&t, "L", &second);
        let mut rx = t.attach("L");
        assert!(rx.try_recv().is_err(), "nothing sent");
        assert!(t.lock().selects.is_empty());
    }

    #[test]
    fn a_selection_waits_for_the_wrapper() {
        let t = Terminals::default();
        let r = RequestId::generate();
        on_screen(&t, "L", &r);
        t.select("L", &r, 2);
        let mut rx = t.attach("L");
        assert_eq!(rx.try_recv().unwrap(), TerminalAction::Select(2));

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
        (p.request.clone(), p.options.iter().map(|o| o.label.clone()).collect())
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

    /// The unreadable menu's text changes every report (a timer): one card, not a
    /// new one (and a cancelled one) every 5 s.
    #[test]
    fn an_unreadable_menu_with_changing_text_stays_one_card() {
        let d = Daemon::open(crate::store::Store::open_in_memory().unwrap(), vec![]).unwrap();
        let native = NativeSessionRef::new(styr_core::ids::AgentKind::Claude, "cl");
        let sid = d.set_sharing(&native, true).unwrap();
        d.terminals.link(&sid, "L");
        d.terminal_prompt("L", Some(menu("Which colour should the boat be?\n(12s)"))).unwrap();
        let (first, _) = shown(&d, "L");
        for secs in [17, 22, 27] {
            let text = format!("Which colour should the boat be?\n({secs}s)");
            d.terminal_prompt("L", Some(menu(&text))).unwrap();
            assert_eq!(shown(&d, "L").0, first);
        }
    }

    /// Claude dropped its hook but the question is still on screen: the same options
    /// come back as buttons, answered by selecting in the terminal.
    #[test]
    fn a_dropped_question_stays_answerable_as_buttons() {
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
        d.terminal_prompt("L", Some(menu("Colour?\n1. Red\n2. Blue\n3. Chat about this")))
            .unwrap();
        let (request, labels) = shown(&d, "L");
        assert_eq!(labels, vec!["Red", "Blue"]);
        let r = d.resolve_screen_permission(&sid, &request, "opt-1", "phone".into());
        assert!(matches!(r, Some(Ok(()))), "{r:?}");
        let mut rx = d.terminals.attach("L");
        assert_eq!(rx.try_recv().unwrap(), TerminalAction::Select(1));
    }

    #[test]
    fn a_menu_is_answered_once() {
        let d = Daemon::open(crate::store::Store::open_in_memory().unwrap(), vec![]).unwrap();
        let native = NativeSessionRef::new(styr_core::ids::AgentKind::Codex, "cx");
        let sid = d.set_sharing(&native, true).unwrap();
        d.terminals.link(&sid, "L");
        let menu = TerminalPrompt {
            title: "Run?".into(),
            detail: "$ touch x".into(),
            options: vec!["Yes".into(), "No".into()],
            selected: 0,
            keys: Vec::new(),
        };
        d.terminal_prompt("L", Some(menu)).unwrap();
        let request = d.terminals.lock().on_screen["L"].request.clone();
        let first = d.resolve_screen_permission(&sid, &request, "opt-0", "phone".into());
        assert!(matches!(first, Some(Ok(()))), "{first:?}");
        let second = d.resolve_screen_permission(&sid, &request, "opt-1", "watch".into());
        assert!(matches!(second, Some(Err(_))), "{second:?}");
        // Only the first answer waits for the wrapper.
        let mut rx = d.terminals.attach("L");
        assert_eq!(rx.try_recv().unwrap(), TerminalAction::Select(0));
        let mut rx = d.terminals.attach("L");
        assert!(rx.try_recv().is_err(), "no second keypress");
    }

    /// Codex's one-hook review is answered with the option's key, not by picking a line.
    #[test]
    fn a_menu_with_keys_is_answered_by_its_key() {
        let d = Daemon::open(crate::store::Store::open_in_memory().unwrap(), vec![]).unwrap();
        let native = NativeSessionRef::new(styr_core::ids::AgentKind::Codex, "cx");
        let sid = d.set_sharing(&native, true).unwrap();
        d.terminals.link(&sid, "L");
        let menu = TerminalPrompt {
            title: "Trust this hook?".into(),
            detail: "PreToolUse hook: styr-hook codex PreToolUse".into(),
            options: vec!["Trust this hook".into(), "Back".into()],
            selected: 0,
            keys: vec!["t".into(), "esc".into()],
        };
        d.terminal_prompt("L", Some(menu)).unwrap();
        let request = d.terminals.lock().on_screen["L"].request.clone();
        let answer = d.resolve_screen_permission(&sid, &request, "opt-0", "phone".into());
        assert!(matches!(answer, Some(Ok(()))), "{answer:?}");
        let mut rx = d.terminals.attach("L");
        assert_eq!(
            rx.try_recv().unwrap(),
            TerminalAction::PressKeys(vec!["t".into()])
        );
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
