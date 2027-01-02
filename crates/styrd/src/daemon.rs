//! Daemon state: the session registry, derived status, and the event bus.
//!
//! Privacy rule: until a session is shared (`/styr`), only its lifecycle
//! (`SessionStarted`, `SessionEnded`, `SharingChanged`) is persisted, so local
//! `styr status` can list it. Content events of unshared sessions update the
//! in-memory status and are otherwise dropped; nothing of them reaches the phone.

use crate::store::{SessionRecord, Store};
use crate::terminals::{self, TerminalAction};
use anyhow::{Context, Result};
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;
use styr_core::StatusTracker;
use styr_core::adapter::{AgentAdapter, HookDecision, RawHook, SessionView, WaitFor};
use styr_core::event::{
    Event, EventKind, EventSource, PermissionDecision, PermissionDecisionKind,
    PermissionDecisionScope, PermissionOutcome, Resolver, ToolInfo, now_ms,
};
use styr_core::ids::{AgentKind, NativeSessionRef, RequestId, SessionId};
use styr_core::ipc::{Request, Response, SessionSummary, SessionUpdate};
use styr_core::phone::PendingRequest;
use tokio::sync::{broadcast, mpsc, oneshot};

/// What the phone API listens to.
#[derive(Debug, Clone)]
#[allow(clippy::large_enum_variant)] // short-lived broadcast values
pub enum BusMsg {
    TasksChanged,
    /// The people-task queue changed (`ServerMsg::TasksChanged`); throttled.
    HumanTasksChanged,
    ClaimsChanged,
    IdeasChanged,
    NotesChanged,
    DoneChanged,
    /// A recurring job or one of its runs changed (docs/jobs.md).
    JobsChanged,
    ProjectsChanged,
    /// The "went quiet" card appeared, changed or was put away.
    QuietChanged,
    /// The recovery report after an unclean stop changed (`ServerMsg::Recovery`).
    RecoveryChanged,
    UsageQueueChanged,
    BriefsChanged,
    PipelineWake,
    PromptReviewsChanged(SessionId),
    /// A session's work items changed (`ServerMsg::WorkItems`).
    WorkItemsChanged(SessionId),
    /// Something about shipping changed (`ServerMsg::Ship`).
    ShipChanged,
    PromptHandedOff(SessionId, styr_core::ids::DeviceId, String),
    /// A persisted event of a shared session.
    Event(Event),
    /// A session's summary (status, metadata, sharing) may have changed.
    SessionChanged(Arc<session_updates::SessionChange>),
    /// A phone registered a Live Activity token.
    LiveTokens,
    /// The reply being written in a session's terminal (see `ServerMsg::Preview`).
    Preview(
        SessionId,
        Option<String>,
        Option<styr_core::phone::WorkStatus>,
    ),
    /// A session's terminal screen, while a phone watches (see `ServerMsg::Screen`).
    Screen(SessionId, String, u16),
    TerminalFrame(SessionId, String, bool, u16, u16),
    /// A frame of a terminal of your own (see `ServerMsg::ShellFrame`).
    ShellFrame(String, String, bool, u16, u16),
    /// A terminal of your own closed (its exit status, if any).
    ShellClosed(String, Option<i32>),
}

#[path = "agent_replaced.rs"]
pub(crate) mod agent_replaced;
#[path = "agent_watch.rs"]
pub mod agent_watch;
#[path = "audit.rs"]
pub mod audit;
#[path = "auto_helpers.rs"]
mod auto_helpers;
#[path = "briefs.rs"]
pub(crate) mod briefs;
#[path = "health.rs"]
pub(crate) mod health;
#[path = "goal_limits.rs"]
pub(crate) mod goal_limits;
#[path = "goal_permit.rs"]
mod goal_permit;
#[path = "goal_report.rs"]
mod goal_report;
#[path = "night_shift.rs"]
pub(crate) mod night_shift;
pub(crate) use briefs::{
    DELIVERY_PREFIX as BRIEF_DELIVERY_PREFIX, RESEND_PREFIX as BRIEF_RESEND_PREFIX,
    delivery_id as brief_delivery_id, message_text as brief_message_text,
};
#[path = "caller.rs"]
pub(crate) mod caller;
pub(crate) mod catch_up;
#[path = "context_packs.rs"]
pub(crate) mod context_packs;
#[path = "digest.rs"]
pub(crate) mod digest;
#[path = "handoff.rs"]
pub(crate) mod handoff;
#[path = "ideas.rs"]
mod ideas;
#[path = "build_health.rs"]
pub mod build_health;
#[path = "crashes.rs"]
pub mod crashes;
#[path = "looks_wrong.rs"]
pub(crate) mod looks_wrong;
#[path = "work_items.rs"]
pub(crate) mod work_items;
#[path = "lead_answers.rs"]
pub(crate) mod lead_answers;
#[path = "lead_wait.rs"]
pub(crate) mod lead_wait;
#[path = "answers.rs"]
pub(crate) mod answers;
#[path = "learn.rs"]
pub(crate) mod learn;
#[path = "machine_watch.rs"]
pub mod machine_watch;
#[path = "mail.rs"]
mod mail;
#[path = "morning.rs"]
pub(crate) mod morning;
#[path = "notes.rs"]
pub(crate) mod notes;
#[path = "done.rs"]
pub(crate) mod done;
pub(crate) mod phone_presence;
#[path = "pipeline.rs"]
pub(crate) mod pipeline;
#[path = "quiet.rs"]
pub mod quiet;
#[path = "recovery.rs"]
pub mod recovery;
#[path = "projects.rs"]
mod projects;
#[path = "reviews.rs"]
pub(crate) mod reviews;
#[path = "roundup.rs"]
pub(crate) mod roundup;
#[path = "sail.rs"]
pub(crate) mod sail;
pub use crate::policy;

#[derive(Clone)]
pub(crate) enum PhoneDisconnect {
    Device(String),
    All,
    /// This device's newly claimed route (`keep`) greeted: its earlier managed
    /// routes close, so a socket on a network the phone left can't count as
    /// present. Connections that never opted into route management stay.
    Replaced { device: String, keep: u64 },
}

struct PhoneSnapshotRequest {
    full: bool,
    reply: oneshot::Sender<Result<Vec<SessionSummary>>>,
}

#[path = "coverage.rs"]
pub(crate) mod coverage;

#[path = "apps.rs"]
pub(crate) mod apps;

#[path = "team.rs"]
pub(crate) mod team;

#[path = "resume.rs"]
pub(crate) mod resume;

#[path = "change_reviews.rs"]
mod change_reviews;
#[path = "checkouts.rs"]
pub(crate) mod checkouts;
#[path = "checks.rs"]
pub(crate) mod checks;
#[path = "checks_notify.rs"]
pub(crate) mod checks_notify;
#[path = "deck.rs"]
pub(crate) mod deck;
#[path = "deck_share.rs"]
pub(crate) mod deck_share;
#[path = "edit_overlaps.rs"]
mod edit_overlaps;
#[path = "forms.rs"]
pub(crate) mod forms;
#[path = "jobs.rs"]
pub(crate) mod jobs;
#[path = "circles.rs"]
pub(crate) mod circles;
#[path = "ladder.rs"]
pub(crate) mod ladder;
#[path = "long_sessions.rs"]
pub(crate) mod long_sessions;
#[path = "night.rs"]
pub(crate) mod night;
#[path = "results.rs"]
pub(crate) mod results;
#[path = "repos.rs"]
mod repos;
#[path = "build_folders.rs"]
pub(crate) mod build_folders;
#[path = "rehearse.rs"]
pub(crate) mod rehearse;
#[path = "ship.rs"]
pub(crate) mod ship;
#[path = "session_branches.rs"]
pub(crate) mod session_branches;
#[path = "session_updates.rs"]
pub(crate) mod session_updates;
#[path = "claude_login.rs"]
pub(crate) mod claude_login;
#[path = "sizes.rs"]
pub(crate) mod sizes;
#[path = "slack.rs"]
pub mod slack;
#[path = "task.rs"]
pub(crate) mod task;
#[path = "tokens.rs"]
pub(crate) mod tokens;
#[path = "usage_history.rs"]
pub(crate) mod usage_history;
#[path = "usage_queue.rs"]
pub(crate) mod usage_queue;
#[path = "worktrees.rs"]
mod worktrees;

pub struct Daemon {
    inner: Mutex<Inner>,
    weak_self: std::sync::Weak<Self>,
    resume_drafts: Mutex<HashMap<String, resume::Draft>>,
    bus: broadcast::Sender<BusMsg>,
    pub(crate) health: health::Monitor,
    session_changes: session_updates::SessionChanges,
    pub auth: crate::auth::Auth,
    pub(crate) jwks: std::sync::LazyLock<crate::idp::JwksCache>,
    pub auth_throttle: crate::api::AuthThrottle,
    /// Other apps' start limits (docs/apps.md).
    pub(crate) app_limits: apps::AppLimits,
    pub(crate) preview: crate::api::preview::Preview,
    api_urls: Mutex<Vec<String>>,
    /// Local-network fallback: `wss://` URLs and the certificate's SHA-256.
    lan: Mutex<(Vec<String>, Option<String>)>,
    pub(crate) phone_disconnect: broadcast::Sender<PhoneDisconnect>,
    pub(crate) phone_presence: phone_presence::PhonePresence,
    phone_db: Option<std::path::PathBuf>,
    phone_snapshots: OnceLock<std::io::Result<mpsc::Sender<PhoneSnapshotRequest>>>,
    /// Requests an app said it has on screen, newest last.
    shown_requests: Mutex<std::collections::VecDeque<(SessionId, RequestId)>>,
    adapters: HashMap<AgentKind, Arc<dyn AgentAdapter>>,
    pub(crate) broker: crate::permissions::Broker,
    mail: mail::Mail,
    pub(crate) callers: caller::Peers,
    pub(crate) self_restart: crate::self_restart::SelfRestart,
    pub(crate) prompt_gate: Mutex<()>,
    brief_gates: briefs::BriefGates,
    goal_gate: goal_limits::Gate,
    permit_publishing: goal_permit::Publishing,
    /// One change to the Leads' waits at a time (`lead_wait.rs`).
    lead_wait_gate: Mutex<()>,
    pub(crate) prompts: crate::prompts::Prompts,
    pub(crate) terminals: crate::terminals::Terminals,
    /// Terminals of your own, opened from the app (`crate::shells`).
    pub(crate) shells: crate::shells::Shells,
    /// `/styr` typed in a `styr <agent>` terminal before its session's first hook.
    pending_shares: Mutex<HashMap<String, bool>>,
    pub(crate) peer_state: crate::peers::Peers,
    pusher: std::sync::RwLock<Option<Arc<crate::push::Pusher>>>,
    /// A phone changed its push levels or its bundle: look at the held alerts now.
    roundup_wake: tokio::sync::Notify,
    pub(crate) slack: slack::Slack,
    data_dir: Mutex<Option<std::path::PathBuf>>,
    token_prices: Mutex<tokens::PriceCache>,
    token_refresh: Mutex<HashSet<SessionId>>,
    /// Transcripts followed for replies as they're written.
    pub(crate) follower: crate::follow::Follower,
    /// Read-aloud audio for the phone (Kokoro on this Mac).
    pub speech: crate::speech::Speech,
    /// Pictures of this Mac's screen, asked for by the owner.
    pub(crate) screen_glance: crate::screen_glance::ScreenGlance,
    pub(crate) agent_watch: agent_watch::AgentWatch,
    /// Sessions whose agent program was replaced under them (`agent_replaced.rs`).
    pub(crate) agent_replaced: agent_replaced::Replaced,
    /// Sessions out of budget (budget.json) and their pushes.
    pub(crate) budget: Mutex<crate::budget::BudgetMem>,
    /// The project's checks after turns that changed it (`daemon/checks.rs`).
    pub(crate) checks: checks::Checks,
    pub(crate) workload: Arc<crate::workload::Gate>,
    /// What an unclean stop interrupted (recovery.rs).
    recovery: recovery::Recovery,
    /// How strained this Mac is (`machine_watch.rs`).
    pub(crate) machine: machine_watch::Machine,
    pub(crate) builds: build_folders::BuildFolders,
    /// Landing ready work by the repository's own steps (`daemon/ship.rs`).
    ship: ship::Ship,
    pub(crate) checkpoint_revert: Mutex<()>,
    review_refs: Mutex<()>,
    finished_turns: Mutex<VecDeque<FinishedTurnChanges>>,
    #[cfg(test)]
    pub(crate) turn_capture_gate: Mutex<Option<TurnCaptureGate>>,
    checkout_roots: checkouts::Roots,
    /// Recurring jobs' runs and watch folders (`daemon/jobs.rs`).
    pub(crate) jobs: jobs::Jobs,
    /// Explore nights' running sessions and their unattended rules (`night_explore.rs`).
    pub(crate) explore: night::explore::Explore,
    routing_corrupt_warned: std::sync::Once,
    pack_in_flight:
        Mutex<HashMap<(String, String), tokio::sync::watch::Sender<context_packs::PackResult>>>,
    handoff_in_flight: Mutex<HashSet<SessionId>>,
    long_sessions: long_sessions::LongSessions,
    /// Helpers' questions offered to their Lead first (`lead_answers.rs`).
    pub(crate) lead_answers: lead_answers::LeadAnswers,
    branch_creation: Mutex<()>,
    branch_operation: Mutex<()>,
    pub(crate) lead_start: Mutex<()>,
    /// One Lead replacement at a time.
    pub(crate) lead_replace: tokio::sync::Mutex<()>,
    #[cfg(feature = "testkit")]
    lead_test_terminal: std::sync::OnceLock<crate::launcher::TerminalOpener>,
    claude_login: claude_login::Gate,
    tasks: task::Tasks,
    coverage_changed: tokio::sync::Notify,
    deck_folders: deck::DeckFolders,
    deck_shares: std::sync::OnceLock<deck_share::ShareStore>,
}

struct Inner {
    store: Store,
    projects: projects::Projects,
    trackers: HashMap<SessionId, StatusTracker>,
    shared_sessions: HashMap<SessionId, session_updates::SharedSession>,
    // A foreground ask and its follow-up can briefly hold the same edge.
    waits: HashMap<(SessionId, SessionId), usize>,
    waiting_on: HashMap<SessionId, Vec<SessionId>>,
    edit_overlaps: edit_overlaps::State,
    ingest_publications: HashMap<SessionId, VecDeque<IngestPublication>>,
    /// Ended sessions have no visible activity or pending requests. Replay
    /// their full tracker only if a hook/event changes them again.
    deferred_ended: HashSet<SessionId>,
    /// Sessions whose wrappers are being replaced.
    reopening: HashSet<SessionId>,
    /// Ignore an explicitly attributed late SessionEnd from the replaced wrapper.
    reopened_from: HashMap<SessionId, String>,
    /// The agent's texts this turn, per session: the same reply can come from the
    /// transcript (as it's written) and from the end-of-turn hook; keep the first.
    said: HashMap<SessionId, std::collections::HashSet<String>>,
    /// What "Always for this repo" would keep for requests waiting for the owner.
    always: HashMap<(SessionId, RequestId), answers::Pending>,
}

impl Inner {
    fn waiting_on(&self, id: &SessionId, status: styr_core::SessionStatus) -> Vec<SessionId> {
        if status.needs_user() {
            self.waiting_on.get(id).cloned().unwrap_or_default()
        } else {
            Vec::new()
        }
    }
}

enum IngestChange {
    Ordinary(Arc<AtomicBool>),
    Refresh(Arc<AtomicBool>),
    Immediate(Arc<AtomicBool>, Box<session_updates::SessionSeed>),
    Unshared,
    Hidden,
}

#[derive(Default)]
pub(crate) struct ResolutionWrite<'a> {
    audit: Option<&'a audit::AuditEntry>,
    key: Option<&'a str>,
    decided_by: Option<PermissionDecision>,
    committed: bool,
    /// May replace a "cancelled" resolution: the answer's confirmation came late.
    late: bool,
}

impl<'a> ResolutionWrite<'a> {
    pub(crate) fn menu(
        audit: Option<&'a audit::AuditEntry>,
        key: &'a str,
        decided_by: Option<PermissionDecision>,
    ) -> Self {
        Self {
            audit,
            key: Some(key),
            decided_by,
            committed: false,
            late: false,
        }
    }

    pub(crate) fn late(mut self, late: bool) -> Self {
        self.late = late;
        self
    }
}

struct AutomaticPermission {
    request: RequestId,
    outcome: PermissionOutcome,
    decided_by: PermissionDecision,
    committed: bool,
}

pub(crate) struct AutomaticDecision {
    outcome: PermissionOutcome,
    notice: String,
    warning: bool,
    decided_by: PermissionDecision,
}

#[derive(Default)]
struct IngestOptions<'a, 'b> {
    reaping: Option<&'a SessionRecord>,
    auto_helper: Option<(&'a SessionId, Option<&'a str>)>,
    resolution: Option<&'a mut ResolutionWrite<'b>>,
    automatic: Option<&'a mut AutomaticPermission>,
    transcript_progress: Option<&'a mut usize>,
}

/// Publish in commit order for each session, even if an ingest doing lifecycle
/// bookkeeping finishes after a later ingest.
struct IngestPublication {
    ready: Arc<AtomicBool>,
    events: Vec<Event>,
    change: IngestChange,
}

const TURN_BASELINE_TIMEOUT: Duration = Duration::from_secs(3);

struct TurnBaseline {
    session: SessionId,
    seq: u64,
    checks_seq: Option<u64>,
    cwd: std::path::PathBuf,
    at_ms: i64,
    label: String,
}

struct FinishedTurnChanges {
    session: SessionId,
    seq: u64,
    stat: Arc<OnceLock<crate::checkpoints::TurnDiffStat>>,
}

#[cfg(test)]
type TurnCaptureGate = (
    std::sync::mpsc::Receiver<()>,
    tokio::sync::oneshot::Sender<()>,
);

/// A short session title from the first prompt (one line, ≤ 80 chars).
fn first_line_title(text: &str) -> String {
    let line = text
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("");
    if line.chars().count() <= 80 {
        line.to_owned()
    } else {
        format!("{}…", line.chars().take(79).collect::<String>())
    }
}

fn normalize_session_name(name: &str) -> Result<String> {
    let name = name.split_whitespace().collect::<Vec<_>>().join(" ");
    anyhow::ensure!(
        name.chars().count() <= 80,
        "a name can be 80 characters at most"
    );
    Ok(name)
}

/// The stand-in native id of a session shared before its agent created it.
pub(crate) fn placeholder_native(agent: AgentKind, launch: &str) -> NativeSessionRef {
    NativeSessionRef::new(agent, format!("launch:{launch}"))
}

fn always_persisted(kind: &EventKind) -> bool {
    matches!(
        kind,
        EventKind::SessionStarted { .. }
            | EventKind::SessionEnded { .. }
            | EventKind::SharingChanged { .. }
    )
}

/// Store key: whether team approvers may open terminals of their own.
const TEAM_SHELL_META_KEY: &str = "team_shell";

/// How long a session's terminal may stay detached, when its agent never reported
/// its process, before the session counts as ended (it closed, or its agent quit).
const WRAPPER_GONE_AFTER: std::time::Duration = std::time::Duration::from_secs(60);
/// Why a session can't take an action its wrapper doesn't know yet.
const OLDER_WRAPPER: &str = "This session was started before Styrman was updated. Start it again";

// End has no acknowledgement from older wrappers. Wait for their polls to stop
// for the same interval normally used to consider a wrapper no longer live.
const REOPEN_QUIET: Duration = Duration::from_secs(15);
const REOPEN_TIMEOUT: Duration = Duration::from_secs(20);

struct ReopenGuard<'a> {
    daemon: &'a Daemon,
    session: &'a SessionId,
    old_launch: &'a str,
}

impl Drop for ReopenGuard<'_> {
    fn drop(&mut self) {
        let mut inner = self.daemon.lock();
        self.daemon.terminals.finish_reopen(self.old_launch);
        inner.reopening.remove(self.session);
    }
}

/// Marks the agent's own dialog closed if a permission wait is dropped mid-way
/// (the hook went away: answered in the terminal).
struct DialogGuard {
    daemon: Arc<Daemon>,
    session: SessionId,
    /// False once the wait finished normally (the outcome says what to do).
    armed: bool,
}

impl Drop for DialogGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        self.daemon.terminals.dialog_closed(&self.session);
        self.daemon.pump_terminal(&self.session);
    }
}

impl Daemon {
    /// Load sessions from the event log and cancel requests whose waits ended with the old daemon.
    pub fn open(store: Store, adapters: Vec<Arc<dyn AgentAdapter>>) -> Result<Arc<Self>> {
        let (daemon, stale) = Self::open_for_service(store, adapters)?;
        daemon.recover_checks(stale);
        daemon.recover_review_refs();
        Ok(daemon)
    }

    pub(crate) fn open_for_service(
        store: Store,
        adapters: Vec<Arc<dyn AgentAdapter>>,
    ) -> Result<(Arc<Self>, Vec<String>)> {
        #[cfg(test)]
        crate::test_limits::allow_parallel_test_files();
        let mut inner = Inner {
            projects: projects::Projects::new(store.projects()?),
            store,
            trackers: HashMap::new(),
            shared_sessions: HashMap::new(),
            waits: HashMap::new(),
            waiting_on: HashMap::new(),
            edit_overlaps: Default::default(),
            ingest_publications: HashMap::new(),
            deferred_ended: HashSet::new(),
            reopening: HashSet::new(),
            reopened_from: HashMap::new(),
            said: HashMap::new(),
            always: HashMap::new(),
        };
        let now = now_ms();
        const AUDIT_RETENTION_MS: i64 = 180 * 24 * 60 * 60 * 1_000;
        if let Err(error) = inner.store.prune_audit(now - AUDIT_RETENTION_MS) {
            tracing::warn!(%error, "could not prune audit log");
        }
        inner.store.prune_handoff_context(now)?;
        inner.store.fail_interrupted_tasks(now)?;
        let menu_answers = terminals::saved_menu_answers(&inner.store);
        let recovering_requests: HashSet<_> = menu_answers
            .iter()
            .filter(|(_, answer)| answer.confirmed)
            .map(|(_, answer)| (answer.session.clone(), answer.request.clone()))
            .collect();
        // Review-reserve cards still waiting for the owner survive the restart.
        let parked_cards: HashSet<_> = usage_queue::parked_goal_cards(&inner.store)?
            .into_iter()
            .collect();
        let mut relink = Vec::new();
        // Status as the history left it, before the requests below are closed:
        // what the recovery report shows (recovery.rs).
        let mut status_before_start = std::collections::HashMap::new();
        inner.deferred_ended = inner.store.completed_sessions()?;
        // Ended sessions skip the replay below, so close their unanswered
        // requests here (older daemons left them open; the app keeps showing them).
        for (session, request) in inner.store.unanswered_requests()? {
            if inner.deferred_ended.contains(&session) {
                let kind = EventKind::PermissionResolved {
                    request,
                    outcome: PermissionOutcome::Cancelled,
                    by: Resolver::Daemon,
                    decided_by: None,
                };
                inner
                    .store
                    .append(&session, EventSource::Daemon, kind, now)?;
            }
        }
        for rec in inner.store.sessions()? {
            if rec.shared {
                inner
                    .shared_sessions
                    .insert(rec.id.clone(), Default::default());
            }
            if inner.deferred_ended.contains(&rec.id) {
                let mut tracker = StatusTracker::default();
                tracker.apply(&EventKind::SessionEnded { reason: None });
                inner.trackers.insert(rec.id, tracker);
                continue;
            }
            let timed = inner.store.timed_event_kinds(&rec.id)?;
            let mut tracker = StatusTracker::default();
            for (at_ms, kind) in &timed {
                tracker.apply_at(kind, *at_ms);
            }
            let kinds: Vec<_> = timed.into_iter().map(|(_, kind)| kind).collect();
            // Requests the history never closed: the open ones, plus any a turn
            // end dropped without a closing event (older daemons did that).
            let mut dangling: std::collections::BTreeSet<_> =
                tracker.open_requests().cloned().collect();
            let mut unanswered = std::collections::BTreeSet::new();
            for kind in &kinds {
                match kind {
                    EventKind::PermissionRequested { request, .. } => {
                        unanswered.insert(request.clone());
                    }
                    EventKind::PermissionResolved { request, .. } => {
                        unanswered.remove(request);
                    }
                    _ => {}
                }
            }
            dangling.extend(unanswered);
            status_before_start.insert(rec.id.clone(), tracker.status());
            for request in dangling {
                let resolved = inner.store.permission_resolved(&rec.id, &request)?;
                let key = (rec.id.clone(), request.clone());
                if !resolved
                    && tracker.open_requests().any(|open| open == &request)
                    && (recovering_requests.contains(&key) || parked_cards.contains(&key))
                {
                    continue;
                }
                let kind = EventKind::PermissionResolved {
                    request,
                    outcome: PermissionOutcome::Cancelled,
                    by: Resolver::Daemon,
                    decided_by: None,
                };
                tracker.apply(&kind);
                if !resolved {
                    inner
                        .store
                        .append(&rec.id, EventSource::Daemon, kind, now)?;
                }
            }
            if let Some(launch) = &rec.launch_id
                && tracker.status() != styr_core::SessionStatus::Done
            {
                relink.push((rec.id.clone(), launch.clone()));
            }
            inner.trackers.insert(rec.id.clone(), tracker);
        }
        let (bus, _) = broadcast::channel(health::BUS_CAPACITY);
        let health = health::Monitor::new(inner.store.database_path());
        let phone_db = inner.store.database_path();
        let phone_presence =
            phone_presence::PhonePresence::new(phone_db.clone(), inner.store.catch_up_cursor());
        let daemon = Arc::new_cyclic(|weak_self| Self {
            inner: Mutex::new(inner),
            weak_self: weak_self.clone(),
            checkout_roots: Default::default(),
            resume_drafts: Mutex::new(HashMap::new()),
            session_changes: session_updates::SessionChanges::new(bus.clone()),
            bus,
            health,
            auth: crate::auth::Auth::default(),
            jwks: std::sync::LazyLock::new(crate::idp::JwksCache::new),
            auth_throttle: Default::default(),
            app_limits: Default::default(),
            preview: Default::default(),
            phone_disconnect: broadcast::channel(64).0,
            phone_presence,
            phone_db,
            phone_snapshots: OnceLock::new(),
            shown_requests: Mutex::default(),
            api_urls: Mutex::new(Vec::new()),
            lan: Mutex::new((Vec::new(), None)),
            adapters: adapters.into_iter().map(|a| (a.kind(), a)).collect(),
            broker: Default::default(),
            mail: Default::default(),
            callers: Default::default(),
            self_restart: Default::default(),
            prompt_gate: Default::default(),
            brief_gates: Default::default(),
            goal_gate: Default::default(),
            permit_publishing: Default::default(),
            lead_wait_gate: Default::default(),
            prompts: Default::default(),
            terminals: Default::default(),
            shells: Default::default(),
            pending_shares: Mutex::new(HashMap::new()),
            peer_state: Default::default(),
            pusher: Default::default(),
            roundup_wake: Default::default(),
            slack: Default::default(),
            data_dir: Mutex::new(None),
            token_prices: Mutex::new(tokens::PriceCache::default()),
            token_refresh: Mutex::new(HashSet::new()),
            follower: Default::default(),
            speech: Default::default(),
            screen_glance: Default::default(),
            agent_watch: Default::default(),
            agent_replaced: Default::default(),
            budget: Default::default(),
            checks: Default::default(),
            workload: Default::default(),
            recovery: recovery::Recovery::with_start_statuses(status_before_start),
            machine: Default::default(),
            builds: Default::default(),
            ship: Default::default(),
            checkpoint_revert: Default::default(),
            review_refs: Default::default(),
            finished_turns: Default::default(),
            #[cfg(test)]
            turn_capture_gate: Default::default(),
            jobs: Default::default(),
            explore: Default::default(),
            routing_corrupt_warned: std::sync::Once::new(),
            pack_in_flight: Default::default(),
            handoff_in_flight: Default::default(),
            long_sessions: Default::default(),
            lead_answers: Default::default(),
            branch_creation: Mutex::new(()),
            branch_operation: Mutex::new(()),
            lead_start: Mutex::new(()),
            lead_replace: tokio::sync::Mutex::new(()),
            #[cfg(feature = "testkit")]
            lead_test_terminal: Default::default(),
            claude_login: Default::default(),
            tasks: Default::default(),
            coverage_changed: Default::default(),
            deck_folders: Default::default(),
            deck_shares: Default::default(),
        });
        let stale_checks = daemon.checks_attach();
        for (session, launch) in relink {
            daemon.terminals.link(&session, &launch);
        }
        daemon.keep_queues()?;
        daemon.restore_fresh_replacements()?;
        daemon.recover_menu_answers(menu_answers);
        Ok((daemon, stale_checks))
    }

    /// Rebuild the in-memory queues from the prompts still awaiting pickup.
    fn keep_queues(&self) -> Result<()> {
        let kept = {
            let g = self.lock();
            g.store.reconcile_prompt_queues()?;
            g.store.queued_prompts()?
        };
        let mut stale = HashSet::new();
        for (session, queue, prompt) in kept {
            let open = {
                let g = self.lock();
                g.store.session(&session)?.is_some_and(|s| s.shared)
                    && g.trackers
                        .get(&session)
                        .is_none_or(|t| t.status() != styr_core::SessionStatus::Done)
            };
            if !open {
                stale.insert(session);
                continue;
            }
            let id = prompt.id.clone();
            let position = match queue.as_str() {
                "cache" => self.restore_cache_prompt(&session, prompt),
                "terminal" => self.terminals.enqueue(&session, prompt),
                _ => match self.prompts.submit(&session, prompt) {
                    crate::prompts::Delivery::Queued(n) => n,
                    crate::prompts::Delivery::Delivered => unreachable!("no hooks at startup"),
                },
            };
            if let Some(id) = id {
                self.prompts
                    .remember(&session, &id, crate::prompts::Delivery::Queued(position));
            }
        }
        let g = self.lock();
        for session in stale {
            g.store.clear_queued_prompts(&session)?;
        }
        Ok(())
    }

    pub fn adapter(&self, agent: AgentKind) -> Option<&Arc<dyn AgentAdapter>> {
        self.adapters.get(&agent)
    }

    /// Find or create the session record and describe it for an adapter.
    pub fn session_view(&self, native: &NativeSessionRef) -> Result<SessionView> {
        let mut g = self.lock();
        let inner = &mut *g;
        let rec = match inner.store.session_by_native(native)? {
            Some(rec) => rec,
            None => {
                inner
                    .store
                    .upsert_session(&SessionUpdate::for_native(native.clone()), now_ms())?
                    .0
            }
        };
        let open_requests = inner
            .trackers
            .get(&rec.id)
            .map(|t| t.open_requests().cloned().collect())
            .unwrap_or_default();
        Ok(SessionView {
            id: rec.id,
            native: rec.native,
            shared: rec.shared,
            open_requests,
        })
    }

    /// Handle one hook. Never fails: anything unexpected becomes `PassThrough`,
    /// so the agent behaves exactly as it would without Styrman.
    pub async fn handle_hook(self: &Arc<Self>, hook: RawHook) -> styr_core::ipc::HookOutput {
        self.handle_hook_from_peer(hook, None).await
    }

    async fn handle_hook_from_peer(
        self: &Arc<Self>,
        hook: RawHook,
        peer_pid: Option<u32>,
    ) -> styr_core::ipc::HookOutput {
        let Some(adapter) = self.adapter(hook.agent).cloned() else {
            return Default::default();
        };
        if hook.event == "SessionEnd"
            && let Some(native) = adapter.native_session(&hook)
        {
            let g = self.lock();
            if let Ok(Some(rec)) = g.store.session_by_native(&native)
                && (g.reopening.contains(&rec.id)
                    || hook
                        .launch_id
                        .as_ref()
                        .is_some_and(|launch| g.reopened_from.get(&rec.id) == Some(launch)))
            {
                return Default::default();
            }
        }
        let decision = match self.process_hook(adapter.as_ref(), &hook, peer_pid).await {
            Ok(d) => d,
            Err(e) => {
                tracing::warn!(agent = %hook.agent, event = %hook.event, "hook failed open: {e:#}");
                HookDecision::PassThrough
            }
        };
        let decision = self.with_machine_notice(adapter.as_ref(), &hook, decision);
        if decision == HookDecision::PassThrough {
            return Default::default();
        }
        styr_core::ipc::HookOutput {
            stdout: adapter.render_reply(&hook, &decision),
            exit: adapter
                .render_exit(&hook, &decision)
                .map(|(code, stderr)| styr_core::ipc::HookExit { code, stderr }),
        }
    }

    async fn process_hook(
        self: &Arc<Self>,
        adapter: &dyn AgentAdapter,
        hook: &RawHook,
        peer_pid: Option<u32>,
    ) -> Result<HookDecision> {
        let baseline_deadline = tokio::time::Instant::now() + TURN_BASELINE_TIMEOUT;
        let Some(native) = adapter.native_session(hook) else {
            return Ok(HookDecision::PassThrough);
        };
        let continuing = hook.event == "SessionStart"
            && matches!(
                hook.payload["source"].as_str(),
                Some("resume" | "fork" | "clear" | "compact")
            );
        let direct = if continuing {
            None
        } else {
            self.direct_hook_lead(peer_pid, &native, hook.agent_pid)?
        };
        let hook = if let Some((pid, _)) = &direct {
            // A nested agent can inherit the lead's launch ID. It has no
            // terminal of its own to adopt or to match by folder.
            RawHook {
                launch_id: None,
                agent_pid: Some(*pid),
                ..hook.clone()
            }
        } else {
            self.fix_codex_launch(adapter, hook.clone())
        };
        let (view, adopted) = {
            // A wrapper command can find either the placeholder or the linked
            // native session, but cannot create a placeholder between these steps.
            let _sharing = hook.launch_id.as_ref().map(|_| {
                self.pending_shares.lock().unwrap_or_else(|p| p.into_inner())
            });
            let adopted = match &hook.launch_id {
                Some(launch) => self.adopt_placeholder(hook.agent, launch, &native)?,
                None => false,
            };
            // Fork and clear continue the conversation in the same terminal.
            if !adopted
                && hook.event == "SessionStart"
                && let Some(launch) = hook.launch_id.as_deref()
                && matches!(hook.payload["source"].as_str(), Some("fork" | "clear"))
            {
                self.continue_in_terminal(hook.agent, launch, &native)?;
            }
            let view = self.session_view(&native)?;
            if let Some(launch) = &hook.launch_id {
                self.terminals.link(&view.id, launch);
            }
            (view, adopted)
        };
        if let Some(v) = &hook.agent_version {
            self.saw_agent_version(hook.agent, v);
        }
        // The agent moving on closes any dialog of its own it showed in the terminal
        // (a Notification hook comes *while* it shows, so not that one).
        if matches!(
            hook.event.as_str(),
            "PreToolUse"
                | "PostToolUse"
                | "PostToolUseFailure"
                | "Stop"
                | "UserPromptSubmit"
                | "SessionEnd"
        ) {
            self.terminals.dialog_closed(&view.id);
        }
        let plan = adapter.on_hook(&hook, &view)?;
        tracing::debug!(session = %view.id, event = %hook.event, shared = view.shared, n = plan.events.len(), "hook");
        let update = plan
            .session
            .clone()
            .unwrap_or_else(|| SessionUpdate::for_native(native.clone()));
        let mut events = plan.events;
        if let Some((_, lead)) = &direct {
            if plan.set_sharing != Some(false) && auto_helpers::can_auto_share(&events) {
                self.share_direct_helper(&update, lead)?;
            }
            self.attribute_direct_prompt(&view.id, lead, &mut events)?;
        }
        if adopted {
            // The placeholder already announced the session.
            events.retain(|e| !matches!(e, EventKind::SessionStarted { .. }));
        }
        // Restarted from the phone (another model): the agent quitting and resuming is
        // the same session going on.
        if let Some(l) = hook.launch_id.as_deref()
            && self.terminals.restarting(l)
        {
            if events
                .iter()
                .any(|e| matches!(e, EventKind::SessionStarted { .. }))
            {
                self.terminals.restarted(l);
            }
            events.retain(|e| {
                !matches!(
                    e,
                    EventKind::SessionStarted { .. } | EventKind::SessionEnded { .. }
                )
            });
        }
        if hook.launch_id.is_none()
            && hook.agent == AgentKind::Claude
            && self.terminals.launch_of(&view.id).is_some()
        {
            // It said it ran in a `styr` terminal but doesn't any more (a background
            // session that inherited the wrapper's environment): stop typing into it.
            self.unlink_terminal(&view.id)?;
        }
        for e in &events {
            if let EventKind::ToolCall {
                tool,
                status: styr_core::event::ToolStatus::Pending,
                ..
            } = e
            {
                self.terminals.note_tool(&view.id, tool);
            }
        }
        // A prompt we typed into the terminal for the phone comes back as a normal
        // UserPromptSubmit: attribute it to the phone.
        let wake = if hook.agent == AgentKind::Claude && hook.event == "UserPromptSubmit" {
            match hook.payload["prompt"].as_str() {
                Some(text) if text.contains("Stop hook blocking error") => {
                    self.claim_hook_prompt(&view.id, text)?
                }
                _ => None,
            }
        } else {
            None
        };
        let mut attributed = Vec::with_capacity(events.len());
        for mut e in events {
            if let EventKind::UserMessage {
                text,
                origin,
                prompt_id,
            } = &mut e
                && *origin == styr_core::event::Origin::Terminal
                && let Some(p) = self.claim_terminal_prompt(&view.id, text)?
            {
                if !p.parts.is_empty() {
                    attributed.extend(p.into_parts().into_iter().map(|p| EventKind::UserMessage {
                        text: p.text,
                        origin: styr_core::event::Origin::Remote(p.device),
                        prompt_id: p.id,
                    }));
                    continue;
                }
                *origin = styr_core::event::Origin::Remote(p.device);
                *prompt_id = p.id;
                // Some agents wrap or reflow the prompt on its way back. For
                // the generated suffix, use the exact text we typed so ingest
                // can reliably separate the system note from the user's words.
                if p.text.ends_with(crate::launcher::CHECKS_NOTE)
                    || notes::is_handoff_prompt(&p.text)
                    || !notes::split_background(&p.text).0.is_empty()
                {
                    *text = p.text;
                }
            }
            attributed.push(e);
        }
        if let Some(prompt) = wake {
            attributed.extend(
                prompt
                    .into_parts()
                    .into_iter()
                    .map(|p| EventKind::UserMessage {
                        text: p.text,
                        origin: styr_core::event::Origin::Remote(p.device),
                        prompt_id: p.id,
                    }),
            );
        }
        let mut events = attributed;
        // A prompt typed in the terminal, unsharing or the session ending stands down
        // any background wait for a phone prompt.
        let typed_in_terminal = events.iter().any(|e| {
            matches!(
                e,
                EventKind::UserMessage {
                    origin: styr_core::event::Origin::Terminal,
                    ..
                }
            )
        });
        let ended = events
            .iter()
            .any(|e| matches!(e, EventKind::SessionEnded { .. }));
        // Text the agent wrote before this step goes first (from its transcript).
        if events.iter().any(|e| {
            matches!(
                e,
                EventKind::ToolCall { .. }
                    | EventKind::PermissionRequested { .. }
                    | EventKind::AssistantMessage { .. }
                    | EventKind::TurnEnded { .. }
            )
        }) {
            self.follower.catch_up(self, &view.id);
        }
        let refresh = events.iter().any(|kind| {
            matches!(
                kind,
                EventKind::SessionStarted { .. }
                    | EventKind::TurnEnded { .. }
                    | EventKind::SessionEnded { .. }
            )
        });
        // What "Always for this repo" would keep for a request asked here: found on
        // disk before the lock is taken.
        let always = match (&plan.wait, update.cwd.as_deref()) {
            (Some(WaitFor::Permission { request, .. }), Some(cwd)) => {
                events.iter().find_map(|event| match event {
                    EventKind::PermissionRequested {
                        request: r,
                        tool,
                        options,
                        ..
                    } if r == request => Some(answers::probe(cwd, tool, options)),
                    _ => None,
                })
            }
            _ => None,
        };
        let (shared_now, gone, permission, (id, _, baseline)) = {
            let mut pending_shares = hook.launch_id.as_ref().map(|launch| {
                (launch, self.pending_shares.lock().unwrap_or_else(|p| p.into_inner()))
            });
            // Match and record under the same lock so a concurrent hook cannot
            // change which requests are open between the lookup and resolution.
            let mut g = self.lock();
            let shared = g.store.session(&view.id)?.is_some_and(|s| s.shared);
            // A `/styr` caught by the terminal wrapper before this session existed.
            let pending = pending_shares.as_mut().and_then(|(launch, shares)| shares.remove(*launch));
            let sharing = plan.set_sharing.or(pending);
            let shared_now = sharing.unwrap_or(shared);
            if shared_now != shared {
                events.insert(0, EventKind::SharingChanged { shared: shared_now });
            }
            let mut auto_decision = None;
            let mut permission = None;
            if let Some(WaitFor::Permission { request, timeout }) = &plan.wait
                && !g.store.permission_resolved(&view.id, request)?
                && let Some((tool, options)) = events.iter().find_map(|event| match event {
                    EventKind::PermissionRequested {
                        request: r,
                        tool,
                        options,
                        ..
                    } if r == request => Some((tool, options)),
                    _ => None,
                })
            {
                if let Some(decision) = self.auto_decide_permission(
                    &g.store,
                    &view.id,
                    shared_now,
                    update.cwd.as_deref(),
                    tool,
                    options,
                )? {
                    if decision.decided_by.kind
                        == styr_core::event::PermissionDecisionKind::SavedAnswer
                    {
                        // For the card's Undo: exactly the saved answers used.
                        Self::note_saved_answer_use(
                            &g.store,
                            &view.id,
                            request,
                            update.cwd.as_deref(),
                            tool,
                            options,
                        )?;
                    }
                    events.push(EventKind::Notice {
                        level: if decision.warning {
                            styr_core::event::Level::Warning
                        } else {
                            styr_core::event::Level::Info
                        },
                        text: decision.notice,
                    });
                    auto_decision = Some(AutomaticPermission {
                        request: request.clone(),
                        outcome: decision.outcome,
                        decided_by: decision.decided_by,
                        committed: false,
                    });
                } else if shared_now {
                    answers::note_request(&mut g, &view.id, request, always);
                    // A phone can answer as soon as the event reaches its socket.
                    permission = Some(self.wait_for_permission(
                        view.id.clone(),
                        request.clone(),
                        options.clone(),
                        *timeout,
                    ));
                }
            }
            if hook.agent == AgentKind::Claude
                && matches!(
                    hook.event.as_str(),
                    "PostToolUse" | "PostToolUseFailure" | "PermissionDenied"
                )
                && let Some(tool) = events.iter().find_map(|event| match event {
                    EventKind::ToolCall { tool, .. } => Some(tool),
                    _ => None,
                })
                && let Some(request) = Self::completed_permission_request(&g, &view.id, tool)
            {
                events.insert(
                    0,
                    EventKind::PermissionResolved {
                        request,
                        outcome: PermissionOutcome::Cancelled,
                        by: Resolver::Terminal,
                        decided_by: None,
                    },
                );
            }
            let ingested = self.ingest_current(
                g,
                &update,
                EventSource::Hook,
                events,
                IngestOptions {
                    automatic: auto_decision.as_mut(),
                    ..Default::default()
                },
            );
            if let Some(automatic) = auto_decision
                && automatic.committed
            {
                if let Err(error) = ingested {
                    tracing::warn!(%error, session = %view.id, "automatic permission committed before a later hook write failed");
                }
                return Ok(HookDecision::Permission(automatic.outcome));
            }
            (
                shared_now,
                ended || plan.set_sharing == Some(false),
                permission,
                ingested?,
            )
        };
        if let Some(baseline) = baseline {
            self.capture_turn_baseline(baseline, baseline_deadline)
                .await;
        }
        if refresh {
            let d = self.clone();
            tokio::task::spawn_blocking(move || d.refresh_tokens(&id));
        }
        if hook.event == "SessionStart" && hook.payload["source"].as_str() != Some("compact") {
            // Next steps as buttons on the phone: only for sessions it shows.
            let next = (shared_now || self.summary(&view.id)?.is_some_and(|s| s.shared))
                // ... and how to leave a note for later agents (shared sessions can).
                .then(|| format!("{}\n\n{}", notes::PROPOSE_HINT, pipeline::NEXT_STEPS));
            // Quiet hours on this Mac: say so before the agent writes a lot of code.
            let next = match (self.workload.quiet_until(), next) {
                (Some(until), Some(next)) => Some(format!("{}\n\n{next}", quiet_hint(&until))),
                (Some(until), None) => Some(quiet_hint(&until)),
                (None, next) => next,
            };
            let text = match (self.applicable_context(update.cwd.as_deref())?, next) {
                (Some(context), Some(next)) => Some(format!("{context}\n\n{next}")),
                (context, next) => context.or(next),
            };
            if let Some(text) = text {
                return Ok(HookDecision::SessionContext(text));
            }
        }
        if gone {
            self.clear_long_session(&view.id);
            self.prompts.clear(&view.id);
            self.terminals.forget(&view.id);
        } else if typed_in_terminal {
            self.prompts.release(&view.id);
        }
        if hook.event == "PreToolUse" {
            // agy names the tool and its input differently.
            let (tool, input) = match hook.payload.get("toolCall") {
                Some(call) => (&call["name"], &call["args"]),
                None => (&hook.payload["tool_name"], &hook.payload["tool_input"]),
            };
            if let Some(reason) =
                self.night_shift_refusal(&view.id, tool.as_str().unwrap_or_default(), input)?
            {
                return Ok(HookDecision::DenyTool { reason });
            }
        }
        if let Some(reply) = plan.reply {
            // A job's builds already run in its slot: no point suggesting `styr turn`.
            if matches!(reply, HookDecision::ToolHint(_))
                && self.workload.manages_agent(&view.id, update.cwd.as_deref())
            {
                return Ok(HookDecision::PassThrough);
            }
            // Quiet hours: `styr turn` would not run it, so don't suggest it.
            if matches!(reply, HookDecision::ToolHint(_))
                && let Some(until) = self.workload.quiet_until()
            {
                return Ok(HookDecision::ToolHint(quiet_hint(&until)));
            }
            return Ok(reply);
        }
        if let (true, Some(WaitFor::NextPrompt { timeout })) = (shared_now, &plan.wait) {
            return Ok(match self.wait_for_prompt(&view.id, *timeout).await {
                Some(p) => {
                    let _gate = self.prompt_gate.lock().unwrap_or_else(|p| p.into_inner());
                    if p.device.as_str() == pipeline::DEVICE
                        && !self
                            .lock()
                            .store
                            .assigned_task(&view.id)?
                            .is_some_and(|task| p.id.as_deref() == Some(&task.prompt_id))
                    {
                        return Ok(HookDecision::PassThrough);
                    }
                    let Some(p) = self.still_waiting_prompt(&view.id, p) else {
                        return Ok(HookDecision::PassThrough);
                    };
                    tracing::info!(session = %view.id, "delivering a prompt from the phone");
                    let text = p.text.clone();
                    if self.offer_hook_prompt(&view.id, p) {
                        HookDecision::Prompt(text)
                    } else {
                        HookDecision::PassThrough
                    }
                }
                None => HookDecision::PassThrough,
            });
        }
        if let Some(permission) = permission {
            // Only shared sessions ever wait for the phone; others pass straight through.
            // Claude shows its own dialog in the terminal while it waits for this,
            // and keeps it until its next hook (it closes a moment after an answer
            // from the phone, or stays when the phone didn't answer). A phone message
            // typed in that time would answer the dialog instead of reaching Claude.
            // Answered in the terminal, the hook goes away and this wait is dropped
            // mid-way: the guard then marks the dialog gone (and types what waited).
            let mut guard = (hook.agent == AgentKind::Claude).then(|| {
                self.terminals.dialog_shown(&view.id);
                DialogGuard {
                    daemon: self.clone(),
                    session: view.id.clone(),
                    armed: true,
                }
            });
            let outcome = permission.await;
            if let Some(g) = guard.as_mut() {
                g.armed = false;
            }
            match &outcome {
                // Answered in the terminal: its dialog is gone already.
                PermissionOutcome::Cancelled => {
                    self.terminals.dialog_closed(&view.id);
                    self.pump_terminal(&view.id);
                }
                PermissionOutcome::Selected { .. } => {
                    const CLOSING: std::time::Duration = std::time::Duration::from_secs(5);
                    self.terminals.dialog_closing(&view.id, CLOSING);
                    // Its next hook usually comes first; if not, type after this.
                    let (d, id) = (self.clone(), view.id.clone());
                    tokio::spawn(async move {
                        tokio::time::sleep(CLOSING + std::time::Duration::from_millis(100)).await;
                        d.pump_terminal(&id);
                    });
                }
                // Unanswered: it asks in the terminal until it moves on.
                PermissionOutcome::TimedOut | PermissionOutcome::SentUnconfirmed { .. } => {}
            }
            return Ok(HookDecision::Permission(outcome));
        }
        // A session opened before the window began still learns of it at its next turn.
        if hook.event == "UserPromptSubmit"
            && let Some(until) = self.workload.quiet_until()
        {
            return Ok(HookDecision::SessionContext(quiet_hint(&until)));
        }
        Ok(HookDecision::PassThrough)
    }

    /// Live stream of persisted events of shared sessions (for the phone API).
    /// Whether a permission request is still waiting for an answer.
    pub fn request_open(&self, session: &SessionId, request: &styr_core::ids::RequestId) -> bool {
        self.lock()
            .trackers
            .get(session)
            .is_some_and(|t| t.open_requests().any(|r| r == request))
    }

    pub(crate) fn notification_request_open(
        &self,
        session: &SessionId,
        request: &RequestId,
    ) -> bool {
        let g = self.lock();
        g.shared_sessions.contains_key(session)
            && g.trackers
                .get(session)
                .is_some_and(|t| t.open_requests().any(|r| r == request))
    }

    pub(crate) fn open_permission_events(&self) -> Result<Vec<Event>> {
        let g = self.lock();
        let mut events = Vec::new();
        for session in g.shared_sessions.keys() {
            if let Some(tracker) = g.trackers.get(session) {
                for request in tracker.open_requests() {
                    if let Some(seq) = g.store.permission_seq(session, request)? {
                        events.extend(g.store.events_since(session, seq - 1, 1)?);
                    }
                }
            }
        }
        Ok(events)
    }

    pub(crate) fn save_menu_dispatch(
        &self,
        key: &str,
        answer: &terminals::SavedMenuAnswer,
    ) -> Result<()> {
        let mut g = self.lock();
        anyhow::ensure!(
            g.shared_sessions.contains_key(&answer.session)
                && g.trackers
                    .get(&answer.session)
                    .is_some_and(|t| t.open_requests().any(|r| r == &answer.request)),
            "that menu is gone or its session is no longer shared"
        );
        g.store.set_meta(key, &serde_json::to_string(answer)?)
    }

    pub(crate) fn saved_menu_answer(
        &self,
        key: &str,
    ) -> Result<Option<terminals::SavedMenuAnswer>> {
        self.lock()
            .store
            .meta(key)?
            .map(|value| serde_json::from_str(&value).map_err(Into::into))
            .transpose()
    }

    pub(crate) fn save_menu_confirmation(
        &self,
        key: &str,
        answer: &terminals::SavedMenuAnswer,
    ) -> Result<bool> {
        let mut g = self.lock();
        if g.store.meta(key)?.is_none() {
            return Ok(false);
        }
        g.store.set_meta(key, &serde_json::to_string(answer)?)?;
        Ok(true)
    }

    pub(crate) fn drop_menu_dispatch(&self, key: &str) -> Result<()> {
        self.lock().store.delete_meta(key)
    }

    pub fn subscribe(&self) -> broadcast::Receiver<BusMsg> {
        self.bus.subscribe()
    }

    /// A shared session's native ref and tracked status, read from memory.
    pub(crate) fn pump_state(
        &self,
        id: &SessionId,
    ) -> Option<(NativeSessionRef, styr_core::SessionStatus)> {
        let g = self.lock();
        if !g.shared_sessions.contains_key(id) {
            return None;
        }
        let record = g.store.session(id).ok().flatten()?;
        let status = g
            .trackers
            .get(id)
            .map_or(styr_core::SessionStatus::Waiting, |t| {
                self.terminals.delivery_status(id, t)
            });
        Some((record.native, status))
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        // A panic while holding the lock must not take the daemon down for good.
        self.inner.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Register/refresh a session and record events. Returns the session id and the
    /// seqs of the events that were persisted.
    pub fn ingest(
        &self,
        update: &SessionUpdate,
        source: EventSource,
        events: Vec<EventKind>,
    ) -> Result<(SessionId, Vec<u64>)> {
        let (id, seqs, _) = self.ingest_current(
            self.lock(),
            update,
            source,
            events,
            IngestOptions::default(),
        )?;
        Ok((id, seqs))
    }

    /// Transcript events are one-to-one with the inputs. On a partial write,
    /// return the length of the prefix the follower no longer needs to retry.
    pub(crate) fn ingest_transcript(
        &self,
        session: &SessionId,
        native: &NativeSessionRef,
        events: &[EventKind],
    ) -> std::result::Result<(), (usize, anyhow::Error)> {
        let g = self.lock();
        let record = g.store.session(session).map_err(|error| (0, error))?;
        if !record.is_some_and(|r| r.shared && &r.native == native) {
            return Ok(());
        }
        let mut progress = 0;
        self.ingest_current(
            g,
            &SessionUpdate::for_native(native.clone()),
            EventSource::Transcript,
            events.to_vec(),
            IngestOptions {
                transcript_progress: Some(&mut progress),
                ..Default::default()
            },
        )
        .map(|_| ())
        .map_err(|error| (progress, error))
    }

    pub(crate) fn ingest_screen_request(
        &self,
        session: &SessionId,
        update: &SessionUpdate,
        request: EventKind,
    ) -> Result<bool> {
        let g = self.lock();
        if !g.shared_sessions.contains_key(session) {
            return Ok(false);
        }
        let (_, seqs, _) = self.ingest_current(
            g,
            update,
            EventSource::Pty,
            vec![request],
            IngestOptions::default(),
        )?;
        Ok(!seqs.is_empty())
    }

    async fn capture_turn_baseline(
        self: &Arc<Self>,
        turn: TurnBaseline,
        deadline: tokio::time::Instant,
    ) {
        use crate::checkpoints;
        use tokio::time::{Instant, timeout_at};

        if Instant::now() >= deadline {
            return;
        }
        let cwd = turn.cwd.clone();
        let (session, seq) = (turn.session.clone(), turn.seq);
        let check_changes = turn.checks_seq.is_some();
        let daemon = self.clone();
        #[cfg(test)]
        let gate = self.turn_capture_gate.lock().unwrap().take();
        // The worker can create Git objects, but only the hook can accept them
        // for this turn. A timed-out or disconnected hook drops the result.
        let mut capture = tokio::task::spawn_blocking(move || {
            #[cfg(test)]
            if let Some((release, _)) = &gate {
                let _ = release.recv_timeout(Duration::from_secs(20));
            }
            let root = checkpoints::git_root(&cwd);
            if let Some(root) = &root
                && let Err(error) = daemon
                    .lock()
                    .store
                    .identify_turn_checkout(&session, seq, root)
            {
                tracing::warn!(%error, %session, seq, "could not record turn checkout");
            }
            let baseline = root.map(|root| {
                let tree = checkpoints::capture_turn_tree(&root);
                // Checks also detect HEAD changes and use a read-only comparison
                // after the turn. Keep that fingerprint tied to the same barrier.
                let fingerprint = check_changes
                    .then(|| checks::fingerprint(&root).and_then(checks::Fingerprint::complete))
                    .flatten();
                (root, tree, fingerprint)
            });
            #[cfg(test)]
            if let Some((_, finished)) = gate {
                let _ = finished.send(());
            }
            (Instant::now(), baseline)
        });
        let baseline = match timeout_at(deadline, &mut capture).await {
            Ok(Ok((finished, baseline))) if finished <= deadline => baseline,
            Ok(Err(error)) => {
                tracing::warn!(%error, session = %turn.session, seq = turn.seq, "turn baseline worker failed");
                return;
            }
            _ => {
                capture.abort();
                return;
            }
        };
        let daemon = self.clone();
        let publish = tokio::task::spawn_blocking(move || {
            let Some((root, tree, fingerprint)) = baseline else {
                daemon.finish_turn_baseline(&turn, None, None);
                return;
            };
            if let (Some(seq), Some(fingerprint)) = (turn.checks_seq, fingerprint) {
                daemon.checks_accept_baseline(&turn.session, seq, root.clone(), fingerprint);
            }
            let tree = match tree {
                Ok(tree) => tree,
                Err(error) => {
                    daemon.finish_turn_baseline(
                        &turn,
                        Some(&format!("before-turn capture failed: {error}")),
                        None,
                    );
                    return;
                }
            };
            match checkpoints::store_turn_tree(
                &root,
                &turn.session,
                turn.seq,
                turn.at_ms,
                &turn.label,
                &tree,
            ) {
                Ok(reused) => daemon.finish_turn_baseline(&turn, None, reused),
                Err(error) => {
                    tracing::warn!(%error, session = %turn.session, seq = turn.seq, "could not store turn checkpoint");
                    daemon.finish_turn_baseline(
                        &turn,
                        Some("the before-turn snapshot could not be saved"),
                        None,
                    );
                }
            }
        });
        // Publishing uses only the accepted tree. It can finish later if the
        // hook has used up its wait budget.
        let _ = timeout_at(deadline, publish).await;
    }

    fn finish_turn_baseline(&self, turn: &TurnBaseline, reason: Option<&str>, reused: Option<u64>) {
        if let Err(error) =
            self.lock()
                .store
                .finish_turn_baseline(&turn.session, turn.seq, reason, reused)
        {
            tracing::warn!(%error, session = %turn.session, seq = turn.seq, "could not finish recording turn baseline");
        }
    }

    pub(crate) fn reserve_checkpoint_backup(
        &self,
        session: &SessionId,
        highest_ref: u64,
    ) -> Result<u64> {
        let mut g = self.lock();
        let event_seq = g
            .store
            .session(session)?
            .context("unknown session")?
            .last_seq;
        let key = format!("checkpoint_backup_seq:{session}");
        let reserved = g.store.meta(&key)?.map_or(Ok(0), |seq| seq.parse())?;
        let seq = crate::checkpoints::next_backup_seq(highest_ref.max(event_seq).max(reserved))?;
        g.store.set_meta(&key, &seq.to_string())?;
        Ok(seq)
    }

    fn compute_finished_turn_changes(
        &self,
        record: &SessionRecord,
        seq: u64,
        checkpoint: u64,
    ) {
        let Some(cwd) = record.cwd.clone() else {
            return;
        };
        let session = record.id.clone();
        let agent = record.native.agent;
        let stat = Arc::new(OnceLock::new());
        {
            let mut turns = self
                .finished_turns
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            if turns.len() == 256 {
                turns.pop_front();
            }
            turns.push_back(FinishedTurnChanges {
                session: session.clone(),
                seq,
                stat: stat.clone(),
            });
        }
        let daemon = self.weak_self.clone();
        let _ = std::thread::Builder::new()
            .name("styrd-turn-diff".into())
            .spawn(move || {
                let snapshot = crate::checkpoints::TurnDiff::read(&cwd, &session, checkpoint)
                    .and_then(|turn| {
                        if let Some(changes) = turn.stat() {
                            let _ = stat.set(changes);
                        }
                        edit_overlaps::Snapshot::read(&turn, agent, seq).ok()
                    });
                if let Some(daemon) = daemon.upgrade() {
                    daemon.record_edit_overlaps(&session, seq, checkpoint, snapshot);
                }
            });
    }

    pub(crate) fn finished_turn_changes(
        &self,
        ev: &Event,
    ) -> Option<crate::checkpoints::TurnDiffStat> {
        let stat = self
            .finished_turns
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .iter()
            .rev()
            .find(|turn| turn.session == ev.session && turn.seq == ev.seq)?
            .stat
            .get()
            .copied()?;
        // A new turn may have started while Git was reading the checkout.
        self.lock()
            .store
            .finish_checkpoint_seq(&ev.session, ev.seq)
            .ok()
            .flatten()?;
        Some(stat)
    }

    pub(crate) fn finished_turn_checks(
        &self,
        ev: &Event,
    ) -> Option<(styr_core::checks::ChecksState, Option<u32>)> {
        self.lock()
            .store
            .checks_for_turn(&ev.session, ev.seq)
            .ok()
            .flatten()
    }

    pub(crate) fn turn_baselines_for_checkout(
        &self,
        root: &std::path::Path,
    ) -> Result<Vec<crate::store::TurnBaselineRecord>> {
        let mut rows = self.lock().store.turn_baselines_for_checkout(root)?;
        // A deadline can expire before Git identifies the checkout. Resolve
        // those rows from the folder recorded at the turn, even if it has moved since.
        let mut roots = HashMap::new();
        rows.retain(|row| {
            row.checkout.is_some()
                || *roots.entry(row.cwd.clone()).or_insert_with(|| {
                    if let Some(resolved) = crate::checkpoints::git_root(&row.cwd) {
                        return resolved == root;
                    }
                    // A renamed subfolder can still have left edits in its original
                    // checkout. Resolve an existing parent to account for symlinks.
                    row.cwd.starts_with(root)
                        || row
                            .cwd
                            .ancestors()
                            .skip(1)
                            .find_map(|parent| parent.canonicalize().ok())
                            .is_some_and(|parent| parent.starts_with(root))
                })
        });
        Ok(rows)
    }

    /// Resolve a screen card only while its request is still open. A confirmed
    /// write is audited even when the turn already closed the request.
    pub(crate) fn persist_menu_resolution(
        &self,
        session: &SessionId,
        request: &RequestId,
        outcome: PermissionOutcome,
        by: Resolver,
        write: ResolutionWrite<'_>,
    ) -> Result<bool> {
        let result =
            self.persist_permission_resolution(session, request, outcome, by, EventSource::Pty, write);
        if let Err(error) = &result {
            self.terminals.release_screen_request(session, request);
            self.terminals.note_failed_screen_close(session, request);
            tracing::warn!(%error, %session, %request, "could not save terminal menu resolution");
            self.notify_session_changed(session);
            self.pump_terminal(session);
        } else if matches!(&result, Ok(false))
            && self.terminals.release_screen_request(session, request)
        {
            self.notify_session_changed(session);
            self.pump_terminal(session);
        }
        result
    }

    pub(crate) fn persist_hook_resolution(
        &self,
        session: &SessionId,
        request: &RequestId,
        outcome: PermissionOutcome,
        by: Resolver,
        audit: Option<&audit::AuditEntry>,
        decided_by: Option<PermissionDecision>,
    ) -> Result<bool> {
        self.persist_permission_resolution(
            session,
            request,
            outcome,
            by,
            EventSource::Daemon,
            ResolutionWrite {
                audit,
                decided_by,
                ..Default::default()
            },
        )
    }

    fn persist_permission_resolution(
        &self,
        session: &SessionId,
        request: &RequestId,
        outcome: PermissionOutcome,
        by: Resolver,
        source: EventSource,
        mut write: ResolutionWrite<'_>,
    ) -> Result<bool> {
        let mut g = self.lock();
        let Some(rec) = g.store.session(session)? else {
            if let Some(key) = write.key {
                g.store.finish_closed_menu_answer(key, write.audit)?;
            }
            return Ok(false);
        };
        let result = self.ingest_current(
            g,
            &SessionUpdate::for_native(rec.native),
            source,
            vec![EventKind::PermissionResolved {
                request: request.clone(),
                outcome,
                by,
                decided_by: write.decided_by.take(),
            }],
            IngestOptions {
                resolution: Some(&mut write),
                ..Default::default()
            },
        );
        if let Err(error) = result {
            if !write.committed {
                return Err(error);
            }
            tracing::warn!(%error, %session, %request, "permission committed but publication failed");
        }
        Ok(write.committed)
    }

    fn ingest_current(
        &self,
        mut g: std::sync::MutexGuard<'_, Inner>,
        update: &SessionUpdate,
        source: EventSource,
        events: Vec<EventKind>,
        options: IngestOptions<'_, '_>,
    ) -> Result<(SessionId, Vec<u64>, Option<TurnBaseline>)> {
        let IngestOptions {
            reaping,
            auto_helper,
            resolution: mut resolution_write,
            mut automatic,
            transcript_progress,
        } = options;
        let now = now_ms();
        let inner = &mut *g;
        if let Some(previous) = reaping
            && (inner.reopening.contains(&previous.id)
                || inner.store.session(&previous.id)?.is_none_or(|current| {
                    current.agent_pid != previous.agent_pid
                        || current.launch_id != previous.launch_id
                        || current.native != previous.native
                })
                || inner
                    .trackers
                    .get(&previous.id)
                    .is_some_and(|t| t.status() == styr_core::SessionStatus::Done))
        {
            return Ok((previous.id.clone(), vec![], None));
        }
        let (rec, _) = inner.store.upsert_session(update, now)?;
        // A stopped background task ends with its own `task_ended` (see
        // `with_stopped_tasks`). Only a stop with a task id looks anything up, and
        // each lookup is one indexed query for that session and shell.
        let events = {
            let shells = styr_adapter_claude::stopped_shells(&events);
            if shells.is_empty() {
                events
            } else {
                let mut started = std::collections::HashMap::new();
                for shell in shells {
                    if let Some(call) = inner.store.unended_task_for_shell(&rec.id, &shell)? {
                        started.insert(shell, call);
                    }
                }
                styr_adapter_claude::with_stopped_tasks(events, |shell| started.get(shell).cloned())
            }
        };
        let mut seqs = Vec::new();
        let mut published = Vec::new();
        // Check/notice events don't change a tracker's state. In particular,
        // interrupted-check recovery shouldn't replay an ended history.
        if inner.deferred_ended.contains(&rec.id)
            && events.iter().any(|kind| {
                !matches!(
                    kind,
                    EventKind::Checks { .. }
                        | EventKind::AgentChecks { .. }
                        | EventKind::Notice { .. }
                        | EventKind::TaskEnded { .. }
                        | EventKind::FileShared { .. }
                        | EventKind::GoalReport { .. }
                        | EventKind::GoalReportUpdate { .. }
                        | EventKind::Error { fatal: false, .. }
                )
            })
        {
            let mut tracker = StatusTracker::default();
            for (at_ms, kind) in inner.store.timed_event_kinds(&rec.id)? {
                tracker.apply_at(&kind, at_ms);
            }
            inner.trackers.insert(rec.id.clone(), tracker);
            inner.deferred_ended.remove(&rec.id);
        }
        let tracker = inner.trackers.entry(rec.id.clone()).or_default();
        let old_status = tracker.status();
        let mut shared = rec.shared;
        let mut urgent = false;
        let mut title: Option<String> = None;
        let mut baseline = None;
        let mut checks_seq = None;
        let mut checks_turns = Vec::new();
        let mut discarded = Vec::new();
        let mut budget_events = Vec::new();
        let mut usage_started = false;
        let mut brief_changed = false;
        let mut usage_ended = false;
        let mut reset_overlaps = false;
        let mut started_model = None;
        let mut reported_model = None;
        let reopening = inner.reopening.contains(&rec.id);
        let input_index = std::cell::Cell::new(0);
        let mut committed_input_end = 0;
        let mut events = events
            .into_iter()
            .enumerate()
            .map(|(index, kind)| {
                input_index.set(index);
                kind
            })
            .flat_map(|kind| notes::attributed_events(kind, source))
            .flat_map(|(kind, source)| {
                crate::launcher::split_checks_note(kind)
                    .into_iter()
                    .map(move |kind| (kind, source))
            });
        let mut before_boundary = VecDeque::new();
        // A later write can fail after earlier events committed. Finish publishing
        // and processing that prefix before returning the write error.
        let result = (|| -> Result<()> {
            while let Some((mut kind, source)) =
                before_boundary.pop_front().or_else(|| events.next())
            {
                if reopening && matches!(kind, EventKind::SessionEnded { .. }) {
                    continue;
                }
                if matches!(
                    kind,
                    EventKind::TurnEnded { .. }
                        | EventKind::SessionEnded { .. }
                        | EventKind::SessionStarted { .. }
                ) {
                    // Reserve cards belong to a queued start, not an agent turn.
                    let ended = matches!(kind, EventKind::SessionEnded { .. });
                    let requests: Vec<_> = if ended {
                        tracker.open_requests().collect()
                    } else {
                        tracker.turn_requests().collect()
                    };
                    before_boundary.extend(requests.into_iter().map(|request| {
                        (
                            EventKind::PermissionResolved {
                                request: request.clone(),
                                outcome: PermissionOutcome::Cancelled,
                                by: Resolver::Daemon,
                                decided_by: None,
                            },
                            EventSource::Daemon,
                        )
                    }));
                    if !before_boundary.is_empty() {
                        before_boundary.push_back((kind, source));
                        continue;
                    }
                }
                if let EventKind::PermissionRequested { request, .. } = &kind
                    && inner.store.permission_resolved(&rec.id, request)?
                {
                    continue;
                }
                if let EventKind::PermissionRequested { request, .. } = &kind
                    && let Some(auto) = automatic.as_mut().filter(|auto| &auto.request == request)
                {
                    let resolution = EventKind::PermissionResolved {
                        request: request.clone(),
                        outcome: auto.outcome.clone(),
                        by: Resolver::Daemon,
                        decided_by: Some(auto.decided_by.clone()),
                    };
                    if shared {
                        let pair = inner
                            .store
                            .append_automatic_permission(&rec.id, source, kind, resolution, now)?;
                        for event in pair {
                            tracker.apply_at(&event.kind, event.at_ms);
                            seqs.push(event.seq);
                            published.push(event);
                        }
                    } else {
                        tracker.apply_at(&kind, now);
                        tracker.apply(&resolution);
                    }
                    self.terminals
                        .release_screen_request(&rec.id, &auto.request);
                    auto.committed = true;
                    urgent = true;
                    continue;
                }
                if shared
                    && let EventKind::PermissionRequested {
                        tool,
                        options,
                        decided_by,
                        command_comparison,
                        ..
                    } = &mut kind
                    && decided_by.is_none()
                {
                    if tool.kind == styr_core::event::ToolKind::Execute
                        && let Some(command) = policy::extract_command(tool)
                        && let Some(cwd) = rec.current_cwd.as_deref().or(rec.cwd.as_deref())
                        && cwd.is_absolute()
                    {
                        *command_comparison = inner.store.command_changes(cwd, command)
                            .unwrap_or_else(|error| {
                                tracing::warn!(%error, session = %rec.id, "comparing command approvals");
                                None
                            });
                    }
                    // This is display metadata. Failure to resolve the scope must
                    // leave the original request and permission flow intact.
                    *decided_by = Self::open_permission_decision(&inner.store, &rec.id, tool, options)
                        .unwrap_or_else(|error| {
                            tracing::warn!(%error, session = %rec.id, "explaining open permission request");
                            None
                        });
                }
                let mut correction = false;
                let closing = if let EventKind::PermissionResolved {
                    request, outcome, ..
                } = &kind
                {
                    let was_open = tracker.open_requests().any(|r| r == request);
                    let already_resolved =
                        was_open && inner.store.permission_resolved(&rec.id, request)?;
                    let unshared_dispatch =
                        !shared && matches!(outcome, PermissionOutcome::SentUnconfirmed { .. });
                    // The card closed as "cancelled" while the phone's answer was
                    // still unreported: record the answer over it. Any other
                    // resolution (another answer, the terminal's) stands.
                    // Unsharing since the request ends that: re-sharing
                    // doesn't bring the old answer back.
                    correction = shared
                        && (!was_open || already_resolved)
                        && resolution_write.as_ref().is_some_and(|write| write.late)
                        && matches!(
                            inner.store.goal_permission_outcome(&rec.id, request)?,
                            Some(PermissionOutcome::Cancelled)
                        )
                        && match inner.store.permission_seq(&rec.id, request)? {
                            Some(seq) => !inner.store.unshared_since(&rec.id, seq)?,
                            None => false,
                        };
                    // A stale confirmation can still need its dispatch journal retired.
                    if !correction && (!was_open || already_resolved || unshared_dispatch) {
                        if let Some(write) = resolution_write.as_ref()
                            && let Some(key) = write.key
                        {
                            inner.store.finish_closed_menu_answer(key, write.audit)?;
                        }
                        if !was_open || already_resolved {
                            self.terminals.release_screen_request(&rec.id, request);
                        }
                        if already_resolved {
                            tracker.apply(&EventKind::PermissionResolved {
                                request: request.clone(),
                                outcome: PermissionOutcome::Cancelled,
                                by: Resolver::Daemon,
                                decided_by: None,
                            });
                        }
                        continue;
                    }
                    Some(request.clone())
                } else {
                    None
                };
                if let EventKind::AssistantMessage {
                    text,
                    mode: styr_core::event::TextMode::Final,
                    ..
                } = &kind
                    && inner
                        .said
                        .get(&rec.id)
                        .is_some_and(|said| said.contains(text.trim()))
                {
                    continue;
                }
                let mut local = None;
                let event = if let Some(request) = closing {
                    // A previously shared request still needs a durable outcome after unsharing.
                    let event = if inner.store.permission_seq(&rec.id, &request)?.is_some() {
                        let (audit, key) = resolution_write
                            .as_ref()
                            .map_or((None, None), |write| (write.audit, write.key));
                        let appended = if correction {
                            inner
                                .store
                                .append_correction(&rec.id, source, kind, now, audit, key)
                        } else {
                            inner
                                .store
                                .append_with_audit(&rec.id, source, kind, now, audit, key)
                        };
                        let event = match appended {
                            Ok(event) => event,
                            Err(error) => {
                                if self.terminals.release_screen_request(&rec.id, &request) {
                                    self.terminals.note_failed_screen_close(&rec.id, &request);
                                    tracing::warn!(%error, session = %rec.id, %request, "could not save terminal menu resolution");
                                }
                                return Err(error);
                            }
                        };
                        if let Some(write) = resolution_write.as_mut() {
                            write.committed = true;
                        }
                        Some(event)
                    } else {
                        local = Some(kind);
                        None
                    };
                    self.terminals.release_screen_request(&rec.id, &request);
                    self.broker.close(&rec.id, &request);
                    event
                } else if let EventKind::SharingChanged { shared: s } = kind {
                    let mut open = Vec::new();
                    let mut cancelled = Vec::new();
                    if shared && !s {
                        for request in tracker.open_requests() {
                            open.push(request.clone());
                            if inner.store.permission_seq(&rec.id, request)?.is_some()
                                && !inner.store.permission_resolved(&rec.id, request)?
                            {
                                cancelled.push(request.clone());
                            }
                        }
                    }
                    let (resolutions, event) = inner.store.append_sharing(
                        &rec.id,
                        source,
                        s,
                        now,
                        auto_helper,
                        &cancelled,
                    )?;
                    for request in open {
                        self.terminals.release_screen_request(&rec.id, &request);
                        tracker.apply(&EventKind::PermissionResolved {
                            request: request.clone(),
                            outcome: PermissionOutcome::Cancelled,
                            by: Resolver::Daemon,
                            decided_by: None,
                        });
                        self.broker.close(&rec.id, &request);
                    }
                    seqs.extend(resolutions.iter().map(|ev| ev.seq));
                    published.extend(resolutions);
                    if s {
                        inner.shared_sessions.entry(rec.id.clone()).or_default();
                    } else {
                        inner.shared_sessions.remove(&rec.id);
                        self.prompts.clear(&rec.id);
                        self.terminals.clear_queue(&rec.id);
                        self.terminals.dialog_closed(&rec.id);
                    }
                    shared = s;
                    Some(event)
                } else if shared || always_persisted(&kind) {
                    let (event, changed) =
                        inner.store.append_ingested(&rec.id, source, kind, now)?;
                    brief_changed |= changed;
                    Some(event)
                } else {
                    local = Some(kind);
                    None
                };
                let kind = event
                    .as_ref()
                    .map(|ev| &ev.kind)
                    .or(local.as_ref())
                    .expect("ingested event");
                if matches!(
                    kind,
                    EventKind::ToolCall { .. } | EventKind::AssistantMessage { .. }
                ) {
                    self.terminals.note_menu_activity(&rec.id);
                }
                if matches!(
                    kind,
                    EventKind::TurnEnded { .. } | EventKind::SessionEnded { .. }
                ) {
                    self.terminals.dialog_closed(&rec.id);
                }
                tracker.apply_at(kind, event.as_ref().map_or(now, |ev| ev.at_ms));
                urgent |= matches!(
                    kind,
                    EventKind::SessionStarted { .. }
                        | EventKind::SessionEnded { .. }
                        | EventKind::SharingChanged { .. }
                        | EventKind::UserMessage { .. }
                        | EventKind::TurnStarted { .. }
                        | EventKind::TurnEnded { .. }
                        | EventKind::PermissionRequested { .. }
                        | EventKind::PermissionResolved { .. }
                );
                // Prompt attribution is settled here. A bus consumer can lag behind a
                // peer send or miss this event altogether during a burst.
                self.peer_state.runaway.observe(&rec.id, source, kind);
                match kind {
                    EventKind::SessionStarted { model, start, .. } => {
                        usage_started = true;
                        started_model = model.clone();
                        if *start == styr_core::event::StartKind::New
                            && !rec.native.native_id.starts_with("launch:")
                        {
                            reported_model = model.clone();
                        }
                    }
                    EventKind::SessionEnded { .. } => usage_ended = true,
                    _ => {}
                }
                match kind {
                    EventKind::UserMessage { text, .. } => {
                        inner.said.remove(&rec.id);
                        if rec.title.is_none() && title.is_none() {
                            title = Some(first_line_title(text));
                        }
                    }
                    EventKind::AssistantMessage {
                        text,
                        mode: styr_core::event::TextMode::Final,
                        ..
                    } if !text.trim().is_empty() => {
                        inner
                            .said
                            .entry(rec.id.clone())
                            .or_default()
                            .insert(text.trim().to_owned());
                    }
                    _ => {}
                }
                if let Some(ev) = event {
                    if transcript_progress.is_some() {
                        committed_input_end = input_index.get() + 1;
                    }
                    seqs.push(ev.seq);
                    if matches!(ev.kind, EventKind::SessionEnded { .. }) {
                        self.prompts.clear(&rec.id);
                        self.terminals.clear_queue(&rec.id);
                    }
                    if matches!(
                        ev.kind,
                        EventKind::UserMessage { .. } | EventKind::SessionEnded { .. }
                    ) {
                        let _ = inner
                            .store
                            .clear_claim(styr_core::team::ClaimKind::Session, rec.id.as_str());
                    }
                    match &ev.kind {
                        EventKind::UserMessage { text, .. } if shared => {
                            if self.checks_turn_started(&rec.id, ev.seq) {
                                checks_seq = Some(ev.seq);
                            }
                            baseline = rec.cwd.clone().map(|cwd| TurnBaseline {
                                session: rec.id.clone(),
                                seq: ev.seq,
                                checks_seq,
                                cwd,
                                at_ms: ev.at_ms,
                                label: first_line_title(text),
                            });
                        }
                        EventKind::TurnEnded { reason, .. } => {
                            if let Some(start) = self.checks_take_turn(&rec.id)
                                && shared
                                && *reason == styr_core::event::TurnEndReason::EndTurn
                            {
                                checks_turns.push((ev.seq, start));
                            }
                            baseline = None;
                            checks_seq = None;
                        }
                        EventKind::SessionStarted {
                            start: styr_core::event::StartKind::Compact,
                            ..
                        } => {}
                        EventKind::SessionStarted { .. }
                        | EventKind::SessionEnded { .. }
                        | EventKind::SharingChanged { shared: false } => {
                            reset_overlaps = true;
                            self.checks_take_turn(&rec.id);
                            baseline = None;
                            checks_seq = None;
                        }
                        _ => {}
                    }
                    let pipeline =
                        pipeline::on_event(&mut inner.store, &rec.id, Some(ev.seq), &ev.kind);
                    if shared {
                        budget_events.push((ev.kind.clone(), ev.at_ms));
                        published.push(ev);
                    }
                    if let Some(prompt) = pipeline? {
                        discarded.push(prompt);
                    }
                }
            }
            Ok(())
        })();
        if let Some(progress) = transcript_progress {
            *progress = input_index.get().max(committed_input_end);
        }
        if let Some(t) = title
            && let Err(error) = inner.store.set_title_if_empty(&rec.id, &t)
        {
            tracing::warn!(%error, session = %rec.id, "could not record session title");
        }
        let session_gone = tracker.status() == styr_core::SessionStatus::Done;
        let wait_visibility_changed =
            shared != rec.shared || session_gone != (old_status == styr_core::SessionStatus::Done);
        let wake_pipeline = rec.worker && (old_status != tracker.status() || shared != rec.shared);
        urgent |= old_status != tracker.status();
        let change = if let Some(visibility) = inner.shared_sessions.get_mut(&rec.id) {
            if urgent {
                visibility.transition();
                match inner.store.session(&rec.id) {
                    Ok(Some(record)) => IngestChange::Immediate(
                        visibility.visible.clone(),
                        Box::new(session_updates::SessionSeed {
                            record,
                            status: tracker.status(),
                            activity: tracker.activity(),
                        }),
                    ),
                    Ok(None) => IngestChange::Refresh(visibility.visible.clone()),
                    Err(error) => {
                        tracing::warn!(%error, session = %rec.id, "could not read session summary after ingest");
                        IngestChange::Refresh(visibility.visible.clone())
                    }
                }
            } else {
                IngestChange::Ordinary(visibility.ordinary.clone())
            }
        } else if rec.shared {
            IngestChange::Unshared
        } else {
            IngestChange::Hidden
        };
        // A timeout or disconnect can leave this row behind without doing any
        // additional work on the hook's path.
        if let Some(turn) = &baseline
            && let Err(error) =
                inner
                    .store
                    .begin_turn_baseline(&turn.session, turn.seq, &turn.label, &turn.cwd)
        {
            tracing::warn!(%error, session = %turn.session, seq = turn.seq, "could not record unavailable turn baseline");
        }
        let finished_turn_end = published.iter().rev().find_map(|ev| {
            matches!(ev.kind, EventKind::TurnEnded { reason, .. }
                if reason != styr_core::event::TurnEndReason::Interrupted)
            .then_some(ev.seq)
        });
        // A stop (interrupt) is the owner's own turn end: never answer it with a reminder.
        let turn_ended = published.iter().any(|ev| {
            matches!(ev.kind, EventKind::TurnEnded { reason, .. }
                if reason != styr_core::event::TurnEndReason::Interrupted)
        });
        let finished_turn = rec.cwd.as_ref().and_then(|_| {
            let end = finished_turn_end?;
            let checkpoint = inner.store.finish_checkpoint_seq(&rec.id, end).ok().flatten()?;
            Some((end, checkpoint))
        });
        let publication = if published.is_empty() && matches!(change, IngestChange::Hidden) {
            None
        } else {
            let ready = Arc::new(AtomicBool::new(false));
            inner
                .ingest_publications
                .entry(rec.id.clone())
                .or_default()
                .push_back(IngestPublication {
                    ready: ready.clone(),
                    events: published,
                    change,
                });
            Some(ready)
        };
        if brief_changed {
            let _ = self.bus.send(BusMsg::BriefsChanged);
        }
        if wait_visibility_changed {
            self.refresh_waiting_on(&mut g);
        }
        if session_gone || !shared || reset_overlaps
            || (finished_turn_end.is_some() && finished_turn.is_none())
        {
            self.clear_edit_overlaps(&mut g, &rec.id);
        }
        drop(g);
        if let Some((end, checkpoint)) = finished_turn {
            self.compute_finished_turn_changes(&rec, end, checkpoint);
        }
        if session_gone {
            self.clear_long_session(&rec.id);
            self.mail.end_session(&rec.id);
        }
        // Before the events reach the bus: the notifier then sees the mark.
        for (kind, at) in budget_events {
            self.budget_event(&rec.id, rec.native.agent, &kind, at);
        }
        if let Some(model) = reported_model
            && let Err(error) = self.record_reported_launch_model(&rec.id, &model)
        {
            tracing::warn!(%error, session = %rec.id, "could not record reported launch model");
        }
        self.usage_lifecycle(
            &rec.id,
            rec.native.agent,
            started_model.as_deref().or(rec.model.as_deref()),
            usage_started,
            usage_ended,
            now,
        );
        for (seq, start) in checks_turns {
            self.checks_turn_ended(&rec, seq, start);
        }
        if wake_pipeline {
            self.wake_pipeline();
        }
        if !discarded.is_empty() {
            for prompt in discarded {
                self.discard_task_prompt(&rec.id, &prompt);
            }
            self.pipeline_changed();
        }
        if let Some(ready) = publication {
            self.publish_ingests(&rec.id, ready);
        }
        if turn_ended {
            self.circles_turn_ended(&rec.id);
            self.daily_restart_turn_ended(&rec.id);
        }
        if usage_ended
            && self
                .prompt_reviews(&rec.id)
                .is_ok_and(|reviews| !reviews.is_empty())
        {
            let _ = self.bus.send(BusMsg::PromptReviewsChanged(rec.id.clone()));
        }
        // The status may now allow typing a held phone prompt.
        self.pump_terminal(&rec.id);
        result?;
        Ok((rec.id, seqs, baseline))
    }

    fn publish_ingests(&self, id: &SessionId, ready: Arc<AtomicBool>) {
        let mut g = self.lock();
        ready.store(true, Ordering::Relaxed);
        let Some(queue) = g.ingest_publications.get_mut(id) else {
            return;
        };
        while queue
            .front()
            .is_some_and(|p| p.ready.load(Ordering::Relaxed))
        {
            let publication = queue.pop_front().expect("ready ingest");
            for event in publication.events {
                let _ = self.bus.send(BusMsg::Event(event));
            }
            match publication.change {
                IngestChange::Ordinary(valid) => self.session_changes.ordinary(id, valid),
                IngestChange::Refresh(valid) => self.session_changes.immediate(id, valid, None),
                IngestChange::Immediate(valid, seed) => {
                    self.session_changes.immediate(id, valid, Some(seed));
                }
                IngestChange::Unshared => self.session_changes.remove(id, false),
                IngestChange::Hidden => {}
            }
        }
        if queue.is_empty() {
            g.ingest_publications.remove(id);
        }
    }

    /// Turn sharing on/off for a native session (creating the record if needed).
    /// A no-op when the state is unchanged.
    pub fn set_sharing(&self, native: &NativeSessionRef, shared: bool) -> Result<SessionId> {
        let g = self.lock();
        if let Some(rec) = g.store.session_by_native(native)?
            && rec.shared == shared
        {
            return Ok(rec.id);
        }
        let (id, _, _) = self.ingest_current(
            g,
            &SessionUpdate::for_native(native.clone()),
            EventSource::Daemon,
            vec![EventKind::SharingChanged { shared }],
            IngestOptions::default(),
        )?;
        if !shared {
            self.clear_long_session(&id);
            self.recovery_forget(&id);
        }
        Ok(id)
    }

    pub fn session_by_native(&self, native: &NativeSessionRef) -> Result<Option<SessionRecord>> {
        self.lock().store.session_by_native(native)
    }

    fn summary_of(inner: &Inner, rec: SessionRecord) -> SessionSummary {
        let mut s = Self::summary_base(inner, rec);
        Self::load_summary_metadata(&inner.store, &mut s);
        s.notify_replies = inner
            .store
            .meta(&format!("notify_replies.{}", s.id))
            .ok()
            .flatten()
            .is_some();
        s
    }

    fn load_summary_metadata(store: &Store, s: &mut SessionSummary) {
        let own_branch = store.session_branch(&s.id).ok().flatten();
        let form_title = store.session_form_title(&s.id).ok().flatten();
        let size = store.size_record(&s.id).ok().flatten().map(|r| r.choice);
        Self::summary_metadata(s, own_branch, form_title, size);
        s.ladder = store.ladder_history(&s.id).ok().flatten();
    }

    fn summary_metadata(
        s: &mut SessionSummary,
        own_branch: Option<session_branches::BranchRecord>,
        form_title: Option<String>,
        size: Option<styr_core::size::SizeChoice>,
    ) {
        let own_branch = own_branch.filter(|b| b.info.review.is_none());
        s.own_branch = own_branch.as_ref().map(|b| b.info.branch.clone());
        s.own_branch_repo = own_branch.map(|b| b.info.repo);
        s.form_title = form_title;
        s.size = size;
    }

    fn summary_base(inner: &Inner, rec: SessionRecord) -> SessionSummary {
        let tracker = inner.trackers.get(&rec.id);
        let status = tracker
            .map(|t| t.status())
            .unwrap_or(styr_core::SessionStatus::Waiting);
        let activity = tracker.and_then(|t| t.activity());
        SessionSummary {
            project: None,
            id: rec.id.clone(),
            agent: rec.native.agent,
            native_id: rec.native.native_id,
            cwd: rec.cwd,
            title: rec.title,
            model: rec.model,
            shared: rec.shared,
            worker: rec.worker,
            notify_replies: false,
            status,
            waiting_on: inner.waiting_on(&rec.id, status),
            checkout_activity: None,
            edit_overlap: inner.edit_overlaps.active(&rec.id),
            created_ms: rec.created_ms,
            updated_ms: rec.updated_ms,
            last_seq: rec.last_seq,
            // Never answered yet: listed from when it started.
            spoke_ms: rec.spoke_ms.or(Some(rec.created_ms)),
            in_terminal_wrapper: false,
            can_type_now: false,
            terminal_menu_open: false,
            accepts_prompts: false,
            activity,
            mode: None,
            helper_of: None,
            asked_by: None,
            name: None,
            role: rec.role,
            effort: None,
            outdated: false,
            behind: false,
            agent_updated: false,
            out_of_budget: None,
            checks: None,
            viewer_owns_session: false,
            own_branch: None,
            own_branch_repo: None,
            form_title: None,
            token_usage: None,
            ladder: None,
            long_session: None,
            auto_fresh: false,
            auto_fresh_locked: false,
            fresh_state_folder: None,
            lead_answer: None,
            size: None,
        }
    }

    fn with_live_capabilities(
        &self,
        mut s: SessionSummary,
        auto: long_sessions::AutoFresh,
    ) -> SessionSummary {
        s.out_of_budget = self.session_out(&s.id);
        s.in_terminal_wrapper = self.terminals.is_live(&s.id);
        s.mode = s
            .in_terminal_wrapper
            .then(|| self.terminals.mode_of(&s.id))
            .flatten();
        if s.in_terminal_wrapper
            && let Some(launch) = self.terminals.launch_of(&s.id)
        {
            let (model, effort) = self.terminals.chosen(&launch);
            if model.is_some() {
                s.model = model;
            }
            s.effort = effort;
            let level = self.terminals.level_of(&launch);
            s.can_type_now = level >= styr_core::ipc::WRAPPER_LEVEL_LIVE_TERMINAL;
            s.terminal_menu_open = self.terminals.menu_blocks(&s.id);
            s.outdated = level < styr_core::ipc::WRAPPER_LEVEL_FULL;
            s.behind = level < styr_core::ipc::WRAPPER_LEVEL_MENU_OUTCOME;
        }
        s.agent_updated = self.agent_replaced.is_flagged(&s.id);
        s.long_session = self.long_session_state(&s);
        s.auto_fresh = auto.enabled;
        s.auto_fresh_locked = self.started_by_agent(&s.id).is_some();
        s.fresh_state_folder = auto.state_folder;
        s.lead_answer = self.lead_answer_shown(&s.id);
        // Claude can also take prompts through its background Stop hook.
        s.accepts_prompts = s.in_terminal_wrapper || s.agent == AgentKind::Claude;
        s
    }

    fn with_capabilities(&self, mut s: SessionSummary) -> SessionSummary {
        s.helper_of = self.helper_of(&s.id);
        s.asked_by = self.asked_from_elsewhere(&s.id);
        s.name = self.name_of(&s.id);
        s.checks = self.checks_brief(&s.id);
        let auto = self.auto_fresh_setting(&s.id);
        self.with_live_capabilities(s, auto)
    }

    pub fn summaries(&self, include_unshared: bool) -> Result<Vec<SessionSummary>> {
        Ok(self.summary_list(include_unshared, true, false)?.0)
    }

    pub(crate) fn phone_snapshot(
        &self,
        full: bool,
    ) -> Result<(Vec<SessionSummary>, Vec<PendingRequest>)> {
        self.summary_list(false, full, true)
    }

    /// Once the current app has its hello, load the initial list off both the
    /// socket runtime and the shared blocking pool used for catch-up and git.
    pub(crate) async fn initial_phone_sessions(&self, full: bool) -> Result<Vec<SessionSummary>> {
        let worker = self
            .phone_snapshots
            .get_or_init(|| {
                let (send, mut receive) = mpsc::channel::<PhoneSnapshotRequest>(8);
                let daemon = self.weak_self.clone();
                std::thread::Builder::new()
                    .name("phone-snapshot".into())
                    .spawn(move || {
                        while let Some(request) = receive.blocking_recv() {
                            let Some(daemon) = daemon.upgrade() else { break };
                            if !request.reply.is_closed() {
                                let sessions = daemon
                                    .summary_list(false, request.full, false)
                                    .map(|(sessions, _)| sessions);
                                let _ = request.reply.send(sessions);
                            }
                        }
                    })?;
                Ok(send)
            })
            .as_ref()
            .map_err(|error| anyhow::anyhow!("could not start phone snapshot worker: {error}"))?;
        let (reply, result) = oneshot::channel();
        worker
            .send(PhoneSnapshotRequest { full, reply })
            .await
            .context("phone snapshot worker stopped")?;
        result.await.context("phone snapshot worker stopped")?
    }

    fn summary_list(
        &self,
        include_unshared: bool,
        full: bool,
        with_pending: bool,
    ) -> Result<(Vec<SessionSummary>, Vec<PendingRequest>)> {
        let prices = full.then(|| self.token_prices());
        let parents = self.helper_parents();
        let mut g = self.lock();
        let rows = g.store.summary_rows(full)?;
        // One query each, instead of one per session.
        let auto_by_session: HashMap<SessionId, long_sessions::AutoFresh> = g
            .store
            .meta_with_prefix("auto_fresh.")
            .unwrap_or_default()
            .into_iter()
            .filter_map(|(k, v)| {
                let id = SessionId::from(k.strip_prefix("auto_fresh.")?);
                Some((id, serde_json::from_str(&v).ok()?))
            })
            .collect();
        let notify_replies: HashSet<SessionId> = g
            .store
            .meta_with_prefix("notify_replies.")
            .unwrap_or_default()
            .into_iter()
            .filter_map(|(key, _)| Some(SessionId::from(key.strip_prefix("notify_replies.")?)))
            .collect();
        let successors: HashMap<String, String> = g
            .store
            .meta_with_prefix("fresh_successor.")
            .unwrap_or_default()
            .into_iter()
            .collect();
        // Include unshared sessions in the relationship lookup, as the
        // individual summary does, even when they aren't part of the result.
        let folders: HashMap<_, _> = rows
            .iter()
            .map(|r| (r.record.id.clone(), r.record.cwd.clone()))
            .collect();
        // Who started whom, on purpose: a helper reporting back to the session that
        // started it must not become that session's parent (a loop in the list).
        let started: HashMap<SessionId, SessionId> = rows
            .iter()
            .filter_map(|r| {
                let id = &r.record.id;
                let by = parents.get(id).cloned().or_else(|| r.started_by.clone())?;
                (by != *id).then(|| (id.clone(), by))
            })
            .collect();
        let mut checks = g.store.latest_checks_of_sessions().unwrap_or_default();
        let prompts = g.store.last_prompt_devices(include_unshared).ok();
        if full {
            let cutoffs: HashSet<_> = rows
                .iter()
                .filter(|r| include_unshared || r.record.shared)
                .flat_map(|r| {
                    std::iter::once((r.record.id.clone(), i64::MAX)).chain(
                        r.ladder
                            .iter()
                            .flat_map(|history| &history.steps)
                            .map(|step| {
                                (step.session.clone(), step.finished_ms.unwrap_or(i64::MAX))
                            }),
                    )
                })
                .collect();
            if let Err(e) = g.store.warm_summary_token_totals(&cutoffs) {
                // Fall back to the individual reads below if the batch fails.
                tracing::warn!(%e, "could not load session token totals");
            }
        }
        let mut autos = Vec::new();
        let has_projects = !g.projects.is_empty();
        let mut family = HashMap::new();
        let mut list: Vec<SessionSummary> = rows
            .into_iter()
            .filter(|r| has_projects || include_unshared || r.record.shared)
            .filter_map(|r| {
                let mut s = Self::summary_base(&g, r.record);
                Self::summary_metadata(&mut s, r.branch, r.form_title, r.size);
                let valid = |asker: &SessionId| *asker != s.id && folders.contains_key(asker);
                // A malformed historical event must not break the session list.
                // Fall back to the old per-session lookup only on a batch error.
                let prompt = match &prompts {
                    Some(devices) => devices.get(&s.id).cloned(),
                    None => g.store.last_prompt_device(&s.id).ok().flatten(),
                };
                let prompted = prompt
                    .as_deref()
                    .and_then(|d| d.strip_prefix(crate::peers::AGENT_DEVICE_PREFIX))
                    .map(SessionId::from)
                    .map(|a| Self::fresh_successor_with(&g.store, &successors, &a))
                    .filter(valid)
                    .filter(|a| !started_under(a, &s.id, |x| started.get(x).cloned()));
                let same_folder = |asker: &SessionId| match (
                    folders.get(asker).and_then(|p| p.as_ref()),
                    s.cwd.as_ref(),
                ) {
                    (Some(x), Some(y)) => x.starts_with(y) || y.starts_with(x),
                    _ => true,
                };
                s.asked_by = prompted.as_ref().filter(|a| !same_folder(a)).cloned();
                s.helper_of = parents
                    .get(&s.id)
                    .cloned()
                    .or_else(|| r.started_by.filter(valid))
                    .or_else(|| prompted.filter(same_folder));
                if has_projects {
                    family.insert(s.id.clone(), s.helper_of.clone());
                }
                if !include_unshared && !s.shared {
                    return None;
                }
                s.name = r.name;
                s.notify_replies = notify_replies.contains(&s.id);
                autos.push(auto_by_session.get(&s.id).cloned().unwrap_or_default());
                s.checks = checks.remove(&s.id);
                s.ladder = r.ladder;
                if let Some(prices) = &prices {
                    Self::load_summary_tokens(&mut g.store, &mut s, prices);
                }
                Some(s)
            })
            .collect();
        if has_projects {
            for s in &mut list {
                s.project = g.projects.membership(&s.id, |id| {
                    Some((folders.get(id)?.as_deref(), family.get(id)?.as_ref()))
                });
            }
        }
        let pending = if with_pending {
            Self::phone_pending_requests(&g, &list)?
        } else {
            vec![]
        };
        drop(g);
        let list = list
            .into_iter()
            .zip(autos)
            .map(|(s, auto)| self.with_live_capabilities(s, auto))
            .collect();
        Ok((list, pending))
    }

    pub(crate) fn shared_session_ids(&self) -> HashSet<SessionId> {
        self.lock().shared_sessions.keys().cloned().collect()
    }

    /// The agent session that sent `id`'s latest prompt, if an agent did.
    /// The agent session that started `id` as its helper, if it's still known.
    pub(crate) fn started_by_agent(&self, id: &SessionId) -> Option<SessionId> {
        let g = self.lock();
        let key = format!("{}{id}", crate::peers::HELPER_OF_KEY);
        let asker = SessionId::from(g.store.meta(&key).ok().flatten()?.as_str());
        (asker != *id && g.store.session(&asker).ok().flatten().is_some()).then_some(asker)
    }

    pub(crate) fn set_fresh_successor(
        &self,
        old: &SessionId,
        new: &SessionId,
    ) -> Result<Vec<SessionId>> {
        let moved = self.lock().store.save_fresh_successor(old, new)?;
        let _ = self.bus.send(BusMsg::BriefsChanged);
        Ok(moved)
    }

    pub(crate) fn fresh_successor(&self, id: &SessionId) -> SessionId {
        Self::fresh_successor_in(&self.lock().store, id)
    }

    fn fresh_successor_in(store: &Store, id: &SessionId) -> SessionId {
        let links = store
            .meta_with_prefix("fresh_successor.")
            .unwrap_or_default();
        Self::fresh_successor_with(store, &links.into_iter().collect(), id)
    }

    /// Same, with the successor links (`fresh_successor.<old>` -> new) loaded once.
    fn fresh_successor_with(
        store: &Store,
        links: &HashMap<String, String>,
        id: &SessionId,
    ) -> SessionId {
        let mut current = id.clone();
        let mut seen = HashSet::new();
        while seen.insert(current.clone()) {
            let Some(next) = links.get(&format!("fresh_successor.{current}")) else {
                break;
            };
            current = SessionId::from(next.as_str());
        }
        if current == *id {
            return current;
        }
        // Intermediates may be unshared or forgotten after several refreshes.
        if store
            .session(&current)
            .ok()
            .flatten()
            .is_some_and(|s| s.shared)
            && !store
                .last_session_ended(&current)
                .ok()
                .flatten()
                .unwrap_or(false)
        {
            current
        } else {
            id.clone()
        }
    }

    pub(crate) fn clear_started_by_agent(&self, id: &SessionId) -> Result<()> {
        self.lock()
            .store
            .delete_meta(&format!("{}{id}", crate::peers::HELPER_OF_KEY))
    }

    pub(crate) fn save_started_by_agent(&self, id: &SessionId, asker: &SessionId) -> Result<()> {
        let key = format!("{}{id}", crate::peers::HELPER_OF_KEY);
        self.lock().store.set_meta(&key, asker.as_str())
    }

    /// Whether two sessions work in the same folder (or one inside the other).
    pub(crate) fn same_folder(&self, a: &SessionId, b: &SessionId) -> bool {
        let g = self.lock();
        let cwd = |id: &SessionId| g.store.session(id).ok().flatten().and_then(|s| s.cwd);
        match (cwd(a), cwd(b)) {
            (Some(x), Some(y)) => x.starts_with(&y) || y.starts_with(&x),
            _ => true,
        }
    }

    pub(crate) fn prompted_by_agent(&self, id: &SessionId) -> Option<SessionId> {
        let g = self.lock();
        let device = g.store.last_prompt_device(id).ok().flatten()?;
        let asker = SessionId::from(device.strip_prefix(crate::peers::AGENT_DEVICE_PREFIX)?);
        drop(g);
        let asker = self.fresh_successor(&asker);
        let known = asker != *id && self.lock().store.session(&asker).ok().flatten().is_some();
        // After the lock above is released: `started_parent` takes it again.
        (known && !started_under(&asker, id, |x| self.started_parent(x))).then_some(asker)
    }

    fn load_summary_tokens(store: &mut Store, s: &mut SessionSummary, prices: &tokens::Prices) {
        if let Ok(counts) = store.summary_token_totals(&s.id, i64::MAX) {
            s.token_usage = tokens::breakdown(prices, counts).0;
        }
        if let Some(history) = &mut s.ladder {
            for step in &mut history.steps {
                if let Ok(counts) =
                    store.summary_token_totals(&step.session, step.finished_ms.unwrap_or(i64::MAX))
                    && let Some(usage) = tokens::breakdown(prices, counts).0
                {
                    step.token_usage = Some(usage);
                }
            }
        }
    }

    fn finish_summary(&self, s: SessionSummary) -> SessionSummary {
        let mut s = self.with_capabilities(s);
        if self.has_projects() {
            let mut family = HashMap::new();
            family.insert(s.id.clone(), (s.cwd.clone(), s.helper_of.clone()));
            let mut parent = s.helper_of.clone();
            while let Some(id) = parent.filter(|id| !family.contains_key(id)) {
                let record = self.lock().store.session(&id).ok().flatten();
                let Some(record) = record else { break };
                parent = self.helper_of(&id);
                family.insert(id, (record.cwd, parent.clone()));
            }
            s.project = self.lock().projects.membership(&s.id, |id| {
                let (folder, parent) = family.get(id)?;
                Some((folder.as_deref(), parent.as_ref()))
            });
        }
        s
    }

    pub fn summary(&self, id: &SessionId) -> Result<Option<SessionSummary>> {
        let prices = self.token_prices();
        let mut g = self.lock();
        let Some(record) = g.store.session(id)? else {
            return Ok(None);
        };
        let mut s = Self::summary_of(&g, record);
        Self::load_summary_tokens(&mut g.store, &mut s, &prices);
        drop(g);
        Ok(Some(self.finish_summary(s)))
    }

    fn phone_summary(
        &self,
        id: &SessionId,
        seed: Option<&session_updates::SessionSeed>,
    ) -> Result<Option<session_updates::PhoneSummary>> {
        let prices = self.token_prices();
        let mut g = self.lock();
        let Some(shared) = g.shared_sessions.get(id) else {
            return Ok(None);
        };
        let visible = shared.visible.clone();
        let record = match seed {
            Some(seed) => seed.record.clone(),
            None => match g.store.session(id)? {
                Some(record) => record,
                None => return Ok(None),
            },
        };
        let mut summary = Self::summary_of(&g, record.clone());
        if let Some(seed) = seed {
            summary.status = seed.status;
            summary.waiting_on = g.waiting_on(id, seed.status);
            summary.activity.clone_from(&seed.activity);
        }
        Self::load_summary_tokens(&mut g.store, &mut summary, &prices);
        drop(g);
        let summary = self.finish_summary(summary);
        let checkout = checkouts::CheckoutInput::from_session(&record, &summary);
        Ok(Some(session_updates::PhoneSummary {
            summary,
            checkout,
            visible,
        }))
    }

    pub fn notify_session_changed(&self, id: &SessionId) {
        self.notify_session(id, true);
    }

    fn notify_session_progress(&self, id: &SessionId) {
        self.notify_session(id, false);
    }

    fn notify_session(&self, id: &SessionId, immediate: bool) {
        self.queue_session_change(&mut self.lock(), id, immediate);
    }

    fn queue_session_change(&self, g: &mut Inner, id: &SessionId, immediate: bool) {
        let Some(shared) = g.shared_sessions.get(id) else {
            return;
        };
        let valid = shared.ordinary.clone();
        if let Some(queue) = g.ingest_publications.get_mut(id) {
            queue.push_back(IngestPublication {
                ready: Arc::new(AtomicBool::new(true)),
                events: Vec::new(),
                change: if immediate {
                    IngestChange::Refresh(valid)
                } else {
                    IngestChange::Ordinary(valid)
                },
            });
        } else if immediate {
            self.session_changes.immediate(id, valid, None);
        } else {
            self.session_changes.ordinary(id, valid);
        }
    }

    pub(crate) fn set_session_wait(&self, pair: &(SessionId, SessionId), waiting: bool) {
        let mut g = self.lock();
        let changed = if waiting {
            let count = g.waits.entry(pair.clone()).or_default();
            *count += 1;
            *count == 1
        } else if let Some(count) = g.waits.get_mut(pair) {
            *count -= 1;
            if *count == 0 {
                g.waits.remove(pair);
                true
            } else {
                false
            }
        } else {
            false
        };
        if changed {
            self.refresh_waiting_on(&mut g);
        }
    }

    fn refresh_waiting_on(&self, g: &mut Inner) {
        if g.waits.is_empty() && g.waiting_on.is_empty() {
            return;
        }
        let visible = |id: &SessionId| {
            g.shared_sessions.contains_key(id)
                && !g.deferred_ended.contains(id)
                && g.trackers
                    .get(id)
                    .is_some_and(|t| t.status() != styr_core::SessionStatus::Done)
        };
        let mut direct: HashMap<&SessionId, Vec<&SessionId>> = HashMap::new();
        for (asker, target) in g.waits.keys() {
            if visible(asker) && visible(target) {
                direct.entry(target).or_default().push(asker);
            }
        }
        for askers in direct.values_mut() {
            askers.sort_unstable();
        }
        let mut updated = HashMap::new();
        for root in direct.keys().copied() {
            // Visit direct waiters first, then the sessions waiting on them.
            let mut seen = HashSet::from([root]);
            let mut todo = VecDeque::from([root]);
            let mut waiting = Vec::new();
            while let Some(session) = todo.pop_front() {
                for &asker in direct.get(session).into_iter().flatten() {
                    if seen.insert(asker) {
                        todo.push_back(asker);
                        waiting.push(asker.clone());
                    }
                }
            }
            if !waiting.is_empty() {
                updated.insert(root.clone(), waiting);
            }
        }
        let previous = std::mem::replace(&mut g.waiting_on, updated);
        let changed: HashSet<_> = previous
            .keys()
            .chain(g.waiting_on.keys())
            .filter(|id| {
                previous.get(*id) != g.waiting_on.get(*id)
                    && g.trackers.get(*id).is_some_and(|t| t.status().needs_user())
            })
            .cloned()
            .collect();
        for id in changed {
            self.queue_session_change(g, &id, true);
        }
    }

    /// Delete a session and its history; phones drop it from their list.
    pub fn forget_session(&self, id: &SessionId) -> Result<bool> {
        let _gate = self.prompt_gate.lock().unwrap_or_else(|p| p.into_inner());
        anyhow::ensure!(
            self.session_branch_record(id)?
                .is_none_or(|row| row.info.review.is_some()),
            "Apply or discard this session's own branch before forgetting it."
        );
        let assignment = self.lock().store.assigned_task(id)?;
        if let Some(assignment) = assignment {
            self.lock().store.finish_task(
                &assignment.id,
                styr_core::phone::TaskState::Failed,
                Some("Worker session was removed"),
                now_ms(),
            )?;
            self.pipeline_changed();
        }
        self.terminals.forget(id);
        self.mail.end_session(id);
        let (existed, review_roots) = {
            let mut g = self.lock();
            g.trackers.remove(id);
            g.deferred_ended.remove(id);
            g.reopened_from.remove(id);
            g.said.remove(id);
            g.store.delete_meta(&format!("name.{id}"))?;
            g.store
                .delete_meta(&format!("{}{id}", crate::peers::HELPER_OF_KEY))?;
            terminals::forget_menu_answers(&mut g.store, id)?;
            for prefix in [
                "auto_fresh",
                "notify_replies",
                "long_warning",
                "long_dismissed",
                "fresh_pending",
                "cache_offer",
            ] {
                g.store.delete_meta(&format!("{prefix}.{id}"))?;
            }
            let review_roots = g.store.review_roots(None, Some(id))?;
            let existed = g.store.delete_session(id)?;
            g.shared_sessions.remove(id);
            g.ingest_publications.remove(id);
            self.refresh_waiting_on(&mut g);
            self.clear_edit_overlaps(&mut g, id);
            if existed {
                self.session_changes.remove(id, true);
            }
            (existed, review_roots)
        };
        self.prompts.clear(id);
        self.clear_long_session(id);
        self.forget_shown(id);
        self.recovery_forget(id);
        drop(_gate);
        if !review_roots.is_empty() {
            self.sweep_review_refs(review_roots);
        }
        Ok(existed)
    }

    /// End sessions whose agent process is gone (closed terminal, crash, kill -9):
    /// they never sent SessionEnd and would otherwise wait for you forever.
    /// Shared Claude and Codex sessions with a transcript, for `follow`.
    pub fn follow_targets(&self) -> Result<Vec<crate::follow::Target>> {
        let g = self.lock();
        Ok(g.store
            .transcript_sessions()?
            .into_iter()
            .filter_map(|r| Self::follow_target_of(&g, r))
            .collect())
    }

    pub(crate) fn follow_target(&self, id: &SessionId) -> Result<Option<crate::follow::Target>> {
        let g = self.lock();
        Ok(g.store
            .session(id)?
            .and_then(|r| Self::follow_target_of(&g, r)))
    }

    fn follow_target_of(g: &Inner, r: SessionRecord) -> Option<crate::follow::Target> {
        if !r.shared || !matches!(r.native.agent, AgentKind::Claude | AgentKind::Codex) {
            return None;
        }
        let status = g.trackers.get(&r.id).map(|t| t.status());
        if status == Some(styr_core::SessionStatus::Done) {
            return None;
        }
        Some(crate::follow::Target {
            active: matches!(
                status,
                Some(styr_core::SessionStatus::Working | styr_core::SessionStatus::NeedsApproval)
            ),
            path: r.transcript_path?,
            id: r.id,
            native: r.native,
        })
    }

    pub fn reap_dead_sessions(&self) -> Result<usize> {
        self.lock().store.prune_handoff_context(now_ms())?;
        let n = self.reap_dead_sessions_after(WRAPPER_GONE_AFTER)?;
        if let Err(e) = self.refresh_agent_replaced() {
            tracing::warn!("checking for updated agents: {e:#}");
        }
        self.reap_merged_edits();
        Ok(n)
    }

    /// Flag the live sessions whose agent program was replaced or moved since the
    /// process started, and tell the phones when a session's flag changes.
    pub(crate) fn refresh_agent_replaced(&self) -> Result<()> {
        let live: Vec<(SessionId, u32)> = {
            let g = self.lock();
            g.store
                .sessions()?
                .into_iter()
                .filter(|r| {
                    g.trackers.get(&r.id).map(|t| t.status())
                        != Some(styr_core::SessionStatus::Done)
                })
                .filter_map(|r| Some((r.id, r.agent_pid?)))
                .collect()
        };
        for id in self
            .agent_replaced
            .update(&live, agent_replaced::image_of, agent_replaced::stat)
        {
            self.notify_session_changed(&id);
        }
        Ok(())
    }

    /// `gone_after`: how long a wrapper with no agent pid must be away.
    pub(crate) fn reap_dead_sessions_after(
        &self,
        gone_after: std::time::Duration,
    ) -> Result<usize> {
        let candidates: Vec<SessionRecord> = {
            let g = self.lock();
            g.store
                .sessions()?
                .into_iter()
                .filter(|r| {
                    g.trackers.get(&r.id).map(|t| t.status())
                        != Some(styr_core::SessionStatus::Done)
                })
                .filter(|r| !g.reopening.contains(&r.id))
                .filter(|r| {
                    r.agent_pid.is_some() || self.terminals.wrapper_gone_for(&r.id, gone_after)
                })
                .collect()
        };
        let mut n = 0;
        for rec in candidates {
            let alive = match rec.agent_pid {
                // SAFETY: kill with signal 0 only checks that the process exists.
                Some(pid) => {
                    (unsafe { libc::kill(pid as libc::pid_t, 0) }) == 0
                        || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
                }
                None => false,
            };
            if alive {
                continue;
            }
            // Revalidate under the store lock. A replacement could have reserved its
            // launch and cleared the old PID since the reaper collected this record.
            let (_, ended, _) = self.ingest_current(
                self.lock(),
                &SessionUpdate::for_native(rec.native.clone()),
                EventSource::Daemon,
                vec![EventKind::SessionEnded {
                    reason: Some("the agent process exited".into()),
                }],
                IngestOptions {
                    reaping: Some(&rec),
                    ..Default::default()
                },
            )?;
            if ended.is_empty() {
                continue;
            }
            tracing::info!(session = %rec.id, pid = ?rec.agent_pid, "agent process is gone; ending the session");
            self.prompts.clear(&rec.id);
            n += 1;
        }
        Ok(n)
    }

    // ---- agent versions ----

    pub(crate) fn is_verified(&self, agent: AgentKind, version: &str) -> bool {
        let built_in = self
            .adapter(agent)
            .is_some_and(|a| a.verified_versions().contains(&version));
        built_in
            || self
                .lock()
                .store
                .meta(&format!("verified.{agent}"))
                .ok()
                .flatten()
                .is_some_and(|list| list.split(',').any(|v| v == version))
    }

    pub fn mark_verified(&self, agent: AgentKind, version: &str) -> Result<()> {
        let key = format!("verified.{agent}");
        let mut g = self.lock();
        let mut list: Vec<String> = g
            .store
            .meta(&key)?
            .map(|l| l.split(',').map(str::to_owned).collect())
            .unwrap_or_default();
        if !list.iter().any(|v| v == version) {
            list.push(version.to_owned());
            g.store.set_meta(&key, &list.join(","))?;
        }
        Ok(())
    }

    pub fn agent_versions(&self) -> Vec<styr_core::ipc::AgentVersionInfo> {
        AgentKind::ALL
            .into_iter()
            .filter_map(|agent| {
                let version = self
                    .lock()
                    .store
                    .meta(&format!("seen.{agent}"))
                    .ok()
                    .flatten()?;
                let verified = self.is_verified(agent, &version);
                Some(styr_core::ipc::AgentVersionInfo {
                    agent,
                    version,
                    verified,
                    last_check: self.last_check(agent),
                })
            })
            .collect()
    }

    /// Things worth telling the user about, shown by `styr status`, `styr doctor` and the phone.
    pub fn warnings(&self) -> Vec<String> {
        self.agent_warnings()
            .into_iter()
            .chain(crate::gatekeeper::codex_warning())
            .collect()
    }

    /// Agent versions that aren't verified: checking, failed, or never checked.
    pub fn agent_warnings(&self) -> Vec<String> {
        let checking = self.agent_checking();
        self.agent_versions()
            .into_iter()
            .filter(|a| !a.verified)
            .map(|a| {
                let name = agent_watch::agent_name(a.agent);
                match &a.last_check {
                    Some(c) if c.version == a.version => agent_watch::check_line(a.agent, c),
                    _ if checking == Some(a.agent) => {
                        format!("{name} {} installed — checking it now.", a.version)
                    }
                    _ => format!(
                        "{name} {} hasn't been checked with Styrman yet. Run `styr doctor --live --agent {}` on the machine.",
                        a.version,
                        a.agent.as_str()
                    ),
                }
            })
            .collect()
    }

    // ---- phones ----

    pub fn pusher(&self) -> Option<Arc<crate::push::Pusher>> {
        self.pusher
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    /// (Re)load the APNs config from the data dir.
    pub fn reload_push(&self, dir: Option<&std::path::Path>) -> Result<bool> {
        if let Some(d) = dir {
            *self.data_dir.lock().unwrap_or_else(|p| p.into_inner()) = Some(d.to_path_buf());
        }
        let Some(dir) = self
            .data_dir
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
        else {
            return Ok(false);
        };
        let p = crate::push::Pusher::load(&dir)?.map(|mut p| {
            p.failures = self.health.failures.clone();
            Arc::new(p)
        });
        let on = p.is_some();
        *self.pusher.write().unwrap_or_else(|p| p.into_inner()) = p;
        Ok(on)
    }

    pub(crate) fn lock_store_devices(&self) -> Result<Vec<crate::store::DeviceRecord>> {
        self.lock().store.devices()
    }

    pub fn set_push_token(
        &self,
        device: &str,
        token: &str,
        env: &str,
        platform: styr_core::phone::PushPlatform,
    ) -> Result<()> {
        self.lock()
            .store
            .set_push_token(device, token, env, platform)
    }

    pub(crate) fn forget_push_token(&self, device: &crate::store::DeviceRecord) -> Result<()> {
        self.lock().store.forget_push_token(device)
    }

    pub fn set_notify(&self, device: &str, on: bool, finished: bool) -> Result<()> {
        self.lock().store.set_notify(device, on, finished)
    }

    pub fn set_notify_checks(
        &self,
        device: &str,
        checks: styr_core::phone::ChecksNotify,
    ) -> Result<()> {
        self.lock().store.set_notify_checks(device, checks.as_str())
    }

    pub fn set_reminder_minutes(&self, device: &str, minutes: u32) -> Result<()> {
        self.lock().store.set_reminder_minutes(device, minutes)
    }

    /// Like `set_activity_token`, without waking the Live Activity loop (it calls this).
    pub fn set_activity_token_quiet(
        &self,
        device: &str,
        start: bool,
        token: Option<&str>,
    ) -> Result<()> {
        self.lock().store.set_activity_token(device, start, token)
    }

    pub fn set_activity_token(&self, device: &str, start: bool, token: Option<&str>) -> Result<()> {
        self.lock().store.set_activity_token(device, start, token)?;
        // A new token gets the current state right away.
        let _ = self.bus.send(BusMsg::LiveTokens);
        Ok(())
    }

    /// An app displayed this request (`request_shown`): no fallback push for it.
    /// Only a device that may answer it, and would be alerted about it, counts:
    /// a viewer looking at it says nothing about whether the approver saw it.
    pub(crate) fn request_shown(&self, device: &str, session: &SessionId, request: &RequestId) {
        let may_answer = self.notification_request_open(session, request)
            && self
                .check(device, crate::api::Need::Permission(request), Some(session))
                .is_ok()
            && self
                .can_receive_notification(
                    device,
                    Some(session),
                    Some(request.as_str()),
                    false,
                    false,
                )
                .unwrap_or(false);
        if !may_answer {
            return;
        }
        let mut shown = self.shown_requests.lock().unwrap_or_else(|p| p.into_inner());
        let key = (session.clone(), request.clone());
        if !shown.contains(&key) {
            shown.push_back(key);
            if shown.len() > 512 {
                shown.pop_front();
            }
        }
    }

    pub(crate) fn was_request_shown(&self, session: &SessionId, request: &RequestId) -> bool {
        self.shown_requests
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .iter()
            .any(|(s, r)| s == session && r == request)
    }

    /// Connected phones, and which of them report what they display.
    pub(crate) fn connected_phones(&self) -> std::collections::HashMap<String, bool> {
        self.phone_presence.live_phones()
    }

    pub fn is_device_live(&self, device: &str) -> bool {
        self.phone_presence.is_live(device)
    }

    pub(crate) fn deliver_terminal_prompt(&self, session: &SessionId, idle: bool) -> bool {
        // Queue transfers acquire these locks in the same order.
        let _delivery = self
            .terminals
            .delivery_gate
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let mut g = self.lock();
        let resend_idle = idle
            && g.trackers.get(session).is_none_or(|tracker| {
                self.terminals.delivery_status(session, tracker)
                    == styr_core::SessionStatus::Waiting
            });
        self.terminals.try_deliver_locked(
            session,
            idle,
            resend_idle,
            Some(&mut g.store),
            |prompt| {
                self.publish_prompt_handoff(session, prompt);
            })
    }

    fn publish_prompt_handoff(&self, session: &SessionId, prompt: &crate::prompts::QueuedPrompt) {
        for part in prompt.members() {
            if part.app
                && let Some(id) = &part.id
            {
                let _ = self.bus.send(BusMsg::PromptHandedOff(
                    session.clone(),
                    part.device.clone(),
                    id.clone(),
                ));
            }
        }
    }

    pub(crate) fn still_waiting_prompt(
        &self,
        session: &SessionId,
        prompt: crate::prompts::QueuedPrompt,
    ) -> Option<crate::prompts::QueuedPrompt> {
        let g = self.lock();
        let waiting = prompt
            .into_parts()
            .into_iter()
            .filter(|part| {
                part.key
                    .as_deref()
                    .is_none_or(|key| g.store.waiting_key(session, key).unwrap_or(true))
            })
            .collect::<Vec<_>>();
        (!waiting.is_empty()).then(|| crate::prompts::QueuedPrompt::combine(waiting))
    }

    fn offer_hook_prompt(&self, session: &SessionId, prompt: crate::prompts::QueuedPrompt) -> bool {
        let result = {
            let mut g = self.lock();
            if prompt.members().iter().any(|part| part.is_brief_resend())
                && g.trackers
                    .get(session)
                    .is_some_and(|t| t.status() != styr_core::SessionStatus::Waiting)
            {
                drop(g);
                self.prompts.requeue_front(session, prompt);
                return false;
            }
            g.store.mark_prompt_dispatch(session, "hook", &prompt)
        };
        match result {
            Ok(batch) => {
                self.publish_prompt_handoff(session, &prompt);
                if batch.is_none() {
                    self.prompts.offer(session, prompt);
                }
                self.schedule_prompt_review(session);
                true
            }
            Err(error) => {
                tracing::warn!(%session, %error, "could not record background prompt offer");
                if let Some(waiting) = self.still_waiting_prompt(session, prompt) {
                    self.prompts.requeue_front(session, waiting);
                }
                false
            }
        }
    }

    pub(crate) fn schedule_prompt_review(&self, session: &SessionId) {
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            let bus = self.bus.clone();
            let session = session.clone();
            runtime.spawn(async move {
                tokio::time::sleep(crate::prompts::PICKUP_GRACE).await;
                let _ = bus.send(BusMsg::PromptReviewsChanged(session));
                let _ = bus.send(BusMsg::PipelineWake);
            });
        }
    }

    pub(crate) fn has_active_prompt_offer(&self, session: &SessionId) -> bool {
        self.prompts.has_offered(session)
            || self
                .lock()
                .store
                .active_prompt_dispatch(session)
                .unwrap_or(true)
    }

    pub(crate) fn has_pending_prompt_work(&self, session: &SessionId) -> bool {
        self.prompts.queued(session) != 0
            || self.terminals.has_pending_prompt(session)
            || self.prompts.has_offered(session)
            // While a StopWait is receiving its channel value, the durable row
            // still counts as waiting until the offer is recorded.
            || self.lock().store.waiting_or_active_prompt(session).unwrap_or(true)
    }

    fn claim_prompt_dispatch(
        &self,
        session: &SessionId,
        route: &str,
        matches: impl Fn(&crate::prompts::QueuedPrompt, bool) -> bool,
    ) -> Result<Option<crate::prompts::QueuedPrompt>> {
        let mut g = self.lock();
        let offers = g.store.prompt_dispatches(session)?;
        let mut offers = offers
            .into_iter()
            .filter(|offer| offer.route == route && !offer.review_only)
            .collect::<Vec<_>>();
        let index = offers
            .iter()
            .position(|offer| matches(&offer.prompt, false))
            .or_else(|| offers.iter().position(|offer| matches(&offer.prompt, true)));
        let Some(index) = index else { return Ok(None) };
        let offer = offers.swap_remove(index);
        g.store.finish_prompt_dispatch(session, &offer.batch)?;
        drop(g);
        if offer.needs_review(now_ms()) {
            let _ = self.bus.send(BusMsg::PromptReviewsChanged(session.clone()));
        }
        Ok(Some(offer.prompt))
    }

    fn claim_hook_prompt(
        &self,
        session: &SessionId,
        text: &str,
    ) -> Result<Option<crate::prompts::QueuedPrompt>> {
        Ok(self
            .claim_prompt_dispatch(session, "hook", |prompt, wrapped| {
                !wrapped && prompt.matches_wake(text)
            })?
            .or_else(|| self.prompts.claim_wake(session, text)))
    }

    fn claim_terminal_prompt(
        &self,
        session: &SessionId,
        text: &str,
    ) -> Result<Option<crate::prompts::QueuedPrompt>> {
        Ok(self
            .claim_prompt_dispatch(session, "terminal", |prompt, wrapped| {
                crate::terminals::terminal_offer_matches(prompt, text, wrapped)
            })?
            .or_else(|| self.terminals.claim_typed(session, text)))
    }

    fn cancel_queued_prompt(&self, session: &SessionId, id: &str) -> Result<()> {
        let _gate = self.prompt_gate.lock().unwrap_or_else(|p| p.into_inner());
        let mut g = self.lock();
        let result = g.store.cancel_prompt(session, id);
        self.terminals.remove_prompt(session, id);
        self.prompts.remove_prompt(session, id);
        result
    }

    pub(crate) fn recall_prompt(
        &self,
        session: &SessionId,
        id: &str,
        device: &str,
    ) -> Result<crate::store::RecallResult> {
        use crate::store::RecallResult;
        let _gate = self.prompt_gate.lock().unwrap_or_else(|p| p.into_inner());
        {
            let mut g = self.lock();
            if !g.store.session(session)?.is_some_and(|s| s.shared) {
                return Ok(RecallResult::Unavailable);
            }
            // Both delivery paths must claim the same durable row before
            // sending. Keep the store locked while removing the queue copies.
            let result = g.store.recall_prompt(session, id, device)?;
            if !matches!(result, RecallResult::Recalled) {
                return Ok(result);
            }
            self.terminals.remove_prompt(session, id);
            self.prompts.remove_prompt(session, id);
        }
        self.remove_recalled_cache_prompt(session, id);
        self.wake_pipeline();
        Ok(RecallResult::Recalled)
    }

    pub(crate) fn recall_already_succeeded(
        &self,
        session: &SessionId,
        id: &str,
        device: &str,
    ) -> Result<bool> {
        Ok(self
            .lock()
            .store
            .app_prompt_owner(session, id)?
            .is_some_and(|(owner, recalled)| owner == device && recalled))
    }

    pub(crate) fn app_prompt_status(
        &self,
        session: &SessionId,
        id: &str,
        device: &str,
    ) -> Result<styr_core::phone::PromptStatus> {
        self.lock().store.app_prompt_status(session, id, device)
    }

    pub(crate) fn prompt_confirmed(&self, session: &SessionId, id: &str) -> bool {
        self.lock()
            .store
            .prompt_delivered(session, id)
            .unwrap_or(false)
    }

    pub(crate) fn prompt_reviews(
        &self,
        session: &SessionId,
    ) -> Result<Vec<styr_core::phone::PromptReview>> {
        let g = self.lock();
        if !g.store.session(session)?.is_some_and(|s| s.shared) {
            return Ok(vec![]);
        }
        let now = now_ms();
        Ok(g.store
            .prompt_dispatches(session)?
            .into_iter()
            .filter(|offer| offer.needs_review(now))
            .map(|offer| styr_core::phone::PromptReview {
                batch: offer.batch,
                prompt_ids: offer
                    .prompt
                    .members()
                    .iter()
                    .filter_map(|p| p.id.clone())
                    .collect(),
                includes_anonymous: offer.prompt.members().iter().any(|p| p.id.is_none()),
                text: offer.prompt.text,
            })
            .collect())
    }

    pub(crate) fn review_prompt(
        &self,
        session: &SessionId,
        batch: &str,
        retry: bool,
    ) -> Result<()> {
        let _gate = self.prompt_gate.lock().unwrap_or_else(|p| p.into_inner());
        let g = self.lock();
        let record = g
            .store
            .session(session)?
            .filter(|s| s.shared)
            .context("unknown session")?;
        let offer = g
            .store
            .prompt_dispatches(session)?
            .into_iter()
            .find(|offer| offer.batch == batch && offer.needs_review(now_ms()))
            .context("this prompt no longer needs review")?;

        if retry {
            anyhow::ensure!(
                g.trackers
                    .get(session)
                    .is_none_or(|t| t.status() != styr_core::SessionStatus::Done),
                "the session has ended"
            );
            let terminal = self.terminals.is_live(session)
                || (record.native.agent != AgentKind::Claude && offer.route == "terminal");
            let queue = if terminal { "terminal" } else { "hook" };
            g.store.retry_prompt_dispatch(session, batch, queue)?;
            let parts = offer.prompt.into_parts();
            if terminal {
                for part in parts {
                    self.terminals.enqueue(session, part);
                }
                drop(g);
                self.pump_terminal(session);
            } else {
                self.prompts.submit_many(session, parts);
            }
        } else {
            g.store.dismiss_prompt_dispatch(session, batch)?;
            drop(g);
            self.prompts.forget_reviewed(session, &offer.prompt);
        }
        let _ = self.bus.send(BusMsg::PromptReviewsChanged(session.clone()));
        Ok(())
    }

    /// A prompt typed on the phone for a shared session.
    pub fn send_prompt(
        &self,
        session: &SessionId,
        text: &str,
        device: styr_core::ids::DeviceId,
        id: Option<String>,
    ) -> Result<crate::prompts::Delivery> {
        anyhow::ensure!(
            !id.as_deref()
                .is_some_and(|id| id.starts_with(BRIEF_DELIVERY_PREFIX)),
            "reserved prompt id"
        );
        self.send_prompt_from(session, text, device, id, false)
    }

    pub(crate) fn send_app_prompt(
        &self,
        session: &SessionId,
        text: &str,
        device: styr_core::ids::DeviceId,
        id: Option<String>,
    ) -> Result<crate::prompts::Delivery> {
        anyhow::ensure!(
            !id.as_deref()
                .is_some_and(|id| id.starts_with(BRIEF_DELIVERY_PREFIX)),
            "reserved prompt id"
        );
        self.send_prompt_from(session, text, device, id, true)
    }

    fn send_prompt_from(
        &self,
        session: &SessionId,
        text: &str,
        device: styr_core::ids::DeviceId,
        id: Option<String>,
        app: bool,
    ) -> Result<crate::prompts::Delivery> {
        let text = text.trim();
        anyhow::ensure!(!text.is_empty(), "empty prompt");
        let _gate = self.prompt_gate.lock().unwrap_or_else(|p| p.into_inner());
        self.send_prompt_gated(session, text, device, id, app)
    }

    /// A next-step button's reply. Freshness and the once-only claim are decided under
    /// the prompt gate, the same lock every other prompt is accepted under, so no prompt
    /// can be accepted between the check and the enqueue. The claim is stored (it
    /// survives a restart) and released if the prompt is not accepted.
    pub fn send_next_step(
        &self,
        session: &SessionId,
        text: &str,
        device: styr_core::ids::DeviceId,
        turn: u64,
    ) -> Result<crate::prompts::Delivery> {
        let text = text.trim();
        anyhow::ensure!(!text.is_empty(), "empty prompt");
        let _gate = self.prompt_gate.lock().unwrap_or_else(|p| p.into_inner());
        self.claim_next_step(session, turn)
            .map_err(|message| anyhow::anyhow!(message))?;
        let result = self.send_prompt_gated(session, text, device, None, false);
        if result.is_err() {
            let _ = self.lock().store.release_next_step(session, turn);
        }
        result
    }

    /// Claim the next-step buttons of the turn ending at `turn` of `session` (call under
    /// `prompt_gate`; see `send_next_step`). Refused when anything came after that turn:
    /// your own message, another turn, the agent working again, or a prompt already
    /// accepted but not yet picked up; or when a button of that turn was already sent
    /// (stored, so it holds across a restart and across devices).
    fn claim_next_step(&self, session: &SessionId, turn: u64) -> Result<(), String> {
        let summary = self
            .summary(session)
            .map_err(|e| format!("{e:#}"))?
            .filter(|s| s.shared)
            .ok_or_else(|| format!("unknown session {session}"))?;
        // Claim first: a second tap says "already sent", not "out of date" (the first
        // one's own prompt is queued by then).
        if !self
            .lock()
            .store
            .claim_next_step(session, turn)
            .map_err(|e| format!("{e:#}"))?
        {
            return Err("that suggestion was already sent".into());
        }
        let moved_on = summary.status == styr_core::SessionStatus::Working
            || self
                .events(session, turn, 5000)
                .map_err(|e| format!("{e:#}"))?
                .iter()
                .any(|e| {
                    matches!(
                        e.kind,
                        styr_core::event::EventKind::UserMessage { .. }
                            | styr_core::event::EventKind::TurnEnded { .. }
                    )
                })
            || self
                .lock()
                .store
                .has_queued_prompts(session)
                .map_err(|e| format!("{e:#}"))?;
        if moved_on {
            let _ = self.lock().store.release_next_step(session, turn);
            return Err(crate::quick::STALE_NEXT_STEP.into());
        }
        Ok(())
    }

    fn send_prompt_gated(
        &self,
        session: &SessionId,
        text: &str,
        device: styr_core::ids::DeviceId,
        id: Option<String>,
        app: bool,
    ) -> Result<crate::prompts::Delivery> {
        use crate::prompts::Delivery;
        use styr_core::phone::PromptStatus;
        if let Some(key) = id.as_deref() {
            {
                let g = self.lock();
                if let Some((owner, _)) = g
                    .store
                    .app_prompt_owner(session, key)
                    .context(crate::prompts::SAVE_ERROR)?
                {
                    anyhow::ensure!(owner == device.as_str(), "Prompt belongs to another sender");
                    return Ok(
                        match g.store.app_prompt_status(session, key, device.as_str())? {
                            PromptStatus::Queued { position, .. } => {
                                Delivery::Queued(position as usize)
                            }
                            PromptStatus::Handed { .. } | PromptStatus::Gone => Delivery::Delivered,
                        },
                    );
                }
                if app {
                    // This id may have been accepted by an older daemon.
                    if g.store.prompt_pending(session, key)? {
                        return Ok(Delivery::Queued(1));
                    }
                    if g.store.prompt_delivered(session, key)? {
                        return Ok(Delivery::Delivered);
                    }
                }
            }
            if app {
                return self.send_phone_prompt(session, text, device, id, true);
            }
            return self.prompts.once(session, key, || {
                {
                    let g = self.lock();
                    if g.store
                        .prompt_pending(session, key)
                        .context(crate::prompts::SAVE_ERROR)?
                    {
                        return Ok(crate::prompts::Delivery::Queued(1));
                    }
                    if g.store
                        .prompt_delivered(session, key)
                        .context(crate::prompts::SAVE_ERROR)?
                    {
                        return Ok(crate::prompts::Delivery::Delivered);
                    }
                }
                self.send_phone_prompt(session, text, device, id.clone(), false)
            });
        }
        self.send_phone_prompt(session, text, device, None, false)
    }

    fn send_phone_prompt(
        &self,
        session: &SessionId,
        text: &str,
        device: styr_core::ids::DeviceId,
        id: Option<String>,
        app: bool,
    ) -> Result<crate::prompts::Delivery> {
        if crate::prompts::has_terminal_controls(text) {
            let g = self.lock();
            anyhow::ensure!(
                !Self::requires_text_prompt(&g.store, &device)?,
                "Prompts in team mode must contain text without terminal controls."
            );
        }
        // Too long to type into a terminal: it goes as a file the agent reads, and
        // a short message pointing at it (a long paste never fails to send).
        let pointer;
        let text = if text.chars().count() > crate::prompts::MAX_PROMPT_CHARS {
            let path = self.save_upload(session, "message.md", text.as_bytes())?;
            pointer = crate::prompts::long_prompt_pointer(&path);
            pointer.as_str()
        } else {
            text
        };
        let mut prompt = crate::prompts::QueuedPrompt::new(text, device, id);
        prompt.app = app;
        self.send_user_prompt(session, prompt)
    }

    /// Whether `device` is a paired phone or another app, whose person's role counts
    /// (not this Mac's own CLI, jobs or agents).
    fn remote_device(store: &Store, device: &styr_core::ids::DeviceId) -> Result<bool> {
        Ok(device.as_str().starts_with(apps::APP_DEVICE_PREFIX)
            || store.device(device.as_str())?.is_some())
    }

    pub(crate) fn requires_text_prompt(
        store: &Store,
        device: &styr_core::ids::DeviceId,
    ) -> Result<bool> {
        Ok(store.team_mode()? == policy::Mode::Team
            && Self::remote_device(store, device)?
            && !store
                .person_for_device(device.as_str())?
                .is_some_and(|p| p.role == policy::Role::Owner))
    }

    pub(crate) fn enqueue_terminal_prompt(
        &self,
        session: &SessionId,
        mut prompt: crate::prompts::QueuedPrompt,
    ) -> Result<usize> {
        let g = self.lock();
        Self::persist_prompt(&g, session, "terminal", &mut prompt)?;
        Ok(self.terminals.enqueue(session, prompt))
    }

    fn persist_prompt(
        inner: &Inner,
        session: &SessionId,
        queue: &str,
        prompt: &mut crate::prompts::QueuedPrompt,
    ) -> Result<()> {
        Self::validate_prompt_lifecycle(inner, session, prompt)?;
        anyhow::ensure!(
            inner
                .trackers
                .get(session)
                .is_none_or(|t| t.status() != styr_core::SessionStatus::Done),
            "the session has ended"
        );
        inner.store.enqueue_prompt(session, queue, prompt)?;
        prompt.session_since = None;
        Ok(())
    }

    fn validate_prompt_lifecycle(
        inner: &Inner,
        session: &SessionId,
        prompt: &crate::prompts::QueuedPrompt,
    ) -> Result<()> {
        if let Some(since) = prompt.session_since {
            anyhow::ensure!(
                Self::peer_asker_active(inner, session, since)?,
                "the session that asked for the reply closed or stopped sharing"
            );
        }
        lead_wait::admit(&inner.store, prompt)
    }

    fn peer_asker_active(inner: &Inner, session: &SessionId, since: u64) -> Result<bool> {
        Ok(inner.shared_sessions.contains_key(session)
            && inner
                .trackers
                .get(session)
                .is_some_and(|t| t.status() != styr_core::SessionStatus::Done)
            && !inner.store.session_closed_since(session, since)?)
    }

    pub(crate) fn peer_asker_continues(&self, session: &SessionId, since: u64) -> Result<bool> {
        Self::peer_asker_active(&self.lock(), session, since)
    }

    pub(crate) fn send_late_prompt(
        &self,
        session: &SessionId,
        prompt: crate::prompts::QueuedPrompt,
    ) -> Result<crate::prompts::Delivery> {
        let _gate = self.prompt_gate.lock().unwrap_or_else(|p| p.into_inner());
        self.send_user_prompt(session, prompt)
    }

    fn send_prompt_once(
        &self,
        session: &SessionId,
        mut prompt: crate::prompts::QueuedPrompt,
    ) -> Result<crate::prompts::Delivery> {
        let summary = self
            .summary(session)?
            .filter(|s| s.shared)
            .context("unknown session")?;
        anyhow::ensure!(
            summary.status != styr_core::SessionStatus::Done,
            "the session has ended"
        );
        anyhow::ensure!(
            summary.accepts_prompts,
            "This session wasn't started through Styrman, so it can't take messages from the phone. Start it again in a new terminal tab after `styr setup`."
        );
        let delivery = if self.terminals.is_live(session) {
            let position = self.enqueue_terminal_prompt(session, prompt)?;
            if position == 1 && self.pump_terminal(session) {
                crate::prompts::Delivery::Delivered
            } else {
                crate::prompts::Delivery::Queued(position)
            }
        } else {
            let g = self.lock();
            Self::persist_prompt(&g, session, "hook", &mut prompt)?;
            self.prompts.submit(session, prompt)
        };
        tracing::info!(%session, ?delivery, "prompt from the phone");
        Ok(delivery)
    }

    /// From the phone: switch a session's permission mode. Only Claude, and only inside
    /// `styr claude` (the wrapper presses Shift+Tab until its footer shows `mode`).
    pub fn set_mode(&self, session: &SessionId, mode: &str) -> Result<()> {
        anyhow::ensure!(
            crate::terminals::MODES.contains(&mode),
            "unknown mode {mode}"
        );
        let summary = self
            .summary(session)?
            .filter(|s| s.shared)
            .context("unknown session")?;
        anyhow::ensure!(
            summary.agent == AgentKind::Claude,
            "Only Claude's mode can be changed from the phone so far."
        );
        anyhow::ensure!(
            summary.status != styr_core::SessionStatus::Done,
            "the session has ended"
        );
        let launch = self
            .terminals
            .launch_of(session)
            .filter(|_| self.terminals.is_live(session))
            .context("To change its mode from here, start it with `styr claude`.")?;
        self.terminals.set_mode(&launch, mode);
        tracing::info!(%session, mode, "mode change from the phone");
        Ok(())
    }

    /// The name the user gave a session, if any.
    pub fn name_of(&self, session: &SessionId) -> Option<String> {
        self.lock()
            .store
            .meta(&format!("name.{session}"))
            .ok()
            .flatten()
            .filter(|n| !n.is_empty())
    }

    /// Name a session (empty: its own title again). Phones show the name; its cmux
    /// tab takes it too when it runs in a `styr` new enough to title tabs.
    pub fn rename(&self, session: &SessionId, name: &str) -> Result<()> {
        self.rename_session(session, name, false).map(|_| ())
    }

    /// Returns the new name when a shared, active Lead's display name changed.
    pub(crate) fn rename_session(
        &self,
        session: &SessionId,
        name: &str,
        shared_only: bool,
    ) -> Result<Option<String>> {
        let (name, changed_lead) = {
            let mut g = self.lock();
            let record = g
                .store
                .session(session)?
                .filter(|s| !shared_only || s.shared)
                .context("unknown session")?;
            let is_lead = record.role == Some(styr_core::ipc::SessionRole::Lead);
            let name = if is_lead {
                repos::normalize_lead_name(name)
            } else {
                normalize_session_name(name)?
            };
            let key = format!("name.{session}");
            let active = g
                .trackers
                .get(session)
                .is_none_or(|t| t.status() != styr_core::SessionStatus::Done);
            let changed = if is_lead && record.shared && active {
                let old = repos::normalize_lead_name(&g.store.meta(&key)?.unwrap_or_default());
                repos::lead_display_name(&old) != repos::lead_display_name(&name)
            } else {
                false
            };
            g.store.set_meta(&key, &name)?;
            (name, changed)
        };
        if let Some(launch) = self
            .terminals
            .launch_of(session)
            .filter(|l| self.terminals.is_live(session) && self.terminals.level_of(l) >= 3)
        {
            self.terminals.set_title(&launch, &name);
        }
        self.notify_session_changed(session);
        tracing::info!(%session, "renamed");
        Ok(changed_lead.then_some(name))
    }

    /// `rename`, from the phone: shared sessions only.
    pub fn rename_shared(&self, session: &SessionId, name: &str) -> Result<()> {
        self.rename_session(session, name, true).map(|_| ())
    }

    /// Read or change the setting under the same lock used to forget sessions.
    pub(crate) fn notify_replies(
        &self,
        session: &SessionId,
        on: Option<bool>,
        shared_only: bool,
    ) -> Result<bool> {
        let mut g = self.lock();
        g.store
            .session(session)?
            .filter(|record| !shared_only || record.shared)
            .context("unknown session")?;
        let key = format!("notify_replies.{session}");
        let Some(on) = on else {
            return Ok(g.store.meta(&key)?.is_some());
        };
        if on {
            g.store.set_meta(&key, "1")?;
        } else {
            g.store.delete_meta(&key)?;
        }
        drop(g);
        self.notify_session_changed(session);
        Ok(on)
    }

    /// From the phone: quit the agent in its terminal (and close the tab if the phone
    /// opened it), then stop sharing. A session that has already ended is just removed.
    pub fn end_session(&self, session: &SessionId) -> Result<()> {
        let summary = self
            .summary(session)?
            .filter(|s| s.shared)
            .context("unknown session")?;
        let native =
            styr_core::ids::NativeSessionRef::new(summary.agent, summary.native_id.clone());
        if summary.status != styr_core::SessionStatus::Done {
            let launch = self
                .terminals
                .launch_of(session)
                .filter(|_| self.terminals.is_live(session))
                .context(
                    "This session isn't running in `styr` on the machine, so it can't be ended from here. Quit it in its terminal.",
                )?;
            self.terminals.end(&launch);
            tracing::info!(%session, "ending the session from the phone");
        }
        if self
            .session_branch_record(session)?
            .is_none_or(|row| row.info.review.is_some())
        {
            self.set_sharing(&native, false)?;
        }
        Ok(())
    }

    /// From the phone: restart the agent with another model and/or effort, resuming
    /// the same conversation in the same terminal. Only while it waits for a prompt:
    /// restarting mid-turn would lose the turn.
    pub fn set_model(
        &self,
        session: &SessionId,
        model: Option<String>,
        effort: Option<String>,
    ) -> Result<()> {
        let summary = self
            .summary(session)?
            .filter(|s| s.shared)
            .context("unknown session")?;
        anyhow::ensure!(
            model.is_some() || effort.is_some(),
            "Choose a model or effort."
        );
        let safe = |v: &Option<String>| {
            v.as_deref().is_none_or(|v| {
                !v.is_empty()
                    && v.len() <= 80
                    && v.bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"-._:[]/".contains(&b))
            })
        };
        anyhow::ensure!(safe(&model) && safe(&effort), "That isn't a model name.");
        let launch = self
            .terminals
            .launch_of(session)
            .filter(|_| self.terminals.is_live(session))
            .context("Its model can only be changed for sessions started with `styr` (or from the phone).")?;
        anyhow::ensure!(
            self.terminals.level_of(&launch) >= 2,
            "{OLDER_WRAPPER} to change its model from here."
        );
        anyhow::ensure!(
            !matches!(
                summary.status,
                styr_core::SessionStatus::Working | styr_core::SessionStatus::NeedsApproval
            ),
            "It's working: change the model once it's done (or stop it first)."
        );
        let mode = (summary.agent == AgentKind::Claude)
            .then(|| self.terminals.mode_of(session))
            .flatten();
        tracing::info!(%session, ?model, ?effort, "restarting with another model from the phone");
        self.terminals.restart(
            &launch,
            crate::terminals::Restart {
                resume: summary.native_id,
                model,
                effort,
                mode,
            },
        );
        Ok(())
    }

    /// Reopen an existing conversation in a fresh wrapper running the current binary.
    pub async fn reopen_session(self: &Arc<Self>, session: &SessionId) -> Result<SessionId> {
        self.reopen_session_with(
            session,
            REOPEN_QUIET,
            REOPEN_TIMEOUT,
            |cwd, title, command, launch| {
                crate::launcher::open_terminal(&title, &cwd, &command, &launch, None)
            },
        )
        .await
    }

    async fn reopen_session_with(
        self: &Arc<Self>,
        session: &SessionId,
        quiet: Duration,
        timeout: Duration,
        open: impl FnOnce(std::path::PathBuf, String, String, String) -> Result<&'static str>
        + Send
        + 'static,
    ) -> Result<SessionId> {
        let (old_launch, cwd, title, command) = {
            let mut g = self.lock();
            let rec = g
                .store
                .session(session)?
                .filter(|r| r.shared)
                .context("unknown session")?;
            let summary = Self::summary_of(&g, rec);
            anyhow::ensure!(
                !matches!(
                    summary.status,
                    styr_core::SessionStatus::Working | styr_core::SessionStatus::NeedsApproval
                ),
                "It's working: restart it once it's done (or stop it first)."
            );
            let old_launch = self
                .terminals
                .launch_of(session)
                .context("This session isn't running in a Styrman terminal.")?;
            let mode = self.terminals.mode_of(session);
            let command = crate::launcher::resume_command(
                summary.agent,
                &summary.native_id,
                mode.as_deref(),
            )?;
            let cwd = summary
                .cwd
                .filter(|cwd| cwd.is_absolute() && cwd.is_dir())
                .context("This session's working folder is unavailable.")?;
            let folder = cwd.file_name().unwrap_or(cwd.as_os_str()).to_string_lossy();
            let title = format!("{} · {folder}", crate::launcher::agent_label(summary.agent));
            anyhow::ensure!(
                !g.reopening.contains(session),
                "Its terminal is already restarting."
            );
            self.terminals.end_for_reopen(&old_launch)?;
            g.reopening.insert(session.clone());
            (old_launch, cwd, title, command)
        };
        let _guard = ReopenGuard {
            daemon: self,
            session,
            old_launch: &old_launch,
        };
        tokio::time::timeout(timeout, async {
            while !self.terminals.stopped_for_reopen(&old_launch, quiet) {
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        })
        .await
        .context("The old terminal didn't close in time.")?;

        let launch = crate::launcher::random_hex();
        {
            // Reserve the launch against the existing native session before opening it.
            // AttachTerminal or the agent's first hook can arrive before open returns.
            let mut g = self.lock();
            let rec = g
                .store
                .session(session)?
                .filter(|r| r.shared)
                .context("unknown session")?;
            anyhow::ensure!(
                self.terminals.launch_of(session).as_deref() == Some(&old_launch),
                "This session moved to another terminal."
            );
            g.store.replace_terminal(&rec.id, Some(&launch))?;
            g.reopened_from.insert(session.clone(), old_launch.clone());
            self.terminals.link_pending(session, &launch);
        }
        self.notify_session_changed(session);
        let command = format!("STYR_PRESET_LAUNCH_ID={launch} {command}");
        let command = self.with_build_folder(session, &cwd, &launch, command);
        let launch_for_open = launch.clone();
        let opened =
            tokio::task::spawn_blocking(move || open(cwd, title, command, launch_for_open))
                .await
                .context("couldn't open the replacement terminal")
                .and_then(|result| result);
        let opened = match opened {
            Ok(opened) => opened,
            Err(e) => {
                self.clear_unattached_reopen(session, &launch)?;
                return Err(e);
            }
        };
        tracing::info!(%session, %launch, %opened, "reopened in a new terminal");
        let (d, id) = (self.clone(), session.clone());
        tokio::spawn(async move {
            tokio::time::sleep(crate::launcher::START_GRACE).await;
            if let Err(e) = d.clear_unattached_reopen(&id, &launch) {
                tracing::warn!(session = %id, "couldn't clear an unstarted terminal: {e:#}");
            }
        });
        Ok(session.clone())
    }

    fn clear_unattached_reopen(&self, session: &SessionId, launch: &str) -> Result<()> {
        let mut g = self.lock();
        if self.terminals.unlink_pending(session, launch) {
            if let Err(e) = g.store.replace_terminal(session, None) {
                self.terminals.link_pending(session, launch);
                return Err(e);
            }
            drop(g);
            self.notify_session_changed(session);
        }
        Ok(())
    }

    /// From the phone: send this session's terminal screen for the next 20 s.
    pub fn watch_screen(&self, session: &SessionId) -> Result<()> {
        self.summary(session)?
            .filter(|s| s.shared)
            .context("unknown session")?;
        let launch = self
            .terminals
            .launch_of(session)
            .filter(|_| self.terminals.is_live(session))
            .context("Its terminal can only be shown for sessions started with `styr` (or from the phone).")?;
        anyhow::ensure!(
            self.terminals.level_of(&launch) >= 1,
            "{OLDER_WRAPPER} to see its terminal here."
        );
        self.terminals.watch_screen(&launch);
        Ok(())
    }

    /// From the phone: press keys in the agent's terminal, to answer something there
    /// Styrman can't read for you (an unknown question, a setup screen).
    pub fn press_keys(&self, session: &SessionId, keys: &[String]) -> Result<()> {
        anyhow::ensure!(!keys.is_empty() && keys.len() <= 20, "no keys");
        if let Some(k) = keys.iter().find(|k| styr_core::ipc::key_bytes(k).is_none()) {
            anyhow::bail!("'{k}' isn't a key the phone can press");
        }
        let launch = self.keypress_launch(session)?;
        anyhow::ensure!(
            self.terminals.level_of(&launch) >= 4,
            "{OLDER_WRAPPER} to press keys in it from here."
        );
        tracing::info!(%session, ?keys, "keys from the phone");
        self.terminals.press_keys(&launch, keys.to_vec());
        Ok(())
    }

    fn keypress_launch(&self, session: &SessionId) -> Result<String> {
        self.summary(session)?
            .filter(|s| s.shared)
            .context("unknown session")?;
        self.terminals
            .launch_of(session)
            .filter(|_| self.terminals.is_live(session))
            .context(
                "Its terminal isn't one Styrman runs (start it with `styr` or from the phone).",
            )
    }

    pub fn terminal_input(&self, session: &SessionId, data: String) -> Result<()> {
        use base64::{Engine, engine::general_purpose::STANDARD};
        use styr_core::ipc::MAX_TERMINAL_INPUT_BYTES;

        let launch = self.keypress_launch(session)?;
        anyhow::ensure!(
            data.len() <= MAX_TERMINAL_INPUT_BYTES.div_ceil(3) * 4,
            "Terminal input exceeds 64 KiB."
        );
        let bytes = STANDARD
            .decode(&data)
            .context("Invalid base64 terminal input")?;
        anyhow::ensure!(
            bytes.len() <= MAX_TERMINAL_INPUT_BYTES,
            "Terminal input exceeds 64 KiB."
        );
        self.terminals
            .live_action(&launch, TerminalAction::TerminalInput(data))
    }

    pub(crate) fn type_queued_prompt_now(
        &self,
        session: &SessionId,
        id: &str,
        device: &str,
        confirmed_menu: bool,
    ) -> Result<()> {
        use crate::api::Need;
        // Match queue transfers: prompt gate -> delivery gate -> store -> queue.
        let _gate = self.prompt_gate.lock().unwrap_or_else(|p| p.into_inner());
        let delivery = self
            .terminals
            .delivery_gate
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let mut g = self.lock();
        Self::check_phone_targets_in(
            &g,
            device,
            [(Need::Manage, None), (Need::ControlTerminal, Some(session))],
            "",
        )
        .map_err(|(_, _, reason)| reason)?;
        let rec = g
            .store
            .session(session)?
            .filter(|s| s.shared)
            .context("unknown session")?;
        let prompt = g
            .store
            .waiting_app_prompt(session, id, device)?
            .context("That prompt is no longer waiting.")?;
        let prompt = self.terminals.type_queued_prompt_now(
            session,
            prompt,
            confirmed_menu,
            rec.native.agent,
            &mut g.store,
        )?;
        self.terminals.remove_prompt(session, id);
        self.prompts.remove_prompt(session, id);
        drop(g);
        drop(delivery);
        self.remove_recalled_cache_prompt(session, id);
        self.publish_prompt_handoff(session, &prompt);
        self.schedule_prompt_review(session);
        Ok(())
    }

    pub fn terminal_resize(&self, session: &SessionId, cols: u16, rows: u16) -> Result<()> {
        let launch = self.keypress_launch(session)?;
        self.terminals
            .live_action(&launch, TerminalAction::TerminalResize { cols, rows })
    }

    /// From the phone: stop the current turn (Esc in the agent's terminal). The turn is
    /// marked as interrupted right away: Claude reports no end for an interrupted turn.
    pub fn interrupt(&self, session: &SessionId) -> Result<()> {
        let summary = self
            .summary(session)?
            .filter(|s| s.shared)
            .context("unknown session")?;
        anyhow::ensure!(
            matches!(
                summary.status,
                styr_core::SessionStatus::Working | styr_core::SessionStatus::NeedsApproval
            ),
            "It isn't working on anything right now."
        );
        let launch = self
            .terminals
            .launch_of(session)
            .filter(|_| self.terminals.is_live(session))
            .context("To stop it from here, start it with `styr` (or from the phone). Press Esc in its terminal.")?;
        anyhow::ensure!(
            self.terminals.level_of(&launch) >= 1,
            "{OLDER_WRAPPER} to stop it from here. Press Esc in its terminal for now."
        );
        self.terminals.interrupt(&launch);
        let native = styr_core::ids::NativeSessionRef::new(summary.agent, summary.native_id);
        self.ingest(
            &SessionUpdate::for_native(native),
            EventSource::Daemon,
            vec![EventKind::TurnEnded {
                turn: None,
                reason: styr_core::event::TurnEndReason::Interrupted,
                last_message: None,
            }],
        )?;
        tracing::info!(%session, "turn stopped from the phone");
        Ok(())
    }

    /// `/styr` (or `/styr off`) caught by a `styr <agent>` terminal wrapper, for an
    /// agent that rejects unknown slash commands itself (Codex). Applies to the
    /// sessions running in that terminal, or to its first one once its hooks arrive.
    /// Returns how many sessions changed now (0: deferred).
    pub fn share_launch(
        &self,
        launch_id: &str,
        shared: bool,
        agent: Option<AgentKind>,
        cwd: Option<std::path::PathBuf>,
        agent_pid: Option<u32>,
    ) -> Result<usize> {
        let mut pending_shares = self
            .pending_shares
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        pending_shares.remove(launch_id);
        let mut n = 0;
        for id in self.terminals.sessions_of(launch_id) {
            let Some(rec) = self.lock().store.session(&id)? else {
                continue;
            };
            if self
                .summary(&id)?
                .is_some_and(|s| s.status != styr_core::SessionStatus::Done)
            {
                self.set_sharing(&rec.native, shared)?;
                n += 1;
            }
        }
        if n == 0
            && shared
            && let Some(agent) = agent
        {
            // No session yet (Codex creates it with the first prompt): put a
            // placeholder on the phone now. Prompts sent to it are typed into the
            // terminal; the first hook from this terminal adopts it.
            let native = placeholder_native(agent, launch_id);
            let update = SessionUpdate {
                cwd: cwd.clone(),
                agent_pid,
                launch_id: Some(launch_id.to_owned()),
                ..SessionUpdate::for_native(native.clone())
            };
            let (id, _) = self.ingest(
                &update,
                EventSource::Daemon,
                vec![
                    EventKind::SessionStarted {
                        agent,
                        native,
                        cwd,
                        workspace_roots: vec![],
                        model: None,
                        title: None,
                        start: styr_core::event::StartKind::New,
                    },
                    EventKind::SharingChanged { shared: true },
                ],
            )?;
            self.terminals.link(&id, launch_id);
            self.notify_session_changed(&id);
            return Ok(1);
        }
        if n == 0 {
            pending_shares.insert(launch_id.to_owned(), shared);
        }
        Ok(n)
    }

    /// The session doesn't run in the terminal it was linked to: forget the link
    /// (here and on disk); prompts waiting to be typed go to its Stop hook instead.
    fn unlink_terminal(&self, session: &SessionId) -> Result<()> {
        let launch = self.terminals.launch_of(session);
        let _gate = self.prompt_gate.lock().unwrap_or_else(|p| p.into_inner());
        let _delivery = self
            .terminals
            .delivery_gate
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        {
            let g = self.lock();
            g.store
                .move_prompt_queue(session, "terminal", "hook", None)?;
        }
        let waiting = self.terminals.unlink(session);
        let n = waiting.len();
        for prompt in waiting {
            self.prompts.submit(session, prompt);
        }
        self.lock().store.clear_launch(session)?;
        tracing::info!(%session, ?launch, n, "session is not in its terminal; unlinked");
        Ok(())
    }

    /// Codex may run hooks in its shared background server, whose environment names
    /// whichever terminal started it (or none). Link such a hook to the right
    /// `styr codex` instead: the one its session already runs in, else the newest
    /// live wrapper in the hook's folder that has no real session yet.
    fn fix_codex_launch(&self, adapter: &dyn AgentAdapter, mut hook: RawHook) -> RawHook {
        if hook.agent != AgentKind::Codex {
            return hook;
        }
        let Some(cwd) = hook.payload["cwd"].as_str().map(std::path::PathBuf::from) else {
            return hook;
        };
        if hook
            .launch_id
            .as_deref()
            .is_some_and(|l| self.terminals.wrapper_in(l, AgentKind::Codex, &cwd))
        {
            return hook;
        }
        let known = adapter
            .native_session(&hook)
            .and_then(|n| self.session_by_native(&n).ok().flatten());
        if let Some(l) = known
            .as_ref()
            .and_then(|rec| self.terminals.launch_of(&rec.id))
        {
            hook.launch_id = Some(l);
            return hook;
        }
        let free = self
            .terminals
            .live_wrappers_in(AgentKind::Codex, &cwd)
            .into_iter()
            .find(|l| {
                self.terminals.sessions_of(l).iter().all(|s| {
                    self.lock()
                        .store
                        .session(s)
                        .ok()
                        .flatten()
                        .is_none_or(|r| r.native.native_id.starts_with("launch:"))
                })
            });
        if let Some(l) = free {
            tracing::debug!(launch = %l, stale = ?hook.launch_id, "Codex hook matched to its terminal by folder");
            hook.launch_id = Some(l);
        }
        hook
    }

    /// If `launch` has a placeholder session and `native` doesn't exist yet, turn the
    /// placeholder into `native`. Returns whether it did.
    fn adopt_placeholder(
        &self,
        agent: AgentKind,
        launch: &str,
        native: &NativeSessionRef,
    ) -> Result<bool> {
        let mut g = self.lock();
        let Some(rec) = g
            .store
            .session_by_native(&placeholder_native(agent, launch))?
        else {
            return Ok(false);
        };
        if g.store.session_by_native(native)?.is_some() {
            return Ok(false);
        }
        g.store.rename_native(&rec.id, &native.native_id)?;
        tracing::info!(session = %rec.id, native = %native.native_id, "placeholder session adopted");
        Ok(true)
    }

    /// A new session id from the agent in terminal `launch`: the session that ran
    /// there (the most recent of that agent) takes it, keeping its history and sharing.
    pub(crate) fn continue_in_terminal(
        &self,
        agent: AgentKind,
        launch: &str,
        native: &NativeSessionRef,
    ) -> Result<bool> {
        let mut g = self.lock();
        if g.store.session_by_native(native)?.is_some() {
            return Ok(false);
        }
        let mut before: Vec<SessionRecord> = self
            .terminals
            .sessions_of(launch)
            .iter()
            .filter_map(|id| g.store.session(id).ok().flatten())
            .filter(|r| r.native.agent == agent)
            .collect();
        before.sort_by_key(|r| r.updated_ms);
        let Some(rec) = before.pop() else {
            return Ok(false);
        };
        g.store.rename_native(&rec.id, &native.native_id)?;
        // A new conversation counts as a restart for the daily Lead restart.
        g.store.set_meta(
            &format!("{}{}", self::long_sessions::DAILY_SINCE_KEY, rec.id),
            &styr_core::event::now_ms().to_string(),
        )?;
        tracing::info!(session = %rec.id, native = %native.native_id, "same terminal, new conversation id: the session goes on");
        Ok(true)
    }

    fn push_status(&self) -> Response {
        let p = self.pusher();
        Response::PushStatus {
            configured: p.is_some(),
            details: p.as_ref().is_some_and(|p| p.cfg.details),
            devices_with_token: self.devices_with_token(),
            relay: p.as_ref().and_then(|p| p.relay_url().map(str::to_owned)),
        }
    }

    #[cfg(feature = "testkit")]
    #[doc(hidden)]
    pub fn use_workload_test_runner(
        &self,
        launch: impl Fn(&Daemon, AgentKind, &std::path::Path) -> Result<SessionId>
        + Send
        + Sync
        + 'static,
    ) {
        self.checks.use_shell(checks::Shell {
            program: "/bin/sh".into(),
            ..Default::default()
        });
        self.jobs
            .use_launcher(Arc::new(move |daemon, agent, cwd, _, _, _| {
                launch(daemon, agent, cwd)
            }));
        self.jobs.use_near_limit(Arc::new(|_| None));
    }

    pub(crate) fn workload_agent_pid(&self, session: &SessionId) -> Option<u32> {
        self.lock().store.session(session).ok().flatten()?.agent_pid
    }

    /// Styrman's data folder (once the daemon has started).
    pub fn data_dir_path(&self) -> Option<std::path::PathBuf> {
        self.data_dir()
    }

    fn data_dir(&self) -> Option<std::path::PathBuf> {
        self.data_dir
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    pub fn set_lan(&self, urls: Vec<String>, cert: Option<String>) {
        *self.lan.lock().unwrap_or_else(|p| p.into_inner()) = (urls, cert);
    }

    /// The local-network URLs (empty without a certificate) and the certificate's SHA-256.
    pub fn lan(&self) -> (Vec<String>, Option<String>) {
        self.lan.lock().unwrap_or_else(|p| p.into_inner()).clone()
    }

    pub fn set_api_urls(&self, urls: Vec<String>) {
        *self.api_urls.lock().unwrap_or_else(|p| p.into_inner()) = urls;
    }

    pub fn api_urls(&self) -> Vec<String> {
        self.api_urls
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    /// This Mac's name, as phones show it. `STYR_HOST_NAME` sets another (demos,
    /// screenshots).
    pub fn host_name() -> String {
        if let Ok(h) = std::env::var("STYR_HOST_NAME")
            && !h.trim().is_empty()
        {
            return h;
        }
        let h = gethostname::gethostname().to_string_lossy().into_owned();
        h.strip_suffix(".local").unwrap_or(&h).to_owned()
    }

    /// The device id for a valid, unrevoked bearer token.
    pub fn authenticate(&self, token: &str) -> Option<String> {
        let (id, secret) = crate::auth::parse_token(token)?;
        let mut g = self.lock();
        let id = Self::verified_device(&g.store, id, secret).ok()??;
        let _ = g.store.touch_device(&id, now_ms());
        Some(id)
    }

    /// The presence worker records last seen when this WebSocket opens.
    pub(crate) fn authenticate_websocket(&self, token: &str) -> Result<Option<String>> {
        let Some((id, secret)) = crate::auth::parse_token(token) else {
            return Ok(None);
        };
        self.with_phone_reader(|store| Self::verified_device(store, id, secret))?
    }

    fn with_phone_reader<T>(&self, read: impl FnOnce(&Store) -> T) -> Result<T> {
        match &self.phone_db {
            // WAL readers can authenticate and greet even while the daemon is
            // holding its main store lock for another connection.
            Some(path) => Ok(read(&Store::open_reader(path)?)),
            None => Ok(read(&self.lock().store)),
        }
    }

    pub(crate) fn websocket_hello_permissions(
        &self,
        device: &str,
    ) -> Result<(bool, bool), policy::Denied> {
        self.with_phone_reader(|store| {
            let (person, mode) = Self::phone_actor(store, device)?;
            if mode == policy::Mode::Personal {
                return Ok((true, true));
            }
            policy::authorize(mode, person.as_ref(), &policy::Action::Read)?;
            let manage = policy::authorize(mode, person.as_ref(), &policy::Action::Manage).is_ok();
            let shell = person
                .as_ref()
                .is_some_and(|actor| Self::may_open_team_shell(store, actor));
            Ok((shell, manage))
        })
        .map_err(|_| policy::Denied::new("couldn't open the phone database"))?
    }

    fn verified_device(store: &Store, id: &str, secret: &str) -> Result<Option<String>> {
        Ok(store
            .device(id)?
            .filter(|dev| !dev.revoked && crate::auth::secret_matches(secret, &dev.secret_hash))
            .map(|dev| dev.id))
    }

    fn devices_with_token(&self) -> Vec<String> {
        self.lock_store_devices()
            .unwrap_or_default()
            .into_iter()
            .filter(|d| !d.revoked && d.push_token.is_some())
            .map(|d| match d.push_platform {
                styr_core::phone::PushPlatform::Apns => d.name,
                styr_core::phone::PushPlatform::Fcm => format!("{} (fcm)", d.name),
            })
            .collect()
    }

    /// Whether the owner let this device see the screen. No device may until then.
    pub(crate) fn screen_glance_allowed(&self, device: &str) -> bool {
        let meta = self.lock().store.meta(&screen_glance_key(device));
        matches!(meta, Ok(Some(value)) if value == "on")
    }

    /// Allow or stop the one active device whose id ends with `device`.
    fn set_screen_glance(&self, device: &str, on: bool) -> Result<()> {
        let end = device.to_ascii_uppercase();
        let hits: Vec<_> = self
            .devices()?
            .into_iter()
            .filter(|d| !d.revoked && !end.is_empty() && d.id.to_ascii_uppercase().ends_with(&end))
            .collect();
        let [hit] = hits.as_slice() else {
            anyhow::bail!(
                "'{device}' must match exactly one active device ({} matched; see styr devices)",
                hits.len()
            );
        };
        let key = screen_glance_key(&hit.id);
        if on {
            self.lock().store.set_meta(&key, "on")?;
        } else {
            self.lock().store.delete_meta(&key)?;
        }
        let change = if on { "allowed" } else { "stopped allowing" };
        let detail = format!("{change} {} to see the screen", hit.name);
        self.audit(
            audit::AuditEntry::new(styr_core::audit::AuditKind::ScreenGlance, detail)
                .device(hit.id.clone()),
        );
        Ok(())
    }

    fn screen_glance_devices(&self) -> Result<Vec<styr_core::ipc::ScreenGlanceDevice>> {
        Ok(self
            .devices()?
            .into_iter()
            .filter(|d| !d.revoked)
            .map(|d| styr_core::ipc::ScreenGlanceDevice {
                allowed: self.screen_glance_allowed(&d.id),
                id: d.id,
                name: d.name,
            })
            .collect())
    }

    pub fn devices(&self) -> Result<Vec<styr_core::ipc::DeviceInfo>> {
        Ok(self
            .lock()
            .store
            .devices()?
            .into_iter()
            .map(|d| styr_core::ipc::DeviceInfo {
                id: d.id,
                name: d.name,
                created_ms: d.created_ms,
                last_seen_ms: d.last_seen_ms,
                revoked: d.revoked,
            })
            .collect())
    }

    /// Display-only helper for `styr team`. Authorization decisions must read
    /// `store.team_mode()` directly and fail closed on error instead of falling back.
    pub fn mode(&self) -> policy::Mode {
        self.lock()
            .store
            .team_mode()
            .unwrap_or(policy::Mode::Personal)
    }

    pub fn person_for_device(&self, device_id: &str) -> Option<policy::Person> {
        self.lock()
            .store
            .person_for_device(device_id)
            .ok()
            .flatten()
    }

    pub fn session_owner(&self, session: &SessionId) -> Option<String> {
        self.lock().store.session_started_by(session).ok().flatten()
    }

    pub(crate) fn phone_owns_session(&self, device: &str, session: &SessionId) -> bool {
        let g = self.lock();
        match g.store.team_mode() {
            Ok(policy::Mode::Personal) => true,
            Ok(policy::Mode::Team) => match (
                g.store.person_for_device(device),
                g.store.session_started_by(session),
            ) {
                (Ok(Some(person)), Ok(Some(owner))) => person.id == owner,
                _ => false,
            },
            Err(_) => false,
        }
    }

    pub(crate) fn record_launch_owner(
        &self,
        session: &SessionId,
        started_by: Option<&str>,
    ) -> Result<()> {
        let mut g = self.lock();
        let mode = g.store.team_mode()?;
        match (mode, started_by) {
            (policy::Mode::Personal, None) => Ok(()),
            (policy::Mode::Team, None) => {
                anyhow::bail!("team mode requires a person to start a session")
            }
            (_, Some(pid)) => {
                let ok = g.store.set_session_started_by(session, Some(pid))?;
                anyhow::ensure!(ok, "session vanished before recording owner");
                Ok(())
            }
        }
    }

    pub fn authorize(
        &self,
        device_id: &str,
        action: &policy::Action<'_>,
    ) -> Result<(), policy::Denied> {
        let g = self.lock();
        let mode = match g.store.team_mode() {
            Ok(m) => m,
            Err(_) => return Err(policy::Denied::new("couldn't read team mode")),
        };
        if mode == policy::Mode::Personal {
            return Ok(());
        }
        let person = match g.store.person_for_device(device_id) {
            Ok(p) => p,
            Err(_) => {
                return Err(policy::Denied::new(
                    "couldn't look up person for this device",
                ));
            }
        };
        policy::authorize(mode, person.as_ref(), action)
    }

    fn team_shell_allowed_in(store: &crate::store::Store) -> bool {
        store.meta(TEAM_SHELL_META_KEY).ok().flatten().as_deref() == Some("allow")
    }

    /// Whether team approvers may open terminals of their own (owners always may).
    pub fn team_shell_allowed(&self) -> bool {
        Self::team_shell_allowed_in(&self.lock().store)
    }

    pub fn set_team_shell(&self, allow: bool) -> Result<()> {
        self.lock()
            .store
            .set_meta(TEAM_SHELL_META_KEY, if allow { "allow" } else { "deny" })
    }

    /// `styr team terminals allow|deny`: audited, and a deny closes approvers'
    /// terminals and drops their connections at once.
    pub(crate) fn set_team_shell_audited(&self, allow: bool) -> Result<()> {
        self.set_team_shell(allow)?;
        self.audit(styr_core::audit::AuditEntry::new(
            styr_core::audit::AuditKind::ModeChange,
            if allow {
                "approvers may open terminals"
            } else {
                "only the owner may open terminals"
            },
        ));
        if !allow {
            self.revoke_stale_access();
        }
        Ok(())
    }

    /// After a people, workspace or terminal change: close terminals their
    /// owners may no longer open, and drop every phone connection so each
    /// reconnects under the new rules.
    pub(crate) fn revoke_stale_access(&self) {
        let still_allowed = {
            let g = self.lock();
            let team = g.store.team_mode().ok() == Some(policy::Mode::Team);
            let shell_allowed = Self::team_shell_allowed_in(&g.store);
            let people = g.store.people().unwrap_or_default();
            move |owner: &str| {
                if owner.is_empty() {
                    return !team;
                }
                team && people.iter().any(|p| {
                    p.id == owner
                        && (p.role == policy::Role::Owner
                            || (p.role == policy::Role::Approver && shell_allowed))
                })
            }
        };
        self.shells.close_unless(still_allowed);
        self.disconnect_all_phones();
    }

    /// Open a terminal of your own (`ClientMsg::OpenShell`): in `session`'s folder,
    /// else `cwd` (`~` is the home folder), else the home folder. `owner` is who
    /// may see and type in it.
    pub(crate) fn open_shell(
        self: &Arc<Self>,
        owner: &str,
        session: Option<&SessionId>,
        cwd: Option<&str>,
        cols: u16,
        rows: u16,
        reuse_except: Option<&[String]>,
        actor: crate::shells::ShellActor,
    ) -> Result<styr_core::phone::ShellInfo> {
        let home = std::env::var_os("HOME")
            .map(std::path::PathBuf::from)
            .context("HOME is not set")?;
        let folder = match (session, cwd.map(str::trim).filter(|c| !c.is_empty())) {
            (Some(s), _) => self
                .summary(s)?
                .and_then(|s| s.cwd)
                .context("that session has no folder")?,
            (None, Some("~")) | (None, None) => home,
            (None, Some(c)) => match c.strip_prefix("~/") {
                Some(rest) => home.join(rest),
                None => c.into(),
            },
        };
        let folder = std::fs::canonicalize(&folder)
            .with_context(|| format!("{} doesn't exist", folder.display()))?;
        if let Some(except) = reuse_except {
            if let Some(info) = self.shells.reuse(owner, &folder, except) {
                return Ok(info);
            }
        }
        let daemon = Arc::downgrade(self);
        self.shells.open(
            self.bus.clone(),
            owner,
            &crate::launcher::login_shell(),
            &folder,
            (cols, rows),
            actor,
            move |entry| {
                if let Some(daemon) = daemon.upgrade() {
                    daemon.audit(entry);
                }
            },
        )
    }

    pub(crate) fn check(
        &self,
        device: &str,
        need: crate::api::Need<'_>,
        session: Option<&SessionId>,
    ) -> Result<Option<policy::Person>, policy::Denied> {
        self.check_phone_targets(device, [(need, session)], "")
            .map(|(person, _)| person)
            .map_err(|(_, _, denied)| denied)
    }

    pub(crate) fn check_phone_targets<'a>(
        &self,
        device: &str,
        checks: impl IntoIterator<Item = (crate::api::Need<'a>, Option<&'a SessionId>)>,
        cwd: &str,
    ) -> Result<
        (Option<policy::Person>, policy::Mode),
        (crate::api::Need<'a>, Option<&'a SessionId>, policy::Denied),
    > {
        Self::check_phone_targets_in(&self.lock(), device, checks, cwd)
    }

    fn phone_actor(
        store: &Store,
        device: &str,
    ) -> Result<(Option<policy::Person>, policy::Mode), policy::Denied> {
        use policy::{Denied, Mode};
        let mode = store
            .team_mode()
            .map_err(|_| Denied::new("couldn't read team mode"))?;
        let person = store
            .active_phone_person(device)
            .map_err(|_| Denied::new("couldn't look up person for this device"))?
            .ok_or_else(|| Denied::new("this device is no longer active"))?;
        if mode == Mode::Team
            && store
                .reauth_required(device)
                .map_err(|_| Denied::new("couldn't check device sign-in"))?
        {
            return Err(Denied::new("sign-in required; reauthenticate this device"));
        }
        Ok((person, mode))
    }

    fn may_open_team_shell(store: &Store, actor: &policy::Person) -> bool {
        actor.role == policy::Role::Owner
            || (actor.role == policy::Role::Approver && Self::team_shell_allowed_in(store))
    }

    fn check_phone_targets_in<'a>(
        g: &Inner,
        device: &str,
        checks: impl IntoIterator<Item = (crate::api::Need<'a>, Option<&'a SessionId>)>,
        cwd: &str,
    ) -> Result<
        (Option<policy::Person>, policy::Mode),
        (crate::api::Need<'a>, Option<&'a SessionId>, policy::Denied),
    > {
        use crate::api::Need;
        use policy::{Action, Denied, WorkspaceAction};

        let mut checks = checks.into_iter().peekable();
        let first = checks.peek().copied().unwrap_or((Need::Read, None));
        let (person, mode) =
            Self::phone_actor(&g.store, device).map_err(|denied| (first.0, first.1, denied))?;
        if mode == policy::Mode::Personal {
            return Ok((person, mode));
        }

        for (need, session) in checks {
            let denied = |mut reason: Denied| {
                reason.person_id = person.as_ref().map(|p| p.id.clone());
                (need, session, reason)
            };
            let Some(actor) = person.as_ref() else {
                return Err(denied(Denied::new("this device isn't linked to a person")));
            };
            let scoped = match need {
                // A terminal can do anything you can: the owner's, and approvers'
                // only when the owner allows it (`styr team terminals allow`).
                Need::Shell => {
                    if !Self::may_open_team_shell(&g.store, actor) {
                        return Err(denied(Denied::new(
                            "only the owner can open a terminal on this machine",
                        )));
                    }
                    continue;
                }
                Need::Read | Need::TaskEdit | Need::Approve | Need::Propose | Need::Manage => {
                    let action = match need {
                        Need::Read => Action::Read,
                        Need::TaskEdit => Action::StartSession { cwd },
                        Need::Propose => Action::ProposeNote,
                        Need::Manage => Action::Manage,
                        _ => Action::Approve {
                            session_owner: None,
                        },
                    };
                    policy::authorize(mode, Some(actor), &action).map_err(denied)?;
                    continue;
                }
                Need::Start if actor.role == policy::Role::Owner => continue,
                Need::Start => {
                    let path = std::path::Path::new(cwd);
                    let workspace = if path.is_absolute() {
                        Self::resolve_workspace(&g.store, path).map_err(|_| {
                            denied(Denied::new("couldn't resolve the workspace folder"))
                        })?
                    } else {
                        None
                    };
                    (
                        WorkspaceAction::Start,
                        workspace.into_iter().collect(),
                        false,
                    )
                }
                Need::Prompt
                | Need::Reply
                | Need::ControlTerminal
                | Need::Permission(_)
                | Need::Commit => {
                    let session = session.ok_or_else(|| denied(Denied::new("missing session")))?;
                    let action = match need {
                        Need::Permission(request) => {
                            let lookup_failed =
                                |_| denied(Denied::new("couldn't look up the permission request"));
                            let pending = Self::pending_permission(g, session, request)
                                .map_err(lookup_failed)?;
                            let Some((tool, _)) = pending else {
                                let known = g
                                    .store
                                    .session(session)
                                    .map_err(lookup_failed)?
                                    .is_some_and(|s| s.shared)
                                    && g.store
                                        .permission_request(session, request)
                                        .map_err(lookup_failed)?
                                        .is_some();
                                return Err(denied(Denied::new(if known {
                                    "that request was already answered or closed"
                                } else {
                                    "no pending permission request for this session"
                                })));
                            };
                            Some(tool)
                        }
                        _ => None,
                    };
                    if let Some(tool) = action {
                        Self::authorize_permission_answer(g, actor, session, &tool)
                            .map_err(|error| denied(Denied::new(error.to_string())))?;
                        continue;
                    }
                    if matches!(need, Need::Reply)
                        && Self::session_coverage(g, session, None)
                            .map_err(|_| denied(Denied::new("couldn't check claim coverage")))?
                            .is_some_and(|grant| grant.cover_id == actor.id)
                    {
                        continue;
                    }
                    if actor.role == policy::Role::Owner {
                        continue;
                    }
                    let (workspaces, owner) =
                        Self::session_workspaces(&g.store, session).map_err(|_| {
                            denied(Denied::new("couldn't look up the session workspace"))
                        })?;
                    let action = match need {
                        Need::Commit => WorkspaceAction::Commit,
                        Need::ControlTerminal => WorkspaceAction::ControlTerminal,
                        _ => WorkspaceAction::Steer,
                    };
                    (
                        action,
                        workspaces,
                        owner.as_deref() == Some(actor.id.as_str()),
                    )
                }
            };
            let (action, workspaces, own_session) = scoped;
            Self::authorize_in_workspaces(actor, action, &workspaces, own_session)
                .map_err(denied)?;
        }
        Ok((person, mode))
    }

    fn authorize_in_workspaces(
        actor: &policy::Person,
        action: policy::WorkspaceAction,
        workspaces: &[styr_core::ipc::WorkspaceInfo],
        own_session: bool,
    ) -> Result<(), policy::Denied> {
        use policy::WorkspaceAccess;
        if workspaces.is_empty() {
            return policy::authorize_workspace(
                actor,
                action,
                WorkspaceAccess::for_person(None, actor),
                own_session,
            );
        }
        // Every workspace must allow it (the stricter wins).
        for workspace in workspaces {
            policy::authorize_workspace(
                actor,
                action,
                WorkspaceAccess::for_person(Some(workspace), actor),
                own_session,
            )?;
        }
        Ok(())
    }

    /// Team-mode authorization shared by a permission reply and the catch-up
    /// reader. The caller supplies the tool from the request it is checking.
    fn authorize_permission(
        store: &Store,
        actor: &policy::Person,
        session: &SessionId,
        tool: &ToolInfo,
    ) -> Result<(), policy::Denied> {
        use policy::{Denied, Role, WorkspaceAction};
        if tool.name == mail::APPROVAL_TOOL
            && mail::team_owner(store).ok().flatten().as_deref() != Some(actor.id.as_str())
        {
            return Err(Denied::new("only the Mac owner can approve mail access"));
        }
        if tool.name == briefs::RESERVE_TOOL && actor.role != Role::Owner {
            return Err(Denied::new(
                "only an owner can approve spending the goal's review reserve",
            ));
        }
        if actor.role == Role::Owner {
            return Ok(());
        }
        let (workspaces, owner) = Self::session_workspaces(store, session)
            .map_err(|_| Denied::new("couldn't look up the session workspace"))?;
        let action = if tool.name == "AskUserQuestion" {
            WorkspaceAction::Steer
        } else {
            WorkspaceAction::Permission {
                allow_listed: policy::WorkspaceMemberGate::evaluate(&workspaces, tool).allows_member(),
            }
        };
        Self::authorize_in_workspaces(
            actor,
            action,
            &workspaces,
            owner.as_deref() == Some(actor.id.as_str()),
        )
    }

    pub(crate) fn authorize_screen_answer(
        &self,
        device: &styr_core::ids::DeviceId,
        session: &SessionId,
        tool: &ToolInfo,
    ) -> Result<()> {
        let g = self.lock();
        if g.store.team_mode()? == policy::Mode::Team && Self::remote_device(&g.store, device)? {
            let actor = g
                .store
                .person_for_device(device.as_str())?
                .context("this device isn't linked to an active person")?;
            Self::authorize_permission_answer(&g, &actor, session, tool)?;
        }
        Ok(())
    }

    /// Evaluate workspace auto-allow / deny rules when a permission request arrives.
    fn auto_decide_permission(
        &self,
        store: &Store,
        session: &SessionId,
        shared: bool,
        cwd: Option<&std::path::Path>,
        tool: &styr_core::event::ToolInfo,
        options: &[styr_core::event::PermissionOption],
    ) -> Result<Option<AutomaticDecision>> {
        use crate::daemon::audit::{AuditEntry, AuditKind};
        use styr_core::event::OptionKind;
        use styr_core::team::ApprovalLevel;

        if tool.name == "terminal" || options.iter().any(|o| terminals::is_fallback_key(&o.id)) {
            return Ok(None);
        }
        // A running explore night's session: answered from its plan, never waits.
        if let Some(decision) = self.night_decision(store, session, tool, options)? {
            return Ok(Some(decision));
        }
        if !shared {
            return Ok(None);
        }
        // A question: only the owner's saved answer to the same one answers it.
        if Self::permission_is_question(tool, options) {
            return Self::saved_answer_decision(store, session, cwd, tool, options);
        }
        if store.team_mode()? != policy::Mode::Team {
            // Personal mode: the goal's permit, else the user's own always-allow rules.
            if let Some(decision) = self.permit_decision(store, session, cwd, tool, options)? {
                return Ok(Some(decision));
            }
            return Self::learned_decision(store, session, cwd, tool, options);
        }
        // The hook's folder and the session's own and current folders: any
        // deny denies; it auto-allows only if every workspace auto-allows.
        let mut workspaces = Self::session_workspaces(store, session)?.0;
        if let Some(cwd) = cwd
            && let Some(workspace) = Self::folder_workspace(store, cwd)?
            && !workspaces.iter().any(|w| w.id == workspace.id)
        {
            workspaces.push(workspace);
        }
        let decisions: Vec<_> = workspaces
            .iter()
            .map(|w| (w, policy::evaluate_workspace_rules(&w.rules, tool)))
            .collect();
        let deny = decisions
            .iter()
            .find(|(_, rule)| rule.is_some_and(|r| r.level == ApprovalLevel::Deny));
        let decided = match deny {
            Some((w, rule)) => Some((*w, rule.expect("deny rule"), 0)),
            None if !decisions.is_empty()
                && decisions
                    .iter()
                    .all(|(_, rule)| rule.is_some_and(|r| r.level == ApprovalLevel::AutoAllow)) =>
            {
                decisions
                    .first()
                    .map(|(w, rule)| (*w, rule.expect("allow rule"), decisions.len() - 1))
            }
            None => None,
        };
        let Some((workspace, rule, other_workspaces)) = decided else {
            // A workspace rule about this request, whoever it wants asked, goes first.
            if decisions.iter().all(|(_, rule)| rule.is_none()) {
                return self.permit_decision(store, session, cwd, tool, options);
            }
            return Ok(None);
        };
        match rule.level {
            ApprovalLevel::AutoAllow => {
                let Some(outcome) = learn::allow_once(options) else {
                    return Ok(None);
                };
                let label = rule.pattern_label();
                let _ = store.insert_audit(
                    &AuditEntry::new(
                        AuditKind::Approve,
                        format!(
                            "auto-allowed by workspace rule `{label}` in {}",
                            workspace.name
                        ),
                    )
                    .session(session.as_str()),
                );
                let mut text = format!("Allowed by workspace rule ‘{label}’");
                if other_workspaces > 0 {
                    let suffix = if other_workspaces == 1 {
                        "rule"
                    } else {
                        "rules"
                    };
                    text.push_str(&format!(" and {other_workspaces} other workspace {suffix}"));
                }
                Ok(Some(AutomaticDecision {
                    outcome,
                    notice: format!("Allowed by workspace rule `{label}`"),
                    warning: false,
                    decided_by: policy::workspace_rule_decision(workspace, text),
                }))
            }
            ApprovalLevel::Deny => {
                let Some(opt) = options.iter().find(|o| o.kind == OptionKind::RejectOnce) else {
                    return Ok(None);
                };
                let outcome = PermissionOutcome::Selected {
                    option: opt.id.clone(),
                    kind: opt.kind,
                };
                let label = rule.pattern_label();
                let _ = store.insert_audit(
                    &AuditEntry::new(
                        AuditKind::Denied,
                        format!("denied by workspace rule `{label}` in {}", workspace.name),
                    )
                    .session(session.as_str()),
                );
                Ok(Some(AutomaticDecision {
                    outcome,
                    notice: format!("Denied by workspace rule `{label}`"),
                    warning: true,
                    decided_by: policy::workspace_rule_decision(
                        workspace,
                        format!("Denied by workspace rule ‘{label}’"),
                    ),
                }))
            }
            ApprovalLevel::Member | ApprovalLevel::Approver => Ok(None),
        }
    }

    fn permission_is_question(
        tool: &ToolInfo,
        options: &[styr_core::event::PermissionOption],
    ) -> bool {
        tool.name == "AskUserQuestion"
            || options
                .iter()
                .any(|o| o.id == styr_core::event::ANSWER_OPTION)
    }

    fn open_permission_decision(
        store: &Store,
        session: &SessionId,
        tool: &ToolInfo,
        options: &[styr_core::event::PermissionOption],
    ) -> Result<Option<PermissionDecision>> {
        if store.team_mode()? != policy::Mode::Team
            || Self::permission_is_question(tool, options)
            || matches!(
                tool.name.as_str(),
                mail::APPROVAL_TOOL | briefs::RESERVE_TOOL
            )
        {
            return Ok(None);
        }
        let (workspaces, _) = Self::session_workspaces(store, session)?;
        Ok(policy::WorkspaceMemberGate::evaluate(&workspaces, tool).explanation())
    }

    fn resolve_workspace(
        store: &Store,
        path: &std::path::Path,
    ) -> Result<Option<styr_core::ipc::WorkspaceInfo>> {
        match path.canonicalize() {
            Ok(path) if path.is_dir() => store.workspace_for_path(&path),
            Ok(_) => Ok(None),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error.into()),
        }
    }

    fn folder_workspace(
        store: &Store,
        path: &std::path::Path,
    ) -> Result<Option<styr_core::ipc::WorkspaceInfo>> {
        if !path.is_absolute() {
            return Ok(None);
        }
        match path.canonicalize() {
            Ok(path) => store.workspace_for_path(&path),
            // Keep a historical session scoped to its folder after the folder is removed.
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                store.workspace_for_path(&pipeline::folder(path)?)
            }
            Err(error) => Err(error.into()),
        }
    }

    /// The workspaces of a session's own folder and of the folder its agent is in
    /// now (it may have `cd`'d into another workspace), and who started it.
    fn session_workspaces(
        store: &Store,
        session: &SessionId,
    ) -> Result<(Vec<styr_core::ipc::WorkspaceInfo>, Option<String>)> {
        anyhow::ensure!(store.session(session)?.is_some(), "unknown session");
        let mut workspaces: Vec<styr_core::ipc::WorkspaceInfo> = Vec::new();
        for folder in store.session_folders(session)? {
            if let Some(workspace) = Self::folder_workspace(store, &folder)?
                && !workspaces.iter().any(|w| w.id == workspace.id)
            {
                workspaces.push(workspace);
            }
        }
        Ok((workspaces, store.session_started_by(session)?))
    }

    fn pending_permission(
        g: &Inner,
        session: &SessionId,
        request: &RequestId,
    ) -> Result<
        Option<(
            styr_core::event::ToolInfo,
            Vec<styr_core::event::PermissionOption>,
        )>,
    > {
        if !g
            .trackers
            .get(session)
            .is_some_and(|t| t.open_requests().any(|r| r == request))
            || !g.store.session(session)?.is_some_and(|s| s.shared)
        {
            return Ok(None);
        }
        g.store.permission_request(session, request)
    }

    pub(crate) fn permission_record(
        &self,
        session: &SessionId,
        request: &RequestId,
    ) -> Result<
        Option<(
            styr_core::event::ToolInfo,
            Vec<styr_core::event::PermissionOption>,
        )>,
    > {
        self.lock().store.permission_request(session, request)
    }

    fn completed_permission_request(
        g: &Inner,
        session: &SessionId,
        finished: &ToolInfo,
    ) -> Option<RequestId> {
        // Open requests for the same tool. An unreadable request could be
        // another match, so it makes the result ambiguous.
        let mut same_tool = Vec::new();
        for request in g.trackers.get(session)?.open_requests() {
            let (tool, _) = g.store.permission_request(session, request).ok()??;
            if !finished.name.is_empty() && tool.name == finished.name {
                same_tool.push((request, tool));
            }
        }
        // A phone may have closed a different request for this tool just
        // before the completion arrived. Require matching inputs even when
        // only one request remains open.
        let mut matches = same_tool
            .iter()
            .filter(|(_, tool)| styr_adapter_claude::matches_permission_input(finished, tool));
        let (Some((request, _)), None) = (matches.next(), matches.next()) else {
            return None;
        };
        // A closed request with the same input overlapped this one. The
        // completion may still belong to that request.
        let seq = g.store.permission_seq(session, request).ok()??;
        for closed in g.store.permissions_closed_after(session, seq).ok()? {
            let (tool, _) = g.store.permission_request(session, &closed).ok()??;
            if styr_adapter_claude::matches_permission_input(finished, &tool) {
                return None;
            }
        }
        Some((*request).clone())
    }

    pub(crate) fn can_receive_notification(
        &self,
        device: &str,
        session: Option<&SessionId>,
        request: Option<&str>,
        waiting_reply: bool,
        question: bool,
    ) -> Result<bool> {
        let g = self.lock();
        let mode = g.store.team_mode()?;
        let Some(person) = g.store.active_phone_person(device)? else {
            return Ok(false);
        };
        if mode == policy::Mode::Personal {
            return Ok(true);
        }
        if g.store.reauth_required(device)? {
            return Ok(false);
        }
        let Some(person) = person else {
            return Ok(false);
        };
        Self::person_can_receive_notification(
            &g,
            &person,
            session,
            request,
            waiting_reply,
            question,
        )
    }

    fn person_can_receive_notification(
        g: &Inner,
        person: &policy::Person,
        session: Option<&SessionId>,
        request: Option<&str>,
        waiting_reply: bool,
        question: bool,
    ) -> Result<bool> {
        let Some(session) = session else {
            return Ok(true);
        };
        let decision = if let Some(request) = request {
            let pending = Self::pending_permission(g, session, &RequestId::from(request))?;
            if pending.is_none() && !question {
                return Ok(false);
            }
            pending.map(|(tool, _)| tool)
        } else {
            None
        };
        if decision
            .as_ref()
            .is_some_and(|tool| tool.name == briefs::RESERVE_TOOL)
        {
            return Ok(person.role == policy::Role::Owner);
        }
        if (decision.is_some() || waiting_reply)
            && let Some(grant) = Self::session_coverage(g, session, decision.as_ref())?
        {
            return Ok(grant.cover_id == person.id);
        }
        let (workspaces, owner) = Self::session_workspaces(&g.store, session)?;
        // Every workspace the session is in must agree (the stricter wins).
        let approver = !workspaces.is_empty()
            && workspaces
                .iter()
                .all(|w| policy::WorkspaceAccess::for_person(Some(w), person).approver);
        // The session's owner counts only while they're an active member of its workspaces.
        let owner_active = |id: &str| -> Result<bool> {
            Ok(!workspaces.is_empty()
                && workspaces
                    .iter()
                    .all(|w| w.people.iter().any(|p| p.id == id))
                && g.store
                    .person(id)?
                    .is_some_and(|p| p.role != policy::Role::Viewer))
        };
        let own_session = owner.as_deref() == Some(person.id.as_str()) && owner_active(&person.id)?;
        let steer = own_session || approver;
        let Some(tool) = decision.filter(|_| !question) else {
            return Ok(steer);
        };
        if tool.name == mail::APPROVAL_TOOL {
            return Ok(mail::team_owner(&g.store)?.as_deref() == Some(person.id.as_str()));
        }
        // A question is steering: it goes to the owner and the approvers.
        if matches!(tool.name.as_str(), "AskUserQuestion" | "terminal") {
            return Ok(steer);
        }
        if policy::WorkspaceMemberGate::evaluate(&workspaces, &tool).allows_member()
            && let Some(owner) = owner.as_deref()
            && owner_active(owner)?
        {
            return Ok(own_session);
        }
        let has_approvers = !workspaces.is_empty()
            && workspaces.iter().all(|w| {
                w.people.iter().any(|p| {
                    p.approver
                        && p.role
                            .parse::<policy::Role>()
                            .is_ok_and(|r| r >= policy::Role::Approver)
                })
            });
        Ok(approver || (!has_approvers && person.role == policy::Role::Owner))
    }

    fn disconnect_all_phones(&self) {
        let _ = self.phone_disconnect.send(PhoneDisconnect::All);
        let _ = self.bus.send(BusMsg::LiveTokens);
    }

    fn resolve_workspace_id(store: &Store, query: &str) -> Result<String> {
        let workspaces = store.workspaces()?;
        let query = query.trim();
        anyhow::ensure!(!query.is_empty(), "workspace name or id is required");
        let path = std::path::Path::new(query);
        // Trailing slashes, `..`, symlinks, case and deleted folders all resolve.
        let canonical = path
            .is_absolute()
            .then(|| pipeline::folder(path).ok())
            .flatten();
        let same = |w: &std::path::Path| {
            canonical.as_deref().is_some_and(|c| {
                crate::store::workspace_store::path_within(c, w)
                    && c.components().count() == w.components().count()
            })
        };
        if let Some(workspace) = workspaces
            .iter()
            .find(|w| w.id == query || w.path == path || same(&w.path))
        {
            return Ok(workspace.id.clone());
        }
        let mut matches = workspaces
            .iter()
            .filter(|w| w.name == query || w.id.starts_with(query));
        let workspace = matches
            .next()
            .with_context(|| format!("unknown workspace '{query}'"))?;
        anyhow::ensure!(matches.next().is_none(), "ambiguous workspace '{query}'");
        Ok(workspace.id.clone())
    }

    fn resolve_person_id(store: &Store, query: &str) -> Result<policy::Person> {
        let q = query.trim();
        let people = store.people()?;
        if let Some(exact) = people.iter().find(|p| p.id == q) {
            return Ok(exact.clone());
        }
        let by_name: Vec<_> = people
            .iter()
            .filter(|p| p.name.eq_ignore_ascii_case(q))
            .cloned()
            .collect();
        if by_name.len() == 1 {
            return Ok(by_name.into_iter().next().unwrap());
        }
        if by_name.len() > 1 {
            anyhow::bail!("more than one person named '{q}' — use the person id");
        }
        let by_prefix: Vec<_> = people
            .iter()
            .filter(|p| p.id.starts_with(q))
            .cloned()
            .collect();
        match by_prefix.len() {
            1 => Ok(by_prefix.into_iter().next().unwrap()),
            0 => anyhow::bail!("no person matching '{q}'"),
            _ => anyhow::bail!("more than one person matches '{q}' — give more of the id"),
        }
    }

    fn resolve_device_id(store: &Store, query: &str) -> Result<String> {
        let q = query.trim();
        let up = q.to_ascii_uppercase();
        let devices = store.devices()?;
        let active: Vec<_> = devices.into_iter().filter(|d| !d.revoked).collect();
        if let Some(exact) = active.iter().find(|d| d.id == q || d.id == up) {
            return Ok(exact.id.clone());
        }
        let hits: Vec<_> = active
            .into_iter()
            .filter(|d| d.id.starts_with(&up) || d.id.ends_with(&up))
            .collect();
        match hits.len() {
            1 => Ok(hits.into_iter().next().unwrap().id),
            0 => anyhow::bail!("no active device matching '{q}'"),
            _ => anyhow::bail!("more than one device matches '{q}' — give more of its id"),
        }
    }

    /// Whether `request` of `session` is still waiting for an answer.
    pub fn is_open_request(
        &self,
        session: &SessionId,
        request: &styr_core::ids::RequestId,
    ) -> bool {
        self.lock()
            .trackers
            .get(session)
            .is_some_and(|t| t.open_requests().any(|r| r == request))
    }

    /// The requests of `session` still waiting for an answer, oldest first.
    pub(crate) fn open_request_ids(&self, session: &SessionId) -> Vec<RequestId> {
        self.lock()
            .trackers
            .get(session)
            .map(|t| t.open_requests().cloned().collect())
            .unwrap_or_default()
    }

    pub fn events(&self, session: &SessionId, since_seq: u64, limit: u32) -> Result<Vec<Event>> {
        self.lock()
            .store
            .events_since(session, since_seq, limit.min(5000))
    }

    fn events_without_permission_details(
        &self,
        session: &SessionId,
        since_seq: u64,
        limit: u32,
    ) -> Result<Vec<Event>> {
        let mut events = self.events(session, since_seq, limit)?;
        Self::redact_unscoped_permission_explanations(&mut events);
        Ok(events)
    }

    /// Session history is readable by teammates outside its workspace. Rule
    /// details follow the workspace that supplied the decision, including after
    /// a change of folder or membership.
    pub(crate) fn redact_permission_explanations(&self, device: &str, events: &mut [Event]) {
        if events.iter().any(|event| {
            matches!(
                &event.kind,
                EventKind::PermissionRequested { decided_by: Some(_), .. }
                    | EventKind::PermissionRequested { command_comparison: Some(_), .. }
                    | EventKind::PermissionResolved { decided_by: Some(_), .. }
                    | EventKind::Notice { .. }
            )
        }) {
            Self::redact_permission_explanations_in(Some((&self.lock(), device)), events);
        }
    }

    pub(crate) fn redact_unscoped_permission_explanations(events: &mut [Event]) {
        Self::redact_permission_explanations_in(None, events);
    }

    fn redact_permission_explanations_in(viewer: Option<(&Inner, &str)>, events: &mut [Event]) {
        Self::scope_edit_overlap_history(viewer, events);
        fn decision(kind: &mut EventKind) -> Option<&mut Option<PermissionDecision>> {
            match kind {
                EventKind::PermissionRequested { decided_by, .. }
                | EventKind::PermissionResolved { decided_by, .. } => Some(decided_by),
                _ => None,
            }
        }
        fn private_notice(kind: &EventKind) -> Option<&'static str> {
            let EventKind::Notice { text, .. } = kind else {
                return None;
            };
            // Older events put rule details in unscoped notices. Those details
            // cannot be attributed to a historical workspace with certainty.
            [
                ("Allowed by workspace rule `", "Allowed by workspace rules"),
                ("Denied by workspace rule `", "Denied by workspace rules"),
                ("Allowed by your rule: ", "Allowed by a learned approval"),
                ("Night: allowed `", "Allowed by the night guard"),
                ("Night: refused `", "Denied by the night guard"),
            ]
            .into_iter()
            .find_map(|(prefix, replacement)| text.starts_with(prefix).then_some(replacement))
        }

        if !events.iter_mut().any(|event| {
            matches!(&event.kind, EventKind::PermissionRequested { command_comparison: Some(_), .. })
                || decision(&mut event.kind).is_some_and(|explanation| explanation.is_some())
                || private_notice(&event.kind).is_some()
        }) {
            return;
        }
        let access = viewer.and_then(|(g, device)| {
            match Self::check_phone_targets_in(g, device, [(crate::api::Need::Read, None)], "") {
                Ok(access) => Some(access),
                Err((_, _, denied)) => {
                    tracing::warn!(%device, error = %denied, "could not check permission explanation visibility");
                    None
                }
            }
        });
        if matches!(&access, Some((Some(person), _)) if person.role == policy::Role::Owner) {
            return;
        }
        let personal_device = matches!(&access, Some((None, policy::Mode::Personal)));
        let person = access.and_then(|(person, _)| person);
        let mut workspaces = None;
        for event in events {
            if !personal_device
                && let EventKind::PermissionRequested { command_comparison, .. } = &mut event.kind
            {
                *command_comparison = None;
            }
            if let Some(explanation) = decision(&mut event.kind)
                && let Some(details) = explanation
            {
                let visible = match &details.workspace_id {
                    Some(id) => person.as_ref().zip(viewer).is_some_and(|(person, (g, _))| {
                        workspaces
                            .get_or_insert_with(|| g.store.workspaces().unwrap_or_else(|error| {
                                tracing::warn!(%error, "could not look up workspaces for permission explanation visibility");
                                Vec::new()
                            }))
                            .iter()
                            .any(|workspace| {
                                &workspace.id == id && policy::workspace_visible(workspace, person)
                            })
                    }),
                    None if details.kind == PermissionDecisionKind::PolicyMode
                        && details.scope == PermissionDecisionScope::Team =>
                    {
                        person.is_some()
                    }
                    None => {
                        personal_device
                            && matches!(
                                details.scope,
                                PermissionDecisionScope::Repo | PermissionDecisionScope::Personal
                            )
                    }
                };
                if !visible {
                    *explanation = None;
                }
            }
            if let Some(replacement) = private_notice(&event.kind)
                && let EventKind::Notice { text, .. } = &mut event.kind
                && !(personal_device && text.starts_with("Allowed by your rule: "))
            {
                *text = replacement.into();
            }
        }
    }

    pub(crate) fn phone_head(&self, session: &SessionId) -> Result<Option<u64>> {
        Ok(self
            .lock()
            .store
            .session(session)?
            .filter(|s| s.shared)
            .map(|s| s.last_seq))
    }

    /// Check sharing under the same lock as the history read.
    pub(crate) fn phone_events(
        &self,
        device: Option<&str>,
        session: &SessionId,
        since: u64,
        limit: u32,
    ) -> Result<Option<Vec<Event>>> {
        let g = self.lock();
        if !g.store.session(session)?.is_some_and(|s| s.shared) {
            return Ok(None);
        }
        let mut events = g.store.events_since(session, since, limit)?;
        Self::redact_permission_explanations_in(device.map(|device| (&*g, device)), &mut events);
        Ok(Some(events))
    }

    pub(crate) fn phone_subscription(
        &self,
        session: &SessionId,
    ) -> Result<Option<(u64, Vec<PendingRequest>)>> {
        let g = self.lock();
        let Some(record) = g.store.session(session)?.filter(|s| s.shared) else {
            return Ok(None);
        };
        Ok(Some((
            record.last_seq,
            Self::open_request_refs(&g, session)?,
        )))
    }

    pub(crate) fn phone_window(
        &self,
        device: &str,
        session: &SessionId,
        tail: u32,
    ) -> Result<Option<(u64, u64, Vec<Event>)>> {
        let g = self.lock();
        let Some(record) = g.store.session(session)?.filter(|s| s.shared) else {
            return Ok(None);
        };
        let head = record.last_seq;
        let mut from = head.saturating_sub(u64::from(tail).saturating_sub(1)).max(1);
        if let Some(turn) = g.store.phone_turn_start(session, head)? {
            from = from.min(turn);
        }
        let mut older_requests = Vec::new();
        for request in Self::open_request_refs(&g, session)? {
            if request.seq >= from {
                break;
            }
            older_requests.extend(g.store.events_between(session, request.seq, request.seq)?);
        }
        Self::redact_permission_explanations_in(Some((&g, device)), &mut older_requests);
        Ok(Some((head, from, older_requests)))
    }

    pub(crate) fn phone_events_between(
        &self,
        device: &str,
        session: &SessionId,
        from: u64,
        through: u64,
    ) -> Result<Option<Vec<Event>>> {
        let g = self.lock();
        if !g.store.session(session)?.is_some_and(|s| s.shared) {
            return Ok(None);
        }
        let mut events = g.store.events_between(session, from, through)?;
        Self::redact_permission_explanations_in(Some((&g, device)), &mut events);
        Ok(Some(events))
    }

    fn phone_pending_requests(
        g: &Inner,
        visible_sessions: &[SessionSummary],
    ) -> Result<Vec<PendingRequest>> {
        let mut pending = Vec::new();
        for summary in visible_sessions {
            let session = &summary.id;
            if g.trackers
                .get(session)
                .is_some_and(|tracker| tracker.open_requests().next().is_some())
                && summary.shared
            {
                pending.extend(Self::open_request_refs(g, session)?);
            }
        }
        pending.sort_unstable_by(|a, b| (&a.session, a.seq).cmp(&(&b.session, b.seq)));
        Ok(pending)
    }

    fn open_request_refs(g: &Inner, session: &SessionId) -> Result<Vec<PendingRequest>> {
        let mut pending = Vec::new();
        if let Some(tracker) = g.trackers.get(session) {
            for request in tracker.open_requests() {
                if let Some(seq) = g.store.permission_seq(session, request)? {
                    pending.push(PendingRequest {
                        session: session.clone(),
                        request: request.clone(),
                        seq,
                    });
                }
            }
        }
        pending.sort_unstable_by_key(|request| request.seq);
        Ok(pending)
    }

    /// What `person` (from the phone's token) may browse in the file browser.
    pub fn file_scope(&self, person: Option<&policy::Person>) -> Result<crate::files::Scope> {
        let home = std::env::var_os("HOME").context("HOME is not set")?;
        let g = self.lock();
        let mode = g.store.team_mode()?;
        let workspaces = if mode == policy::Mode::Team {
            g.store.workspaces()?
        } else {
            vec![]
        };
        Ok(crate::files::Scope::for_person(
            mode,
            person,
            &workspaces,
            std::path::Path::new(&home),
        ))
    }

    pub fn audit(&self, entry: audit::AuditEntry) {
        if let Err(error) = self.lock().store.insert_audit(&entry) {
            tracing::warn!(%error, "could not write audit entry");
        }
    }

    /// Answer one IPC request.
    pub async fn handle(self: &Arc<Self>, req: Request) -> Response {
        self.handle_from_peer(req, None).await
    }

    pub(crate) async fn handle_from_peer(
        self: &Arc<Self>,
        req: Request,
        peer_pid: Option<u32>,
    ) -> Response {
        self.handle_request(req, peer_pid)
            .await
            .unwrap_or_else(|e| Response::Error {
                message: format!("{e:#}"),
            })
    }

    /// Local IPC writes to pairings, people, roles, team mode and workspaces
    /// come only from the owner's own terminal. Agents can still read them.
    fn owner_terminal<T>(
        &self,
        peer_pid: Option<u32>,
        change: impl FnOnce() -> Result<T>,
    ) -> Result<T> {
        self.require_owner_terminal(peer_pid)?;
        change()
    }

    /// For writes that must `.await` or only sometimes write (a read is open).
    fn require_owner_terminal(&self, peer_pid: Option<u32>) -> Result<()> {
        anyhow::ensure!(
            self.caller_is_owner(peer_pid),
            "Only the owner can do this from their own terminal."
        );
        Ok(())
    }

    async fn handle_request(
        self: &Arc<Self>,
        req: Request,
        peer_pid: Option<u32>,
    ) -> Result<Response> {
        match req {
            Request::Audit {
                since_ms,
                limit,
                person,
            } => self
                .lock()
                .store
                .audit_entries(since_ms, limit, person.as_deref())
                .map(|entries| Response::Audit { entries }),
            Request::RulesFor { cwd } => self
                .applicable_context(Some(&cwd))
                .map(|text| Response::Rules { text }),
            Request::SetRule { scope, text } => self.owner_terminal(peer_pid, || {
                self.set_rule(&scope, &text).map(|_| Response::Ok)
            }),
            Request::SetAutoFresh {
                session,
                enabled,
                state_folder,
            } => {
                // The owner, or the Lead itself (it may set its own auto-fresh).
                if !self.caller_is_owner(peer_pid) {
                    anyhow::ensure!(
                        self.lead_fresh_is_self(&session, peer_pid)?,
                        "Only the owner can do this from their own terminal."
                    );
                }
                self.set_auto_fresh(&session, enabled, state_folder)
                    .map(|_| Response::Ok)
            }
            Request::SetAutoFreshDefault { enabled } => self.owner_terminal(peer_pid, || {
                self.set_auto_fresh_default(enabled).map(|_| Response::Ok)
            }),
            Request::FreshSession { session } => {
                if self.lead_fresh_is_self(&session, peer_pid)? {
                    self.queue_lead_fresh(session)?;
                    return Ok(Response::FreshQueued);
                }
                self.fresh_session(&session)
                    .await
                    .map(|replacement| Response::FreshStarted { replacement })
            }
            Request::ConfirmFresh {
                session,
                replacement,
            } => {
                self.require_lead_owner(&session, peer_pid)?;
                self.confirm_fresh(&session, &replacement)
                    .map(|_| Response::Ok)
            }
            Request::QuietHours { set } => {
                anyhow::ensure!(
                    set.is_none() || self.caller_is_owner(peer_pid),
                    "only the machine owner may change quiet hours. Run this from your own terminal."
                );
                let text = self.workload.quiet_config(set.as_deref())?;
                if let Some(set) = set {
                    self.audit(
                        styr_core::audit::AuditEntry::new(
                            styr_core::audit::AuditKind::Workload,
                            format!("quiet hours {set}"),
                        )
                        .device("cli"),
                    );
                }
                Ok(Response::QuietHours { text })
            }
            Request::LongSessionConfig { set } => self
                .long_session_config(set)
                .map(|text| Response::LongSessionConfig { text }),
            Request::HandoffNote { session } => self
                .request_handoff(&session)
                .await
                .map(|text| Response::ContextText { text }),
            Request::ListHandoffs { cwd, area } => self
                .list_handoffs(&cwd, area.as_deref())
                .map(|text| Response::ContextText { text }),
            Request::Review {
                cwd,
                target,
                launch_id,
            } => {
                let caller = self.local_caller(peer_pid, launch_id.as_deref());
                self.review_target(cwd, target, caller)
                    .await
                    .map(|text| Response::ContextText { text })
            }
            Request::ReviewConfig {
                large_lines,
                on_apply,
            } => self.review_config(large_lines).and_then(|large_lines| {
                self.review_on_apply(on_apply)
                    .map(|on_apply| Response::ReviewConfig {
                        large_lines,
                        on_apply,
                    })
            }),
            Request::ContextPack {
                cwd,
                area,
                launch_id,
            } => {
                let source = launch_id
                    .as_deref()
                    .and_then(|id| self.session_of_launch(id))
                    .map(|s| s.id);
                self.context_pack(&cwd, area.as_deref(), source)
                    .await
                    .map(|text| Response::ContextText { text })
            }
            Request::NotesFor { cwd } => {
                self.notes_for(&cwd).map(|notes| Response::Notes { notes })
            }
            Request::AddNote {
                scope,
                text,
                pinned,
            } => self
                .add_note(&scope, &text, pinned, None)
                .map(|_| Response::Ok),
            Request::RemoveNote { id } => self.remove_note(id).map(|_| Response::Ok),
            Request::ProposeNote {
                launch_id,
                session,
                text,
            } => {
                let target = match (session, launch_id) {
                    (Some(id), _) => Ok(SessionId::from(id.as_str())),
                    (None, Some(l)) => self.session_of_launch(&l).map(|s| s.id).ok_or_else(|| {
                        anyhow::anyhow!("this terminal's session isn't shared with the phone; type /styr in it first")
                    }),
                    (None, None) => Err(anyhow::anyhow!(
                        "run this from an agent session started through Styrman, or pass --session <id> (see `styr status`)"
                    )),
                };
                target
                    .and_then(|id| self.propose_note(&id, &text))
                    .map(|note| Response::Notes { notes: vec![note] })
            }
            Request::Projects => self
                .projects(true)
                .map(|projects| Response::Projects { projects }),
            Request::AddProject { path, name } => self
                .add_project(&path, name.as_deref())
                .map(|()| Response::Ok),
            Request::RenameProject { id, name } => {
                self.rename_project(&id, &name).map(|()| Response::Ok)
            }
            Request::RemoveProject { id } => self.remove_project(&id).map(|()| Response::Ok),
            Request::MoveProject { id, to } => self.move_project(&id, to).map(|()| Response::Ok),
            Request::AllowRules => self
                .allow_rules()
                .map(|(rules, enabled)| Response::AllowRules { rules, enabled }),
            Request::DeleteAllowRule { id } => self.delete_allow_rule(id).map(|()| Response::Ok),
            Request::SetAllowRuleWorktrees { id, on } => {
                self.set_allow_rule_worktrees(id, on).map(|()| Response::Ok)
            }
            Request::SetLearnApprovals { on } => {
                self.set_learn_approvals(on).map(|()| Response::Ok)
            }
            Request::SavedAnswers => self
                .saved_answers()
                .map(|answers| Response::SavedAnswers { answers }),
            Request::ForgetSavedAnswer { id } => {
                self.forget_saved_answer(id).map(|()| Response::Ok)
            }
            Request::IdeasFor { cwd } => {
                self.ideas_for(&cwd).map(|ideas| Response::Ideas { ideas })
            }
            Request::SaveIdea { idea } => self.save_idea(idea).map(|_| Response::Ok),
            Request::CompleteIdea { cwd, idea } => {
                self.complete_idea(&cwd, &idea).map(|_| Response::Ok)
            }
            Request::Work {
                action,
                session,
                launch_id,
            } => {
                let caller = self.local_caller(peer_pid, launch_id.as_deref());
                self.handle_work(caller, session, action)
            }
            Request::LeadAnswer {
                session,
                offer,
                answer,
                owner,
                launch_id,
            } => {
                let caller = self.local_caller(peer_pid, launch_id.as_deref());
                self.handle_lead_answer(caller, &session, offer.as_deref(), answer, owner)
            }
            Request::LeadWait {
                action,
                session,
                launch_id,
            } => {
                let caller = self.local_caller(peer_pid, launch_id.as_deref());
                self.handle_lead_wait(caller, session, action)
            }
            Request::ListTasks => self
                .task_snapshot()
                .map(|(tasks, paused)| Response::Tasks { tasks, paused }),
            Request::SetPipelinePaused { paused } => self
                .set_pipeline_paused(paused)
                .and_then(|_| self.task_snapshot())
                .map(|(tasks, paused)| Response::Tasks { tasks, paused }),
            Request::AddTask {
                folder,
                text,
                launch_id,
            } => {
                let caller = self.local_caller(peer_pid, launch_id.as_deref());
                let session = caller.launch()?.and_then(|l| self.session_of_launch(l));
                anyhow::ensure!(
                    caller.is_owner() || session.is_some(),
                    "share this agent session before adding a pipeline task"
                );
                let by = session
                    .as_ref()
                    .map_or_else(|| "mac".to_owned(), |s| format!("agent:{}", s.id));
                let submitted_by = session.as_ref().and_then(|s| self.session_owner(&s.id));
                self.add_task(&folder, &text, &by, submitted_by.as_deref())
                    .map(|id| Response::TaskAdded { id })
            }
            Request::FinishTask {
                id,
                failed,
                result,
                launch_id,
            } => {
                let caller = self.local_caller(peer_pid, launch_id.as_deref());
                let launch = caller.launch()?;
                let worker = launch.and_then(|l| self.session_of_launch(l));
                if launch.is_some() && worker.is_none() {
                    Err(anyhow::anyhow!(
                        "share this terminal’s agent session before finishing a pipeline task"
                    ))
                } else {
                    let state = if failed {
                        styr_core::phone::TaskState::Failed
                    } else {
                        styr_core::phone::TaskState::Done
                    };
                    self.finish_pipeline_task(
                        &id,
                        state,
                        result.as_deref(),
                        worker.as_ref().map(|w| &w.id),
                        None,
                    )
                    .map(|_| Response::Ok)
                }
            }
            Request::SetWorker {
                session,
                launch_id,
                on,
            } => session
                .or_else(|| {
                    launch_id
                        .as_deref()
                        .and_then(|l| self.session_of_launch(l))
                        .map(|s| s.id)
                })
                .context("run this inside a shared Styrman session or pass --session")
                .and_then(|id| self.set_worker(&id, on))
                .map(|_| Response::Ok),
            Request::Hello => Ok(Response::Hello {
                protocol: styr_core::ipc::PROTOCOL_VERSION,
                daemon_version: styr_core::VERSION.to_owned(),
                pid: std::process::id(),
            }),
            // `ipc::connection` starts the shutdown once this answer is written.
            Request::RestartDaemon => {
                self.require_owner_terminal(peer_pid)?;
                let daemon = self.clone();
                tokio::task::spawn_blocking(move || daemon.self_restart.ensure_comes_back())
                    .await??;
                Ok(Response::DaemonRestarting {
                    pid: std::process::id(),
                })
            }
            Request::ListSessions { include_unshared } => self
                .summaries(include_unshared)
                .map(|sessions| Response::Sessions { sessions }),
            Request::ListCheckoutSessions { include_unshared } => {
                let daemon = self.clone();
                tokio::task::spawn_blocking(move || daemon.checkout_groups(include_unshared))
                    .await
                    .map_err(anyhow::Error::from)
                    .and_then(|result| result)
                    .map(|checkouts| Response::CheckoutSessions { checkouts })
            }
            Request::ListRepos { since_ms } => {
                self.authorize_repo_digest(peer_pid)?;
                let daemon = self.clone();
                tokio::task::spawn_blocking(move || daemon.repo_digest(since_ms)).await?
            }
            Request::StartLead {
                agent,
                cwd,
                prompt: _,
                cmux_workspace,
                force,
                name,
                replace,
                replaces,
            } => {
                let replace = replace.then_some(replaces);
                self.start_lead_request(agent, cwd, peer_pid, cmux_workspace, force, replace, name)
                    .await
            }
            Request::Ingest {
                session,
                source,
                events,
            } => self
                .ingest_hook_report(session, source, events, peer_pid)
                .map(|(session, seqs)| Response::Ingested { session, seqs }),
            Request::SetSharing { native, shared } => {
                self.set_sharing(&native, shared).map(|_| Response::Ok)
            }
            Request::Hook { hook } => {
                let out = self.handle_hook_from_peer(hook, peer_pid).await;
                Ok(Response::HookReply {
                    stdout: out.stdout,
                    exit: out.exit,
                })
            }
            Request::ExportCheckpoint { session } => {
                let daemon = self.clone();
                tokio::task::spawn_blocking(move || daemon.export_checkpoint(&session, None))
                    .await
                    .map_err(anyhow::Error::from)
                    .and_then(|result| result)
                    .and_then(|(preview, checkpoint)| {
                        checkpoint.with_context(|| {
                            preview
                                .warnings
                                .first()
                                .cloned()
                                .unwrap_or_else(|| "checkpoint exceeds the transfer limit".into())
                        })
                    })
                    .map(|checkpoint| Response::Checkpoint { checkpoint })
            }
            Request::ImportCheckpoint { request } => {
                let daemon = self.clone();
                tokio::task::spawn_blocking(move || daemon.import_checkpoint(request, None))
                    .await
                    .map_err(anyhow::Error::from)
                    .and_then(|result| result)
                    .map(|result| Response::Resumed { resumed: result })
            }
            Request::CreatePairing => self.owner_terminal(peer_pid, || self.create_pairing(None)),
            Request::CreatePairingFor { person } => {
                self.owner_terminal(peer_pid, || self.create_pairing(Some(&person)))
            }
            Request::CreateAppPairing {
                app,
                dir,
                challenge,
            } => self.owner_terminal(peer_pid, || {
                let issued = self.create_app_pairing(&app, &dir, challenge.as_deref(), None, None)?;
                Ok(Response::AppPairing {
                    app: issued.app.name.into(),
                    code: issued.code,
                    expires_ms: issued.expires_ms,
                    mac_url: issued.mac_url,
                    pin: issued.pin,
                    dir: issued.dir.to_string_lossy().into_owned(),
                    dir_display: issued.dir_display,
                    host: issued.host,
                })
            }),
            Request::ListPeople => self.list_ipc_people(),
            Request::AddPerson { name, role } => self.owner_terminal(peer_pid, || {
                self.apply_admin_direct(styr_core::team::AdminChange::AddPerson {
                    name,
                    role,
                    email: None,
                })
            }),
            Request::AddPersonWithEmail { name, role, email } => {
                self.owner_terminal(peer_pid, || {
                    self.apply_admin_direct(styr_core::team::AdminChange::AddPerson {
                        name,
                        role,
                        email: Some(email),
                    })
                })
            }
            Request::SetPersonRole { person, role } => self.owner_terminal(peer_pid, || {
                self.apply_admin_direct(styr_core::team::AdminChange::SetPersonRole {
                    person,
                    role,
                })
            }),
            Request::RemovePerson { person } => self.owner_terminal(peer_pid, || {
                self.apply_admin_direct(styr_core::team::AdminChange::RemovePerson { person })
            }),
            Request::LinkDevice { device, person } => self.owner_terminal(peer_pid, || {
                self.apply_admin_direct(styr_core::team::AdminChange::LinkDevice { device, person })
            }),
            Request::GetTeamMode => Ok(Response::TeamMode {
                mode: self.mode().as_str().to_owned(),
            }),
            Request::SetTeamMode { mode } => self.owner_terminal(peer_pid, || {
                self.apply_admin_direct(styr_core::team::AdminChange::SetTeamMode { mode })
            }),
            Request::TeamShell { allow } => (|| {
                if let Some(allow) = allow {
                    self.owner_terminal(peer_pid, || self.set_team_shell_audited(allow))?;
                }
                Ok(Response::TeamShell {
                    allow: self.team_shell_allowed(),
                })
            })(),
            Request::ListWorkspaces => self
                .lock()
                .store
                .workspaces()
                .map(|workspaces| Response::Workspaces { workspaces }),
            Request::AddWorkspace { path, name } => self.owner_terminal(peer_pid, || {
                self.apply_admin_direct(styr_core::team::AdminChange::AddWorkspace { path, name })
            }),
            Request::RemoveWorkspace { workspace } => self.owner_terminal(peer_pid, || {
                self.apply_admin_direct(styr_core::team::AdminChange::RemoveWorkspace { workspace })
            }),
            Request::SetWorkspacePerson {
                workspace,
                person,
                approver,
                remove,
            } => self.owner_terminal(peer_pid, || {
                self.apply_admin_direct(styr_core::team::AdminChange::SetWorkspacePerson {
                    workspace,
                    person,
                    approver,
                    remove,
                })
            }),
            Request::SetWorkspaceAllow {
                workspace,
                prefix,
                remove,
            } => self.owner_terminal(peer_pid, || {
                self.apply_admin_direct(styr_core::team::AdminChange::SetWorkspaceAllow {
                    workspace,
                    prefix,
                    remove,
                })
            }),
            Request::ListWorkspaceRules { workspace } => {
                let g = self.lock();
                Self::resolve_workspace_id(&g.store, &workspace).and_then(|id| {
                    Ok(Response::WorkspaceRules {
                        rules: g.store.workspace_rules(&id)?,
                    })
                })
            }
            Request::AddWorkspaceRule {
                workspace,
                tool_kind,
                prefix,
                level,
                allow_shell_chaining,
            } => self.owner_terminal(peer_pid, || {
                self.apply_admin_direct(styr_core::team::AdminChange::AddWorkspaceRule {
                    workspace,
                    tool_kind,
                    prefix,
                    level,
                    allow_shell_chaining,
                })
            }),
            Request::RemoveWorkspaceRule { workspace, rule_id } => {
                self.owner_terminal(peer_pid, || {
                    self.apply_admin_direct(styr_core::team::AdminChange::RemoveWorkspaceRule {
                        workspace,
                        rule_id,
                    })
                })
            }
            Request::GetSignInConfig => self
                .lock()
                .store
                .signin_config()
                .map(|config| Response::SignInConfig { config }),
            Request::SetSignInProvider {
                provider,
                client_id,
                allow_personal,
                trusted_tenants,
            } => self.owner_terminal(peer_pid, || {
                self.configure_signin(&provider, client_id, allow_personal, trusted_tenants)
            }),
            Request::SetPersonIdentity {
                person,
                provider,
                subject,
            } => self.owner_terminal(peer_pid, || {
                self.set_person_identity(&person, &provider, &subject)
            }),
            Request::StartWorktreeSession {
                allow_api_billing,
                ladder_minutes,
                agent,
                auto_agent,
                cwd,
                prompt,
                base,
                cmux_workspace,
                launch_id: _,
                size,
                model,
                effort,
                wait_ok,
                terminal,
            } => {
                let launch_id = self.cli_start_launch(peer_pid)?;
                // Only the owner's own terminal may choose to pay per token.
                let allow_api_billing = allow_api_billing && self.caller_is_owner(peer_pid);
                self.start_cli_request(
                    agent,
                    cwd,
                    prompt,
                    launch_id,
                    cmux_workspace,
                    true,
                    base,
                    ladder_minutes,
                    sizes::SizeRequest {
                        size,
                        model,
                        effort,
                        auto_agent,
                        pin_agent: !auto_agent,
                        ..Default::default()
                    },
                    wait_ok,
                    terminal,
                    None,
                    None,
                    None,
                    None,
                    false,
                    allow_api_billing,
                )
                .await
            }
            Request::StartSession {
                allow_api_billing,
                area,
                read_only,
                pack,
                agent,
                auto_agent,
                cwd,
                prompt,
                cmux_workspace,
                launch_id: _,
                size,
                model,
                effort,
                wait_ok,
                terminal,
            } => {
                let launch_id = self.cli_start_launch(peer_pid)?;
                // Only the owner's own terminal may choose to pay per token.
                let allow_api_billing = allow_api_billing && self.caller_is_owner(peer_pid);
                anyhow::ensure!(
                    !read_only
                        || (!auto_agent && matches!(agent, AgentKind::Claude | AgentKind::Codex)),
                    "choose claude or codex for a read-only start"
                );
                let (background, pack_notice) = if pack {
                    let source = launch_id
                        .as_deref()
                        .and_then(|id| self.session_of_launch(id))
                        .map(|s| s.id);
                    context_packs::pack_background(
                        self.context_pack(&cwd, area.as_deref(), source).await,
                    )
                } else {
                    (None, None)
                };
                self.start_cli_request(
                    agent,
                    cwd,
                    prompt,
                    launch_id,
                    cmux_workspace,
                    false,
                    None,
                    None,
                    sizes::SizeRequest {
                        size: if pack && size.is_none() && model.is_none() && effort.is_none() {
                            Some(styr_core::size::SizeAsk::Small)
                        } else {
                            size
                        },
                        model,
                        effort,
                        auto_agent,
                        pin_agent: !auto_agent,
                        ..Default::default()
                    },
                    wait_ok,
                    terminal,
                    area,
                    background,
                    pack_notice,
                    None,
                    read_only,
                    allow_api_billing,
                )
                .await
            }
            Request::ShareLaunch {
                launch_id,
                shared,
                agent,
                cwd,
                agent_pid,
            } => self
                .share_launch(&launch_id, shared, agent, cwd, agent_pid)
                .map(|n| Response::LaunchShared { sessions: n }),
            Request::SendPrompt { session, text } => {
                // `styr send` uses this request when it has no launch hint.
                anyhow::ensure!(
                    self.caller_is_owner(peer_pid),
                    "only the machine owner may send a prompt without an agent session; run this from your own terminal or from a shared Styrman agent session"
                );
                self.send_prompt(&session, &text, "cli".into(), None)
                    .map(|d| Response::PromptAccepted {
                        delivered: d == crate::prompts::Delivery::Delivered,
                    })
            }
            Request::SendPeerPrompt {
                session,
                text,
                launch_id,
            } => {
                let caller = self.local_caller(peer_pid, Some(&launch_id));
                let launch = caller
                    .launch()?
                    .context("sending a peer prompt needs a launch id")?;
                self.send_peer_prompt(launch, &session, &text)
                    .map(|d| Response::PromptAccepted {
                        delivered: d == crate::prompts::Delivery::Delivered,
                    })
            }
            Request::PushReload => self.reload_push(None).map(|_| self.push_status()),
            Request::PushStatus => Ok(self.push_status()),
            Request::Peers { launch_id } => {
                let me = if let Some(launch) = &launch_id {
                    let caller = self.local_caller(peer_pid, Some(launch));
                    caller.launch()?.and_then(|l| self.session_of_launch(l))
                } else {
                    None
                };
                self.peers(me.as_ref().map(|s| &s.id))
                    .map(|sessions| Response::Peers {
                        me: me.map(|s| s.id),
                        sessions,
                    })
            }
            Request::Ask {
                launch_id,
                to,
                text,
                wait_secs,
                cmux_workspace,
                size,
                model,
                effort,
            } => {
                let caller = self.local_caller(peer_pid, launch_id.as_deref());
                let wait = wait_secs.map(std::time::Duration::from_secs);
                self.ask(
                    caller.launch()?,
                    &to,
                    &text,
                    wait,
                    cmux_workspace.as_deref(),
                    &sizes::SizeRequest {
                        size,
                        model,
                        effort,
                        pin_agent: true,
                        ..Default::default()
                    },
                )
                .await
                .and_then(|o| match o {
                    crate::peers::AskOutcome::Reply(r) => Ok(Response::AskReply {
                        reply: Some(r),
                        timed_out: false,
                    }),
                    crate::peers::AskOutcome::Queued(start) => Ok(Response::QueuedStart { start: *start }),
                    crate::peers::AskOutcome::Sent => Ok(Response::AskReply {
                        reply: None,
                        timed_out: false,
                    }),
                    crate::peers::AskOutcome::TimedOut => Ok(Response::AskReply {
                        reply: None,
                        timed_out: true,
                    }),
                    // A timed-out response can carry status text in the existing IPC shape.
                    crate::peers::AskOutcome::LateReplyPending => Ok(Response::AskReply {
                        reply: Some(
                            "The peer is still working. Its reply will be delivered to this session as a message when it's ready."
                                .into(),
                        ),
                        timed_out: true,
                    }),
                    crate::peers::AskOutcome::NotPickedUp => Err(anyhow::anyhow!(
                        "the agent started for this never took the message; it may be stuck starting up (see its terminal tab)"
                    )),
                    crate::peers::AskOutcome::Failed(e) => Err(anyhow::anyhow!(
                        "the other agent stopped with an error instead of answering{}",
                        e.map(|e| format!(": {e}")).unwrap_or_default()
                    )),
                })
            }
            Request::PressKeys { session, keys } => {
                anyhow::ensure!(
                    self.caller_is_owner(peer_pid),
                    "only the machine owner may send keys over local IPC. Run this from your own terminal."
                );
                self.press_keys(&session, &keys).map(|()| Response::Ok)
            }
            Request::AnswerPermission {
                session,
                request,
                option,
            } => {
                anyhow::ensure!(
                    self.caller_is_owner(peer_pid),
                    "only the machine owner may answer approvals over local IPC. Run this from your own terminal."
                );
                anyhow::ensure!(
                    !self
                        .permission_record(&session, &request)?
                        .is_some_and(|(tool, _)| tool.name == mail::APPROVAL_TOOL),
                    "mail access must be approved on the Mac owner's phone"
                );
                self.answer_permission_from_mac(&session, &request, &option)
                    .await
                    .map(|_| Response::Ok)
                    .map_err(|e| anyhow::anyhow!(e))
            }
            Request::Workload {
                action: styr_core::workload::WorkloadAction::Show,
            } => Ok(Response::Workload {
                workload: self.workload_snapshot(),
            }),
            Request::Recovery => Ok(Response::Recovery {
                report: self.recovery_report(),
            }),
            Request::Machine => {
                let machine = self.machine.health().map(|h| (*h).clone());
                // In team mode names and paths across sessions are the owner's.
                let team = self.lock().store.team_mode()? == policy::Mode::Team;
                let machine = if team && !self.caller_is_owner(peer_pid) {
                    machine.map(styr_core::machine::MachineHealth::without_names)
                } else {
                    machine
                };
                Ok(Response::Machine {
                    machine: machine.map(Box::new),
                })
            }
            Request::Turn { action } => {
                use styr_core::workload::TurnAction;
                let gone = || anyhow::anyhow!("That place in the queue is gone (canceled, or the daemon restarted). Run the command again.");
                let turn = match action {
                    TurnAction::Enter {
                        label,
                        command,
                        cwd,
                        token,
                    } => self.workload.turn_enter(
                        label,
                        command,
                        cwd.as_deref().map(std::path::Path::new),
                        peer_pid,
                        token,
                    ),
                    TurnAction::Started {
                        id,
                        child_pid,
                        label,
                        command,
                    } => {
                        anyhow::ensure!(
                            self.workload.turn_started(&id, peer_pid, child_pid, label, command),
                            "That place in the queue is not yours."
                        );
                        self.workload.turn_status(&id).ok_or_else(gone)?
                    }
                    TurnAction::Poll { id } => {
                        self.workload.turn_poll(&id, peer_pid).await.ok_or_else(gone)?
                    }
                    TurnAction::Leave { id } => {
                        self.workload.turn_leave(&id, peer_pid);
                        styr_core::workload::TurnStatus {
                            id,
                            state: styr_core::workload::TurnState::Passthrough,
                            ahead: 0,
                            waiting_on: None,
                            held: None,
                            queued_ms: 0,
                            quiet_until: None,
                        }
                    }
                };
                Ok(Response::Turn { turn })
            }
            Request::Workload { action } => {
                anyhow::ensure!(
                    self.caller_is_owner(peer_pid),
                    "only the machine owner may manage workload. Run this from your own terminal."
                );
                let detail = action.audit_detail();
                self.workload.apply(action)?;
                if let Some(detail) = detail {
                    self.audit(
                        styr_core::audit::AuditEntry::new(
                            styr_core::audit::AuditKind::Workload,
                            detail,
                        )
                        .device("cli"),
                    );
                }
                Ok(Response::Workload {
                    workload: self.workload_snapshot(),
                })
            }
            Request::Checks {
                folder,
                action,
                launch_id,
            } => {
                let daemon = self.clone();
                tokio::task::spawn_blocking(move || {
                    let caller = daemon.local_caller(peer_pid, launch_id.as_deref());
                    let launch =
                        if launch_id.is_none() && action == styr_core::checks::ChecksAction::Show {
                            None
                        } else {
                            caller.launch()?
                        };
                    daemon.checks_command(&folder, action, launch)
                })
                .await
                .map_err(anyhow::Error::from)
                .and_then(|r| r)
                .map(|report| Response::Checks { report })
            }
            Request::CheckVerdict {
                folder,
                passed,
                summary,
                started_ms,
                tests_passed,
                tests_failed,
                launch_id,
            } => {
                let daemon = self.clone();
                tokio::task::spawn_blocking(move || {
                    let caller = daemon.local_caller(peer_pid, launch_id.as_deref());
                    if let Some(launch) = caller.launch()? {
                        daemon.checks_verdict(
                            launch,
                            &folder,
                            passed,
                            summary,
                            started_ms,
                            (tests_passed, tests_failed),
                        )?;
                    }
                    Ok(Response::Ok)
                })
                .await
                .map_err(anyhow::Error::from)
                .and_then(|r| r)
            }
            Request::Rehearse {
                folder,
                base,
                items,
                launch_id,
            } => {
                let caller = self.local_caller(peer_pid, launch_id.as_deref());
                let (launch, owner) = (caller.launch()?.map(str::to_owned), caller.is_owner());
                self.rehearse_request(folder, base, items, launch, owner)
                    .await
                    .map(|run| Response::Rehearsal { run })
            }
            Request::RehearsalStatus { run, launch_id } => {
                let caller = self.local_caller(peer_pid, launch_id.as_deref());
                // The owner reads any; an agent only its own session's.
                let own = (!caller.is_owner())
                    .then(|| {
                        caller.launch().map(|launch| {
                            launch
                                .and_then(|l| self.session_of_launch(l))
                                .map(|s| s.id)
                        })
                    })
                    .transpose()?;
                let daemon = self.clone();
                tokio::task::spawn_blocking(move || {
                    let found = daemon.rehearsal(&run)?;
                    if let Some(own) = own {
                        anyhow::ensure!(
                            own.is_some() && found.session == own,
                            "no such rehearsal in this session"
                        );
                    }
                    Ok(found)
                })
                .await
                .map_err(anyhow::Error::from)
                .and_then(|r| r)
                .map(|run| Response::Rehearsal { run })
            }
            Request::ShowFile {
                launch_id,
                session,
                path,
                caption,
                command,
                inputs,
            } => {
                let target = match (session, launch_id) {
                    (Some(id), _) => Ok(SessionId::from(id.as_str())),
                    (None, Some(l)) => self.session_of_launch(&l).map(|s| s.id).ok_or_else(|| {
                        anyhow::anyhow!("this terminal's session isn't shared with the phone; type /styr in it first")
                    }),
                    (None, None) => Err(anyhow::anyhow!(
                        "run this from an agent session started through Styrman, or pass --session <id> (see `styr status`)"
                    )),
                };
                target
                    .and_then(|id| {
                        let hints = results::Hints { command, inputs };
                        self.show_file_with(&id, &path, caption, &hints)
                    })
                    .map(|_| Response::Ok)
            }
            Request::ListResults { folder, session } => self
                .list_results(folder.as_deref(), session.map(SessionId::from).as_ref())
                .map(|results| Response::ResultList { results }),
            Request::GetResult { id } => self
                .result_detail(&id)
                .map(|detail| Response::ResultDetail { detail }),
            Request::ApproveResult { id, version, by } => self
                .approve_result(&id, version, &by, None)
                .map(|detail| Response::ResultDetail { detail }),
            Request::Night { night, folder } => self
                .night_ipc(night, folder.as_deref())
                .await
                .map(|night| Response::Night { night }),
            Request::Branch { session, action } => self
                .review_session_branch_tiered(&session, action, None, &[])
                .await
                .map(|result| Response::Branch { review: result }),
            Request::Forms { forms } => {
                let d = self.clone();
                tokio::task::spawn_blocking(move || d.forms_ipc(forms, peer_pid))
                    .await
                    .map_err(anyhow::Error::from)
                    .and_then(|result| result)
                    .map(|forms| Response::Forms { forms })
            }
            Request::Jobs { jobs } => self
                .jobs_ipc(jobs)
                .await
                .map(|jobs| Response::Jobs { jobs }),
            Request::HumanTaskCreate {
                folder,
                options,
                labels,
                launch_id,
            } => {
                let d = self.clone();
                tokio::task::spawn_blocking(move || {
                    let caller = d.local_caller(peer_pid, launch_id.as_deref());
                    d.create_task_as(&folder, options, labels, caller)
                })
                .await
                .map_err(anyhow::Error::from)
                .and_then(|r| r)
                .map(|task| {
                    let me = self.clone();
                    let summary = task.clone();
                    tokio::spawn(async move {
                        let d = me.clone();
                        let id = summary.id.clone();
                        let _ = tokio::task::spawn_blocking(move || d.notify_task(&id)).await;
                        me.push_task(&summary).await;
                    });
                    Response::HumanTask {
                        task,
                        answers_path: None,
                    }
                })
            }
            Request::HumanTaskStatus { id } => {
                let d = self.clone();
                tokio::task::spawn_blocking(move || {
                    d.task_status_with_path(&id, &d.task_reader(peer_pid))
                })
                .await
                .map_err(anyhow::Error::from)
                .and_then(|r| r)
                .map(|(task, answers_path)| Response::HumanTask {
                    task,
                    answers_path: Some(answers_path),
                })
            }
            Request::HumanTaskReturnRead { id } => {
                let d = self.clone();
                tokio::task::spawn_blocking(move || d.note_return_read(&id, peer_pid))
                    .await
                    .map_err(anyhow::Error::from)
                    .map(|()| Response::Ok)
            }
            req @ (Request::HumanTaskQueue { .. }
            | Request::HumanTaskClaim { .. }
            | Request::HumanTaskUnclaim { .. }
            | Request::HumanTaskReturn { .. }
            | Request::HumanTaskHandoff { .. }) => {
                let d = self.clone();
                tokio::task::spawn_blocking(move || crate::ipc::human_task(&d, req, peer_pid))
                    .await
                    .map_err(anyhow::Error::from)
                    .and_then(|r| r)
            }
            Request::TaskTokenCreate { name, .. } => {
                let d = self.clone();
                tokio::task::spawn_blocking(move || {
                    anyhow::ensure!(
                        d.caller_is_owner(peer_pid),
                        "only the machine owner may manage task tokens; run this from your own terminal"
                    );
                    let (token, signing_key) = d.create_task_token(&name)?;
                    Ok(Response::TaskTokenCreated { token, signing_key })
                })
                .await
                .map_err(anyhow::Error::from)
                .and_then(|r| r)
            }
            Request::TaskTokenList { .. } => {
                let d = self.clone();
                tokio::task::spawn_blocking(move || {
                    anyhow::ensure!(
                        d.caller_is_owner(peer_pid),
                        "only the machine owner may manage task tokens; run this from your own terminal"
                    );
                    Ok(Response::TaskTokens {
                        names: d.lock().store.task_token_names()?,
                    })
                })
                .await
                .map_err(anyhow::Error::from)
                .and_then(|r| r)
            }
            Request::TaskTokenRevoke { name, .. } => {
                let d = self.clone();
                tokio::task::spawn_blocking(move || {
                    anyhow::ensure!(
                        d.caller_is_owner(peer_pid),
                        "only the machine owner may manage task tokens; run this from your own terminal"
                    );
                    d.lock().store.revoke_task_token(&name)?;
                    Ok(Response::Ok)
                })
                .await
                .map_err(anyhow::Error::from)
                .and_then(|r| r)
            }
            Request::HumanTaskCancel { id, launch_id } => {
                let d = self.clone();
                tokio::task::spawn_blocking(move || {
                    let caller = d.local_caller(peer_pid, launch_id.as_deref());
                    d.cancel_task(&id, caller)
                })
                .await
                .map_err(anyhow::Error::from)
                .and_then(|r| r)
                .map(|task| Response::HumanTask {
                    task,
                    answers_path: None,
                })
            }
            Request::HumanTaskRouting { enabled, .. } => {
                let d = self.clone();
                tokio::task::spawn_blocking(move || {
                    anyhow::ensure!(
                        enabled.is_none() || d.caller_is_owner(peer_pid),
                        "only the machine owner may change task routing; run this from your own terminal"
                    );
                    let mut g = d.lock();
                    if let Some(enabled) = enabled {
                        g.store.set_meta(
                            "tasks_agents_to_people",
                            if enabled { "on" } else { "off" },
                        )?;
                    }
                    Ok(Response::HumanTaskRouting {
                        enabled: g.store.meta("tasks_agents_to_people")?.as_deref() == Some("on"),
                    })
                })
                .await
                .map_err(anyhow::Error::from)
                .and_then(|r| r)
            }
            Request::DeckCreate { folder, labels } => {
                let d = self.clone();
                tokio::task::spawn_blocking(move || d.create_deck(&folder, labels))
                    .await
                    .map_err(anyhow::Error::from)
                    .and_then(|r| r)
                    .map(|deck| {
                        self.tasks_queue_changed();
                        // Only "<source> · <n> to review": no title, folder or names leave the
                        // Mac through Apple or the relay.
                        let n = crate::push::Notification {
                            title: deck.source.clone(),
                            body: format!("{} to review", deck.total),
                            session: None,
                            category: Some("DECK"),
                            collapse_id: Some(format!("deck-{}", deck.id)),
                            request: Some(deck.id.clone()),
                        };
                        let me = self.clone();
                        tokio::spawn(async move {
                            me.push_to_devices(&n, true).await;
                        });
                        Response::Deck { deck }
                    })
            }
            Request::DeckStatus { id } => {
                let d = self.clone();
                tokio::task::spawn_blocking(move || d.deck_status(&id))
                    .await
                    .map_err(anyhow::Error::from)
                    .and_then(|r| r)
                    .map(|deck| Response::Deck { deck })
            }
            Request::DeckList => {
                let d = self.clone();
                tokio::task::spawn_blocking(move || d.list_decks())
                    .await
                    .map_err(anyhow::Error::from)
                    .and_then(|r| r)
                    .map(|decks| Response::Decks { decks })
            }
            Request::DeckCancel { id, launch_id } => {
                let d = self.clone();
                tokio::task::spawn_blocking(move || {
                    let caller = d.local_caller(peer_pid, launch_id.as_deref());
                    if launch_id.is_some() {
                        caller.launch()?;
                    }
                    if d.deck_record(&id)?.human_task {
                        d.cancel_task(&id, caller)?;
                        d.deck_summary(&id)
                    } else {
                        d.cancel_deck(&id)
                    }
                })
                .await
                .map_err(anyhow::Error::from)
                .and_then(|r| r)
                .map(|deck| Response::Deck { deck })
            }
            Request::DeckShare { .. }
            | Request::DeckUnshare { .. }
            | Request::DeckShares
            | Request::DeckBoardShare { .. } => {
                let d = self.clone();
                tokio::task::spawn_blocking(move || d.handle_deck_share(req, peer_pid))
                    .await
                    .map_err(anyhow::Error::from)
                    .and_then(|r| r)
            }
            Request::PushRelay { url } => {
                self.require_owner_terminal(peer_pid)?;
                match self.data_dir() {
                    Some(dir) => match crate::push::register_relay(&dir, &url).await {
                        Ok(()) => self.reload_push(None).map(|_| self.push_status()),
                        Err(e) => Err(e),
                    },
                    None => Err(anyhow::anyhow!("no data directory")),
                }
            }
            Request::PushTest => {
                let n = crate::push::Notification {
                    title: "Styrman".into(),
                    body: "Push notifications work.".into(),
                    session: None,
                    category: None,
                    collapse_id: Some("styrman-test".into()),
                    request: None,
                };
                let results = self.push_to_devices(&n, true).await;
                Ok(Response::PushResults {
                    results: results
                        .into_iter()
                        .map(|(id, r)| (id, format!("{r:?}")))
                        .collect(),
                })
            }
            Request::AttachTerminal {
                launch_id,
                agent,
                cwd,
                level,
            } => {
                self.callers.note_wrapper(&launch_id, peer_pid);
                let level_changed = self.terminals.note_level(&launch_id, level);
                if let (Some(agent), Some(cwd)) = (agent, &cwd) {
                    self.terminals.note_wrapper(&launch_id, agent, cwd);
                }
                match self.attach_terminal(&launch_id, level_changed).await {
                    Some(crate::terminals::TerminalAction::Type(text)) => {
                        Ok(Response::TypePrompt { text })
                    }
                    Some(TerminalAction::Select(index)) => Ok(Response::SelectOption { index }),
                    Some(TerminalAction::AnswerMenu {
                        menu_id: Some(menu_id),
                        attempt,
                        answer,
                        expires_at_ms,
                    }) => Ok(Response::AnswerTerminalMenu {
                        menu_id,
                        attempt,
                        answer,
                        expires_at_ms: Some(expires_at_ms),
                    }),
                    Some(crate::terminals::TerminalAction::Mode(mode)) => {
                        Ok(Response::SetMode { mode })
                    }
                    Some(crate::terminals::TerminalAction::End) => Ok(Response::EndSession),
                    Some(crate::terminals::TerminalAction::Title(title)) => {
                        Ok(Response::SetTitle { title })
                    }
                    Some(crate::terminals::TerminalAction::Interrupt) => Ok(Response::Interrupt),
                    Some(crate::terminals::TerminalAction::PressKeys(keys)) => {
                        Ok(Response::PressKeys { keys })
                    }
                    Some(crate::terminals::TerminalAction::Restart(r)) => Ok(Response::Restart {
                        resume: r.resume,
                        model: r.model,
                        effort: r.effort,
                        mode: r.mode,
                    }),
                    Some(crate::terminals::TerminalAction::WatchScreen) => {
                        Ok(Response::WatchScreen)
                    }
                    Some(TerminalAction::CheckMenu) => Ok(Response::CheckTerminalMenu),
                    Some(TerminalAction::TerminalInput(data)) => {
                        Ok(Response::TerminalInput { data })
                    }
                    Some(TerminalAction::TerminalResize { cols, rows }) => {
                        Ok(Response::TerminalResize { cols, rows })
                    }
                    Some(TerminalAction::AnswerMenu { menu_id: None, .. }) => {
                        Err(anyhow::anyhow!("terminal menu has no identity"))
                    }
                    None => Err(anyhow::anyhow!("detached")),
                }
            }
            Request::TerminalPrompt {
                launch_id,
                prompt,
                menu_id,
                blocked_without_card,
            } => self
                .terminal_prompt_report(&launch_id, prompt, menu_id, blocked_without_card)
                .map(|later| {
                    if later {
                        let me = self.clone();
                        tokio::spawn(async move {
                            tokio::time::sleep(crate::terminals::MENU_GONE_AFTER).await;
                            me.menu_still_gone(&launch_id);
                        });
                    }
                    Response::Ok
                }),
            Request::TerminalMenuOutcome {
                launch_id,
                attempt,
                outcome,
            } => self
                .finish_menu_answer(&launch_id, &attempt, outcome)
                .map(|()| Response::Ok),
            Request::TerminalScreen {
                launch_id,
                text,
                cols,
            } => {
                self.recheck_legacy_terminal_menu(&launch_id, &text);
                for id in self.terminals.sessions_of(&launch_id) {
                    if self.summary(&id).ok().flatten().is_some_and(|s| s.shared) {
                        let _ = self.bus.send(BusMsg::Screen(id, text.clone(), cols));
                    }
                }
                Ok(Response::Ok)
            }
            Request::TerminalFrame {
                launch_id,
                data,
                full,
                cols,
                rows,
            } => {
                for id in self.terminals.sessions_of(&launch_id) {
                    if self.summary(&id).ok().flatten().is_some_and(|s| s.shared) {
                        let _ = self.bus.send(BusMsg::TerminalFrame(
                            id,
                            data.clone(),
                            full,
                            cols,
                            rows,
                        ));
                    }
                }
                Ok(Response::Ok)
            }
            Request::TerminalPreview {
                launch_id,
                text,
                status,
            } => {
                // Only while it's working: a finished reply comes as a message.
                let sessions = self.terminals.sessions_of(&launch_id);
                let g = self.lock();
                for id in sessions {
                    let working = g.shared_sessions.contains_key(&id)
                        && g.trackers.get(&id).is_some_and(|tracker| {
                            tracker.status() == styr_core::SessionStatus::Working
                        });
                    let mut text = text.clone().filter(|_| working);
                    // Older wrappers leave Claude's updater notice in the text. Another
                    // agent's reply may well contain the same words.
                    if text.is_some()
                        && g.store.session(&id).ok().flatten().is_some_and(|record| {
                            record.native.agent == styr_core::AgentKind::Claude
                        })
                    {
                        text = text.and_then(styr_core::notice::strip_claude_update_notices);
                    }
                    let status = status.clone().filter(|_| working);
                    let _ = self.bus.send(BusMsg::Preview(id, text, status));
                }
                Ok(Response::Ok)
            }
            Request::TerminalMode { launch_id, mode } => {
                if self.terminals.note_mode(&launch_id, mode) {
                    for id in self.terminals.sessions_of(&launch_id) {
                        self.notify_session_progress(&id);
                    }
                }
                Ok(Response::Ok)
            }
            Request::Health => Ok(Response::Health {
                health: self.health.latest().context("no daemon health sample yet")?,
            }),
            Request::Diagnostics => self.devices().map(|devices| Response::Diagnostics {
                daemon_version: styr_core::VERSION.to_owned(),
                pid: std::process::id(),
                api_urls: self.api_urls(),
                lan_urls: self.lan().0,
                push_configured: self.pusher().is_some(),
                devices,
                agents: self.agent_versions(),
                warnings: self.warnings().into_iter().chain(self.health.warnings()).collect(),
            }),
            Request::MarkVerified { agent, version } => {
                self.mark_verified(agent, &version).map(|()| Response::Ok)
            }
            Request::AgentChecked { agent, check } => {
                self.record_check(agent, &check).map(|()| Response::Ok)
            }
            Request::Handoff { session, to } => {
                self.handoff(&session, to, "cli".into())
                    .map(|(session, agent, why)| Response::HandedOff {
                        session,
                        agent,
                        why,
                    })
            }
            Request::PickAgentWithProbe => {
                let d = self.clone();
                match tokio::task::spawn_blocking(move || d.pick_agent_for_size(None, true)).await {
                    Ok(result) => result.map(|(agent, why)| Response::Picked { agent, why }),
                    Err(error) => Err(error.into()),
                }
            }
            Request::PickAgent => self
                .pick_agent(None)
                .map(|(agent, why)| Response::Picked { agent, why }),
            Request::UsageSessions { days } => self
                .usage_sessions(days)
                .map(|sessions| Response::UsageSessions { sessions }),
            Request::UsageHistory => self
                .usage_history()
                .map(|averages| Response::UsageHistory { averages }),
            Request::UsageQueue => self
                .starts_for(None)
                .map(|starts| Response::UsageQueue { starts }),
            Request::DecideStart { id, choice } => self
                .decide_start(&id, None, choice, now_ms())
                .map(|start| Response::QueuedStart { start }),
            Request::UsageConfig { set } => {
                if set.is_some() {
                    self.require_owner_terminal(peer_pid)?;
                }
                set.map_or(Ok(()), |(key, value)| self.set_usage_setting(&key, value))
                    .map(|()| Response::UsageConfig {
                        settings: self.usage_settings(),
                    })
            }
            Request::UsageKeep { rule } => {
                self.require_owner_terminal(peer_pid)?;
                self.set_free_rule(rule).map(|()| Response::UsageConfig {
                    settings: self.usage_settings(),
                })
            }
            Request::GoalBudgetConfig { edit } => {
                anyhow::ensure!(
                    edit.is_none() || self.caller_is_owner(peer_pid),
                    "only the machine owner may change goal budget defaults"
                );
                self.configure_goal_budget(edit)
                    .map(|defaults| Response::GoalBudgetConfig { defaults })
            }
            Request::AdoptGoal {
                launch_id,
                size,
                limit_cents,
            } => {
                let caller = self.local_caller(peer_pid, Some(&launch_id));
                let lead = caller
                    .launch()?
                    .and_then(|launch| self.session_of_launch(launch))
                    .context("run this inside a shared Lead session")?;
                self.adopt_goal(&lead.id, size, limit_cents)
                    .map(|(revision, budget)| Response::GoalAdopted { revision, budget })
            }
            Request::GoalPermit {
                launch_id,
                checks,
                end,
            } => {
                let caller = self.local_caller(peer_pid, Some(&launch_id));
                let lead = caller
                    .launch()?
                    .and_then(|launch| self.session_of_launch(launch))
                    .context("run this inside the goal's shared Lead session")?;
                if end {
                    self.end_goal_permit(&lead.id)
                } else {
                    self.propose_goal_permit(&lead.id, &checks).map(Some)
                }
                .map(|permit| Response::GoalPermit { permit })
            }
            Request::GoalReport { launch_id, report } => {
                let caller = self.local_caller(peer_pid, Some(&launch_id));
                let lead = caller
                    .launch()?
                    .and_then(|launch| self.session_of_launch(launch))
                    .context("run this inside a shared Lead session")?;
                self.file_goal_report(&lead.id, report)
                    .map(|()| Response::Ok)
            }
            Request::NightShift { shift, launch_id } => {
                self.night_shift_request(shift, peer_pid, launch_id.as_deref())
                    .map(|shift| Response::NightShift { shift })
            }
            Request::Budget => Ok(Response::Budget {
                budget: self.budget(),
            }),
            Request::Agents => Ok(Response::Agents {
                agents: self.agent_versions(),
                updates: self.agent_updates(),
                watch: self.agent_watch_mode(),
                checking: self.agent_checking(),
            }),
            Request::SetAgentWatch { mode } => {
                self.owner_terminal(peer_pid, || {
                    self.set_agent_watch_mode(mode).map(|()| Response::Ok)
                })
            }
            Request::AutoHelpers { enabled } => self
                .auto_helpers_config(enabled, peer_pid)
                .map(|enabled| Response::AutoHelpers { enabled }),
            Request::Sizes {
                set,
                reset,
                reset_all,
            } => (|| {
                if reset_all {
                    self.reset_size_table(None)?;
                } else if let Some(a) = reset {
                    self.reset_size_table(Some(a))?;
                }
                if let Some(e) = set {
                    self.set_size_entry(e.agent, e.size, &e.model, e.effort.as_deref())?;
                }
                Ok(Response::Sizes {
                    table: self.size_table(),
                })
            })(),
            Request::Routing { set, reset, bias } => {
                self.configure_routing(set, reset, bias)
                    .map(|routing| Response::Routing {
                        routing,
                        sizes: self.size_table(),
                    })
            }
            Request::SizeStats => self.size_stats().map(|stats| Response::SizeStats { stats }),
            Request::BriefTime { time } => {
                if time.is_some() {
                    self.require_owner_terminal(peer_pid)?;
                }
                time.map_or(Ok(()), |t| self.set_brief_time(&t))
                    .and_then(|()| self.brief_time())
                    .map(|time| Response::BriefTime { time })
            }
            Request::MyName { name } => (|| {
                if let Some(name) = name {
                    anyhow::ensure!(
                        self.caller_is_owner(peer_pid),
                        "only the machine owner may set their name (run it from your own shell, outside an agent session)"
                    );
                    self.set_my_name(&name)?;
                }
                self.my_name().map(|name| Response::MyName { name })
            })(),
            Request::ShareUrl { url } => (|| {
                if let Some(url) = url {
                    anyhow::ensure!(
                        self.caller_is_owner(peer_pid),
                        "only the machine owner may change where deck links point (run it from your own shell, outside an agent session)"
                    );
                    self.set_deck_share_url(&url)?;
                }
                self.deck_share_url().map(|url| Response::ShareUrl { url })
            })(),
            Request::Mail { launch_id, request } => {
                self.handle_mail(peer_pid, launch_id, request).await
            }
            Request::MorningBrief {
                since_ms,
                include_mail,
            } => self
                .morning_brief_with_mail(
                    since_ms,
                    None,
                    include_mail && self.mail_peer_is_human(peer_pid),
                )
                .await
                .map(|mut brief| {
                    // Night shift goals are the owner's, not for agents.
                    if !self.caller_is_owner(peer_pid) {
                        brief.shift.clear();
                    }
                    Response::MorningBrief { brief }
                }),
            Request::ForgetSessions { ids } => ids
                .iter()
                .try_for_each(|id| self.forget_session(id).map(|_| ()))
                .map(|()| Response::Ok),
            Request::RenameSession { session, name } => {
                if let Some(name) = self.rename_session(&session, &name, false)?
                    && self.caller_is_owner(peer_pid)
                {
                    self.notify_lead_of_rename(&session, &name, "cli".into(), None);
                }
                Ok(Response::Ok)
            }
            Request::NotifyReplies {
                session,
                launch_id,
                on,
            } => {
                let caller = self.local_caller(peer_pid, launch_id.as_deref());
                let session = if let Some(session) = session {
                    anyhow::ensure!(caller.is_owner(), "only the owner can use --session");
                    session
                } else {
                    caller
                        .launch()?
                        .and_then(|launch| self.session_of_launch(launch))
                        .map(|s| s.id)
                        .context("run this from a shared Styrman agent session or use --session from your own terminal")?
                };
                self.notify_replies(&session, on, false)
                    .map(|on| Response::NotifyReplies { on })
            }
            Request::EndSessions { ids } => {
                // Every one of them, even if one fails; then say which failed.
                let failed: Vec<String> = ids
                    .iter()
                    .filter_map(|id| self.end_session(id).err().map(|e| format!("{id}: {e:#}")))
                    .collect();
                if failed.is_empty() {
                    Ok(Response::Ok)
                } else {
                    Err(anyhow::anyhow!(
                        "couldn't end {} of {} sessions:\n{}",
                        failed.len(),
                        ids.len(),
                        failed.join("\n")
                    ))
                }
            }
            // Phones, then other apps' tokens ("Lunta (app) · ~/Lunta Agent").
            Request::ListDevices => self.devices().and_then(|mut devices| {
                devices.extend(self.app_devices()?);
                Ok(Response::Devices { devices })
            }),
            Request::ScreenGlanceAccess { device, on } => {
                if let Some(device) = device {
                    self.require_owner_terminal(peer_pid)?;
                    self.set_screen_glance(&device, on)?;
                }
                self.screen_glance_devices()
                    .map(|devices| Response::ScreenGlanceAccess { devices })
            }
            Request::RevokeDevice { id } => {
                self.require_owner_terminal(peer_pid)?;
                if self.revoke_app(&id, None)? {
                    return Ok(Response::Ok);
                }
                let review_roots = {
                    let mut inner = self.lock();
                    let roots = inner.store.review_roots(Some(&id), None)?;
                    anyhow::ensure!(inner.store.revoke_device(&id)?, "no active device {id}");
                    roots
                };
                let _ = self.phone_disconnect.send(PhoneDisconnect::Device(id));
                if !review_roots.is_empty() {
                    let daemon = self.clone();
                    tokio::task::spawn_blocking(move || daemon.sweep_review_refs(review_roots)).await?;
                }
                Ok(Response::Ok)
            }
            Request::Events {
                session,
                since_seq,
                limit,
            } => self
                .events(&session, since_seq, limit)
                .map(|events| Response::Events { events }),
        }
    }
}

fn screen_glance_key(device: &str) -> String {
    format!("screen_glance.{device}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn auto_resolve_ignores_terminal_keyboard_controls() {
        use styr_core::event::{OptionKind, PermissionOption, ToolInfo, ToolKind};
        let d = Daemon::open(Store::open_in_memory().unwrap(), vec![]).unwrap();
        let home = tempfile::tempdir().unwrap();
        let session = d
            .set_sharing(&NativeSessionRef::new(AgentKind::Claude, "auto-keys"), true)
            .unwrap();
        let tool = ToolInfo {
            name: "terminal".into(),
            kind: ToolKind::Other,
            title: "Unknown menu".into(),
            input: serde_json::Value::Null,
            locations: vec![],
        };
        let option = PermissionOption {
            id: "key-enter".into(),
            kind: OptionKind::AllowOnce,
            label: "Enter".into(),
        };
        let g = d.lock();
        for options in [std::slice::from_ref(&option), &[]] {
            assert!(
                d.auto_decide_permission(
                    &g.store,
                    &session,
                    true,
                    Some(home.path()),
                    &tool,
                    options
                )
                .unwrap()
                .is_none()
            );
        }
    }

    #[tokio::test]
    async fn review_perms_deferred_off_keeps_the_native_codex_link() {
        let d = Daemon::open(Store::open_in_memory().unwrap(), crate::default_adapters()).unwrap();
        let home = tempfile::tempdir().unwrap();
        assert_eq!(
            d.share_launch("wrapper", false, None, None, None).unwrap(),
            0
        );
        let native = NativeSessionRef::new(AgentKind::Codex, "native");
        d.handle_hook(RawHook {
            agent: AgentKind::Codex,
            event: "UserPromptSubmit".into(),
            payload: serde_json::json!({"session_id": "native", "prompt": "Hello", "cwd": home.path()}),
            launched_by_styr: true,
            launch_id: Some("wrapper".into()),
            agent_pid: None,
            agent_version: None,
            hook_timeout_secs: None,
        }).await;
        let before = d.session_by_native(&native).unwrap().unwrap();
        assert!(!before.shared);
        assert_eq!(
            d.share_launch(
                "wrapper",
                true,
                Some(AgentKind::Codex),
                Some(home.path().to_path_buf()),
                None
            )
            .unwrap(),
            1
        );
        let after = d.session_by_native(&native).unwrap().unwrap();
        assert_eq!(before.id, after.id);
        assert!(after.shared);
        assert!(
            d.session_by_native(&placeholder_native(AgentKind::Codex, "wrapper"))
                .unwrap()
                .is_none()
        );
    }

    #[tokio::test]
    async fn review_perms_stop_sharing_wins_after_link_before_permission_ingest() {
        use styr_adapter_claude::ClaudeAdapter;
        use styr_core::adapter::{AdapterError, Capabilities, HookPlan};

        struct StopAfterLink(Arc<Daemon>);
        impl AgentAdapter for StopAfterLink {
            fn kind(&self) -> AgentKind {
                AgentKind::Claude
            }
            fn capabilities(&self) -> Capabilities {
                ClaudeAdapter::default().capabilities()
            }
            fn launcher(&self) -> styr_core::adapter::LaunchSpec {
                ClaudeAdapter::default().launcher()
            }
            fn native_session(&self, hook: &RawHook) -> Option<NativeSessionRef> {
                ClaudeAdapter::default().native_session(hook)
            }
            fn on_hook(
                &self,
                hook: &RawHook,
                view: &SessionView,
            ) -> Result<HookPlan, AdapterError> {
                // The native session exists and is linked, but the hook hasn't
                // reached the permission decision or consumed the deferred share.
                assert_eq!(self.0.terminals.sessions_of("wrapper"), [view.id.clone()]);
                assert!(!view.shared);
                assert_eq!(
                    self.0
                        .share_launch("wrapper", false, None, None, None)
                        .unwrap(),
                    1
                );
                ClaudeAdapter::default().on_hook(hook, view)
            }
        }

        let home = tempfile::tempdir().unwrap();
        let d = Daemon::open(Store::open_in_memory().unwrap(), vec![]).unwrap();
        d.lock().store.set_team_mode(policy::Mode::Team).unwrap();
        assert_eq!(
            d.handle_as_test_owner(Request::AddWorkspace {
                path: home.path().to_path_buf(),
                name: Some("review".into()),
            })
            .await,
            Response::Ok
        );
        assert_eq!(
            d.handle_as_test_owner(Request::AddWorkspaceRule {
                workspace: "review".into(),
                tool_kind: "any".into(),
                prefix: None,
                level: styr_core::team::ApprovalLevel::AutoAllow,
                allow_shell_chaining: false,
            })
            .await,
            Response::Ok
        );
        assert_eq!(
            d.share_launch("wrapper", true, None, None, None).unwrap(),
            0
        );
        let hook = RawHook {
            agent: AgentKind::Claude,
            event: "PermissionRequest".into(),
            payload: serde_json::json!({
                "session_id": "native", "cwd": home.path(),
                "tool_name": "Bash", "tool_input": {"command": "pwd"},
            }),
            launched_by_styr: true,
            launch_id: Some("wrapper".into()),
            agent_pid: None,
            agent_version: None,
            hook_timeout_secs: None,
        };
        let decision = d
            .process_hook(&StopAfterLink(d.clone()), &hook, None)
            .await
            .unwrap();
        assert_eq!(decision, HookDecision::PassThrough);
        let session = d
            .session_view(&NativeSessionRef::new(AgentKind::Claude, "native"))
            .unwrap();
        assert!(!session.shared);
        assert!(d.events(&session.id, 0, 100).unwrap().is_empty());
        assert!(
            !d.lock()
                .store
                .audit_entries(0, 100, None)
                .unwrap()
                .iter()
                .any(|entry| entry.kind == audit::AuditKind::Approve)
        );
    }

    /// An agent that quits at its folder-trust question ("No, exit") before any
    /// hook ran: no pid, only its wrapper. Once the wrapper's request is gone the
    /// session ends instead of needing you forever.
    #[tokio::test]
    async fn an_agent_that_quits_at_the_trust_question_ends_its_session() {
        let d = Daemon::open(Store::open_in_memory().unwrap(), vec![]).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let r = d
            .handle(Request::ShareLaunch {
                launch_id: "L".into(),
                shared: true,
                agent: Some(AgentKind::Claude),
                cwd: Some(dir.path().to_path_buf()),
                agent_pid: None,
            })
            .await;
        assert!(!matches!(r, Response::Error { .. }), "{r:?}");
        // The wrapper: attached again as soon as it's handed something.
        let attach = {
            let d = d.clone();
            tokio::spawn(async move {
                loop {
                    d.handle(Request::AttachTerminal {
                        launch_id: "L".into(),
                        agent: Some(AgentKind::Claude),
                        cwd: None,
                        level: styr_core::ipc::WRAPPER_LEVEL,
                    })
                    .await;
                }
            })
        };
        let session = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let Some(s) = d.terminals.sessions_of("L").pop()
                    && d.terminals.is_live(&s)
                {
                    return s;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        d.handle(Request::TerminalPrompt {
            blocked_without_card: false,
            launch_id: "L".into(),
            menu_id: None,
            prompt: Some(styr_core::ipc::TerminalPrompt {
                title: "Do you trust this folder?".into(),
                detail: dir.path().display().to_string(),
                options: vec!["No, exit".into(), "Yes, I trust this folder".into()],
                selected: 0,
                keys: vec![],
            }),
        })
        .await;
        let status = || d.summary(&session).unwrap().unwrap().status;
        assert_eq!(status(), styr_core::SessionStatus::NeedsApproval);
        // Still attached: not reaped.
        for _ in 0..20 {
            tokio::task::yield_now().await;
        }
        assert_eq!(d.reap_dead_sessions_after(Duration::ZERO).unwrap(), 0);
        // "No, exit": Claude quits, the wrapper exits and its request is dropped.
        attach.abort();
        let _ = attach.await;
        assert_eq!(d.reap_dead_sessions_after(Duration::ZERO).unwrap(), 1);
        assert_eq!(status(), styr_core::SessionStatus::Done);
    }

    #[test]
    fn team_workspace_routes_notifications_and_rejects_unknown_permission() {
        use policy::{Mode, Role};
        use styr_core::event::{ToolInfo, ToolKind};

        let directory = tempfile::tempdir().unwrap();
        let cwd = directory.path().canonicalize().unwrap();
        let mut store = Store::open_in_memory().unwrap();
        store.set_team_mode(Mode::Team).unwrap();
        for (person, role) in [
            ("owner", Role::Owner),
            ("member", Role::Member),
            ("approver", Role::Approver),
            ("other", Role::Approver),
        ] {
            store.add_person(person, person, role, 0).unwrap();
            store.insert_device(person, person, b"hash", 0).unwrap();
            store.link_device_to_person(person, Some(person)).unwrap();
        }
        store
            .add_workspace("workspace", "Project", &cwd, 0)
            .unwrap();
        store
            .set_workspace_person("workspace", "member", false, false)
            .unwrap();
        store
            .set_workspace_person("workspace", "approver", true, false)
            .unwrap();
        store
            .set_workspace_allow("workspace", "git status", false)
            .unwrap();
        let mut update = SessionUpdate::for_native(NativeSessionRef::new(AgentKind::Claude, "one"));
        update.cwd = Some(cwd);
        let session = store.upsert_session(&update, 0).unwrap().0.id;
        store.set_shared(&session, true, 0).unwrap();
        store
            .set_session_started_by(&session, Some("member"))
            .unwrap();
        let daemon = Daemon::open(store, vec![]).unwrap();

        for (request, command) in [("listed", "git status"), ("unlisted", "git diff")] {
            daemon
                .ingest(
                    &update,
                    EventSource::Hook,
                    vec![EventKind::PermissionRequested {
                        request: RequestId::from(request),
                        call: None,
                        reason: None,
                        options: vec![],
                        expires_at_ms: None,
                        tool: ToolInfo {
                            name: "Bash".into(),
                            kind: ToolKind::Execute,
                            title: command.into(),
                            input: serde_json::json!({"command": command}),
                            locations: vec![],
                        },
                        decided_by: None,
                        command_comparison: None,
                    }],
                )
                .unwrap();
        }
        let receives = |device, request| {
            daemon
                .can_receive_notification(device, Some(&session), request, false, false)
                .unwrap()
        };
        assert!(receives("member", Some("listed")));
        assert!(!receives("approver", Some("listed")));
        assert!(!receives("member", Some("unlisted")));
        assert!(receives("approver", Some("unlisted")));
        assert!(!receives("other", Some("unlisted")));
        assert!(!receives("owner", Some("unlisted")));
        assert!(receives("member", None));
        assert!(receives("approver", None));
        assert!(!receives("other", None));
        assert!(!receives("owner", None));
        assert!(!receives("owner", Some("unknown")));
        let unknown = RequestId::from("unknown");
        assert!(
            daemon
                .check(
                    "owner",
                    crate::api::Need::Permission(&unknown),
                    Some(&session)
                )
                .unwrap_err()
                .reason
                .contains("no pending permission request")
        );

        daemon
            .lock()
            .store
            .set_workspace_person("workspace", "approver", false, true)
            .unwrap();
        assert!(receives("owner", Some("unlisted")));
        daemon.lock().store.set_team_mode(Mode::Personal).unwrap();
        assert!(receives("other", Some("unlisted")));
    }

    fn daemon() -> Arc<Daemon> {
        Daemon::open(Store::open_in_memory().unwrap(), vec![]).unwrap()
    }

    #[test]
    #[ignore = "timing run performs 200 cold git lookups"]
    fn phone_snapshot_timing_for_200_sessions() {
        use std::time::Instant;
        use styr_core::phone::ServerMsg;
        use styr_core::usage::Tokens;

        let folders = tempfile::tempdir().unwrap();
        let daemon = daemon();
        let samples: Vec<_> = (0..100)
            .map(|at| tokens::Sample {
                key: at.to_string(),
                turn: 1,
                model: Some("claude-sonnet-5".into()),
                at,
                tokens: Tokens {
                    input: 100,
                    output: 20,
                    ..Default::default()
                },
            })
            .collect();
        for index in 0..200 {
            let cwd = folders.path().join(index.to_string());
            std::fs::create_dir(&cwd).unwrap();
            let native = NativeSessionRef::new(AgentKind::Claude, index.to_string());
            let id = daemon.set_sharing(&native, true).unwrap();
            daemon
                .ingest(
                    &SessionUpdate {
                        cwd: Some(cwd),
                        ..SessionUpdate::for_native(native)
                    },
                    EventSource::Daemon,
                    vec![EventKind::TurnStarted { turn: None }],
                )
                .unwrap();
            daemon
                .lock()
                .store
                .save_token_samples(&id, &tokens::Cursor::default(), &samples)
                .unwrap();
        }

        let start = Instant::now();
        let (sessions, _) = daemon.phone_snapshot(true).unwrap();
        let cold_summaries = start.elapsed();
        assert_eq!(sessions.len(), 200);
        assert!(sessions.iter().all(|s| s.token_usage.is_some()));
        let phase = Instant::now();
        let inputs = daemon.checkout_inputs(&sessions).unwrap();
        assert_eq!(inputs.len(), sessions.len());
        let checkout = daemon.phone_checkout_activity("timing", &inputs).unwrap();
        let cold_checkout = phase.elapsed();
        assert!(checkout.is_empty());
        let phase = Instant::now();
        let json = serde_json::to_vec(&ServerMsg::Sessions { sessions }).unwrap();
        let encoding = phase.elapsed();
        let total = start.elapsed();

        let phase = Instant::now();
        let _ = daemon.summaries(false).unwrap();
        let warm_summaries = phase.elapsed();
        let phase = Instant::now();
        let _ = daemon.lock().store.summary_rows(true).unwrap();
        let joined_rows = phase.elapsed();
        let phase = Instant::now();
        let _ = daemon.phone_checkout_activity("timing", &inputs).unwrap();
        let warm_checkout_roots = phase.elapsed();
        let phase = Instant::now();
        let (sessions, _) = daemon.phone_snapshot(false).unwrap();
        assert_eq!(sessions.len(), 200);
        assert!(sessions.iter().all(|s| s.token_usage.is_none()));
        let _ = daemon.checkout_inputs(&sessions).unwrap();
        let core_json = serde_json::to_vec(&ServerMsg::SessionsCore { sessions }).unwrap();
        let core = phase.elapsed();
        eprintln!(
            "200 sessions: full {total:?} ({full_bytes} bytes), core {core:?} ({core_bytes} bytes)\n\
             Full summaries {cold_summaries:?} cold / {warm_summaries:?} warm (joined rows {joined_rows:?})\n\
             Checkout {cold_checkout:?} cold / {warm_checkout_roots:?} warm roots, full encoding {encoding:?}",
            full_bytes = json.len(),
            core_bytes = core_json.len(),
        );
    }

    #[test]
    fn ladder_summary_list_matches_detail_at_finished_cutoff() {
        use styr_core::ipc::{LadderHistory, LadderStep};
        use styr_core::usage::Tokens;

        let mut store = Store::open_in_memory().unwrap();
        let mut new_session = |name| {
            let update = SessionUpdate::for_native(NativeSessionRef::new(AgentKind::Codex, name));
            store.upsert_session(&update, 1).unwrap().0.id
        };
        let finished = new_session("finished");
        let live = new_session("live");
        let step = |session, finished_ms| LadderStep {
            session,
            agent: AgentKind::Codex,
            choice: serde_json::from_value(serde_json::json!({"why": "test fixture"})).unwrap(),
            reason: "test fixture".into(),
            branch: None,
            worktree: None,
            outcome: None,
            finished_ms,
            token_usage: None,
        };
        let history = LadderHistory {
            stuck_minutes: 1,
            steps: vec![step(finished.clone(), Some(20)), step(live.clone(), None)],
        };
        store
            .set_meta(
                &format!("ladder.history.{finished}"),
                &serde_json::to_string(&history).unwrap(),
            )
            .unwrap();
        let counts = |n| Tokens {
            input: n,
            output: 2 * n,
            cache_read: 3 * n,
            cache_write: 4 * n,
        };
        let samples = [
            (19, Some("model-a"), 1),
            (20, None, 2),
            (21, Some("model-a"), 4),
        ]
        .map(|(at, model, n)| tokens::Sample {
            key: at.to_string(),
            turn: 1,
            model: model.map(str::to_owned),
            at,
            tokens: counts(n),
        });
        for id in [&finished, &live] {
            store
                .set_meta(&format!("ladder.link.{id}"), finished.as_str())
                .unwrap();
            store
                .save_token_samples(id, &tokens::Cursor::default(), &samples)
                .unwrap();
        }
        // Include enough empty ranges to put the last cutoff in a second batch.
        let cutoffs: Vec<_> = (-380..=20).map(|at| (finished.clone(), at)).collect();
        let grouped = store.batch_token_totals_through(&cutoffs).unwrap();
        assert_eq!(grouped.len(), 2);
        assert_eq!(
            grouped[&(finished.clone(), 19)],
            vec![(Some("model-a".into()), counts(1))]
        );
        assert_eq!(
            grouped[&(finished.clone(), 20)],
            vec![(None, counts(2)), (Some("model-a".into()), counts(1))]
        );

        let d = Daemon::open(store, vec![]).unwrap();
        let list = d.summaries(true).unwrap();
        assert_eq!(list.len(), 2);
        for summary in list {
            let detail = d.summary(&summary.id).unwrap().unwrap();
            assert_eq!(summary.ladder, detail.ladder);
            assert_eq!(summary.token_usage.unwrap().tokens, counts(7));
            let history = summary.ladder.unwrap();
            assert_eq!(
                history.steps[0].token_usage.as_ref().unwrap().tokens,
                counts(3)
            );
            assert_eq!(
                history.steps[1].token_usage.as_ref().unwrap().tokens,
                counts(7)
            );
        }

        // A corrected sample invalidates the lifetime and finished-step totals
        // for its session. The other step keeps its own samples.
        let [first, ..] = samples;
        let corrected = tokens::Sample {
            tokens: counts(3),
            ..first
        };
        d.lock()
            .store
            .save_token_samples(&finished, &tokens::Cursor::default(), &[corrected])
            .unwrap();
        let detail = d.summary(&finished).unwrap().unwrap();
        assert_eq!(detail.token_usage.unwrap().tokens, counts(9));
        let ladder = detail.ladder.unwrap();
        assert_eq!(
            ladder.steps[0].token_usage.as_ref().unwrap().tokens,
            counts(5)
        );
        assert_eq!(
            ladder.steps[1].token_usage.as_ref().unwrap().tokens,
            counts(7)
        );
    }

    #[tokio::test]
    async fn audit_ipc_reads_new_entries_and_startup_prunes_old_ones() {
        use audit::{AuditEntry, AuditKind};

        let store = Store::open_in_memory().unwrap();
        let mut old = AuditEntry::new(AuditKind::StartSession, "old").person("ada");
        old.at_ms -= 181 * 24 * 60 * 60 * 1_000;
        store.insert_audit(&old).unwrap();
        let daemon = Daemon::open(store, vec![]).unwrap();
        let recent = AuditEntry::new(AuditKind::Prompt, "recent").person("ada");
        daemon.audit(recent.clone());
        assert_eq!(
            daemon
                .handle(Request::Audit {
                    since_ms: 0,
                    limit: 100,
                    person: Some("ada".into()),
                })
                .await,
            Response::Audit {
                entries: vec![recent],
            }
        );
    }

    fn session(d: &Daemon, native: &str, shared: bool) -> SessionId {
        let native = NativeSessionRef::new(AgentKind::Claude, native);
        d.ingest(
            &SessionUpdate::for_native(native.clone()),
            EventSource::Daemon,
            vec![],
        )
        .unwrap();
        d.set_sharing(&native, shared).unwrap()
    }

    /// A session whose agent's folder was renamed under it (as Homebrew does on an
    /// upgrade) shows `agent_updated`, and the phones are told when that flips. A
    /// daemon-level test: the reaper loop that calls this runs every 30 s.
    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn a_moved_agent_program_flags_the_session_and_notifies() {
        let d = daemon();
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("0.173.0");
        std::fs::create_dir_all(&dir).unwrap();
        let mut child = agent_replaced::spawn_stand_in(&dir);
        let native = NativeSessionRef::new(AgentKind::Codex, "moved");
        let update = SessionUpdate {
            cwd: Some(std::env::current_dir().unwrap()),
            agent_pid: Some(child.id()),
            ..SessionUpdate::for_native(native.clone())
        };
        let (id, _) = d.ingest(&update, EventSource::Daemon, vec![]).unwrap();
        d.set_sharing(&native, true).unwrap();
        // Wait until the process has exec'd the copy, so its image path is known.
        for _ in 0..100 {
            if matches!(agent_replaced::image_of(child.id()), agent_replaced::Image::At(p) if p.ends_with("sleep"))
            {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let mut bus = d.subscribe();
        d.refresh_agent_replaced().unwrap();
        assert!(!d.summary(&id).unwrap().unwrap().agent_updated);

        std::fs::rename(&dir, root.path().join("0.173.0.upgrading")).unwrap();
        d.refresh_agent_replaced().unwrap();
        let s = d.summary(&id).unwrap().unwrap();
        assert!(s.agent_updated);
        assert_eq!(serde_json::to_value(&s).unwrap()["agent_updated"], true);
        let mut told = false;
        while let Ok(msg) = bus.try_recv() {
            told |= matches!(msg, BusMsg::SessionChanged(changed) if changed.id == id);
        }
        assert!(told, "the phones hear about the change");
        // Unchanged on the next pass: no second notice.
        d.refresh_agent_replaced().unwrap();
        assert!(bus.try_recv().is_err());

        let _ = child.kill();
        let _ = child.wait();
        // The process is gone: not flagged any more.
        d.refresh_agent_replaced().unwrap();
        assert!(!d.summary(&id).unwrap().unwrap().agent_updated);
    }

    fn reopen_fixture(d: &Daemon, native: &str, shared: bool) -> (SessionId, NativeSessionRef) {
        let native = NativeSessionRef::new(AgentKind::Claude, native);
        let update = SessionUpdate {
            cwd: Some(std::env::current_dir().unwrap()),
            launch_id: Some("old".into()),
            agent_pid: Some(i32::MAX as u32),
            ..SessionUpdate::for_native(native.clone())
        };
        let (id, _) = d.ingest(&update, EventSource::Daemon, vec![]).unwrap();
        d.set_sharing(&native, shared).unwrap();
        d.terminals.link(&id, "old");
        d.terminals.note_level("old", 4);
        (id, native)
    }

    #[tokio::test]
    async fn reopen_checks_the_session_before_ending_anything() {
        for (native, shared, working, error) in [
            (
                "working",
                true,
                true,
                "It's working: restart it once it's done (or stop it first).",
            ),
            ("launch:stub", true, false, "doesn't have a conversation"),
            ("bad;id", true, false, "invalid conversation id"),
            ("unshared", false, false, "unknown session"),
        ] {
            let d = daemon();
            let (id, native) = reopen_fixture(&d, native, shared);
            if working {
                d.ingest(
                    &SessionUpdate::for_native(native),
                    EventSource::Daemon,
                    vec![EventKind::TurnStarted { turn: None }],
                )
                .unwrap();
            }
            let mut attached = d.terminals.attach("old");
            let result = d.reopen_session(&id).await.unwrap_err();
            assert!(result.to_string().contains(error), "{result:#}");
            assert!(matches!(
                attached.try_recv(),
                Err(tokio::sync::oneshot::error::TryRecvError::Empty)
            ));
        }
    }

    #[tokio::test]
    async fn reopen_preserves_history_and_reassigns_the_existing_session_before_launch() {
        let d = Daemon::open(
            Store::open_in_memory().unwrap(),
            vec![Arc::new(styr_adapter_claude::ClaudeAdapter::default())],
        )
        .unwrap();
        let (id, native) = reopen_fixture(&d, "conversation", true);
        d.ingest(
            &SessionUpdate::for_native(native.clone()),
            EventSource::Hook,
            vec![EventKind::AssistantMessage {
                message: "old-message".into(),
                text: "saved reply".into(),
                mode: styr_core::event::TextMode::Final,
            }],
        )
        .unwrap();
        let before = d.summary(&id).unwrap().unwrap();
        assert!(before.behind && !before.outdated);
        assert_eq!(serde_json::to_value(&before).unwrap()["behind"], true);
        d.terminals.note_mode("old", Some("plan".into()));
        let mut bus = d.subscribe();
        let old = d.terminals.attach("old");
        let (opened, launch) = tokio::sync::oneshot::channel();
        let (release, wait) = std::sync::mpsc::channel();
        let attempt = {
            let d = d.clone();
            let id = id.clone();
            tokio::spawn(async move {
                d.reopen_session_with(&id, Duration::from_millis(100), Duration::from_secs(2),
                    move |_, _, command, launch| {
                        assert_eq!(command, format!("STYR_PRESET_LAUNCH_ID={launch} styr claude --resume conversation --permission-mode plan"));
                        opened.send(launch).unwrap();
                        wait.recv_timeout(Duration::from_secs(10)).unwrap();
                        Ok("test terminal")
                    }).await
            })
        };
        assert_eq!(old.await.unwrap(), TerminalAction::End);
        let hook = |event: &str, launch: &str, pid| RawHook {
            agent: AgentKind::Claude,
            event: event.into(),
            payload: serde_json::json!({"session_id":"conversation","source":"resume","reason":"other"}),
            launched_by_styr: true,
            agent_pid: Some(pid),
            launch_id: Some(launch.into()),
            agent_version: None,
            hook_timeout_secs: None,
        };
        d.handle_hook(hook("SessionEnd", "old", i32::MAX as u32))
            .await;
        assert_eq!(d.reap_dead_sessions().unwrap(), 0);
        let launch = launch.await.unwrap();
        assert_eq!(d.terminals.launch_of(&id).as_deref(), Some(launch.as_str()));
        let rec = d.session_by_native(&native).unwrap().unwrap();
        assert_eq!(rec.id, id);
        assert!(rec.agent_pid.is_none());
        assert!(!d.summary(&id).unwrap().unwrap().in_terminal_wrapper);
        assert_eq!(d.reap_dead_sessions().unwrap(), 0);

        let attach = {
            let d = d.clone();
            let launch = launch.clone();
            tokio::spawn(async move {
                d.handle(Request::AttachTerminal {
                    launch_id: launch,
                    agent: Some(AgentKind::Claude),
                    cwd: None,
                    level: styr_core::ipc::WRAPPER_LEVEL,
                })
                .await
            })
        };
        tokio::time::timeout(Duration::from_secs(5), async {
            while !d.summary(&id).unwrap().unwrap().in_terminal_wrapper {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        d.handle_hook(hook("SessionStart", &launch, std::process::id()))
            .await;
        release.send(()).unwrap();
        assert_eq!(attempt.await.unwrap().unwrap(), id);
        d.handle_hook(hook("SessionEnd", "old", i32::MAX as u32))
            .await;
        let after = d.summary(&id).unwrap().unwrap();
        assert!(after.shared && after.in_terminal_wrapper && !after.behind);
        assert!(
            serde_json::to_value(&after)
                .unwrap()
                .get("behind")
                .is_none()
        );
        assert_eq!(after.status, styr_core::SessionStatus::Waiting);
        assert_eq!(d.summaries(true).unwrap().len(), 1);
        assert!(d.lock().store.event_kinds(&id).unwrap().iter().any(
            |e| matches!(e, EventKind::AssistantMessage { text, .. } if text == "saved reply")
        ));
        while let Ok(msg) = bus.try_recv() {
            assert!(!matches!(
                msg,
                BusMsg::Event(Event {
                    kind: EventKind::SessionEnded { .. },
                    ..
                })
            ));
        }
        attach.abort();
    }

    #[tokio::test]
    async fn reopen_times_out_if_the_old_wrapper_is_still_polling() {
        let d = daemon();
        let (id, _) = reopen_fixture(&d, "conversation", true);
        let old = d.terminals.attach("old");
        let attempt = {
            let d = d.clone();
            let id = id.clone();
            tokio::spawn(async move {
                d.reopen_session_with(
                    &id,
                    Duration::from_millis(100),
                    Duration::from_millis(250),
                    |_, _, _, _| panic!("the old wrapper is still running"),
                )
                .await
            })
        };
        assert_eq!(old.await.unwrap(), TerminalAction::End);
        let _still_attached = d.terminals.attach("old");
        assert!(!d.terminals.stopped_for_reopen("old", Duration::ZERO));
        assert!(
            attempt
                .await
                .unwrap()
                .unwrap_err()
                .to_string()
                .contains("didn't close")
        );
        assert_eq!(d.terminals.launch_of(&id).as_deref(), Some("old"));
        assert_eq!(
            d.summary(&id).unwrap().unwrap().status,
            styr_core::SessionStatus::Waiting
        );
    }

    #[tokio::test]
    async fn live_terminal_frames_relay_only_for_shared_sessions() {
        let d = daemon();
        let shared = session(&d, "shared", true);
        let hidden = session(&d, "hidden", false);
        d.terminals.link(&shared, "launch");
        d.terminals.link(&hidden, "launch");
        let mut bus = d.bus.subscribe();

        for full in [true, false] {
            let result = d
                .handle(Request::TerminalFrame {
                    launch_id: "launch".into(),
                    data: "G1tI".into(),
                    full,
                    cols: 44,
                    rows: 30,
                })
                .await;
            assert!(matches!(result, Response::Ok));
            assert!(matches!(
                bus.try_recv().unwrap(),
                BusMsg::TerminalFrame(id, data, reset, 44, 30)
                    if id == shared && data == "G1tI" && reset == full
            ));
            assert!(bus.try_recv().is_err());
        }
    }

    #[tokio::test]
    async fn live_terminal_actions_require_a_shared_level_five_wrapper() {
        let d = daemon();
        let shared = session(&d, "shared", true);
        let hidden = session(&d, "hidden", false);
        let unlinked = session(&d, "unlinked", true);
        d.terminals.link(&shared, "launch");
        d.terminals.link(&hidden, "launch");
        d.terminals.note_level("launch", 4);
        let prior = d.terminals.attach("launch");
        for error in [
            d.terminal_input(&shared, "G1tI".into()).unwrap_err(),
            d.terminal_resize(&shared, 44, 30).unwrap_err(),
        ] {
            assert!(
                error
                    .to_string()
                    .contains("Start it again to use the live terminal")
            );
        }
        d.press_keys(&shared, &["enter".into()]).unwrap();
        assert!(matches!(prior.await.unwrap(), TerminalAction::PressKeys(_)));

        d.terminals.note_level("launch", 5);
        assert!(d.terminal_input(&hidden, "G1tI".into()).is_err());
        assert!(d.terminal_resize(&unlinked, 44, 30).is_err());
        assert!(d.terminal_input(&shared, "%%%".into()).is_err());
        d.terminal_resize(&shared, 44, 30).unwrap();
        d.terminal_input(&shared, "G1tI".into()).unwrap();
        d.terminal_resize(&shared, 0, 0).unwrap();
        for expected in [
            Response::TerminalResize { cols: 44, rows: 30 },
            Response::TerminalInput {
                data: "G1tI".into(),
            },
            Response::TerminalResize { cols: 0, rows: 0 },
        ] {
            let response = d
                .handle(Request::AttachTerminal {
                    launch_id: "launch".into(),
                    agent: None,
                    cwd: None,
                    level: 5,
                })
                .await;
            assert_eq!(
                serde_json::to_value(response).unwrap(),
                serde_json::to_value(expected).unwrap()
            );
        }
    }

    #[test]
    fn the_phone_renames_shared_sessions_only() {
        let d = daemon();
        let hidden = session(&d, "hidden", false);
        assert!(d.rename_shared(&hidden, "x").is_err());
        assert_eq!(d.name_of(&hidden), None);
        // The Mac may name any session.
        d.rename(&hidden, "mine").unwrap();
        assert_eq!(d.name_of(&hidden).as_deref(), Some("mine"));
        let shared = session(&d, "shared", true);
        d.rename_shared(&shared, "phone").unwrap();
        assert_eq!(d.name_of(&shared).as_deref(), Some("phone"));
    }

    #[test]
    fn forgetting_a_session_drops_its_name_and_replies() {
        let d = daemon();
        let s = session(&d, "s", true);
        d.rename(&s, "named").unwrap();
        d.ingest(
            &SessionUpdate::for_native(NativeSessionRef::new(AgentKind::Claude, "s")),
            EventSource::Hook,
            vec![EventKind::AssistantMessage {
                message: "m1".into(),
                text: "hello".into(),
                mode: styr_core::event::TextMode::Final,
            }],
        )
        .unwrap();
        assert!(d.lock().said.contains_key(&s));
        assert!(d.forget_session(&s).unwrap());
        assert!(!d.lock().said.contains_key(&s));
        assert_eq!(d.lock().store.meta(&format!("name.{s}")).unwrap(), None);
    }

    #[tokio::test]
    async fn ending_several_sessions_tries_them_all() {
        let d = daemon();
        let done = session(&d, "done", true);
        d.ingest(
            &SessionUpdate::for_native(NativeSessionRef::new(AgentKind::Claude, "done")),
            EventSource::Hook,
            vec![EventKind::SessionEnded { reason: None }],
        )
        .unwrap();
        let r = d
            .handle(Request::EndSessions {
                ids: vec![SessionId::from("nope"), done.clone()],
            })
            .await;
        let Response::Error { message } = r else {
            panic!("{r:?}")
        };
        assert!(message.contains("nope"), "{message}");
        assert!(!message.contains(done.as_str()), "{message}");
        assert!(
            !d.summary(&done).unwrap().unwrap().shared,
            "the second one still ended"
        );
    }

    #[tokio::test]
    async fn people_team_mode_and_pairing_link() {
        let d = daemon();

        // Personal mode by default: everything allowed even for unknown device.
        assert_eq!(d.mode(), policy::Mode::Personal);
        assert!(d.authorize("unknown", &policy::Action::Manage).is_ok());

        // Cannot turn team mode on without an owner.
        let err = d
            .handle_as_test_owner(Request::SetTeamMode {
                mode: "team".into(),
            })
            .await;
        assert!(matches!(err, Response::Error { .. }), "{err:?}");

        // Add an owner and a member.
        let Response::PersonAdded { person: owner } = d
            .handle_as_test_owner(Request::AddPerson {
                name: "Alice".into(),
                role: "owner".into(),
            })
            .await
        else {
            panic!("expected PersonAdded")
        };
        let Response::PersonAdded { person: member } = d
            .handle_as_test_owner(Request::AddPerson {
                name: "Bob".into(),
                role: "member".into(),
            })
            .await
        else {
            panic!("expected PersonAdded")
        };

        // Turn team mode on now that an owner exists.
        let Response::TeamMode { mode } = d
            .handle_as_test_owner(Request::SetTeamMode {
                mode: "team".into(),
            })
            .await
        else {
            panic!("expected TeamMode")
        };
        assert_eq!(mode, "team");
        assert_eq!(d.mode(), policy::Mode::Team);

        // Unlinked device is denied in team mode.
        assert!(d.authorize("unlinked", &policy::Action::Read).is_err());

        // Pair with --person links the new device on redemption.
        let Response::Pairing { code, .. } = d
            .handle_as_test_owner(Request::CreatePairingFor {
                person: "Bob".into(),
            })
            .await
        else {
            panic!("expected Pairing")
        };
        let paired = d.pair(&code, "Bob iPhone").unwrap().unwrap();
        let linked = d.person_for_device(&paired.device_id).unwrap();
        assert_eq!(linked.id, member.id);
        assert_eq!(linked.role, policy::Role::Member);

        // Member can read and approve own session, not manage or approve another's.
        assert!(
            d.authorize(&paired.device_id, &policy::Action::Read)
                .is_ok()
        );
        assert!(
            d.authorize(
                &paired.device_id,
                &policy::Action::Approve {
                    session_owner: Some(&member.id)
                }
            )
            .is_ok()
        );
        assert!(
            d.authorize(
                &paired.device_id,
                &policy::Action::Approve {
                    session_owner: Some(&owner.id)
                }
            )
            .is_err()
        );
        assert!(
            d.authorize(&paired.device_id, &policy::Action::Manage)
                .is_err()
        );

        // Promote Bob to owner and verify Manage is now allowed.
        let Response::Ok = d
            .handle_as_test_owner(Request::SetPersonRole {
                person: "Bob".into(),
                role: "owner".into(),
            })
            .await
        else {
            panic!("expected Ok")
        };
        assert!(
            d.authorize(&paired.device_id, &policy::Action::Manage)
                .is_ok()
        );

        // Link device to Alice using device id prefix.
        let prefix: String = paired.device_id.chars().take(8).collect();
        let Response::Ok = d
            .handle_as_test_owner(Request::LinkDevice {
                device: prefix,
                person: "Alice".into(),
            })
            .await
        else {
            panic!("expected Ok")
        };
        assert_eq!(d.person_for_device(&paired.device_id).unwrap().id, owner.id);
    }
}

/// What agents are told while this Mac's quiet hours are on.
fn quiet_hint(until: &str) -> String {
    format!(
        "Quiet hours on this Mac until {until}: edit, read and commit only. Builds, tests, `styr turn` and `styr check` are held until then (they exit at once and say so); don't start them."
    )
}

/// Whether `asker` was started, directly or through other helpers, by `session`
/// (following `parent`, the session that started each one on purpose). Such a
/// helper reporting back is answering, not taking charge: its prompt must not put
/// `session` under it, or the list shows a loop and the family falls apart.
pub(crate) fn started_under(
    asker: &SessionId,
    session: &SessionId,
    parent: impl Fn(&SessionId) -> Option<SessionId>,
) -> bool {
    let mut seen = HashSet::new();
    let mut current = asker.clone();
    while seen.insert(current.clone()) {
        let Some(next) = parent(&current) else {
            return false;
        };
        if next == *session {
            return true;
        }
        current = next;
    }
    false
}
