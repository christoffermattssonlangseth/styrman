//! `styr`: the Styrman CLI. Agent launcher (`styr claude …`), hook helper
//! (`styr hook <agent> <event>`) and inspection commands.

pub(crate) mod hook;
pub(crate) mod launch;
mod pty;

// Keep the hook protocol and agent wrapper outside the CLI stdout policy.
// Unit tests use the standard macros so libtest can capture their output.
#[cfg(not(test))]
macro_rules! print {
    ($($arg:tt)*) => {
        $crate::write_stdout(format_args!($($arg)*))
            .expect("failed printing to stdout")
    };
}

#[cfg(not(test))]
macro_rules! println {
    () => {
        $crate::stdout_line(format_args!("")).expect("failed printing to stdout")
    };
    ($($arg:tt)*) => {
        $crate::stdout_line(format_args!($($arg)*)).expect("failed printing to stdout")
    };
}

mod audit;
mod checks;
mod cmux_access;
mod codex_hooks;
mod deck;
mod human_task;
mod fixes;
mod menu_probe;
mod net;
mod jobs;
mod lead;
mod mail;
mod forms;
mod night;
mod restart;
mod rehearse;
mod repos;
mod results;
mod service;
mod setup;
mod slack;
mod unread_menus;
mod usage_cli;
mod voice;
mod turn;
mod machine;
mod workload;
mod builds;
mod crashes;
mod recover;

use anyhow::{Context, Result, bail, ensure};
use clap::{Parser, Subcommand};
use std::ffi::OsString;
use styr_core::SessionStatus;
use styr_core::event::now_ms;
use styr_core::ids::{AgentKind, NativeSessionRef, SessionId};
use styr_core::ipc::{Client, Request, Response, SessionSummary};
use styr_core::paths::Paths;

#[derive(Parser)]
#[command(
    name = "styr",
    version,
    about = "Styrman: steer your coding agents from anywhere"
)]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(clap::Subcommand)]
enum BranchCommand {
    Show { session: String },
    Recheck { session: String },
    Apply { session: String },
    Discard { session: String },
}

#[derive(clap::Subcommand)]
enum UsageCmd {
    /// Transcript token counts and estimated equivalent cost per session.
    Sessions {
        #[arg(long, conflicts_with = "week")]
        today: bool,
        #[arg(long)]
        week: bool,
        #[arg(long)]
        json: bool,
    },
    /// Approximate usage deltas from completed sessions, grouped by agent and size.
    History {
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand)]
enum Cmd {
    /// Start fresh in the same folder with an explicit handoff note.
    Fresh {
        #[arg(required_unless_present = "auto_default")]
        session: Option<String>,
        /// Owner only: hand off automatically in sessions with no setting of their own.
        #[arg(long, value_name = "on|off", value_parser = ["on", "off"], conflicts_with_all = ["session", "confirm", "auto", "state"])]
        auto_default: Option<String>,
        /// Opt this session into automatic handoff after a long turn.
        #[arg(long, conflicts_with = "confirm", requires = "mode")]
        auto: bool,
        #[arg(value_parser = ["on", "off"], requires = "auto")]
        mode: Option<String>,
        /// Folder containing HANDOFF.md and log.md (relative to the session folder).
        #[arg(long, requires = "auto")]
        state: Option<std::path::PathBuf>,
        /// Confirm ending the original session after its replacement is ready.
        #[arg(long)]
        confirm: Option<String>,
    },
    /// Export the work in a session as a portable checkpoint.
    Checkpoint {
        session: String,
        #[arg(long)]
        out: Option<std::path::PathBuf>,
    },
    /// Continue a portable checkpoint in a fresh worktree on this machine.
    Resume {
        file: std::path::PathBuf,
        #[arg(long)]
        path: Option<std::path::PathBuf>,
        #[arg(long, value_parser = ["claude", "codex", "agy"])]
        agent: Option<String>,
    },

    /// One-step install: background service, agent hooks, routing, then the pairing QR.
    Setup {
        /// Answer yes to every question.
        #[arg(short, long)]
        yes: bool,
    },
    /// Check every part of the setup; `--fix` repairs what it can (asking before it
    /// changes an agent's config or your shell config); `--live` runs an end-to-end
    /// check with Claude Code (and agy and Codex when installed); `--agent codex`
    /// checks only that agent.
    Doctor {
        #[arg(long)]
        live: bool,
        /// Repair what can be repaired, one line per fix.
        #[arg(long)]
        fix: bool,
        /// With --fix: answer yes to every question.
        #[arg(short, long, requires = "fix")]
        yes: bool,
        /// With --live: check only this agent (claude, codex, agy).
        #[arg(long, requires = "live")]
        agent: Option<styr_core::ids::AgentKind>,
        /// Started by styrd after the agent's version changed.
        #[arg(long, hide = true)]
        auto: bool,
    },
    /// Morning brief: what the agents did since you last looked (default: since the
    /// phone last opened it, or 16 hours), what waits for you, what broke.
    Brief {
        /// Cover the last N hours instead.
        #[arg(long)]
        hours: Option<u32>,
        #[arg(long)]
        json: bool,
    },
    /// Search and read connected mailboxes.
    Mail {
        #[command(subcommand)]
        action: mail::MailCmd,
    },
    /// Each agent's budget: % used and reset time per window (5-hour, weekly), from
    /// Karv's export, Codex's logs and the limit messages agents show; source and age of each.
    Usage {
        #[arg(long)]
        json: bool,
        #[command(subcommand)]
        action: Option<UsageCmd>,
    },
    /// Agent versions, whether Styrman has checked them, and menus it couldn't read.
    Agents {
        #[arg(long)]
        json: bool,
    },
    /// Settings: `styr config agent-watch on|all|off` (check new agent versions on
    /// their own; `all` also pushes passing checks); `styr config auto-helpers on|off`
    /// (share agents started directly by shared sessions); `styr config brief-time 08:00|off`
    /// (a daily morning-brief push); `styr config my-name <name>|off` (your app
    /// answers count as yours on decks that list you as a reviewer); `styr config
    /// share-url https://…|off` (the public address deck links use); `styr config
    /// screen-glance <device-id|list> on|off` (which paired devices may see this
    /// Mac's screen; none until you allow one); `styr config
    /// sizes [--stats]` (the model each
    /// task size gets, per agent, and how sized runs went); `styr config size
    /// <agent> <small|medium|large> <model|default> [effort]` (change one; `styr
    /// config size <agent|all> reset` puts the defaults back); `styr config routing
    /// [show|set KIND AGENT MODEL EFFORT|reset]` edits work-kind rules;
    /// `styr config sizes bias [light|balanced|strong]` controls automatic sizing;
    /// `styr config review large-lines 800` changes the large-diff review threshold;
    /// `styr config tasks agents-to-people on|off` (allow agents to route tasks to
    /// people or teams); `styr config quiet-hours 22:00-08:00|off` (hold this Mac's heavy work overnight); `styr config long-session` (context windows, turn-cost
    /// thresholds and cache lifetimes); `styr config goal-budget` (defaults for new Lead goals).
    Config {
        key: String,
        value: Option<String>,
        /// More values (`styr config size claude small haiku low`).
        rest: Vec<String>,
        /// With `sizes`: how sized runs went, per repo and size.
        #[arg(long)]
        stats: bool,
    },
    /// Check that styrd is running.
    Ping,
    /// How the phone reaches this machine (Tailscale, local network); `restart` restarts Tailscale.
    Net {
        #[command(subcommand)]
        action: Option<NetAction>,
    },
    /// Shared notes every agent in this repo is given at its start: list them,
    /// `add` one, `rm <n>` one, or (agents) `propose` one for you to approve.
    Notes {
        #[command(subcommand)]
        action: Option<NotesCmd>,
    },
    /// Print what agents here are given (notes and ideas), or set a folder's notes
    /// as one text (`set`; rules became notes, see `styr notes`).
    Rules {
        #[command(subcommand)]
        action: Option<RulesCmd>,
    },
    /// List, add, rename or remove this machine's pinned projects.
    Projects {
        #[command(subcommand)]
        action: Option<ProjectsCmd>,
    },
    /// Your always-allow rules (approvals that learn): list them, `rm <n>` one,
    /// extend one to linked worktrees, or turn them `off` / `on` everywhere.
    /// The app offers new ones after you
    /// allowed the same kind of request in a repo many times.
    Allow {
        #[command(subcommand)]
        action: Option<AllowCmd>,
    },
    /// Your saved answers ("Always for this repo" on a question): `list` them or
    /// `forget <n>` one. A new session asking the same question in that repo, with
    /// the same options, is answered with your choice.
    Answers {
        #[command(subcommand)]
        action: Option<AnswersCmd>,
    },
    /// This session's work items (the app's Work strip): list them, add one, or
    /// set one's stage, note, title or commit.
    Work {
        #[command(subcommand)]
        action: Option<WorkCmd>,
        /// Another session's items (the owner's own terminal only).
        #[arg(long, global = true)]
        session: Option<String>,
    },
    /// List this folder's ideas, add one, or mark one done.
    Ideas {
        #[command(subcommand)]
        action: Option<IdeasCmd>,
    },
    /// Saved run forms published in a repository.
    Forms {
        #[command(subcommand)]
        action: Option<forms::FormsCmd>,
    },
    /// Recurring jobs: standing orders for an agent (.styrman/jobs.toml), each run a change to approve or discard.
    Jobs {
        #[command(subcommand)]
        action: Option<jobs::JobsCmd>,
    },
    /// How strained this Mac is (load, swap, disk) and what causes it.
    Machine,
    /// Run one heavy command (a build or test run) when the Mac's workload queue
    /// has room: `styr turn -- cargo test`. It waits for its place, runs, frees it.
    Turn {
        /// What to show in `styr workload` (default: the command).
        #[arg(long)]
        label: Option<String>,
        /// The command and its arguments, after `--`.
        #[arg(last = true, required = true)]
        command: Vec<String>,
    },
    /// Show or manage this Mac's checks, job runs and night runs.
    Workload {
        #[command(subcommand)]
        action: Option<workload::WorkloadCmd>,
    },
    /// What the last crash (of Styrman or the Mac) interrupted: sessions with their
    /// repo, branch and uncommitted files, and the build queue. Only reports.
    Recover {
        /// The report as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Overnight experiments: plan, check, start, and read the morning's verdict.
    Night {
        #[command(subcommand)]
        action: night::NightCmd,
    },
    /// Files agents showed, kept with what made them: list this repo's, show one, approve a version.
    Results {
        #[command(subcommand)]
        action: Option<results::ResultsCmd>,
        /// Every folder's results, not only this repo's.
        #[arg(long)]
        all: bool,
        /// Only results from this session.
        #[arg(long)]
        session: Option<String>,
    },
    /// Label images on the phone: open a card deck from a folder with items.json
    /// (answers go to answers.jsonl there), or follow one.
    #[command(args_conflicts_with_subcommands = true)]
    Deck {
        #[command(subcommand)]
        action: Option<deck::DeckCmd>,
        /// The folder with items.json (and optionally deck.json).
        folder: Option<std::path::PathBuf>,
        /// What each swipe means, e.g. right=real,left=false,up=skip.
        #[arg(long)]
        labels: Option<String>,
        /// Print {"id": …} instead of the bare id.
        #[arg(long)]
        json: bool,
    },
    /// Post a human task, wait for answers, or manage the agent pipeline.
    #[command(args_conflicts_with_subcommands = true)]
    Task {
        #[command(subcommand)]
        action: Option<TaskCmd>,
        folder: Option<std::path::PathBuf>,
        #[arg(long = "type", value_parser = ["pick","compare","form","approve","swipe"])]
        kind: Option<String>,
        #[arg(long, conflicts_with = "team")]
        to: Option<String>,
        #[arg(long)]
        team: Option<String>,
        #[arg(long)]
        due: Option<String>,
        #[arg(long)]
        notify: Option<String>,
        #[arg(long)]
        labels: Option<String>,
        /// Post this as the revised version of a task that was returned to you.
        #[arg(long, value_name = "ID")]
        replaces: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Pause the pipeline (no new tasks handed out) or resume it.
    Pipeline {
        #[arg(value_parser = ["pause", "resume"])]
        state: String,
    },
    /// Allow this shared session to take pipeline tasks.
    Worker {
        #[arg(value_parser = ["on", "off"])]
        state: String,
        #[arg(long)]
        session: Option<String>,
    },
    /// Show the running daemon's latest resource and error sample.
    Health {
        #[arg(long)]
        json: bool,
    },
    /// List sessions known to styrd.
    Status {
        /// Group sessions by Git checkout and flag simultaneous work.
        #[arg(long, conflicts_with_all = ["queued", "cancel_start"])]
        checkout: bool,
        /// Show queued starts and recent routing decisions.
        #[arg(long)]
        queued: bool,
        /// Cancel a queued start by ID.
        #[arg(long)]
        cancel_start: Option<String>,
        /// Include sessions that are not shared with the phone.
        #[arg(short, long)]
        all: bool,
        #[arg(long)]
        json: bool,
    },
    /// Summarize shared sessions by repository on this Mac.
    Repos {
        /// Include sessions that ended within this duration (e.g. 30m, 24h, 7d).
        #[arg(long, default_value = "24h")]
        since: String,
        #[arg(long)]
        json: bool,
    },
    /// Start a shared Lead session that watches and reports across repositories.
    #[command(args_conflicts_with_subcommands = true)]
    Lead {
        #[command(subcommand)]
        action: Option<lead::LeadCmd>,
        /// The starting folder. Defaults to your home directory.
        #[arg(short = 'C', long)]
        dir: Option<std::path::PathBuf>,
        #[arg(long, default_value = "claude", value_parser = ["claude", "codex", "agy"])]
        agent: String,
        /// Display name for the new Lead.
        #[arg(long)]
        name: Option<String>,
        /// Start a new Lead even when one is already live.
        #[arg(long)]
        new: bool,
        /// Replace the live Lead: it writes a handoff note and is stopped; the new
        /// Lead is told where the note is. Without it a terminal asks first.
        #[arg(long, conflicts_with = "new")]
        replace: bool,
    },
    /// Adopt the latest owner goal in this Lead session (`adopt`), or ask the owner once
    /// for its Claude helpers' routine steps (`permit --check "cargo test"`), or file its
    /// report when it ends: `styr goal report "<outcome>" --bullet … --decision … --choice …`.
    #[command(name = "goal")]
    Goal {
        #[arg(value_parser = ["adopt", "permit", "report"])]
        action: String,
        /// With `permit`: a command Claude helpers may run without asking, exactly as
        /// written (repeat for more).
        /// Edits and commits in their own worktree are always part of it.
        #[arg(long = "check", value_name = "COMMAND")]
        checks: Vec<String>,
        /// With `permit`: the goal is done, so its permit ends.
        #[arg(long, conflicts_with = "checks")]
        end: bool,
        /// report: the outcome in one line.
        #[arg(required_if_eq("action", "report"))]
        outcome: Option<String>,
        /// report: a supporting point (at most 3).
        #[arg(long = "bullet")]
        bullets: Vec<String>,
        /// report: the one question for the owner.
        #[arg(long)]
        decision: Option<String>,
        /// report: an answer to it, shown as a button (2 or 3).
        #[arg(long = "choice")]
        choices: Vec<String>,
        /// report: a picture from before the change.
        #[arg(long)]
        before: Option<std::path::PathBuf>,
        /// report: a picture from after it.
        #[arg(long)]
        after: Option<std::path::PathBuf>,
        #[arg(long, default_value = "medium")]
        size: styr_core::size::TaskSize,
        /// The owner's explicit goal limit in USD.
        #[arg(long, value_parser = dollar_cents)]
        limit: Option<i64>,
    },
    /// Show recent audit entries.
    Audit {
        /// Relative age (e.g. 24h or 7d) or an absolute Unix timestamp in milliseconds.
        #[arg(long, default_value = "24h")]
        since: String,
        #[arg(long, default_value_t = 100)]
        limit: usize,
        #[arg(long)]
        person: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Print a session's event history.
    Events {
        /// Session id (or a unique prefix/suffix, e.g. the ID column of `styr status`).
        session: String,
        #[arg(long, default_value_t = 0)]
        since: u64,
        #[arg(long, default_value_t = 200)]
        limit: u32,
    },
    /// Share (or stop sharing) a session with the phone by its agent-native id.
    Share {
        agent: AgentKind,
        native_id: String,
        #[arg(long)]
        off: bool,
    },
    /// Name a session (on every phone, and its cmux tab); no name: its own title again
    Rename {
        /// Session id (the ID column of `styr status`).
        id: String,
        /// The name; leave out to clear it.
        name: Vec<String>,
    },
    /// Turn notifications for every reply on or off, or show their status.
    NotifyReplies {
        #[arg(value_enum)]
        action: NotifyRepliesAction,
        #[arg(long)]
        session: Option<String>,
    },
    /// End sessions: quit their agents, as the phone's End does (history is kept)
    End {
        /// Session ids (the ID column of `styr status`).
        #[arg(required = true)]
        ids: Vec<String>,
    },
    /// Delete sessions and their history (from this machine and every phone).
    Forget {
        /// Session ids (the ID column of `styr status --all`).
        ids: Vec<String>,
        /// Forget every session that has ended.
        #[arg(long)]
        ended: bool,
    },
    /// Send a prompt to a shared session (delivered when the agent next stops).
    Send {
        /// Session id (or the ID column of `styr status`).
        session: String,
        /// The prompt.
        text: Vec<String>,
    },
    /// Start an agent in a folder in a new cmux tab (in this workspace when run inside cmux), shared with the phone
    /// (what the phone's New session does).
    ///
    /// Run from an agent, the new session becomes that agent's helper. To hand your own work to a successor,
    /// use `styr fresh` instead: it moves your helpers under the new session.
    New {
        /// Area name or repo-relative path for carried context.
        #[arg(long, conflicts_with = "worktree")]
        area: Option<String>,
        /// Prepare or reuse a context pack before starting.
        #[arg(long, conflicts_with = "worktree")]
        pack: bool,
        /// Allow a large task to wait for a nearby quota reset.
        #[arg(long)]
        wait_ok: bool,
        /// Start Claude even if it is signed in with an API key (pay per token).
        /// Only from your own terminal: ignored from an agent.
        #[arg(long)]
        allow_api_billing: bool,
        #[arg(long)]
        worktree: bool,
        /// Use the agent's read-only review mode.
        #[arg(long, conflicts_with_all = ["worktree", "ladder"])]
        read_only: bool,
        /// Start an isolated task with at most one stronger retry.
        #[arg(long, conflicts_with_all = ["area", "pack"])]
        ladder: bool,
        /// Minutes without progress before retrying (with --ladder).
        #[arg(long, requires = "ladder", value_parser = clap::value_parser!(u32).range(1..))]
        stuck_minutes: Option<u32>,
        /// Local base branch (defaults to the current branch).
        #[arg(long)]
        base: Option<String>,
        /// claude, codex, agy, or auto (an explicit routing override, otherwise the installed, verified agent with most room).
        agent: String,
        /// The folder (inside your home directory). Default: the current one.
        #[arg(long, short = 'C')]
        dir: Option<std::path::PathBuf>,
        /// An optional first message, typed in once the agent is ready.
        prompt: Vec<String>,
        #[command(flatten)]
        sized: SizeArgs,
    },
    /// Prepare or reuse a strong-model context pack.
    Pack {
        repo: std::path::PathBuf,
        #[arg(long)]
        area: Option<String>,
    },
    /// Run a read-only tiered code review of a branch or session.
    Review { target: String },
    /// Review the branch of an isolated session.
    Branch {
        #[command(subcommand)]
        action: BranchCommand,
    },
    /// Continue a session's work with another agent in the same folder: a new
    /// session gets the goal, what was done and what's left; the original stays.
    Handoff {
        session: String,
        /// claude, codex, agy, or auto (the installed, verified one with most room).
        #[arg(long, default_value = "auto")]
        to: String,
    },
    /// List the other shared sessions an agent can talk to.
    Peers {
        #[arg(long)]
        json: bool,
    },
    /// Send a message to another shared agent session and print its reply.
    /// Meant for agents, when the user asks them to consult another agent.
    Ask {
        /// The session: an id from `styr peers` (or a unique part of it), or an agent
        /// name (claude, codex, agy) when only one such session is shared.
        to: String,
        /// The message.
        text: Vec<String>,
        /// Don't wait for the reply.
        #[arg(long)]
        no_wait: bool,
        /// How long to wait for the reply, in seconds.
        #[arg(long, default_value_t = 600)]
        timeout: u64,
        /// Used when the agent has to be started for this.
        #[command(flatten)]
        sized: SizeArgs,
    },
    /// Answer a question your helper asked (for a Lead, when Styrman sends you one),
    /// or pass it on to the owner with --owner.
    Answer {
        /// The helper's session id, as the question named it.
        session: String,
        /// The question's id, as the question named it.
        #[arg(long)]
        offer: String,
        /// The answer: an option's number or label, or your own words.
        text: Vec<String>,
        /// Don't answer: the owner is asked now.
        #[arg(long, conflicts_with = "text")]
        owner: bool,
    },
    /// Show files on the phone, in this agent session: figures, screenshots, PDFs.
    /// Meant for agents, for something the user would want to see.
    /// With --session and no files, show that session's summary.
    Show {
        /// Image files (png, jpg, gif, webp, heic, tiff, svg) or PDFs.
        #[arg(required_unless_present = "session")]
        files: Vec<std::path::PathBuf>,
        /// A line about what it shows.
        #[arg(long, short = 'm')]
        caption: Option<String>,
        /// The session (an id from `styr status`), when not run inside one.
        #[arg(long)]
        session: Option<String>,
        /// The command that made the file, kept with it in `styr results`.
        #[arg(long)]
        command: Option<String>,
        /// A file it was made from (repeat for several), kept with its hash.
        #[arg(long = "input", short = 'i')]
        inputs: Vec<std::path::PathBuf>,
    },
    /// Run configured repository checks, showing failures and full log paths only.
    Check,
    /// The project's checks Styrman runs after an agent's turn changes this
    /// repository: what would run here (no argument), `run` them now, turn them
    /// `on`/`off` here, or `send-back on|off` (failures go back to the agent).
    Checks {
        #[command(subcommand)]
        action: Option<checks::ChecksCmd>,
        /// The folder (default: this one).
        #[arg(long, global = true)]
        dir: Option<std::path::PathBuf>,
    },
    /// Rehearse a batch before merging it: merge the named branches or commits,
    /// in order, onto a temporary checkout of the base, and run the base's checks
    /// there once (confined, through the workload queue). Changes no branch; exit
    /// status 1 on a conflict or a failing check.
    Rehearse {
        /// Branches or commits to combine, in merge order.
        #[arg(required_unless_present = "status")]
        items: Vec<String>,
        /// The branch to combine them on (default: the checkout's branch).
        #[arg(long)]
        base: Option<String>,
        /// The repository's folder (default: this one).
        #[arg(long)]
        dir: Option<std::path::PathBuf>,
        /// Show an earlier rehearsal and whether its verdict still holds.
        #[arg(long, value_name = "RUN", conflicts_with_all = ["items", "base", "dir"])]
        status: Option<String>,
    },
    /// The app's crashes, one card per place (as in the app's Inbox), and the
    /// install scripts' notes for them (symbols, installs, rollbacks).
    Crashes {
        #[command(subcommand)]
        action: Option<crashes::CrashesCmd>,
    },
    /// A health score for every build of the app (drops per foreground hour,
    /// crashes, failed launches; 14 days), each next to the build before it.
    Builds {
        #[command(subcommand)]
        action: Option<builds::BuildsCmd>,
        /// Print JSON.
        #[arg(long, global = true)]
        json: bool,
    },
    /// Crash, hang and memory reports the phone app sent (newest first).
    Diagnostics {
        /// Print the newest report in full (JSON).
        #[arg(long)]
        full: bool,
    },
    /// Read replies aloud on the phone with natural voices made on this Mac (Kokoro).
    Voice {
        #[command(subcommand)]
        action: Option<VoiceCmd>,
    },
    /// Give Styrman the password of cmux's socket (if you set password mode yourself),
    /// so sessions started from the phone can open cmux tabs.
    CmuxPassword { password: String },
    /// Pair a phone: shows a QR code with a one-time code (valid 5 minutes).
    Pair {
        /// Use this phone-API URL instead of the detected Tailscale one,
        /// e.g. ws://my-mac.tailnet.ts.net:4719/v1/ws
        #[arg(long)]
        url: Option<String>,
        /// Print the pairing details as JSON instead of a QR code.
        #[arg(long)]
        json: bool,
        /// Link the newly paired device to this person (name or id) when redeemed.
        #[arg(long)]
        person: Option<String>,
        /// Pair another app instead of a phone (docs/apps.md): prints a one-time
        /// code (2 minutes) the app trades at POST /v1/app/pair. Only `lunta` for now.
        #[arg(long, requires = "dir", conflicts_with = "person")]
        app: Option<String>,
        /// With --app: the one folder (a git checkout inside your home) it may use.
        #[arg(long, requires = "app")]
        dir: Option<String>,
        /// With --app: the app's PKCE challenge, base64url(SHA-256(verifier)); the
        /// app must then send the verifier with the code.
        #[arg(long, requires = "app")]
        challenge: Option<String>,
    },
    /// Run styrd as a launchd agent (starts at login, restarted if it exits).
    Service {
        #[command(subcommand)]
        action: ServiceCmd,
    },
    /// Push notifications (APNs): setup, status, test.
    Push {
        #[command(subcommand)]
        action: PushCmd,
    },
    /// Send notifications and receive replies in a Slack channel.
    Slack {
        #[command(subcommand)]
        action: slack::SlackCmd,
    },
    /// List paired phones, or revoke one.
    Devices {
        #[command(subcommand)]
        action: Option<DeviceCmd>,
    },
    /// Manage people and roles for team mode.
    People {
        /// List people as JSON.
        #[arg(long)]
        json: bool,
        #[command(subcommand)]
        action: Option<PeopleCmd>,
    },
    /// List or manage team workspaces.
    Workspace {
        /// List workspaces as JSON.
        #[arg(long)]
        json: bool,
        #[command(subcommand)]
        action: Option<WorkspaceCmd>,
    },
    /// Show or switch team mode (`styr team`, `styr team on`, `styr team off`).
    Team {
        #[command(subcommand)]
        action: Option<TeamCmd>,
    },
    /// Hook helper called by agent hooks: `styr hook <agent> <event>` (stdin: payload).
    /// Exits 0 and prints nothing unless the daemon has an answer (exit 2 only to wake Claude).
    Hook {
        #[arg(num_args = 0.., trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Launch an agent through Styrman: `styr claude …`, `styr agy …`, `styr codex …`.
    #[command(external_subcommand)]
    Launch(Vec<OsString>),
}

#[derive(Subcommand)]
enum NetAction {
    /// Restart Tailscale (`tailscale down`, then `up`) and wait for the phone API to come back.
    Restart,
}

#[derive(Subcommand)]
enum RulesCmd {
    /// Set the global rule, or a rule for a folder. Pass empty text to clear it.
    Set {
        #[arg(long)]
        folder: Option<std::path::PathBuf>,
        text: String,
    },
    /// Manage per-workspace approval-level rules (auto-allow, member, approver, deny).
    Workspace {
        /// Workspace name, ID, or path.
        workspace: String,
        #[command(subcommand)]
        action: WorkspaceRuleAction,
    },
}

#[derive(Subcommand)]
enum WorkspaceRuleAction {
    /// List approval rules for this workspace.
    List {
        /// Print the rules as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Auto-allow a command prefix or tool kind (e.g. "cargo test" or "edit").
    Allow {
        target: String,
        /// Permit auto-allow even when the command contains shell chaining operators.
        #[arg(long)]
        allow_chaining: bool,
    },
    /// Allow any workspace member to approve a command prefix or tool kind.
    Member { target: String },
    /// Require a workspace approver or owner for a command prefix or tool kind.
    Approver { target: String },
    /// Automatically deny a command prefix or tool kind.
    Deny { target: String },
    /// Remove a workspace approval rule by ID.
    Remove { id: String },
}

#[derive(Subcommand)]
enum ProjectsCmd {
    /// Pin a repo or folder (defaults to the current folder).
    Add {
        path: Option<std::path::PathBuf>,
        #[arg(long, value_name = "NAME")]
        name: Option<String>,
    },
    /// Rename a project by its number or name.
    Rename { project: String, new: String },
    /// Remove a pin by its number or name.
    Rm { project: String },
}

fn listed_projects() -> Result<Vec<styr_core::project::Project>> {
    match call(Request::Projects)? {
        Response::Projects { projects } => Ok(projects),
        other => bail!("unexpected response from styrd: {other:?}"),
    }
}

fn project_id(project: &str) -> Result<String> {
    let projects = listed_projects()?;
    if let Ok(number) = project.parse::<usize>()
        && let Some(pin) = number.checked_sub(1).and_then(|index| projects.get(index))
    {
        return Ok(pin.id.clone());
    }
    let mut matching = projects.into_iter().filter(|pin| pin.name == project);
    let pin = matching.next().with_context(|| format!("No project named {project:?}"))?;
    anyhow::ensure!(matching.next().is_none(), "More than one project named {project:?}. Use its number from `styr projects`.");
    Ok(pin.id)
}

#[derive(Subcommand)]
enum AllowCmd {
    /// Remove a rule by its number in `styr allow`.
    Rm { number: usize },
    /// Include or exclude linked worktrees for a rule by its number in `styr allow`.
    Worktrees {
        #[arg(value_enum)]
        scope: WorktreeScope,
        number: usize,
    },
    /// Stop answering requests by your rules (and offering new ones).
    Off,
    /// Answer requests by your rules again.
    On,
}

#[derive(Subcommand)]
enum AnswersCmd {
    /// List your saved answers (the default).
    List,
    /// Forget a saved answer by its number in `styr answers list`.
    Forget { number: usize },
}

#[derive(Clone, Copy, clap::ValueEnum)]
enum WorktreeScope {
    On,
    Off,
}

#[derive(Subcommand)]
enum NotesCmd {
    /// Ask a running session for a handoff note.
    Handoff { session: String },
    /// List recent notes for this repo and area.
    Handoffs {
        #[arg(short = 'C', long)]
        dir: Option<std::path::PathBuf>,
        #[arg(long)]
        area: Option<String>,
    },
    /// Add a note for this repo (everywhere with --global).
    Add {
        #[arg(required = true)]
        text: Vec<String>,
        /// For every folder, not just this repo.
        #[arg(long)]
        global: bool,
        /// Put it first.
        #[arg(long)]
        pin: bool,
        #[arg(short = 'C', long)]
        dir: Option<std::path::PathBuf>,
    },
    /// Remove a note, or dismiss a proposal, by its number in `styr notes`.
    Rm {
        number: usize,
        #[arg(short = 'C', long)]
        dir: Option<std::path::PathBuf>,
    },
    /// Suggest a note for this repo, for future agents here. Meant for agents: the
    /// user adds it (or not) from the phone, and until then no agent is given it.
    Propose {
        #[arg(required = true)]
        text: Vec<String>,
        /// The session (an id from `styr status`), when not run inside one.
        #[arg(long)]
        session: Option<String>,
    },
}

#[derive(Subcommand)]
enum WorkCmd {
    /// List the items, numbered (the number works as a name for `set`).
    List,
    /// Add an item, e.g. `styr work add "Mail caller check"`.
    Add {
        title: String,
        #[arg(long, value_parser = parse_work_stage)]
        stage: Option<styr_core::work::WorkStage>,
        #[arg(long)]
        note: Option<String>,
    },
    /// Change an item, named by id, number or title. Stages: writing, review,
    /// fixing, checks, ready, installed, needs_you, dropped.
    Set {
        item: String,
        #[arg(long, value_parser = parse_work_stage)]
        stage: Option<styr_core::work::WorkStage>,
        /// One line; "" clears it.
        #[arg(long)]
        note: Option<String>,
        /// Replace the outline with up to four steps ("a; b; c"). "" clears it.
        #[arg(long)]
        outline: Option<String>,
        #[arg(long)]
        title: Option<String>,
        #[arg(long)]
        commit: Option<String>,
    },
    /// What has to hold before an item is ready: "checks(tests): Tests pass;
    /// Device tap test". `checks(<name>):` marks one that a passing run of that
    /// check (.styrman/checks.toml) proves; the owner confirms the others. ""
    /// clears the list.
    Need { item: String, conditions: String },
    /// Say what you saw for a condition (its text or number). Shown as your
    /// claim, never as verified.
    Report {
        item: String,
        condition: String,
        text: String,
    },
    /// Confirm a condition yourself (your own terminal or the app, not an agent).
    Confirm {
        item: String,
        condition: String,
        #[arg(long)]
        undo: bool,
    },
}

fn parse_work_stage(text: &str) -> Result<styr_core::work::WorkStage, String> {
    styr_core::work::WorkStage::parse(text).ok_or_else(|| {
        let all: Vec<_> = styr_core::work::WorkStage::ALL
            .iter()
            .map(|s| s.as_str())
            .collect();
        format!("unknown stage {text:?}; one of {}", all.join(", "))
    })
}

fn work(action: Option<WorkCmd>, session: Option<String>) -> Result<()> {
    use styr_core::work::WorkAction;
    let session = session.map(|s| resolve_session(&s)).transpose()?;
    let action = match action.unwrap_or(WorkCmd::List) {
        WorkCmd::List => WorkAction::List,
        WorkCmd::Add { title, stage, note } => WorkAction::Add { title, stage, note },
        WorkCmd::Set {
            item,
            stage,
            note,
            outline,
            title,
            commit,
        } => WorkAction::Set {
            item,
            stage,
            note,
            outline,
            title,
            commit,
        },
        WorkCmd::Need { item, conditions } => WorkAction::Need { item, conditions },
        WorkCmd::Report {
            item,
            condition,
            text,
        } => WorkAction::Report {
            item,
            condition,
            text,
        },
        WorkCmd::Confirm {
            item,
            condition,
            undo,
        } => WorkAction::Confirm {
            item,
            condition,
            undo,
        },
    };
    let requested_outline = match &action {
        WorkAction::Set { outline: Some(text), .. } => {
            Some(styr_core::work::parse_outline(text).map_err(anyhow::Error::msg)?)
        }
        _ => None,
    };
    let listing = matches!(action, WorkAction::List);
    let Response::WorkItems { items } = call(Request::Work {
        action,
        session,
        launch_id: launch_id(),
    })?
    else {
        bail!("unexpected response");
    };
    if let Some((expected, cut)) = requested_outline {
        if !items.first().is_some_and(|item| item.outline == expected) {
            bail!("the daemon did not save the requested outline. Check its version. Other edits may have been applied");
        }
        if cut {
            eprintln!("Outline shortened to fit four steps of up to 80 characters each.");
        }
    }
    if listing && items.is_empty() {
        println!("No work items. Add one with `styr work add \"<title>\"`.");
    }
    let mut last_session = None;
    let mut number = 0;
    for item in &items {
        if last_session != Some(&item.session) {
            number = 0;
            last_session = Some(&item.session);
        }
        number += 1;
        let writing = item.stage == styr_core::work::WorkStage::Writing;
        let finished = if item.derived.asking.is_some() {
            " (a helper needs you)"
        } else if item.derived.helpers_finished && writing {
            " (helper finished)"
        } else {
            ""
        };
        let prefix = if listing {
            format!("{number}. ")
        } else {
            String::new()
        };
        println!(
            "{prefix}{}  [{}{finished}]  {}",
            item.title, item.stage, item.id
        );
        if let Some(note) = &item.note {
            println!("   {note}");
        }
        if let Some(commit) = &item.commit {
            println!("   commit {commit}");
        }
        if let Some(line) = styr_core::work::verified_line(&item.derived.conditions) {
            println!("   {line}");
            for (n, c) in item.derived.conditions.iter().enumerate() {
                println!(
                    "   {}) {}  [{}]",
                    n + 1,
                    c.text,
                    format!("{:?}", c.state).to_lowercase()
                );
                if let Some(evidence) = &c.evidence {
                    println!("      {evidence}");
                }
                if let Some(claim) = &c.claim {
                    println!("      agent says: {claim}");
                }
            }
        }
        if let Some(time) = item.derived.time {
            println!("   {}", time.label(styr_core::event::now_ms()));
        }
    }
    Ok(())
}

#[derive(Subcommand)]
enum IdeasCmd {
    /// Add an idea for the current folder.
    Add {
        text: String,
        #[arg(short = 'C', long)]
        dir: Option<std::path::PathBuf>,
    },
    /// Remove an idea by its number in the current folder's list or its exact ID.
    Done {
        idea: String,
        #[arg(short = 'C', long)]
        dir: Option<std::path::PathBuf>,
    },
}

#[derive(Subcommand)]
enum TaskCmd {
    /// Wait for a human task (default timeout: 600 seconds).
    ///
    /// Exits 0 when it's answered, 3 when it was returned for revision (the
    /// reason is printed), and 1 when it was cancelled, expired or timed out.
    Wait {
        id: String,
        #[arg(long, default_value_t = 600)]
        timeout: u64,
        #[arg(long)]
        json: bool,
    },
    /// Cancel an open human task.
    Cancel { id: String },
    /// Return an agent's open task to it for revision, as the owner.
    Return {
        id: String,
        /// What to change, in a sentence (up to 500 characters).
        #[arg(long)]
        reason: String,
    },
    /// Manage HTTP posting tokens from the owner shell.
    Token {
        #[command(subcommand)]
        action: TaskTokenCmd,
    },
    /// Queue a task for a folder (the current folder by default).
    Add {
        #[arg(long)]
        folder: Option<std::path::PathBuf>,
        text: String,
    },
    /// List tasks.
    List,
    /// Mark an assigned task done, optionally giving a result.
    Done { id: String, summary: Option<String> },
    /// Mark an assigned task failed.
    Fail { id: String, why: String },
    /// Show the owner's people-task queue.
    Queue {
        #[arg(long)]
        json: bool,
        /// Include up to N recently closed tasks (0–100, default 20).
        #[arg(long, value_name = "N")]
        closed: Option<usize>,
    },
    /// Claim a people task as the owner.
    Claim { id: String },
    /// Return a claimed people task to its original route.
    Unclaim { id: String },
    /// Hand off a people task to a teammate.
    Handoff {
        id: String,
        #[arg(long)]
        to: String,
        #[arg(long)]
        note: Option<String>,
    },
}

#[derive(Subcommand)]
enum TaskTokenCmd {
    /// Create a posting token and print its credentials once.
    Create { name: String },
    /// List active posting token names.
    List,
    /// Revoke a posting token by name.
    Revoke { name: String },
}

fn absolute_folder(folder: Option<std::path::PathBuf>) -> Result<std::path::PathBuf> {
    Ok(match folder {
        Some(p) if p.is_absolute() => p,
        Some(p) => std::env::current_dir()?.join(p),
        None => std::env::current_dir()?,
    })
}

#[derive(Clone, Copy, clap::ValueEnum)]
enum NotifyRepliesAction {
    On,
    Off,
    Status,
}

fn launch_id() -> Option<String> {
    std::env::var("STYR_LAUNCH_ID")
        .ok()
        .filter(|s| !s.is_empty())
}

#[derive(Subcommand)]
enum VoiceCmd {
    /// Install Kokoro and its Python environment (uv needed; about 1 GB in all).
    Setup,
    /// Remove it again; the phone goes back to its own voices.
    Remove,
}

#[derive(Subcommand)]
enum ServiceCmd {
    /// Run styrd in the background: launchd on macOS, a systemd user unit on Linux.
    Install,
    Uninstall,
    Status,
    Start,
    Stop,
    /// Restart styrd, with the new binary if one was installed.
    Restart {
        /// Ask the running styrd to restart itself instead of using launchctl
        /// (macOS). Used by itself where launchctl can't reach the login services,
        /// as over SSH.
        #[arg(long)]
        via_daemon: bool,
    },
}

#[derive(Subcommand)]
enum PushCmd {
    /// Install an APNs key or a Firebase service account key for direct push.
    Setup {
        /// Path to AuthKey_XXXXXXXXXX.p8
        #[arg(required_unless_present = "fcm")]
        key: Option<std::path::PathBuf>,
        /// Path to a Firebase service account JSON key (Android).
        #[arg(long, conflicts_with_all = ["key", "key_id"])]
        fcm: Option<std::path::PathBuf>,
        /// Key ID (default: from the file name).
        #[arg(long)]
        key_id: Option<String>,
        /// Apple Developer team id.
        #[arg(long, default_value = "7R6QL53THM")]
        team: String,
        /// App bundle id.
        #[arg(long, default_value = "com.christoffermattssonlangseth.styrman")]
        topic: String,
    },
    /// Show whether push is on and which phones registered.
    Status,
    /// Send a test notification to every registered phone.
    Test,
    /// Include command titles and reply excerpts in notifications (`on`/`off`).
    Details { state: String },
    /// Get notifications through a push relay instead of your own Apple key
    /// (for people without an Apple developer account). Only the phone's push token
    /// and the short alert ("Claude · repo needs your approval") go to the relay.
    Relay { url: String },
}

#[derive(Subcommand)]
enum DeviceCmd {
    /// Revoke a device (its connection closes at once; it must pair again).
    Revoke {
        /// Device id, or a unique suffix of it (the ID column of `styr devices`).
        id: String,
    },
}

#[derive(Subcommand)]
enum PeopleCmd {
    /// Add a person (defaults to role `member`).
    Add {
        name: String,
        #[arg(long, default_value = "member")]
        role: String,
        #[arg(long)]
        email: Option<String>,
    },
    /// Change a person's role (`viewer`, `member`, `approver`, `owner`).
    Role { person: String, role: String },
    /// Remove a person and unlink their devices.
    Remove { person: String },
    /// Prebind an identity whose verified subject is already known.
    Identity {
        person: String,
        provider: String,
        subject: String,
    },
    /// Link a paired device (id prefix/suffix from `styr devices`) to a person.
    Link { device: String, person: String },
}

#[derive(Subcommand)]
enum WorkspaceCmd {
    /// Add a workspace folder.
    Add {
        path: std::path::PathBuf,
        #[arg(long)]
        name: Option<String>,
    },
    /// Remove a workspace.
    Remove { workspace: String },
    /// Add, change, or remove a workspace member.
    Person {
        workspace: String,
        person: String,
        #[arg(long, conflicts_with = "remove")]
        approver: bool,
        #[arg(long)]
        remove: bool,
    },
    /// Add a command prefix or tool name.
    Allow { workspace: String, prefix: String },
    /// Remove a command prefix or tool name.
    Disallow { workspace: String, prefix: String },
}

fn workspace(action: Option<WorkspaceCmd>, json: bool) -> Result<()> {
    let request = match action {
        None => {
            let Response::Workspaces { workspaces } = call(Request::ListWorkspaces)? else {
                bail!("unexpected response from styrd");
            };
            if json {
                println!("{}", serde_json::to_string_pretty(&workspaces)?);
                return Ok(());
            }
            if workspaces.is_empty() {
                println!("no workspaces yet");
            }
            for workspace in workspaces {
                println!(
                    "{}  {}  ({})",
                    workspace.name,
                    workspace.path.display(),
                    workspace.id
                );
                for person in workspace.people {
                    let membership = if person.approver {
                        "workspace approver"
                    } else {
                        "workspace member"
                    };
                    println!("  {} ({}, {membership})", person.name, person.role);
                }
                for prefix in workspace.allow {
                    println!("  allow {prefix}");
                }
            }
            return Ok(());
        }
        Some(WorkspaceCmd::Add { path, name }) => Request::AddWorkspace {
            path: std::path::absolute(path)?,
            name,
        },
        Some(WorkspaceCmd::Remove { workspace }) => Request::RemoveWorkspace { workspace },
        Some(WorkspaceCmd::Person {
            workspace,
            person,
            approver,
            remove,
        }) => Request::SetWorkspacePerson {
            workspace,
            person,
            approver,
            remove,
        },
        Some(WorkspaceCmd::Allow { workspace, prefix }) => Request::SetWorkspaceAllow {
            workspace,
            prefix,
            remove: false,
        },
        Some(WorkspaceCmd::Disallow { workspace, prefix }) => Request::SetWorkspaceAllow {
            workspace,
            prefix,
            remove: true,
        },
    };
    expect_ok(call(request)?)
}

/// Every team change answers `Ok`; anything else is reported the same way.
fn expect_ok(response: Response) -> Result<()> {
    match response {
        Response::Ok => Ok(()),
        other => bail!("unexpected response from styrd: {other:?}"),
    }
}

#[derive(Subcommand)]
enum TeamCmd {
    /// Turn team mode on (requires at least one owner).
    On,
    /// Turn team mode off (personal mode).
    Off,
    /// Show the daemon's identity provider configuration.
    Config,
    /// Whether approvers may open a terminal of their own from the app
    /// (`allow` or `deny`; without one, shows it). The owner always may.
    Terminals {
        #[arg(value_parser = ["allow", "deny"])]
        setting: Option<String>,
    },
    /// Configure an identity provider for team pairing.
    Signin {
        #[arg(value_parser = ["google", "microsoft"])]
        provider: String,
        #[arg(long, required_unless_present = "disable", conflicts_with = "disable")]
        client_id: Option<String>,
        #[arg(long)]
        disable: bool,
        #[arg(long, value_name = "BOOL")]
        allow_personal: Option<bool>,
        #[arg(long = "trusted-tenant")]
        trusted_tenants: Vec<String>,
    },
}

fn client() -> Client {
    Client::new(Paths::resolve().socket)
}

fn call(req: Request) -> Result<Response> {
    call_with_timeout(req, Some(std::time::Duration::from_secs(5)))
}

fn call_with_timeout(req: Request, timeout: Option<std::time::Duration>) -> Result<Response> {
    client().with_timeout(timeout).call(&req).map_err(|e| {
        if e.is_not_running() {
            anyhow::anyhow!("{e}\nstart it with `styrd` (or load the launchd agent, see README)")
        } else {
            e.into()
        }
    })
}

fn auto_pick_line(auto: bool, agent: Option<AgentKind>, why: Option<&str>) -> Option<String> {
    if !auto {
        return None;
    }
    Some(format!(
        "picked {}: {}",
        styr_core::size::short_agent(agent?),
        why?
    ))
}

fn main() -> Result<()> {
    // `styr hook` must never exit non-zero (exit 2 means "block" to Claude Code),
    // so it is dispatched before clap can reject anything.
    let argv: Vec<String> = std::env::args().collect();
    if argv.get(1).map(String::as_str) == Some("hook") {
        hook::main(&argv[2..]);
    }
    let cli = match Cli::try_parse() {
        Ok(cli) => cli,
        Err(error) if !error.use_stderr() => {
            quiet_broken_pipe(error.print())?;
            std::process::exit(error.exit_code());
        }
        Err(error) => error.exit(),
    };
    match cli.cmd {
        Cmd::Hook { .. } => unreachable!("handled above"),
        Cmd::Launch(mut args) => {
            let name = args.remove(0);
            let agent: AgentKind = name
                .to_str()
                .and_then(|n| n.parse().ok())
                .filter(|a| *a != AgentKind::Pty)
                .with_context(|| {
                    format!("unknown command {name:?} (agents: claude, agy, codex)")
                })?;
            launch::exec(agent, args)?;
        }
        Cmd::Net { action } => match action {
            None => net::status(call(Request::Diagnostics).ok().as_ref()),
            Some(NetAction::Restart) => net::restart(|| call(Request::Diagnostics).ok())?,
        },
        Cmd::Ping => match call(Request::Hello)? {
            Response::Hello {
                protocol,
                daemon_version,
                pid,
            } => {
                println!(
                    "styrd {daemon_version} (pid {pid}, protocol v{protocol}) at {}",
                    client().socket().display()
                );
            }
            other => bail!("unexpected response: {other:?}"),
        },
        Cmd::Rules { action } => match action {
            None => {
                let Response::Rules { text } = call(Request::RulesFor {
                    cwd: absolute_folder(None)?,
                })?
                else {
                    bail!("unexpected response");
                };
                if let Some(text) = text {
                    println!("{text}");
                }
            }
            Some(RulesCmd::Set { folder, text }) => {
                let scope = folder
                    .map(|p| absolute_folder(Some(p)))
                    .transpose()?
                    .map(|p| p.to_string_lossy().into_owned())
                    .unwrap_or_default();
                call(Request::SetRule { scope, text })?;
            }
            Some(RulesCmd::Workspace { workspace, action }) => {
                use styr_core::team::ApprovalLevel;
                let parse_target = |raw: &str| -> Result<(String, Option<String>)> {
                    styr_core::team::parse_rule_target(raw).map_err(anyhow::Error::msg)
                };
                match action {
                    WorkspaceRuleAction::List { json } => {
                        let Response::WorkspaceRules { rules } =
                            call(Request::ListWorkspaceRules { workspace })?
                        else {
                            bail!("unexpected response from styrd");
                        };
                        if json {
                            println!("{}", serde_json::to_string_pretty(&rules)?);
                        } else if rules.is_empty() {
                            println!("No workspace approval rules.");
                        } else {
                            for r in rules {
                                let by = r.added_by.as_deref().unwrap_or("CLI");
                                let chain = if r.allow_shell_chaining {
                                    " [allow-chaining]"
                                } else {
                                    ""
                                };
                                println!(
                                    "{}\t{}\t{}{}\t(by {})",
                                    r.id,
                                    r.level,
                                    r.pattern_label(),
                                    chain,
                                    by
                                );
                            }
                        }
                    }
                    WorkspaceRuleAction::Allow {
                        target,
                        allow_chaining,
                    } => {
                        let (tool_kind, prefix) = parse_target(&target)?;
                        expect_ok(call(Request::AddWorkspaceRule {
                            workspace,
                            tool_kind,
                            prefix,
                            level: ApprovalLevel::AutoAllow,
                            allow_shell_chaining: allow_chaining,
                        })?)?;
                        println!("Added auto_allow rule.");
                    }
                    WorkspaceRuleAction::Member { target } => {
                        let (tool_kind, prefix) = parse_target(&target)?;
                        expect_ok(call(Request::AddWorkspaceRule {
                            workspace,
                            tool_kind,
                            prefix,
                            level: ApprovalLevel::Member,
                            allow_shell_chaining: false,
                        })?)?;
                        println!("Added member rule.");
                    }
                    WorkspaceRuleAction::Approver { target } => {
                        let (tool_kind, prefix) = parse_target(&target)?;
                        expect_ok(call(Request::AddWorkspaceRule {
                            workspace,
                            tool_kind,
                            prefix,
                            level: ApprovalLevel::Approver,
                            allow_shell_chaining: false,
                        })?)?;
                        println!("Added approver rule.");
                    }
                    WorkspaceRuleAction::Deny { target } => {
                        let (tool_kind, prefix) = parse_target(&target)?;
                        expect_ok(call(Request::AddWorkspaceRule {
                            workspace,
                            tool_kind,
                            prefix,
                            level: ApprovalLevel::Deny,
                            allow_shell_chaining: false,
                        })?)?;
                        println!("Added deny rule.");
                    }
                    WorkspaceRuleAction::Remove { id } => {
                        expect_ok(call(Request::RemoveWorkspaceRule {
                            workspace,
                            rule_id: id,
                        })?)?;
                        println!("Removed rule.");
                    }
                }
            }
        },
        Cmd::Projects { action } => match action {
            None => {
                let projects = listed_projects()?;
                if projects.is_empty() {
                    println!("No projects pinned. Use `styr projects add` to pin this folder.");
                }
                for (i, pin) in projects.iter().enumerate() {
                    println!("{}  {}  {}  ({} open)", i + 1, pin.name, pin.root, pin.sessions_open);
                }
            }
            Some(ProjectsCmd::Add { path, name }) => {
                let path = match path {
                    Some(path) => path.canonicalize()?,
                    None => std::env::current_dir()?,
                };
                let path = path.into_os_string().into_string()
                    .map_err(|_| anyhow::anyhow!("Project folder is not valid UTF-8"))?;
                expect_ok(call(Request::AddProject { path, name })?)?;
                println!("Project pinned.");
            }
            Some(ProjectsCmd::Rename { project, new }) => {
                let id = project_id(&project)?;
                expect_ok(call(Request::RenameProject { id, name: new })?)?;
                println!("Project renamed.");
            }
            Some(ProjectsCmd::Rm { project }) => {
                let id = project_id(&project)?;
                expect_ok(call(Request::RemoveProject { id })?)?;
                println!("Project removed.");
            }
        },
        Cmd::Allow { action } => {
            let Response::AllowRules { rules, enabled } = call(Request::AllowRules)? else {
                bail!("unexpected response from styrd");
            };
            match action {
                None => {
                    if !enabled {
                        println!("Always-allow rules are off (`styr allow on` turns them on).");
                    }
                    if rules.is_empty() {
                        println!(
                            "No always-allow rules. The app offers one after you allow the same kind of request in a repo {} times.",
                            5
                        );
                    }
                    for (n, rule) in rules.iter().enumerate() {
                        let worktrees = if rule.worktrees { "on" } else { "off" };
                        println!(
                            "{:>3}. {} in {}  ({}) [worktrees: {worktrees}]",
                            n + 1,
                            rule.label,
                            rule.repo_name,
                            rule.repo
                        );
                    }
                }
                Some(AllowCmd::Rm { number }) => {
                    let Some(rule) = number.checked_sub(1).and_then(|i| rules.get(i)) else {
                        bail!("no rule {number} (see `styr allow`)");
                    };
                    expect_ok(call(Request::DeleteAllowRule { id: rule.id })?)?;
                    println!("Removed: {} in {}", rule.label, rule.repo_name);
                }
                Some(AllowCmd::Worktrees { scope, number }) => {
                    let Some(rule) = number.checked_sub(1).and_then(|i| rules.get(i)) else {
                        bail!("no rule {number} (see `styr allow`)");
                    };
                    let on = matches!(scope, WorktreeScope::On);
                    expect_ok(call(Request::SetAllowRuleWorktrees { id: rule.id, on })?)?;
                    let state = if on { "on" } else { "off" };
                    println!("Linked worktrees {state} for rule {number}.");
                }
                Some(AllowCmd::Off) => {
                    expect_ok(call(Request::SetLearnApprovals { on: false })?)?;
                    println!("Always-allow rules are off: every request asks you again.");
                }
                Some(AllowCmd::On) => {
                    expect_ok(call(Request::SetLearnApprovals { on: true })?)?;
                    println!("Always-allow rules are on.");
                }
            }
        }
        Cmd::Answers { action } => {
            let Response::SavedAnswers { answers } = call(Request::SavedAnswers)? else {
                bail!("unexpected response from styrd");
            };
            match action {
                None | Some(AnswersCmd::List) => {
                    if answers.is_empty() {
                        println!(
                            "No saved answers. Turn on \"Always for this repo\" when you answer a question in the app."
                        );
                    }
                    for (n, answer) in answers.iter().enumerate() {
                        println!(
                            "{:>3}. {} → {}  (in {}, {})",
                            n + 1,
                            answer.question,
                            answer.answer,
                            answer.repo_name,
                            answer.repo
                        );
                    }
                }
                Some(AnswersCmd::Forget { number }) => {
                    let Some(answer) = number.checked_sub(1).and_then(|i| answers.get(i)) else {
                        bail!("no saved answer {number} (see `styr answers list`)");
                    };
                    expect_ok(call(Request::ForgetSavedAnswer { id: answer.id })?)?;
                    println!("Forgotten: {} (in {})", answer.question, answer.repo_name);
                }
            }
        }
        Cmd::Fresh { auto_default: Some(mode), .. } => {
            let enabled = mode == "on";
            ensure!(matches!(call(Request::SetAutoFreshDefault { enabled })?, Response::Ok), "unexpected response");
            println!("Automatic handoff in new sessions: {}", if enabled { "on" } else { "off" });
        }
        Cmd::Fresh { session, confirm, auto, mode, state, .. } => {
            let session = resolve_session(&session.expect("session is required"))?;
            if auto {
                let enabled = mode.as_deref() == Some("on");
                ensure!(enabled || state.is_none(), "--state requires auto fresh on");
                ensure!(matches!(call(Request::SetAutoFresh { session, enabled, state_folder: state })?, Response::Ok), "unexpected response");
                println!("Auto fresh {}", if enabled { "on" } else { "off" });
            } else if let Some(replacement) = confirm {
                let replacement = resolve_session(&replacement)?;
                ensure!(matches!(call(Request::ConfirmFresh { session, replacement })?, Response::Ok), "unexpected response");
                println!("Ended the original session.");
            } else {
                let response = styr_core::ipc::Client::new(styr_core::paths::Paths::resolve().socket)
                    .with_timeout(Some(std::time::Duration::from_secs(150)))
                    .call(&Request::FreshSession { session: session.clone() })?;
                match response {
                    Response::FreshQueued => println!("Fresh restart queued. Finish this turn so the daemon can start the handoff."),
                    Response::FreshStarted { replacement } => println!("Started {replacement}. Once it has taken the handoff note, run styr fresh {session} --confirm {replacement} to end the original."),
                    Response::Error { message } => bail!("{message}"),
                    other => bail!("unexpected response: {other:?}"),
                }
            }
        }
        Cmd::Notes { action } => notes(action)?,
        Cmd::Work { action, session } => work(action, session)?,
        Cmd::Ideas { action } => match action {
            None => {
                let Response::Ideas { ideas } = call(Request::IdeasFor {
                    cwd: absolute_folder(None)?,
                })?
                else {
                    bail!("unexpected response");
                };
                for (index, idea) in ideas.iter().enumerate() {
                    let text = idea.text.trim().replace('\n', "\n   ");
                    println!("{}. {text}", index + 1);
                }
            }
            Some(IdeasCmd::Add { text, dir }) => {
                let id = setup::uuid_v4()?;
                call(Request::SaveIdea {
                    idea: styr_core::phone::Idea {
                        id: id.clone(),
                        folder: absolute_folder(dir)?.to_string_lossy().into_owned(),
                        text,
                        created_ms: now_ms(),
                        tried: None,
                    },
                })?;
                println!("{id}");
            }
            Some(IdeasCmd::Done { idea, dir }) => {
                call(Request::CompleteIdea {
                    cwd: absolute_folder(dir)?,
                    idea,
                })?;
            }
        },
        Cmd::Night { action } => night::run(action)?,
        Cmd::Forms { action } => forms::run(action)?,
        Cmd::Jobs { action } => jobs::run(action)?,
        Cmd::Turn { label, command } => turn::run(label, command)?,
        Cmd::Workload { action } => workload::run(action)?,
        Cmd::Recover { json } => recover::run(json)?,
        Cmd::Machine => machine::run()?,
        Cmd::Results {
            action,
            all,
            session,
        } => {
            let session = session
                .map(|s| resolve_session(&s).map(|id| id.to_string()))
                .transpose()?;
            results::run(action, all, session)?
        }
        Cmd::Deck {
            action,
            folder,
            labels,
            json,
        } => deck::run(action, folder, labels, json)?,
        Cmd::Task { action, folder, kind, to, team, due, notify, labels, replaces, json } => match action {
            None => human_task::create(folder, kind, to, team, due, notify, labels, replaces, json)?,
            Some(TaskCmd::Wait { id, timeout, json }) => human_task::wait(id, timeout, json)?,
            Some(TaskCmd::Cancel { id }) => human_task::cancel(id)?,
            Some(TaskCmd::Return { id, reason }) => human_task::return_for_revision(id, reason)?,
            Some(TaskCmd::Queue { json, closed }) => human_task::queue(json, closed)?,
            Some(TaskCmd::Claim { id }) => human_task::claim(Request::HumanTaskClaim {
                id,
                launch_id: launch_id(),
            })?,
            Some(TaskCmd::Unclaim { id }) => human_task::unclaim(id)?,
            Some(TaskCmd::Handoff { id, to, note }) => {
                human_task::claim(Request::HumanTaskHandoff {
                    id,
                    to,
                    note,
                    launch_id: launch_id(),
                })?
            }
            Some(TaskCmd::Token { action }) => human_task::token(action)?,

            Some(TaskCmd::Add { folder, text }) => {
                let folder = absolute_folder(folder)?.to_string_lossy().into_owned();
                let Response::TaskAdded { id } = call(Request::AddTask {
                    folder,
                    text,
                    launch_id: launch_id(),
                })?
                else {
                    bail!("unexpected response");
                };
                println!("{id}");
            }
            Some(TaskCmd::List) => {
                let Response::Tasks { tasks, paused } = call(Request::ListTasks)? else {
                    bail!("unexpected response");
                };
                println!("Pipeline {}", if paused { "paused" } else { "on" });
                for task in tasks {
                    println!(
                        "{}  {}  {}  {}",
                        task.id,
                        serde_json::to_value(task.state)?
                            .as_str()
                            .unwrap_or_default(),
                        task.folder,
                        task.text.lines().next().unwrap_or_default()
                    );
                }
            }
            Some(TaskCmd::Done { id, summary }) => {
                call(Request::FinishTask {
                    id,
                    failed: false,
                    result: summary,
                    launch_id: launch_id(),
                })?;
            }
            Some(TaskCmd::Fail { id, why }) => {
                call(Request::FinishTask {
                    id,
                    failed: true,
                    result: Some(why),
                    launch_id: launch_id(),
                })?;
            }
        },
        Cmd::Pipeline { state } => {
            let Response::Tasks { paused, .. } = call(Request::SetPipelinePaused {
                paused: state == "pause",
            })?
            else {
                bail!("unexpected response");
            };
            println!("Pipeline {}", if paused { "paused" } else { "on" });
        }
        Cmd::Worker { state, session } => {
            let session = session.as_deref().map(resolve_session).transpose()?;
            call(Request::SetWorker {
                session,
                launch_id: launch_id(),
                on: state == "on",
            })?;
        }
        Cmd::Health { json } => {
            let Response::Health { health } = call(Request::Health)? else {
                bail!("unexpected response to health request");
            };
            if json {
                stdout_line(format_args!("{}", serde_json::to_string_pretty(&health)?))?;
            } else {
                for metric in health.metrics.values() {
                    stdout_line(format_args!("{}", metric.message))?;
                }
            }
        }
        Cmd::Status {
            cancel_start: Some(id),
            ..
        } => {
            usage_cli::print_start(&usage_cli::decide(
                &id,
                styr_core::usage::StartChoice::Cancel,
            )?)?;
        }
        Cmd::Status {
            queued: true, json, ..
        } => usage_cli::show(json)?,
        Cmd::Status { checkout: true, all, json, .. } => {
            let Response::CheckoutSessions { checkouts } = call(Request::ListCheckoutSessions {
                include_unshared: all,
            })? else {
                bail!("unexpected response");
            };
            if json {
                stdout_line(format_args!("{}", serde_json::to_string_pretty(&checkouts)?))?;
            } else if checkouts.is_empty() {
                print_sessions(&[], all)?;
            } else {
                for (i, group) in checkouts.iter().enumerate() {
                    if i != 0 {
                        stdout_line(format_args!(""))?;
                    }
                    if let Some(root) = &group.root {
                        if group.working > 1 {
                            stdout_line(format_args!("{} [{} working]", root.display(), group.working))?;
                        } else {
                            stdout_line(format_args!("{}", root.display()))?;
                        }
                    } else {
                        stdout_line(format_args!("No Git checkout"))?;
                    }
                    print_sessions(&group.sessions, all)?;
                }
            }
            if !json {
                print_auto_helpers_status()?;
            }
        }
        Cmd::Status { all, json, .. } => {
            let Response::Sessions { sessions } = call(Request::ListSessions {
                include_unshared: all,
            })?
            else {
                bail!("unexpected response");
            };
            if json {
                stdout_line(format_args!("{}", serde_json::to_string_pretty(&sessions)?))?;
            } else {
                print_sessions(&sessions, all)?;
                print_auto_helpers_status()?;
                let _ = usage_cli::show(false);
                if let Ok(Response::Diagnostics { warnings, .. }) =
                    client().call(&Request::Diagnostics)
                {
                    for w in warnings {
                        stdout_line(format_args!("\nnote: {w}"))?;
                    }
                }
            }
        }
        Cmd::Audit {
            since,
            limit,
            person,
            json,
        } => audit::run(&since, limit, person, json)?,
        Cmd::Events {
            session,
            since,
            limit,
        } => {
            let id = resolve_session(&session)?;
            let Response::Events { events } = call(Request::Events {
                session: id,
                since_seq: since,
                limit,
            })?
            else {
                bail!("unexpected response");
            };
            for e in events {
                println!("{:>5}  {}", e.seq, serde_json::to_string(&e.kind)?);
            }
        }
        Cmd::Usage {
            action: Some(UsageCmd::History { json: history_json }),
            json,
        } => usage_cli::history(history_json || json)?,
        Cmd::Usage {
            action: Some(UsageCmd::Sessions { today, week: _, json: sessions_json }),
            json,
        } => usage_cli::sessions(if today { 1 } else { 7 }, json || sessions_json)?,
        Cmd::Usage { json, action: None } => usage(json)?,
        Cmd::Agents { json } => agents(json)?,
        Cmd::Brief { hours, json } => brief(hours, json)?,
        Cmd::Mail { action } => mail::run(action)?,
        Cmd::Config {
            key,
            value,
            rest,
            stats,
        } => config(&key, value.as_deref(), &rest, stats)?,
        Cmd::Pair {
            app: Some(app),
            dir,
            challenge,
            json,
            ..
        } => pair_app(app, dir.unwrap_or_default(), challenge, json)?,
        Cmd::Pair {
            url, json, person, ..
        } => pair_for(url, json, person)?,
        Cmd::Setup { yes } => setup::setup(yes)?,
        Cmd::Doctor {
            live: true,
            agent: Some(agent),
            auto,
            ..
        } => {
            if !setup::live_agent(agent, auto)? {
                std::process::exit(1);
            }
        }
        Cmd::Doctor { live, fix, yes, .. } => {
            if !setup::doctor(setup::DoctorOpts { live, fix, yes })? {
                std::process::exit(1);
            }
        }
        Cmd::Rename { id, name } => {
            let session = resolve_session(&id)?;
            let name = name.join(" ");
            call(Request::RenameSession {
                session,
                name: name.clone(),
            })?;
            println!(
                "{}",
                if name.is_empty() {
                    "name cleared".to_owned()
                } else {
                    format!("named \"{name}\"")
                }
            );
        }
        Cmd::NotifyReplies { action, session } => {
            let session = session.as_deref().map(resolve_session).transpose()?;
            let on = match action {
                NotifyRepliesAction::On => Some(true),
                NotifyRepliesAction::Off => Some(false),
                NotifyRepliesAction::Status => None,
            };
            let Response::NotifyReplies { on } = call(Request::NotifyReplies {
                session,
                launch_id: launch_id(),
                on,
            })?
            else {
                bail!("unexpected notify-replies response");
            };
            println!("{}", if on { "on" } else { "off" });
        }
        Cmd::End { ids } => {
            let mut targets = Vec::new();
            for id in &ids {
                targets.push(resolve_session(id)?);
            }
            let n = targets.len();
            call(Request::EndSessions { ids: targets })?;
            println!("ended {n} session{}", if n == 1 { "" } else { "s" });
        }
        Cmd::Forget { ids, ended } => {
            let mut targets = Vec::new();
            for id in &ids {
                targets.push(resolve_session(id)?);
            }
            if ended {
                let Response::Sessions { sessions } = call(Request::ListSessions {
                    include_unshared: true,
                })?
                else {
                    bail!("unexpected response");
                };
                targets.extend(
                    sessions
                        .into_iter()
                        .filter(|s| s.status == SessionStatus::Done)
                        .map(|s| s.id),
                );
            }
            if targets.is_empty() {
                bail!("nothing to forget (give session ids or --ended)");
            }
            let n = targets.len();
            call(Request::ForgetSessions { ids: targets })?;
            println!("forgot {n} session{}", if n == 1 { "" } else { "s" });
        }
        Cmd::Push { action } => push(action)?,
        Cmd::Slack { action } => slack::run(action)?,
        Cmd::Service { action } => match action {
            ServiceCmd::Install => service::install()?,
            ServiceCmd::Uninstall => service::uninstall()?,
            ServiceCmd::Status => {
                service::status()?;
                match client().call(&Request::Hello) {
                    Ok(Response::Hello {
                        pid,
                        daemon_version,
                        ..
                    }) => println!("styrd:  running (pid {pid}, {daemon_version})"),
                    _ => println!("styrd:  not answering"),
                }
            }
            ServiceCmd::Start => service::start()?,
            ServiceCmd::Stop => service::stop()?,
            ServiceCmd::Restart { via_daemon } => service::restart(via_daemon)?,
        },
        Cmd::Peers { json } => {
            let launch_id = std::env::var("STYR_LAUNCH_ID")
                .ok()
                .filter(|s| !s.is_empty());
            let Response::Peers { sessions, .. } = call(Request::Peers { launch_id })? else {
                bail!("unexpected response");
            };
            if json {
                println!("{}", serde_json::to_string_pretty(&sessions)?);
            } else if sessions.is_empty() {
                println!("no other shared sessions (type /styr in an agent to share it)");
            } else {
                println!(
                    "{:<8}  {:<7}  {:<14}  {:<16}  FIRST MESSAGE",
                    "ID", "AGENT", "STATUS", "FOLDER"
                );
                for s in sessions {
                    let id = s.id.as_str();
                    let folder = s
                        .cwd
                        .as_ref()
                        .and_then(|p| p.file_name())
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_default();
                    println!(
                        "{:<8}  {:<7}  {:<14}  {:<16}  {}",
                        &id[id.len().saturating_sub(8)..],
                        s.agent.to_string(),
                        format!("{:?}", s.status).to_lowercase(),
                        folder,
                        s.title.unwrap_or_default()
                    );
                }
            }
        }
        Cmd::Answer {
            session,
            offer,
            text,
            owner,
        } => {
            let text = text.join(" ");
            anyhow::ensure!(owner || !text.trim().is_empty(), "give an answer, or pass it on with --owner");
            let Response::LeadAnswered { message } = call(Request::LeadAnswer {
                session: SessionId::from(session.as_str()),
                offer: Some(offer),
                answer: (!owner).then_some(text),
                owner,
                launch_id: launch_id(),
            })?
            else {
                anyhow::bail!("unexpected response");
            };
            println!("{message}");
        }
        Cmd::Ask {
            to,
            text,
            no_wait,
            timeout,
            sized,
        } => {
            let text = text.join(" ");
            let wait_secs = (!no_wait).then_some(timeout);
            let r = styr_core::ipc::Client::new(styr_core::paths::Paths::resolve().socket)
                .with_timeout(None)
                .call(&Request::Ask {
                    launch_id: launch_id(),
                    to,
                    text,
                    wait_secs,
                    cmux_workspace: std::env::var("CMUX_WORKSPACE_ID")
                        .ok()
                        .filter(|w| !w.is_empty()),
                    size: sized.size,
                    model: sized.model,
                    effort: sized.effort,
                })?;
            match r {
                Response::AskReply {
                    reply: Some(status),
                    timed_out: true,
                } => println!("No reply within {timeout} s. {status}"),
                Response::AskReply {
                    reply: Some(reply), ..
                } => println!("{reply}"),
                Response::AskReply {
                    timed_out: true, ..
                } => {
                    bail!(
                        "no reply within {timeout} s (the message was delivered; the reply will show in that session)"
                    )
                }
                Response::AskReply { .. } => println!("sent"),
                Response::QueuedStart { start } if start.awaiting_goal_approval => {
                    usage_cli::resolve(start, usage_cli::terminal())?
                }
                Response::QueuedStart { start } => usage_cli::print_start(&start)?,
                other => bail!("unexpected response: {other:?}"),
            }
        }
        Cmd::Show {
            files,
            caption,
            session,
            command,
            inputs,
        } => {
            let inputs = inputs
                .iter()
                .map(|p| {
                    std::path::absolute(p).map_err(|e| anyhow::anyhow!("{}: {e}", p.display()))
                })
                .collect::<Result<Vec<_>>>()?;
            let launch_id = std::env::var("STYR_LAUNCH_ID")
                .ok()
                .filter(|s| !s.is_empty());
            // Any session by its id (or a unique part), as `styr events` takes it.
            let session = session
                .map(|s| resolve_session(&s).map(|id| id.to_string()))
                .transpose()?;
            if files.is_empty() {
                let id = session.context("give --session to show a session")?;
                let Response::Sessions { sessions } = call(Request::ListSessions {
                    include_unshared: true,
                })?
                else {
                    bail!("unexpected status response");
                };
                let sessions: Vec<_> = sessions
                    .into_iter()
                    .filter(|s| s.id.as_str() == id)
                    .collect();
                print_sessions(&sessions, true)?;
                return Ok(());
            }
            let n = files.len();
            for (i, f) in files.into_iter().enumerate() {
                let path = std::fs::canonicalize(&f)
                    .map_err(|e| anyhow::anyhow!("{}: {e}", f.display()))?;
                // The caption goes with the last file, under the whole set.
                let caption = if i + 1 == n { caption.clone() } else { None };
                match call(Request::ShowFile {
                    launch_id: launch_id.clone(),
                    session: session.clone(),
                    path: path.clone(),
                    caption,
                    command: command.clone(),
                    inputs: inputs.clone(),
                })? {
                    Response::Ok => println!("shown on the phone: {}", path.display()),
                    other => bail!("unexpected response: {other:?}"),
                }
            }
        }
        Cmd::Crashes { action } => crashes::run(action)?,
        Cmd::Builds { action, json } => {
            let code = builds::run(action, json)?;
            if code != 0 {
                std::process::exit(code);
            }
        }
        Cmd::Diagnostics { full } => {
            let dir = styr_core::paths::Paths::resolve()
                .data_dir
                .join("diagnostics");
            let mut files: Vec<_> = std::fs::read_dir(&dir)
                .map(|d| d.flatten().map(|e| e.path()).collect())
                .unwrap_or_default();
            files.retain(|p| p.extension().is_some_and(|e| e == "json"));
            files.sort();
            files.reverse();
            if files.is_empty() {
                println!(
                    "No reports from the phone app (iOS sends them the day after a crash or hang, at the latest)."
                );
            }
            if full {
                if let Some(newest) = files.first() {
                    println!("{}", std::fs::read_to_string(newest)?);
                }
                return Ok(());
            }
            for f in files.iter().take(20) {
                let when = f
                    .metadata()
                    .and_then(|m| m.modified())
                    .ok()
                    .and_then(|t| t.elapsed().ok())
                    .map(|d| format!("{} h ago", d.as_secs() / 3600))
                    .unwrap_or_default();
                println!("{}  ({when})", f.display());
                let v = std::fs::read(f)
                    .ok()
                    .and_then(|b| serde_json::from_slice(&b).ok())
                    .unwrap_or_default();
                for line in styr_core::diagnostics::summary(&v) {
                    println!("  {line}");
                }
            }
        }
        Cmd::Check => checks::quiet()?,
        Cmd::Checks { action, dir } => checks::run(action, dir)?,
        Cmd::Rehearse {
            items,
            base,
            dir,
            status,
        } => rehearse::run(items, base, dir, status)?,
        Cmd::Voice { action } => match action {
            None => voice::status()?,
            Some(VoiceCmd::Setup) => voice::setup()?,
            Some(VoiceCmd::Remove) => voice::remove()?,
        },
        Cmd::CmuxPassword { password } => {
            cmux_access::store_password(&password)?;
            println!("saved; sessions started from your phone can now open cmux tabs");
        }
        Cmd::Branch { action } => {
            use styr_core::branches::BranchAction;
            let (session, action) = match action {
                BranchCommand::Show { session } => (session, BranchAction::Show),
                BranchCommand::Recheck { session } => (session, BranchAction::Recheck),
                BranchCommand::Apply { session } => (session, BranchAction::Apply),
                BranchCommand::Discard { session } => (session, BranchAction::Discard),
            };
            let session = resolve_session(&session)?;
            let Response::Branch { review: result } = client().with_timeout(None)
                .call(&Request::Branch { session, action })? else {
                bail!("unexpected response");
            };
            println!("{}", result.message);
            if action == BranchAction::Show {
                if let Some(checks) = result.branch.checks {
                    println!("{}", checks.summary);
                }
                if let Some(review) = result.branch.review {
                    println!("{}", review.as_str());
                }
            }
        }
        Cmd::Review { target } => {
            match client().with_timeout(None).call(&Request::Review {
                cwd: std::env::current_dir()?,
                target,
                launch_id: launch_id(),
            })? {
                Response::ContextText { text } => println!("{text}"),
                Response::Error { message } => bail!("{message}"),
                other => bail!("unexpected review response: {other:?}"),
            }
        }
        Cmd::Repos { since, json } => repos::run(&since, json)?,
        Cmd::Lead { action: Some(action), .. } => lead::command(action)?,
        Cmd::Lead { action: None, dir, agent, name, new, replace } => lead::run(dir, parse_agent(&agent)?, name, new, replace)?,
        Cmd::Goal {
            action,
            checks,
            end,
            size,
            limit,
            outcome,
            bullets,
            decision,
            choices,
            before,
            after,
        } => {
            let launch_id = launch_id().context("run this inside a shared Lead session")?;
            if action == "permit" {
                let Response::GoalPermit { permit } = call(Request::GoalPermit {
                    launch_id,
                    checks,
                    end,
                })?
                else {
                    bail!("unexpected response");
                };
                println!("{}", goal_permit_text(permit.as_ref()));
                return Ok(());
            }
            if action == "report" {
                let absolute = |path: Option<std::path::PathBuf>| {
                    path.map(std::path::absolute)
                        .transpose()
                        .context("can't resolve the picture's path")
                };
                let report = styr_core::goal_report::GoalReportDraft {
                    outcome: outcome.context("give the outcome in one line")?,
                    bullets,
                    decision,
                    choices,
                    before: absolute(before)?,
                    after: absolute(after)?,
                };
                let Response::Ok = call(Request::GoalReport { launch_id, report })? else {
                    bail!("unexpected response");
                };
                println!("Goal report filed. It's in this session and on the phone.");
                return Ok(());
            }
            anyhow::ensure!(
                checks.is_empty() && !end,
                "--check and --end go with `styr goal permit`"
            );
            anyhow::ensure!(
                outcome.is_none()
                    && bullets.is_empty()
                    && decision.is_none()
                    && choices.is_empty()
                    && before.is_none()
                    && after.is_none(),
                "those belong to `styr goal report`"
            );
            let Response::GoalAdopted { revision, budget } = call(Request::AdoptGoal {
                launch_id,
                size,
                limit_cents: limit,
            })?
            else {
                bail!("unexpected response");
            };
            let limit = budget
                .limit_cents
                .map_or_else(|| "unlimited".into(), display_dollars);
            println!(
                "Goal Brief revision {revision} · {limit} · {}% reserve",
                budget.reserve_percent
            );
        }
        Cmd::Pack { repo, area } => {
            context_text(Request::ContextPack {
                cwd: std::fs::canonicalize(repo)?,
                area,
                launch_id: launch_id(),
            })?;
        }
        Cmd::New {
            area,
            pack,
            agent,
            dir,
            prompt,
            worktree,
            read_only,
            ladder,
            stuck_minutes,
            base,
            sized,
            wait_ok,
            allow_api_billing,
        } => {
            let prompt = (!prompt.is_empty()).then(|| prompt.join(" "));
            let auto_agent = agent == "auto";
            let agent = if auto_agent {
                AgentKind::Claude // styrd resolves the auto provider (including named models).
            } else {
                parse_agent(&agent)?
            };
            let cwd = std::fs::canonicalize(dir.unwrap_or(std::env::current_dir()?))?;
            let cmux_workspace = std::env::var("CMUX_WORKSPACE_ID").ok();
            let here = cmux_workspace.is_some();
            // Opening the tab can take longer than the usual 5 s (no cmux: tmux or
            // Terminal instead); timing out here said "failed" for a session that started.
            let launch_id = std::env::var("STYR_LAUNCH_ID")
                .ok()
                .filter(|s| !s.is_empty());
            let SizeArgs {
                size,
                model,
                effort,
            } = sized;
            let terminal = usage_cli::terminal();
            if ladder && prompt.is_none() {
                bail!("--ladder requires a task prompt");
            }
            if base.is_some() && !worktree && !ladder {
                bail!("--base requires --worktree or --ladder");
            }
            let request = if worktree || ladder {
                Request::StartWorktreeSession {
                    ladder_minutes: ladder.then_some(stuck_minutes.unwrap_or(15)),
                    agent,
                    auto_agent,
                    cwd,
                    prompt,
                    base,
                    cmux_workspace,
                    launch_id,
                    size,
                    model,
                    effort,
                    wait_ok,
                    terminal,
                    allow_api_billing,
                }
            } else {
                Request::StartSession {
                    area,
                    read_only,
                    pack,
                    agent,
                    auto_agent,
                    cwd,
                    prompt,
                    cmux_workspace,
                    launch_id,
                    size,
                    model,
                    effort,
                    wait_ok,
                    terminal,
                    allow_api_billing,
                }
            };
            let started = styr_core::ipc::Client::new(styr_core::paths::Paths::resolve().socket)
                .with_timeout(Some(std::time::Duration::from_secs(if pack {
                    480
                } else {
                    150
                })))
                .call(&request)
                .map_err(|e| {
                    if e.is_not_running() {
                        anyhow::anyhow!(
                            "{e}\nstart it with `styrd` (or load the launchd agent, see README)"
                        )
                    } else {
                        e.into()
                    }
                })?;
            match started {
                Response::SessionStarting {
                    session,
                    substitution,
                    agent,
                    routing_reason,
                } => {
                    if let Some(line) = auto_pick_line(auto_agent, agent, routing_reason.as_deref())
                    {
                        println!("{line}");
                    }
                    if let Some(message) = substitution {
                        println!("{message}");
                    }
                    if here {
                        println!("started {session} in a new tab in this cmux workspace (shared with your phone)");
                    } else {
                        println!("started {session} in a new cmux tab (shared with your phone)");
                    }
                }
                Response::QueuedStart { start } => {
                    if let Some(line) = auto_pick_line(
                        auto_agent,
                        Some(start.agent),
                        start.routing_reason.as_deref(),
                    ) {
                        println!("{line}");
                    }
                    usage_cli::resolve(start, terminal)?;
                }
                other => bail!("unexpected response: {other:?}"),
            }
        }
        Cmd::Handoff { session, to } => {
            let id = resolve_session(&session)?;
            let to = match to.as_str() {
                "auto" => None,
                other => Some(parse_agent(other)?),
            };
            let reply = styr_core::ipc::Client::new(Paths::resolve().socket)
                .with_timeout(Some(std::time::Duration::from_secs(60)))
                .call(&Request::Handoff { session: id, to })?;
            match reply {
                Response::HandedOff {
                    session,
                    agent,
                    why,
                } => {
                    println!("handed off to {agent}: {session} (the original stays)");
                    if to.is_none() {
                        println!("picked {why}");
                    }
                }
                other => bail!("unexpected response: {other:?}"),
            }
        }
        Cmd::Checkpoint { session, out } => export_work(&session, out)?,
        Cmd::Resume { file, path, agent } => resume_work(file, path, agent.as_deref())?,
        Cmd::Send { session, text } => {
            let id = resolve_session(&session)?;
            let text = text.join(" ");
            let request = match launch_id() {
                Some(launch_id) => Request::SendPeerPrompt {
                    session: id,
                    text,
                    launch_id,
                },
                None => Request::SendPrompt { session: id, text },
            };
            match call(request)? {
                Response::PromptAccepted { delivered: true } => println!("delivered"),
                Response::PromptAccepted { delivered: false } => {
                    println!("queued: delivered when the agent next stops")
                }
                other => bail!("unexpected response: {other:?}"),
            }
        }
        Cmd::Devices { action: None } => {
            let Response::Devices { devices } = call(Request::ListDevices)? else {
                bail!("unexpected response");
            };
            if devices.is_empty() {
                println!("no paired devices (run `styr pair`)");
            }
            let now = now_ms();
            for d in devices {
                println!(
                    "{:<10} {:<24} {:<8} last seen {}",
                    &d.id[d.id.len().saturating_sub(8)..],
                    d.name,
                    if d.revoked { "revoked" } else { "active" },
                    d.last_seen_ms
                        .map(|t| format!("{} ago", ago(now - t)))
                        .unwrap_or_else(|| "never".into())
                );
            }
        }
        Cmd::Devices {
            action: Some(DeviceCmd::Revoke { id }),
        } => {
            let Response::Devices { devices } = call(Request::ListDevices)? else {
                bail!("unexpected response");
            };
            let up = id.to_ascii_uppercase();
            let hits: Vec<_> = devices
                .iter()
                .filter(|d| !d.revoked && d.id.ends_with(&up))
                .collect();
            let [d] = hits.as_slice() else {
                bail!(
                    "'{id}' must match exactly one active device ({} matched)",
                    hits.len()
                );
            };
            call(Request::RevokeDevice { id: d.id.clone() })?;
            println!("revoked {} ({})", d.name, d.id);
        }
        Cmd::Workspace { action, json } => workspace(action, json)?,
        Cmd::People { action: None, json } => {
            let Response::People { people } = call(Request::ListPeople)? else {
                bail!("unexpected response from styrd");
            };
            if json {
                println!("{}", serde_json::to_string_pretty(&people)?);
            } else if people.is_empty() {
                println!("no people yet (run `styr people add <name> --role owner`)");
            }
            for p in people.iter().filter(|_| !json) {
                let short = &p.id[..p.id.len().min(8)];
                let devs = if p.devices.is_empty() {
                    "-".to_owned()
                } else {
                    p.devices.join(", ")
                };
                let email = p
                    .email
                    .as_deref()
                    .map(|email| format!("  {email}"))
                    .unwrap_or_default();
                println!("{short:<10} {:<20} {:<10} {devs}{email}", p.name, p.role);
            }
        }
        Cmd::People {
            action: Some(PeopleCmd::Add { name, role, email }),
            ..
        } => {
            let request = match email {
                Some(email) => Request::AddPersonWithEmail { name, role, email },
                None => Request::AddPerson { name, role },
            };
            let Response::PersonAdded { person } = call(request)? else {
                bail!("unexpected response");
            };
            println!("added {} ({}) as {}", person.name, person.id, person.role);
        }
        Cmd::People {
            action: Some(PeopleCmd::Role { person, role }),
            ..
        } => {
            expect_ok(call(Request::SetPersonRole {
                person: person.clone(),
                role: role.clone(),
            })?)?;
            println!("set {person} role to {role}");
        }
        Cmd::People {
            action: Some(PeopleCmd::Remove { person }),
            ..
        } => {
            expect_ok(call(Request::RemovePerson {
                person: person.clone(),
            })?)?;
            println!("removed {person}");
        }
        Cmd::People {
            action:
                Some(PeopleCmd::Identity {
                    person,
                    provider,
                    subject,
                }),
            ..
        } => {
            expect_ok(call(Request::SetPersonIdentity {
                person,
                provider,
                subject,
            })?)?;
            println!("identity linked");
        }
        Cmd::People {
            action: Some(PeopleCmd::Link { device, person }),
            ..
        } => {
            expect_ok(call(Request::LinkDevice {
                device: device.clone(),
                person: person.clone(),
            })?)?;
            println!("linked device {device} to {person}");
        }
        Cmd::Team {
            action: Some(TeamCmd::Terminals { setting }),
        } => {
            let Response::TeamShell { allow } = call(Request::TeamShell {
                allow: setting.as_deref().map(|s| s == "allow"),
            })?
            else {
                bail!("unexpected response");
            };
            if allow {
                println!("terminals: the owner and approvers may open one from the app");
            } else {
                println!("terminals: only the owner may open one from the app");
            }
        }
        Cmd::Team {
            action: Some(TeamCmd::Config),
        } => {
            let Response::SignInConfig { config } = call(Request::GetSignInConfig)? else {
                bail!("unexpected response");
            };
            println!("{}", serde_json::to_string_pretty(&config)?);
        }
        Cmd::Team {
            action:
                Some(TeamCmd::Signin {
                    provider,
                    client_id,
                    disable: _,
                    allow_personal,
                    trusted_tenants,
                }),
        } => {
            let Response::SignInConfig { config } = call(Request::SetSignInProvider {
                provider,
                client_id,
                allow_personal,
                trusted_tenants,
            })?
            else {
                bail!("unexpected response");
            };
            println!("{}", serde_json::to_string_pretty(&config)?);
        }
        Cmd::Team { action: None } => {
            let Response::TeamMode { mode } = call(Request::GetTeamMode)? else {
                bail!("unexpected response");
            };
            println!("{mode}");
        }
        Cmd::Team {
            action: Some(TeamCmd::On),
        } => {
            let Response::TeamMode { mode } = call(Request::SetTeamMode {
                mode: "team".into(),
            })?
            else {
                bail!("unexpected response");
            };
            println!("mode: {mode}");
        }
        Cmd::Team {
            action: Some(TeamCmd::Off),
        } => {
            let Response::TeamMode { mode } = call(Request::SetTeamMode {
                mode: "personal".into(),
            })?
            else {
                bail!("unexpected response");
            };
            println!("mode: {mode}");
        }
        Cmd::Share {
            agent,
            native_id,
            off,
        } => {
            call(Request::SetSharing {
                native: NativeSessionRef::new(agent, native_id),
                shared: !off,
            })?;
            println!(
                "{}",
                if off {
                    "sharing off"
                } else {
                    "shared with the phone"
                }
            );
        }
    }
    Ok(())
}

fn export_work(session: &str, out: Option<std::path::PathBuf>) -> Result<()> {
    use std::io::Write;
    let Response::Checkpoint { checkpoint } = call(Request::ExportCheckpoint {
        session: resolve_session(session)?,
    })?
    else {
        bail!("unexpected checkpoint response")
    };
    let path =
        out.unwrap_or_else(|| format!("checkpoint-{}.json", checkpoint.payload.manifest.id).into());
    let json = serde_json::to_vec(&checkpoint)?;
    let mut options = std::fs::OpenOptions::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut f = options
        .write(true)
        .create_new(true)
        .open(&path)
        .with_context(|| format!("creating {}", path.display()))?;
    f.write_all(&json)?;
    f.write_all(b"\n")?;
    println!("{}", path.display());
    Ok(())
}

fn resume_work(
    file: std::path::PathBuf,
    path: Option<std::path::PathBuf>,
    agent: Option<&str>,
) -> Result<()> {
    use std::io::Read;
    use styr_core::resume::{Checkpoint, ImportResume, MAX_RESUME_JSON};
    let mut bytes = vec![];
    std::fs::File::open(&file)
        .with_context(|| format!("opening {}", file.display()))?
        .take((MAX_RESUME_JSON + 1) as u64)
        .read_to_end(&mut bytes)?;
    if bytes.len() > MAX_RESUME_JSON {
        bail!("checkpoint file is too large");
    }
    let checkpoint: Checkpoint =
        serde_json::from_slice(&bytes).context("invalid checkpoint JSON")?;
    let request = ImportResume {
        checkpoint,
        path: path.map(std::path::absolute).transpose()?,
        agent: agent.map(|agent| match agent {
            "claude" => AgentKind::Claude,
            "codex" => AgentKind::Codex,
            _ => AgentKind::Antigravity,
        }),
        notes: None,
    };
    let Response::Resumed { resumed } = call(Request::ImportCheckpoint { request })? else {
        bail!("unexpected resume response")
    };
    println!("Continued as {} on {}", resumed.session, resumed.branch);
    println!("{}", resumed.path.display());
    Ok(())
}

fn resolve_session(prefix: &str) -> Result<SessionId> {
    let Response::Sessions { sessions } = call(Request::ListSessions {
        include_unshared: true,
    })?
    else {
        bail!("unexpected response");
    };
    let p = prefix.to_ascii_uppercase();
    let mut hits = sessions.into_iter().filter(|s| {
        s.id.as_str().starts_with(&p)
            || s.id.as_str().ends_with(&p)
            || s.native_id.starts_with(prefix)
    });
    let first = hits
        .next()
        .with_context(|| format!("no session matches '{prefix}'"))?;
    if hits.next().is_some() {
        bail!("'{prefix}' matches more than one session; use more characters");
    }
    Ok(first.id)
}

// Apply only to writes and flushes on CLI stdout.
fn quiet_broken_pipe<T>(result: std::io::Result<T>) -> std::io::Result<T> {
    match result {
        Err(error) if error.kind() == std::io::ErrorKind::BrokenPipe => std::process::exit(0),
        result => result,
    }
}

fn write_stdout(args: std::fmt::Arguments<'_>) -> std::io::Result<()> {
    use std::io::{self, Write};

    let mut out = io::stdout().lock();
    quiet_broken_pipe(out.write_fmt(args))?;
    // Some commands use print! with no trailing newline.
    quiet_broken_pipe(out.flush())
}

fn flush_stdout() -> std::io::Result<()> {
    use std::io::{self, Write};
    quiet_broken_pipe(io::stdout().flush())
}

fn stdout_line(args: std::fmt::Arguments<'_>) -> std::io::Result<()> {
    write_stdout(format_args!("{args}\n"))
}

#[allow(clippy::print_literal)] // header row mirrors the data row format
fn print_sessions(sessions: &[SessionSummary], all: bool) -> std::io::Result<()> {
    if sessions.is_empty() {
        stdout_line(format_args!(
            "{}",
            if all {
                "no sessions yet"
            } else {
                "no shared sessions (run /styr in an agent session; `styr status --all` lists all)"
            }
        ))?;
        return Ok(());
    }
    let now = now_ms();
    stdout_line(format_args!(
        "{:<10} {:<12} {:<15} {:<7} {:>8}  {:<16} {}",
        "ID", "AGENT", "STATUS", "SHARED", "UPDATED", "MODEL", "CWD"
    ))?;
    for s in sessions {
        let status = match s.status {
            SessionStatus::Working => "working",
            SessionStatus::NeedsApproval => "needs approval",
            SessionStatus::Waiting => "needs you",
            SessionStatus::Error => "error",
            SessionStatus::Done => "done",
        };
        let mut cwd = s.cwd.as_ref().map(|p| shorten_home(p)).unwrap_or_default();
        if s.own_branch.is_some() {
            cwd.push_str(" [own branch]");
        }
        if s.role == Some(styr_core::ipc::SessionRole::Lead) {
            match s.name.as_deref().filter(|name| *name != "Lead") {
                Some(name) => {
                    let name: String = name.chars().filter(|ch| !ch.is_control()).collect();
                    cwd.push_str(&format!(" [Lead: {name}]"));
                }
                None => cwd.push_str(" [Lead]"),
            }
        }
        stdout_line(format_args!(
            "{:<10} {:<12} {:<15} {:<7} {:>8}  {:<16} {}",
            &s.id.as_str()[s.id.as_str().len().saturating_sub(8)..],
            s.agent.to_string(),
            status,
            if s.shared { "yes" } else { "no" },
            ago(now - s.updated_ms),
            model_column(s),
            cwd
        ))?;
        if let Some(ladder) = &s.ladder {
            if let Some(label) = ladder.label() {
                stdout_line(format_args!("{:<10} {label}", ""))?;
            }
            for (index, step) in ladder.steps.iter().enumerate() {
                let cost = step
                    .token_usage
                    .as_ref()
                    .map(|t| {
                        let price = t
                            .estimated_usd
                            .map(|usd| format!("estimated ${usd:.4}"))
                            .unwrap_or_else(|| "price unavailable".into());
                        format!(
                            "{} in / {} out / {} cached reads / {} cache writes · {price}{}",
                            t.tokens.input,
                            t.tokens.output,
                            t.tokens.cache_read,
                            t.tokens.cache_write,
                            if t.has_unpriced_models {
                                " (unpriced models)"
                            } else {
                                ""
                            }
                        )
                    })
                    .unwrap_or_else(|| "cost unavailable".into());
                stdout_line(format_args!(
                    "{:<10} step {}: {} · {} · {}",
                    "",
                    index + 1,
                    step.choice.why,
                    step.outcome.as_deref().unwrap_or("running"),
                    cost
                ))?;
            }
        }
        if s.agent_updated {
            stdout_line(format_args!(
                "{:<10} {} was updated: restart it",
                "",
                agent_label(s.agent)
            ))?;
        }
        if let Some(c) = &s.size {
            if let Some(reason) = &c.routing_reason {
                stdout_line(format_args!("{:<10} {reason}", ""))?;
            }
            stdout_line(format_args!(
                "{:<10} {}",
                "",
                c.substitution.as_deref().unwrap_or(&c.why)
            ))?;
        }
    }
    Ok(())
}

/// The agent's name in a sentence ("Claude Code was updated").
fn agent_label(agent: styr_core::ids::AgentKind) -> &'static str {
    use styr_core::ids::AgentKind;
    match agent {
        AgentKind::Claude => "Claude Code",
        AgentKind::Codex => "Codex",
        AgentKind::Antigravity => "agy",
        AgentKind::Pty => "the agent",
    }
}

/// "haiku/low", "opus", "-": the model (and effort) a session runs with.
fn model_column(s: &SessionSummary) -> String {
    let model = s
        .model
        .as_deref()
        .or_else(|| s.size.as_ref().and_then(|c| c.model.as_deref()));
    let effort = s
        .effort
        .as_deref()
        .or_else(|| s.size.as_ref().and_then(|c| c.effort.as_deref()));
    match (model, effort) {
        (Some(m), Some(e)) => format!("{m}/{e}"),
        (Some(m), None) => m.to_owned(),
        (None, Some(e)) => format!("default/{e}"),
        (None, None) => "-".into(),
    }
}

fn shorten_home(p: &std::path::Path) -> String {
    let s = p.display().to_string();
    match std::env::var("HOME") {
        Ok(h) if !h.is_empty() && s.starts_with(&h) => format!("~{}", &s[h.len()..]),
        _ => s,
    }
}

fn notes_here(dir: Option<std::path::PathBuf>) -> Result<Vec<styr_core::phone::Note>> {
    let Response::Notes { notes } = call(Request::NotesFor {
        cwd: absolute_folder(dir)?,
    })?
    else {
        bail!("unexpected response from styrd");
    };
    Ok(notes)
}

fn context_text(request: Request) -> Result<()> {
    match client()
        .with_timeout(Some(std::time::Duration::from_secs(360)))
        .call(&request)?
    {
        Response::ContextText { text } => println!("{text}"),
        Response::Error { message } => bail!("{message}"),
        other => bail!("unexpected response: {other:?}"),
    }
    Ok(())
}

fn notes(action: Option<NotesCmd>) -> Result<()> {
    match action {
        Some(NotesCmd::Handoff { session }) => context_text(Request::HandoffNote {
            session: resolve_session(&session)?,
        })?,
        Some(NotesCmd::Handoffs { dir, area }) => context_text(Request::ListHandoffs {
            cwd: absolute_folder(dir)?,
            area,
        })?,
        None => {
            let notes = notes_here(None)?;
            if notes.is_empty() {
                println!("No notes here yet. Add one with `styr notes add \"text\"`.");
            }
            for (i, n) in notes.iter().enumerate() {
                let text = n.text.trim().replace('\n', "\n   ");
                let mark = if n.proposed { "(proposed) " } else { "" };
                println!("{}. {mark}{text}", i + 1);
                let mut about = vec![n.by.clone(), ago_at(n.created_ms)];
                if n.scope.is_empty() {
                    about.push("everywhere".into());
                }
                if n.pinned {
                    about.push("pinned".into());
                }
                println!("   {}", about.join(" · "));
            }
            if notes.iter().any(|n| n.proposed) {
                println!("\nProposals reach agents once you add them in the app (Inbox, or Settings › Notes & rules).");
            }
        }
        Some(NotesCmd::Add {
            text,
            global,
            pin,
            dir,
        }) => {
            let scope = if global {
                String::new()
            } else {
                absolute_folder(dir)?.to_string_lossy().into_owned()
            };
            expect_ok(call(Request::AddNote {
                scope,
                text: text.join(" "),
                pinned: pin,
            })?)?;
            println!("Added. Agents get it from their next start.");
        }
        Some(NotesCmd::Rm { number, dir }) => {
            let notes = notes_here(dir)?;
            let Some(note) = number.checked_sub(1).and_then(|i| notes.get(i)) else {
                bail!("no note {number} (see `styr notes`)");
            };
            expect_ok(call(Request::RemoveNote { id: note.id })?)?;
            let what = if note.proposed {
                "Dismissed"
            } else {
                "Removed"
            };
            println!("{what}: {}", note.text.lines().next().unwrap_or_default());
        }
        Some(NotesCmd::Propose { text, session }) => {
            let session = session
                .map(|s| resolve_session(&s).map(|id| id.to_string()))
                .transpose()?;
            match call(Request::ProposeNote {
                launch_id: launch_id(),
                session,
                text: text.join(" "),
            })? {
                Response::Notes { .. } => println!(
                    "Proposed. The user decides on the phone; no agent is given it until they add it."
                ),
                other => bail!("unexpected response: {other:?}"),
            }
        }
    }
    Ok(())
}

fn ago(ms: i64) -> String {
    let s = (ms / 1000).max(0);
    match s {
        0..60 => format!("{s}s"),
        60..3600 => format!("{}m", s / 60),
        3600..86400 => format!("{}h", s / 3600),
        _ => format!("{}d", s / 86400),
    }
}

pub(crate) fn pair(url_override: Option<String>, json: bool) -> Result<()> {
    pair_for(url_override, json, None)
}

fn pair_for(url_override: Option<String>, json: bool, person: Option<String>) -> Result<()> {
    let req = match person {
        Some(person) => Request::CreatePairingFor { person },
        None => Request::CreatePairing,
    };
    let (code, expires_ms, urls, host, signin) = match call(req)? {
        Response::Pairing {
            code,
            expires_ms,
            urls,
            host,
        } => (code, expires_ms, urls, host, false),
        Response::PairingSignIn {
            code,
            expires_ms,
            urls,
            host,
        } => (code, expires_ms, urls, host, true),
        _ => bail!("unexpected response"),
    };
    let url = match url_override.or_else(|| urls.first().cloned()) {
        Some(u) => u,
        None => bail!("styrd has no phone API listener (is the port in use? see the daemon log)"),
    };
    let mut link = styr_core::phone::pair_link(&url, &code, &host);
    if signin {
        link.push_str("&signin=1");
    }
    if json {
        let mut output = serde_json::json!({"link": link, "url": url, "code": code, "host": host, "expires_ms": expires_ms});
        if signin {
            output["signin"] = true.into();
        }
        println!("{output}");
        return Ok(());
    }
    let qr = qrcode::QrCode::new(link.as_bytes())
        .map_err(|e| anyhow::anyhow!("encoding QR code: {e:?}"))?;
    let art = qr
        .render::<qrcode::render::unicode::Dense1x2>()
        .dark_color(qrcode::render::unicode::Dense1x2::Light)
        .light_color(qrcode::render::unicode::Dense1x2::Dark)
        .quiet_zone(true)
        .build();
    print!("{}", format_pair_output(&host, &url, &code, &link, &art));
    if signin {
        println!("Sign in on the phone with an approved team identity.");
    }
    Ok(())
}

/// `styr pair --app`: a one-time code for another app (docs/apps.md).
fn pair_app(app: String, dir: String, challenge: Option<String>, json: bool) -> Result<()> {
    let asked = app.clone();
    let reply = match call(Request::CreateAppPairing {
        app,
        dir,
        challenge: challenge.clone(),
    }) {
        Ok(reply) => reply,
        Err(e) => {
            // The daemon refused (not the owner's terminal, unknown app, folder not allowed):
            // with --json, say so on stdout too, then exit non-zero as usual.
            if json {
                let output = serde_json::json!({
                    "app": asked, "refused": true, "error": format!("{e:#}"),
                });
                println!("{output}");
            }
            return Err(e);
        }
    };
    let Response::AppPairing {
        app,
        code,
        expires_ms,
        mac_url,
        pin,
        dir,
        dir_display,
        host,
    } = reply
    else {
        bail!("unexpected response");
    };
    if json {
        let output = serde_json::json!({
            "app": app, "code": code, "mac": mac_url, "pin": pin, "dir": dir,
            "dir_display": dir_display, "host": host, "expires_ms": expires_ms,
            "verifier_needed": challenge.is_some(),
        });
        println!("{output}");
        return Ok(());
    }
    println!("\nLet {app} run Claude/Codex in {dir_display} on {host}:\n");
    println!("  code     {}-{}", &code[..5], &code[5..]);
    println!("  mac      {mac_url}");
    if let Some(pin) = pin {
        println!("  pin      {pin}");
    }
    println!("  folder   {dir}");
    println!(
        "\nEnter these in {app}. The code works once and expires in 2 minutes;\nrevoke the app later with `styr devices revoke <id>`."
    );
    Ok(())
}

/// The line before the `styrman://pair` link: the Mac app pairs from it on the same
/// machine; elsewhere (a server) it's for pasting into the app.
const PAIR_LINK_LINE: &str = if cfg!(target_os = "macos") {
    "  On this Mac: open the link below (or Cmd-click it) to pair the Styrman app here:"
} else {
    "  Or paste this link into the app:"
};

fn format_pair_output(host: &str, url: &str, code: &str, link: &str, art: &str) -> String {
    use std::fmt::Write as _;
    let mut out = String::new();
    let _ = writeln!(
        out,
        "\nScan with the iPhone camera to pair Styrman with {host}:\n"
    );
    let _ = writeln!(out, "{art}");
    let _ = writeln!(out, "Or enter manually in the app:");
    let _ = writeln!(out, "  address  {url}");
    let _ = writeln!(out, "  code     {}-{}", &code[..5], &code[5..]);
    let _ = writeln!(out);
    let _ = writeln!(out, "{PAIR_LINK_LINE}");
    let _ = writeln!(out, "  {link}");
    let _ = writeln!(out, "\nThe code works once and expires in 5 minutes.");
    if url.contains("127.0.0.1") {
        let _ = writeln!(
            out,
            "Note: Tailscale was not detected, so this address only works on this machine (e.g. the iOS Simulator)."
        );
    }
    out
}

fn push(action: PushCmd) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let paths = Paths::resolve();
    let cfg_path = paths.data_dir.join("apns.json");
    let print_status = |r: Response| -> Result<()> {
        let Response::PushStatus {
            configured,
            details,
            devices_with_token,
            relay,
        } = r
        else {
            bail!("unexpected response");
        };
        println!(
            "push: {}",
            if configured {
                "on"
            } else {
                "off (run `styr push relay <url>` or `styr push setup --help`)"
            }
        );
        if let Some(url) = &relay {
            println!("via relay: {url} (only short alerts; details are always off)");
        }
        if configured {
            println!(
                "details in direct notifications: {}",
                if details { "on" } else { "off" }
            );
        }
        if devices_with_token.is_empty() {
            println!("no phone has registered yet (open the app once after updating it)");
        } else {
            println!("registered phones: {}", devices_with_token.join(", "));
        }
        Ok(())
    };
    match action {
        PushCmd::Setup { fcm: Some(key), .. } => {
            use std::io::Write;
            let source =
                std::fs::read(&key).with_context(|| format!("reading {}", key.display()))?;
            let account: serde_json::Value =
                serde_json::from_slice(&source).context("reading Firebase service account JSON")?;
            anyhow::ensure!(
                account["type"] == "service_account"
                    && account["project_id"].as_str().is_some_and(|s| !s.is_empty()
                        && s.bytes()
                            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-'))
                    && account["client_email"]
                        .as_str()
                        .is_some_and(|s| !s.is_empty())
                    && account["private_key"]
                        .as_str()
                        .is_some_and(|s| s.starts_with("-----BEGIN PRIVATE KEY-----")),
                "expected a Firebase service account JSON key"
            );
            std::fs::create_dir_all(&paths.data_dir)?;
            let dest = paths.data_dir.join(styr_core::paths::FCM_KEY_FILE);
            let mut file = tempfile::NamedTempFile::new_in(&paths.data_dir)?;
            file.write_all(&source)?;
            file.persist(&dest)?;
            println!(
                "installed Firebase service account key ({})",
                dest.display()
            );
            print_status(call(Request::PushReload)?)?;
        }
        PushCmd::Setup {
            key,
            key_id,
            team,
            topic,
            fcm: None,
        } => {
            let key = key.context("pass an APNs key or --fcm")?;
            let pem = std::fs::read_to_string(&key)
                .with_context(|| format!("reading {}", key.display()))?;
            anyhow::ensure!(
                pem.contains("BEGIN PRIVATE KEY"),
                "{} is not a .p8 key",
                key.display()
            );
            let key_id = match key_id {
                Some(k) => k,
                None => key
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .and_then(|s| s.strip_prefix("AuthKey_"))
                    .map(str::to_owned)
                    .context("can't read the key id from the file name; pass --key-id")?,
            };
            anyhow::ensure!(
                key_id.len() == 10 && key_id.chars().all(|c| c.is_ascii_alphanumeric()),
                "key id should be 10 letters/digits"
            );
            std::fs::create_dir_all(&paths.data_dir)?;
            let dest = paths.data_dir.join("apns-key.p8");
            std::fs::write(&dest, pem)?;
            std::fs::set_permissions(&dest, std::fs::Permissions::from_mode(0o600))?;
            let details = std::fs::read(&cfg_path)
                .ok()
                .and_then(|b| serde_json::from_slice::<serde_json::Value>(&b).ok())
                .and_then(|v| v["details"].as_bool())
                .unwrap_or(false);
            let cfg = serde_json::json!({"key_id": key_id, "team_id": team, "topic": topic, "details": details});
            std::fs::write(&cfg_path, serde_json::to_vec_pretty(&cfg)?)?;
            std::fs::set_permissions(&cfg_path, std::fs::Permissions::from_mode(0o600))?;
            println!(
                "installed key {key_id} for team {team} ({})",
                dest.display()
            );
            println!(
                "you can delete {} now if you keep a backup elsewhere",
                key.display()
            );
            print_status(call(Request::PushReload)?)?;
        }
        PushCmd::Status => print_status(call(Request::PushStatus)?)?,
        PushCmd::Relay { url } => {
            print_status(call(Request::PushRelay { url })?)?;
        }
        PushCmd::Test => {
            let Response::PushResults { results } = call(Request::PushTest)? else {
                bail!("unexpected response");
            };
            if results.is_empty() {
                println!("nothing sent: push is off or no phone has registered");
            }
            for (id, r) in results {
                println!("{}  {r}", &id[id.len().saturating_sub(8)..]);
            }
        }
        PushCmd::Details { state } => {
            let on = match state.as_str() {
                "on" => true,
                "off" => false,
                _ => bail!("use `on` or `off`"),
            };
            let (path, mut cfg) = if cfg_path.exists() {
                let cfg: serde_json::Value = serde_json::from_slice(&std::fs::read(&cfg_path)?)?;
                (cfg_path, cfg)
            } else {
                anyhow::ensure!(
                    paths.data_dir.join(styr_core::paths::FCM_KEY_FILE).exists(),
                    "direct push is not set up"
                );
                (
                    paths.data_dir.join(styr_core::paths::FCM_DETAILS_FILE),
                    serde_json::json!({}),
                )
            };
            cfg["details"] = on.into();
            std::fs::write(path, serde_json::to_vec_pretty(&cfg)?)?;
            print_status(call(Request::PushReload)?)?;
        }
    }
    Ok(())
}

/// `styr brief`: the morning brief.
fn brief(hours: Option<u32>, json: bool) -> Result<()> {
    let since_ms = hours.map(|h| styr_core::event::now_ms() - i64::from(h) * 3600 * 1000);
    let Response::MorningBrief { brief } = call_with_timeout(
        Request::MorningBrief {
            since_ms,
            include_mail: mail::caller().is_none(),
        },
        Some(std::time::Duration::from_secs(20)),
    )? else {
        anyhow::bail!("unexpected reply from styrd");
    };
    if json {
        println!("{}", serde_json::to_string_pretty(&brief)?);
    } else {
        print!("{}", brief_text(&brief, styr_core::event::now_ms()));
    }
    Ok(())
}

fn brief_text(b: &styr_core::morning::MorningBrief, now_ms: i64) -> String {
    use std::fmt::Write;
    let mut out = String::new();
    let _ = writeln!(
        out,
        "Morning brief, the last {}: {}",
        ago(now_ms - b.since_ms),
        b.headline()
    );
    if !b.worked.is_empty() {
        let _ = writeln!(out, "\nWorked");
        for w in &b.worked {
            let place = [w.folder.as_deref(), w.title.as_deref()]
                .into_iter()
                .flatten()
                .collect::<Vec<_>>()
                .join(" · ");
            let state = if w.running { "running" } else { "ended" };
            let turns = if w.turns == 1 {
                "1 turn".to_owned()
            } else {
                format!("{} turns", w.turns)
            };
            let _ = writeln!(out, "  {} {place} ({turns}, {state})", w.agent.as_str());
            if let Some(o) = &w.outcome {
                let _ = writeln!(out, "    {o}");
            }
            if !w.files.is_empty() {
                let _ = writeln!(out, "    files: {}", w.files.join(", "));
            }
        }
    }
    if !b.waiting.is_empty() {
        let _ = writeln!(out, "\nWaiting for you");
        for w in &b.waiting {
            let kind = match w.kind {
                styr_core::morning::WaitingKind::Approval => "approval",
                styr_core::morning::WaitingKind::Question => "question",
                styr_core::morning::WaitingKind::Deck => "deck",
            };
            let detail = w
                .detail
                .as_deref()
                .map(|d| format!(": {d}"))
                .unwrap_or_default();
            let _ = writeln!(
                out,
                "  {kind:<9} {}{detail} ({} ago)",
                w.title,
                ago(now_ms - w.since_ms)
            );
        }
    }
    if !b.mail.is_empty() {
        let _ = writeln!(out, "\nMail that needs you");
        for message in &b.mail {
            let from = mail::from(message);
            let age = ago(now_ms - message.received_ms);
            let _ = writeln!(out, "  {from} · {} ({age} ago)\n    {}", message.subject, message.id);
        }
    }
    if !b.tasks.is_empty() {
        let _ = writeln!(out, "\nHuman tasks");
        for task in &b.tasks {
            let overdue = if task.due_ms.is_some_and(|due| due <= now_ms) { " (overdue)" } else { "" };
            let _ = writeln!(out, "  {}  {} ({}/{} answered){overdue}", task.id, task.title, task.answered, task.total);
        }
    }
    if !b.jobs.is_empty() {
        let _ = writeln!(out, "\nJobs");
        for r in &b.jobs {
            let _ = writeln!(out, "  {} · {}", r.repo_name, jobs::run_line(r, now_ms));
        }
    }
    if !b.shift.is_empty() {
        let _ = writeln!(out, "\nNight shift");
        for g in &b.shift {
            let _ = writeln!(out, "  {:<8} {}", g.state.word(), g.goal);
            if let Some(report) = &g.report {
                let _ = writeln!(out, "    {report}");
            }
        }
    }
    if !b.nights.is_empty() {
        let _ = writeln!(out, "\nNights");
        for n in &b.nights {
            let _ = writeln!(
                out,
                "  {} ({} ago): `styr night report {}`",
                n.headline,
                ago(now_ms - n.finished_ms),
                n.id
            );
        }
    }
    if !b.broke.is_empty() {
        let _ = writeln!(out, "\nBroke");
        for x in &b.broke {
            let detail = x
                .detail
                .as_deref()
                .map(|d| format!(": {d}"))
                .unwrap_or_default();
            let _ = writeln!(out, "  {}{detail}", x.title);
        }
    }
    out
}

/// `styr agents`: versions, checks, recent updates and unread-menu captures.
/// "claude", "codex", "agy" (or "antigravity").
/// `--size`, `--model`, `--effort` on `styr new` and `styr ask`.
#[derive(clap::Args, Debug, Default)]
struct SizeArgs {
    /// How big the task is: small (a lookup, a rename, a one-file fix), medium (a
    /// feature in a few files), large (design, a tricky bug, a wide refactor), or
    /// auto (guessed roughly from the prompt). Picks the agent's model and effort
    /// (`styr config sizes`).
    #[arg(long)]
    size: Option<styr_core::size::SizeAsk>,
    /// A model by name (the agent's own, e.g. opus); wins over --size.
    #[arg(long)]
    model: Option<String>,
    /// A reasoning effort by name (low, medium, high, …); wins over --size.
    #[arg(long)]
    effort: Option<String>,
}

fn parse_agent(s: &str) -> Result<AgentKind> {
    match s {
        "agy" => Ok(AgentKind::Antigravity),
        other => other.parse().map_err(|e| anyhow::anyhow!("{e}")),
    }
}

fn budget() -> Result<styr_core::budget::Budget> {
    match call(Request::Budget)? {
        Response::Budget { budget } => Ok(budget),
        _ => bail!("unexpected reply from styrd (is it older than this styr?)"),
    }
}

/// `styr usage`: one line per agent.
fn usage(json: bool) -> Result<()> {
    let b = budget()?;
    if json {
        // Additive: each agent also gets `weekly_per_day` (share of the week to spend per day).
        let mut v = serde_json::to_value(&b)?;
        if let Some(list) = v.get_mut("agents").and_then(|l| l.as_array_mut()) {
            for (j, a) in list.iter_mut().zip(&b.agents) {
                if let (Some(p), Some(o)) = (a.weekly_pace(b.at_ms), j.as_object_mut()) {
                    o.insert("weekly_per_day".into(), p.per_day.into());
                }
            }
        }
        println!("{}", serde_json::to_string_pretty(&v)?);
        return Ok(());
    }
    for a in &b.agents {
        let tag = match (a.installed, a.verified) {
            (false, _) => " (not seen)",
            (true, false) => " (not verified)",
            _ => "",
        };
        let pace = a
            .weekly_pace(b.at_ms)
            .map(|p| format!(" · {}%/day of the week to spend", (p.per_day * 100.0).round()))
            .unwrap_or_default();
        println!(
            "{:<7}{}{pace}{tag}",
            a.agent,
            a.line(b.at_ms, audit::local_time)
        );
        if let Some(f) = a.weekly_forecast(b.at_ms) {
            println!(
                "       {}",
                f.sentence(
                    match a.agent.as_str() {
                        "claude" => "Claude",
                        "codex" => "Codex",
                        other => other,
                    },
                    audit::local_weekday_time
                )
            );
        }
        if let Some(o) = a.out.as_ref() {
            println!(
                "       said: {} [{}, {}]",
                o.message,
                o.source,
                styr_core::budget::age(b.at_ms - o.seen_at_ms)
            );
        }
    }
    Ok(())
}

fn agents(json: bool) -> Result<()> {
    let Response::Agents {
        agents,
        updates,
        watch,
        checking,
    } = call(Request::Agents)?
    else {
        anyhow::bail!("unexpected reply from styrd");
    };
    let captures = unread_menus::list();
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "agents": agents,
                "updates": updates,
                "watch": watch,
                "checking": checking,
                "unread_menus": captures,
            }))?
        );
        return Ok(());
    }
    if agents.is_empty() {
        println!("No agent seen yet: versions show up once an agent runs with Styrman's hooks.");
    }
    for a in &agents {
        let state = if checking == Some(a.agent) {
            "checking now".to_owned()
        } else if a.verified {
            "verified".to_owned()
        } else {
            "not verified".to_owned()
        };
        println!("{:<12} {:<12} {state}", a.agent.as_str(), a.version);
        if let Some(c) = &a.last_check {
            let when = ago_at(c.at_ms);
            let how = if c.automatic { "automatic" } else { "by hand" };
            if c.ok {
                println!(
                    "             last check {} ({how}, {when}): works",
                    c.version
                );
            } else {
                println!(
                    "             last check {} ({how}, {when}): {}",
                    c.version,
                    c.failures.join("; ")
                );
            }
        }
    }
    if !updates.is_empty() {
        println!("\nRecent updates:");
        for u in updates.iter().rev().take(5) {
            println!(
                "  {} {} → {} ({})",
                u.agent.as_str(),
                u.from,
                u.to,
                ago_at(u.at_ms)
            );
        }
    }
    println!(
        "\nAutomatic check of new versions: {} (styr config agent-watch on|all|off)",
        watch.as_str()
    );
    if !captures.is_empty() {
        println!("\nMenus Styrman couldn't read (see the guide to turn one into a test):");
        for p in &captures {
            println!("  {}", p.display());
        }
    }
    Ok(())
}

fn ago_at(at_ms: i64) -> String {
    format!("{} ago", ago(styr_core::event::now_ms() - at_ms))
}

fn print_auto_helpers_status() -> Result<()> {
    if let Ok(Response::AutoHelpers { enabled }) =
        client().call(&Request::AutoHelpers { enabled: None })
    {
        stdout_line(format_args!(
            "auto-helpers: {}",
            if enabled { "on" } else { "off" }
        ))?;
    }
    Ok(())
}

fn goal_permit_text(permit: Option<&styr_core::phone::GoalPermit>) -> &'static str {
    use styr_core::phone::GoalPermitState as S;
    match permit.map(|p| p.state) {
        None => "This goal has no permit.",
        Some(S::Proposed) => {
            "Asked the owner. The answer comes as a message; helpers started before it ask as usual."
        }
        Some(S::Granted) => "Granted: Claude helpers started with --worktree work under it, and Codex helpers in their own sandbox (no network). agy helpers ask as usual.",
        Some(_) => "The goal permit has ended; helpers ask as usual.",
    }
}

fn dollar_cents(value: &str) -> std::result::Result<i64, String> {
    let invalid = || "enter a positive USD amount with up to two decimal places".to_owned();
    let (whole, fraction) = value.split_once('.').unwrap_or((value, ""));
    if !whole.bytes().all(|c| c.is_ascii_digit())
        || !fraction.bytes().all(|c| c.is_ascii_digit())
        || fraction.len() > 2
    {
        return Err(invalid());
    }
    let dollars: i64 = if whole.is_empty() {
        0
    } else {
        whole.parse().map_err(|_| invalid())?
    };
    let cents = match fraction.len() {
        0 => 0,
        1 => fraction.parse::<i64>().map_err(|_| invalid())? * 10,
        _ => fraction.parse().map_err(|_| invalid())?,
    };
    dollars
        .checked_mul(100)
        .and_then(|d| d.checked_add(cents))
        .filter(|&amount| amount > 0)
        .ok_or_else(invalid)
}

fn display_dollars(cents: i64) -> String {
    format!("${}.{:02}", cents / 100, cents % 100)
}

fn goal_budget_edit(
    value: Option<&str>,
    rest: &[String],
) -> Result<Option<styr_core::ipc::GoalBudgetEdit>> {
    use styr_core::ipc::GoalBudgetEdit;
    let edit = match (value, rest) {
        (None, []) => None,
        (Some("reset"), []) => Some(GoalBudgetEdit::Reset),
        (Some("reserve"), [pct]) => {
            let pct = pct
                .parse::<u8>()
                .ok()
                .filter(|&x| x <= 100)
                .context("enter a reserve between 0 and 100 percent")?;
            Some(GoalBudgetEdit::Reserve(pct))
        }
        (Some(size @ ("small" | "medium" | "large")), [dollars]) => Some(GoalBudgetEdit::Limit {
            size: size.parse().map_err(anyhow::Error::msg)?,
            cents: dollar_cents(dollars).map_err(anyhow::Error::msg)?,
        }),
        _ => bail!(
            "usage: styr config goal-budget [small|medium|large <dollars>|reserve <pct>|reset]"
        ),
    };
    Ok(edit)
}

/// `styr config <key> [value]`.
fn config(key: &str, value: Option<&str>, rest: &[String], stats: bool) -> Result<()> {
    match key {
        "goal-budget" => {
            let edit = goal_budget_edit(value, rest)?;
            let Response::GoalBudgetConfig { defaults } = call(Request::GoalBudgetConfig { edit })?
            else {
                bail!("unexpected response");
            };
            for size in styr_core::size::TaskSize::ALL {
                println!("{size} {}", display_dollars(defaults.limit(size)));
            }
            println!("reserve {}%", defaults.reserve_percent);
            Ok(())
        }
        "auto-helpers" => {
            let enabled = match (value, rest) {
                (None, []) => None,
                (Some("on"), []) => Some(true),
                (Some("off"), []) => Some(false),
                _ => bail!("usage: styr config auto-helpers [on|off]"),
            };
            let Response::AutoHelpers { enabled } = call(Request::AutoHelpers { enabled })? else {
                bail!("unexpected response");
            };
            println!("auto-helpers: {}", if enabled { "on" } else { "off" });
            Ok(())
        }
        "tasks" => {
            ensure!(
                value == Some("agents-to-people"),
                "usage: styr config tasks agents-to-people [on|off]"
            );
            let enabled = match rest {
                [] => None,
                [v] if v == "on" => Some(true),
                [v] if v == "off" => Some(false),
                _ => bail!("expected on or off"),
            };
            ensure!(
                enabled.is_none() || launch_id().is_none(),
                "change routing from the owner's shell, not an agent"
            );
            let Response::HumanTaskRouting { enabled } = call(Request::HumanTaskRouting {
                enabled,
                launch_id: launch_id(),
            })?
            else {
                bail!("unexpected response");
            };
            println!(
                "tasks agents-to-people: {}",
                if enabled { "on" } else { "off" }
            );
            Ok(())
        }

        "review" => {
            let (large_lines, on_apply) = match (value, rest) {
                (None | Some("show"), []) => (None, None),
                (Some("large-lines"), [n]) => (Some(n.parse()?), None),
                (Some("on_apply"), [enabled]) => (None, Some(enabled.parse::<bool>()?)),
                _ => bail!("usage: styr config review [large-lines VALUE | on_apply true|false]"),
            };
            let Response::ReviewConfig {
                large_lines,
                on_apply: enabled,
            } = call(Request::ReviewConfig { large_lines, on_apply })?
            else {
                bail!("unexpected response");
            };
            ensure!(
                on_apply.is_none_or(|requested| requested == enabled),
                "review on_apply was not saved; check the daemon version"
            );
            println!("Escalate above {large_lines} changed lines");
            println!("Review on Apply: {enabled}");
            Ok(())
        }
        "usage" => {
            // Each pair is one setting for the daemon (`styr config usage gear eco`,
            // `keep 25 15 18:00`: keep 25% of Claude and 15% of Codex free until 18:00).
            if value == Some("keep") {
                let rule = match rest {
                    [off] if off == "off" => None,
                    [claude, codex, until] => {
                        let pct = |s: &String| {
                            s.trim_end_matches('%')
                                .parse::<u8>()
                                .ok()
                                .filter(|p| *p <= 100)
                                .context("percent between 0 and 100")
                        };
                        let (h, m) = until
                            .split_once(':')
                            .and_then(|(h, m)| Some((h.parse::<i32>().ok()?, m.parse::<i32>().ok()?)))
                            .filter(|(h, m)| (0..24).contains(h) && (0..60).contains(m))
                            .context("time as HH:MM")?;
                        let now = styr_core::event::now_ms() / 1000;
                        let at = audit::next_local_clock(h, m, now).context("cannot read the clock")?;
                        Some(styr_core::budget::FreeRule {
                            claude_percent: pct(claude)?,
                            codex_percent: pct(codex)?,
                            until_ms: at * 1000,
                        })
                    }
                    _ => bail!("expected `styr config usage keep CLAUDE% CODEX% HH:MM` or `keep off`"),
                };
                let Response::UsageConfig { settings } = call(Request::UsageKeep { rule })? else {
                    bail!("unexpected response");
                };
                match settings.free {
                    Some(r) => println!(
                        "Keeping {}% of Claude and {}% of Codex free until {}",
                        r.claude_percent, r.codex_percent, audit::local_time(r.until_ms)
                    ),
                    None => println!("No keep-free rule"),
                }
                return Ok(());
            }
            let sets: Vec<(String, u32)> = match (value, rest) {
                (None, []) => vec![],
                (Some("gear"), [mode]) => {
                    let mode = styr_core::budget::GearMode::parse(mode)
                        .context("gear is normal, eco or auto")?;
                    vec![("gear".into(), mode as u32)]
                }
                (Some(name @ ("reserve" | "wait-minutes" | "timeout-minutes")), [value]) => {
                    vec![(name.to_owned(), value.parse()?)]
                }
                _ => bail!(
                    "expected `styr config usage [reserve|wait-minutes|timeout-minutes VALUE | gear normal|eco|auto | keep CLAUDE% CODEX% HH:MM | keep off]`"
                ),
            };
            // One request per setting; an empty list is a plain read.
            let mut requests: Vec<Option<(String, u32)>> = sets.into_iter().map(Some).collect();
            if requests.is_empty() {
                requests.push(None);
            }
            let mut settings = None;
            for set in requests {
                let Response::UsageConfig { settings: s } = call(Request::UsageConfig { set })?
                else {
                    bail!("unexpected response");
                };
                settings = Some(s);
            }
            let settings = settings.context("no reply from styrd")?;
            println!("Claude weekly reserve threshold {}%\nWait limit {} min\nDecision timeout {} min",
                settings.reserve_percent, settings.wait_minutes, settings.timeout_minutes);
            println!("Gear {}", settings.gear.as_str());
            if let Some(rule) = settings.free.filter(|r| r.until_ms > styr_core::event::now_ms()) {
                println!(
                    "Keeping {}% of Claude and {}% of Codex free until {}",
                    rule.claude_percent,
                    rule.codex_percent,
                    audit::local_time(rule.until_ms)
                );
            }
            Ok(())
        }

        "quiet-hours" => {
            let set = match (value, rest) {
                (None, []) => None,
                (Some(window), []) => Some(window.to_owned()),
                _ => bail!("usage: styr config quiet-hours [22:00-08:00|off]"),
            };
            let Response::QuietHours { text } = call(Request::QuietHours { set })? else {
                bail!("unexpected response");
            };
            println!("{text}");
            Ok(())
        }
        "long-session" => {
            let set = match (value, rest) {
                (None, []) => None,
                (Some(name), [value]) => Some((name.to_owned(), value.clone())),
                (Some("window"), [model, tokens]) => Some((format!("window:{model}"), tokens.clone())),
                _ => bail!("usage: styr config long-session [context-percent|cost-per-turn|large-context-tokens|claude-cache-minutes|codex-cache-minutes VALUE | window MODEL TOKENS]"),
            };
            let Response::LongSessionConfig { text } = call(Request::LongSessionConfig { set })? else {
                bail!("unexpected response");
            };
            print!("{text}");
            Ok(())
        }
        "routing" => {
            let (set, reset) = match (value, rest) {
                (None | Some("show"), []) => (None, false),
                (Some("reset"), []) => (None, true),
                (Some("set"), [kind, agent, model, effort]) => (
                    Some((
                        kind.parse().map_err(anyhow::Error::msg)?,
                        parse_agent(agent)?,
                        model.clone(),
                        effort.clone(),
                    )),
                    false,
                ),
                _ => bail!("usage: styr config routing [show|reset|set KIND AGENT MODEL EFFORT]"),
            };
            let Response::Routing { routing, sizes } = call(Request::Routing {
                set,
                reset,
                bias: None,
            })?
            else {
                bail!("unexpected response")
            };
            print!("{}", routing.text(&sizes));
            println!("Size bias: {}", routing.bias);
            Ok(())
        }
        "sizes" => {
            if value == Some("bias") {
                let bias = match rest {
                    [] => None,
                    [bias] => Some(bias.parse().map_err(anyhow::Error::msg)?),
                    _ => bail!("usage: styr config sizes bias [light|balanced|strong]"),
                };
                let Response::Routing { routing, .. } = call(Request::Routing {
                    set: None,
                    reset: false,
                    bias,
                })?
                else {
                    bail!("unexpected response")
                };
                println!("Size bias: {}", routing.bias);
                return Ok(());
            }
            if stats {
                let Response::SizeStats { stats } = call(Request::SizeStats)? else {
                    anyhow::bail!("unexpected reply from styrd (is it older than this styr?)");
                };
                print!("{}", styr_core::size::stats_text(&stats));
                return Ok(());
            }
            let table = sizes_call(None, None, false)?;
            print!("{}", table.text());
            println!(
                "\nChange one: styr config size <agent> <small|medium|large> <model|default> [effort]"
            );
            Ok(())
        }
        "size" => {
            let edit = size_edit(value, rest)?;
            let table = match edit {
                SizeCmd::Set(e) => sizes_call(Some(e), None, false)?,
                SizeCmd::Reset(None) => sizes_call(None, None, true)?,
                SizeCmd::Reset(Some(a)) => sizes_call(None, Some(a), false)?,
            };
            print!("{}", table.text());
            Ok(())
        }
        "agent-watch" => {
            if let Some(v) = value {
                let mode: styr_core::ipc::AgentWatchMode =
                    v.parse().map_err(|e: String| anyhow::anyhow!(e))?;
                call(Request::SetAgentWatch { mode })?;
            }
            let Response::Agents { watch, .. } = call(Request::Agents)? else {
                anyhow::bail!("unexpected reply from styrd");
            };
            println!(
                "agent-watch: {}",
                match watch {
                    styr_core::ipc::AgentWatchMode::On =>
                        "on (new agent versions are checked; you hear of failures)",
                    styr_core::ipc::AgentWatchMode::All =>
                        "all (new agent versions are checked; you hear of every result)",
                    styr_core::ipc::AgentWatchMode::Off =>
                        "off (new versions only show a warning; check with styr doctor --live --agent <a>)",
                }
            );
            Ok(())
        }
        "brief-time" => {
            let time = value.map(str::to_owned);
            let Response::BriefTime { time } = call(Request::BriefTime { time })? else {
                anyhow::bail!("unexpected reply from styrd");
            };
            match time {
                Some(t) => println!(
                    "brief-time: {t} (a morning brief is pushed then when there's something in it; styr config brief-time off)"
                ),
                None => println!(
                    "brief-time: off (styr config brief-time 08:00 pushes a morning brief daily)"
                ),
            }
            Ok(())
        }
        "screen-glance" => {
            let (device, on) = match (value, rest) {
                (None | Some("list"), []) => (None, false),
                (Some(device), [on]) if on == "on" || on == "off" => {
                    (Some(device.to_owned()), on == "on")
                }
                _ => anyhow::bail!("usage: styr config screen-glance <device-id|list> [on|off]"),
            };
            let Response::ScreenGlanceAccess { devices } =
                call(Request::ScreenGlanceAccess { device, on })?
            else {
                anyhow::bail!("unexpected reply from styrd");
            };
            if devices.is_empty() {
                println!("no paired devices (run `styr pair`)");
            }
            for d in devices {
                println!(
                    "{:<10} {:<24} screen glance {}",
                    &d.id[d.id.len().saturating_sub(8)..],
                    d.name,
                    if d.allowed { "on" } else { "off" },
                );
            }
            Ok(())
        }
        "share-url" => {
            let url = value.map(str::to_owned);
            let Response::ShareUrl { url } = call(Request::ShareUrl { url })? else {
                anyhow::bail!("unexpected reply from styrd");
            };
            match url {
                Some(u) => println!(
                    "share-url: {u} (new deck links use it; styr config share-url off goes back to the sharing device)"
                ),
                None => println!(
                    "share-url: not set (links use the sharing device's address; styr config share-url https://… changes it)"
                ),
            }
            Ok(())
        }
        "my-name" => {
            let name = value.map(str::to_owned);
            let Response::MyName { name } = call(Request::MyName { name })? else {
                anyhow::bail!("unexpected reply from styrd");
            };
            match name {
                Some(n) => println!(
                    "my-name: {n} (on decks that list {n} as a reviewer, your app answers count as theirs; styr config my-name off)"
                ),
                None => println!(
                    "my-name: not set (styr config my-name <name> makes your app answers count on decks that list you as a reviewer)"
                ),
            }
            Ok(())
        }
        other => anyhow::bail!(
            "unknown setting '{other}' (known: agent-watch, auto-helpers, brief-time, goal-budget, my-name, screen-glance, share-url, sizes, size, routing, usage)"
        ),
    }
}

#[derive(Debug, PartialEq)]
enum SizeCmd {
    Set(styr_core::ipc::SizeEdit),
    /// None: every agent.
    Reset(Option<AgentKind>),
}

/// `styr config size <agent> <size> <model> [effort]`, or `<agent|all> reset`.
fn size_edit(agent: Option<&str>, rest: &[String]) -> Result<SizeCmd> {
    const USAGE: &str =
        "usage: styr config size <claude|codex|agy> <small|medium|large> <model|default> [effort]";
    let agent = agent.context(USAGE)?;
    if rest.first().map(String::as_str) == Some("reset") && rest.len() == 1 {
        return Ok(SizeCmd::Reset(match agent {
            "all" => None,
            a => Some(parse_agent(a)?),
        }));
    }
    let [size, model, effort @ ..] = rest else {
        anyhow::bail!(USAGE);
    };
    anyhow::ensure!(effort.len() <= 1, USAGE);
    Ok(SizeCmd::Set(styr_core::ipc::SizeEdit {
        agent: parse_agent(agent)?,
        size: size.parse().map_err(|e: String| anyhow::anyhow!(e))?,
        model: model.clone(),
        effort: effort.first().cloned(),
    }))
}

fn sizes_call(
    set: Option<styr_core::ipc::SizeEdit>,
    reset: Option<AgentKind>,
    reset_all: bool,
) -> Result<styr_core::size::SizeTable> {
    let Response::Sizes { table } = call(Request::Sizes {
        set,
        reset,
        reset_all,
    })?
    else {
        anyhow::bail!("unexpected reply from styrd (is it older than this styr?)");
    };
    Ok(table)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn size_config_arguments() {
        let v = |a: &[&str]| a.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(
            size_edit(Some("claude"), &v(&["small", "sonnet", "low"])).unwrap(),
            SizeCmd::Set(styr_core::ipc::SizeEdit {
                agent: AgentKind::Claude,
                size: styr_core::size::TaskSize::Small,
                model: "sonnet".into(),
                effort: Some("low".into()),
            })
        );
        assert!(matches!(
            size_edit(Some("agy"), &v(&["large", "default"])).unwrap(),
            SizeCmd::Set(e) if e.agent == AgentKind::Antigravity && e.effort.is_none()
        ));
        assert_eq!(
            size_edit(Some("all"), &v(&["reset"])).unwrap(),
            SizeCmd::Reset(None)
        );
        assert_eq!(
            size_edit(Some("codex"), &v(&["reset"])).unwrap(),
            SizeCmd::Reset(Some(AgentKind::Codex))
        );
        assert!(size_edit(None, &[]).is_err());
        assert!(size_edit(Some("claude"), &v(&["huge", "opus"])).is_err());
        assert!(size_edit(Some("claude"), &v(&["small"])).is_err());
        assert!(size_edit(Some("claude"), &v(&["small", "a", "b", "c"])).is_err());
    }

    #[test]
    fn auto_start_prints_the_picked_agent_and_routing_reason() {
        let why = "hands-on-code → codex default model, medium effort";
        assert_eq!(
            auto_pick_line(true, Some(AgentKind::Codex), Some(why)),
            Some(format!("picked codex: {why}"))
        );
        assert_eq!(
            auto_pick_line(false, Some(AgentKind::Codex), Some(why)),
            None
        );
        // Older daemons omit the additive fields.
        assert_eq!(auto_pick_line(true, None, None), None);
    }

    #[test]
    fn goal_budget_config_arguments() {
        use styr_core::ipc::GoalBudgetEdit;
        use styr_core::size::TaskSize;

        for (extra, expected) in [
            (vec![], None),
            (
                vec!["small", "2"],
                Some(GoalBudgetEdit::Limit {
                    size: TaskSize::Small,
                    cents: 200,
                }),
            ),
            (
                vec!["medium", "12.50"],
                Some(GoalBudgetEdit::Limit {
                    size: TaskSize::Medium,
                    cents: 1250,
                }),
            ),
            (
                vec!["large", "6.5"],
                Some(GoalBudgetEdit::Limit {
                    size: TaskSize::Large,
                    cents: 650,
                }),
            ),
            (vec!["reserve", "30"], Some(GoalBudgetEdit::Reserve(30))),
            (vec!["reset"], Some(GoalBudgetEdit::Reset)),
        ] {
            let cli =
                Cli::try_parse_from(["styr", "config", "goal-budget"].into_iter().chain(extra))
                    .unwrap();
            let Cmd::Config {
                key, value, rest, ..
            } = cli.cmd
            else {
                panic!("expected config");
            };
            assert_eq!(key, "goal-budget");
            assert_eq!(goal_budget_edit(value.as_deref(), &rest).unwrap(), expected);
        }
        assert!(goal_budget_edit(Some("reserve"), &["101".into()]).is_err());
        assert!(goal_budget_edit(Some("small"), &["0.001".into()]).is_err());
        assert!(goal_budget_edit(Some("reset"), &["extra".into()]).is_err());
    }

    #[test]
    fn review_command_and_config_arguments() {
        let Cmd::Review { target } = Cli::try_parse_from(["styr", "review", "feature/branch"]).unwrap().cmd else {
            panic!("expected review");
        };
        assert_eq!(target, "feature/branch");
        let Cmd::Config { key, value, rest, .. } =
            Cli::try_parse_from(["styr", "config", "review", "large-lines", "1000"]).unwrap().cmd else {
            panic!("expected config");
        };
        assert_eq!(key, "review");
        assert_eq!(value.as_deref(), Some("large-lines"));
        assert_eq!(rest, ["1000"]);
    }

    #[test]
    fn fresh_cli_and_auto_state_folder() {
        let Cmd::Fresh { session, auto, mode, state, confirm, .. } =
            Cli::try_parse_from(["styr", "fresh", "--auto", "S", "on", "--state", "/tmp/state"]).unwrap().cmd
        else { panic!("fresh command") };
        assert_eq!(session.as_deref(), Some("S"));
        assert!(auto);
        assert_eq!(mode.as_deref(), Some("on"));
        assert_eq!(state, Some("/tmp/state".into()));
        assert!(confirm.is_none());
        assert!(Cli::try_parse_from(["styr", "fresh", "S"]).is_ok());
        assert!(Cli::try_parse_from(["styr", "fresh", "S", "--confirm", "N"]).is_ok());
        assert!(Cli::try_parse_from(["styr", "fresh", "--auto", "S", "off"]).is_ok());
        assert!(Cli::try_parse_from(["styr", "fresh", "--auto", "S"]).is_err());
        let Cmd::Fresh { auto_default, session, .. } =
            Cli::try_parse_from(["styr", "fresh", "--auto-default", "on"]).unwrap().cmd
        else { panic!("fresh command") };
        assert_eq!(auto_default.as_deref(), Some("on"));
        assert!(session.is_none());
        assert!(Cli::try_parse_from(["styr", "fresh", "--auto-default", "maybe"]).is_err());
        assert!(Cli::try_parse_from(["styr", "fresh"]).is_err());
    }

    #[test]
    fn routing_config_arguments_and_auto_provider() {
        for (args, key, value, rest) in [
            (vec!["styr", "config", "routing"], "routing", None, vec![]),
            (vec!["styr", "config", "routing", "set", "drive", "claude", "opus", "medium"], "routing", Some("set"), vec!["drive", "claude", "opus", "medium"]),
            (vec!["styr", "config", "routing", "reset"], "routing", Some("reset"), vec![]),
            (vec!["styr", "config", "sizes", "bias", "light"], "sizes", Some("bias"), vec!["light"]),
        ] {
            let Cmd::Config { key: k, value: v, rest: r, .. } = Cli::try_parse_from(args).unwrap().cmd else {
                panic!("expected config");
            };
            assert_eq!(k, key);
            assert_eq!(v.as_deref(), value);
            assert_eq!(r, rest);
        }
        let Cmd::New { agent, sized, .. } = Cli::try_parse_from(["styr", "new", "auto", "--size", "auto", "fix typo"]).unwrap().cmd else {
            panic!("expected new");
        };
        assert_eq!(agent, "auto");
        assert_eq!(sized.size, Some(styr_core::size::SizeAsk::Auto));
    }

    #[test]
    fn new_takes_allow_api_billing() {
        for (args, expected) in [
            (vec!["styr", "new", "claude"], false),
            (vec!["styr", "new", "claude", "--allow-api-billing"], true),
            (vec!["styr", "new", "claude", "--worktree", "--allow-api-billing"], true),
        ] {
            let Cmd::New { allow_api_billing, .. } = Cli::try_parse_from(args).unwrap().cmd else {
                panic!("expected new");
            };
            assert_eq!(allow_api_billing, expected);
        }
    }

    #[test]
    fn new_and_ask_take_a_size() {
        let cli = Cli::try_parse_from(["styr", "new", "claude", "--size", "small", "fix", "it"]).unwrap();
        let Cmd::New { sized, prompt, .. } = cli.cmd else {
            panic!()
        };
        assert_eq!(sized.size, Some(styr_core::size::SizeAsk::Small));
        assert_eq!(prompt, ["fix", "it"]);
        let cli = Cli::try_parse_from([
            "styr", "ask", "codex", "--size", "auto", "--model", "gpt-x", "why?",
        ])
        .unwrap();
        let Cmd::Ask { sized, .. } = cli.cmd else {
            panic!()
        };
        assert_eq!(sized.size, Some(styr_core::size::SizeAsk::Auto));
        assert_eq!(sized.model.as_deref(), Some("gpt-x"));
        assert!(Cli::try_parse_from(["styr", "new", "claude", "--size", "huge"]).is_err());
    }

    #[test]
    fn new_ladder_and_show_session_parse() {
        let cli = Cli::try_parse_from([
            "styr",
            "new",
            "claude",
            "--ladder",
            "--stuck-minutes",
            "7",
            "--base",
            "main",
            "fix typo",
        ])
        .unwrap();
        assert!(matches!(
            cli.cmd,
            Cmd::New {
                ladder: true,
                stuck_minutes: Some(7),
                base: Some(_),
                ..
            }
        ));
        assert!(
            Cli::try_parse_from([
                "styr",
                "new",
                "claude",
                "--ladder",
                "--stuck-minutes",
                "0",
                "fix"
            ])
            .is_err()
        );
        assert!(
            matches!(Cli::try_parse_from(["styr", "show", "--session", "S"]).unwrap().cmd, Cmd::Show { files, .. } if files.is_empty())
        );
    }

    #[test]
    fn context_commands_parse() {
        let cli = Cli::try_parse_from([
            "styr", "new", "claude", "--pack", "--area", "src", "fix", "it",
        ])
        .unwrap();
        let Cmd::New {
            pack, area, prompt, ..
        } = cli.cmd
        else {
            panic!()
        };
        assert!(pack);
        assert_eq!(area.as_deref(), Some("src"));
        assert_eq!(prompt, ["fix", "it"]);
        let cli = Cli::try_parse_from(["styr", "pack", ".", "--area", "daemon"]).unwrap();
        assert!(matches!(cli.cmd, Cmd::Pack { area: Some(a), .. } if a == "daemon"));
        let cli = Cli::try_parse_from(["styr", "notes", "handoff", "session"]).unwrap();
        assert!(
            matches!(cli.cmd, Cmd::Notes { action: Some(NotesCmd::Handoff { session }) } if session == "session")
        );
    }

    #[test]
    fn brief_prints_three_sections() {
        use styr_core::morning::*;
        let now = 100 * 3600 * 1000;
        let b = MorningBrief {
            since_ms: now - 16 * 3600 * 1000,
            until_ms: now,
            worked: vec![BriefWork {
                session: "s".into(),
                agent: styr_core::ids::AgentKind::Codex,
                folder: Some("styrman".into()),
                title: Some("Fix push".into()),
                turns: 3,
                outcome: Some("All tests pass.".into()),
                files: vec!["src/push.rs".into()],
                running: false,
                last_ms: now,
            }],
            waiting: vec![BriefWaiting {
                kind: WaitingKind::Approval,
                session: Some("s".into()),
                deck: None,
                title: "styrman · Fix push".into(),
                detail: Some("Run `cargo test`".into()),
                since_ms: now - 2 * 3600 * 1000,
            }],
            broke: vec![],
            jobs: vec![],
            nights: vec![],
            tasks: vec![],
            mail: vec![],
            shift: vec![],
        };
        let text = brief_text(&b, now);
        assert!(
            text.starts_with("Morning brief, the last 16h: 1 session worked, 1 waiting for you\n"),
            "{text}"
        );
        assert!(text.contains("  codex styrman · Fix push (3 turns, ended)\n    All tests pass.\n    files: src/push.rs\n"), "{text}");
        assert!(
            text.contains("  approval  styrman · Fix push: Run `cargo test` (2h ago)"),
            "{text}"
        );
        assert!(!text.contains("Broke"));

        let b = MorningBrief {
            mail: vec![MailNeed {
                account: "outlook:owner@example.test".into(),
                from_name: "Sofia".into(),
                from_address: "sofia@example.test".into(),
                subject: "Can you review this?".into(),
                received_ms: now - 60_000,
                id: "outlook:owner@example.test:message".into(),
            }],
            ..b
        };
        let text = brief_text(&b, now);
        assert!(text.contains("1 email needs you"));
        assert!(text.contains("Mail that needs you\n  Sofia <sofia@example.test> · Can you review this? (1m ago)"));
        assert!(text.contains("outlook:owner@example.test:message"));
    }

    #[test]
    fn team_lists_print_json() {
        for args in [
            &["styr", "people", "--json"][..],
            &["styr", "workspace", "--json"],
            &["styr", "rules", "workspace", "harbor", "list", "--json"],
        ] {
            assert!(Cli::try_parse_from(args).is_ok(), "{args:?}");
        }
    }

    #[test]
    fn mail_commands_parse() {
        let cli = Cli::try_parse_from(["styr", "mail", "search", "subject:invoice"]).unwrap();
        assert!(matches!(
            cli.cmd,
            Cmd::Mail { action: mail::MailCmd::Search { limit: 20, account: None, .. } }
        ));
        for args in [
            &["styr", "mail", "add", "gmail", "--client-id", "id", "--client-secret-file", "/tmp/gmail-secret"][..],
            &["styr", "mail", "add", "outlook", "--client-id", "id", "--tenant", "org"],
            &["styr", "mail", "list"],
            &["styr", "mail", "remove", "gmail:person@example.test"],
            &["styr", "mail", "read", "gmail:person@example.test:message", "--json"],
        ] {
            assert!(Cli::try_parse_from(args).is_ok(), "{args:?}");
        }
        assert!(Cli::try_parse_from([
            "styr", "mail", "add", "gmail", "--client-id", "id", "--client-secret", "secret",
        ]).is_err());
    }

    #[test]
    fn night_explore_commands_parse() {
        for args in [
            &["styr", "night", "new", "--explore", "wide"][..],
            &["styr", "night", "confirm", "01J", "2"],
            &["styr", "night", "apply", "01J", "1"],
            &["styr", "night", "discard", "01J", "3", "--dead-end"],
        ] {
            assert!(Cli::try_parse_from(args).is_ok(), "{args:?}");
        }
        assert!(Cli::try_parse_from(["styr", "night", "confirm", "01J", "x"]).is_err());
    }

    #[test]
    fn answers_cli_lists_and_forgets() {
        assert!(matches!(
            Cli::try_parse_from(["styr", "answers"]).unwrap().cmd,
            Cmd::Answers { action: None }
        ));
        assert!(matches!(
            Cli::try_parse_from(["styr", "answers", "list"]).unwrap().cmd,
            Cmd::Answers { action: Some(AnswersCmd::List) }
        ));
        assert!(matches!(
            Cli::try_parse_from(["styr", "answers", "forget", "2"]).unwrap().cmd,
            Cmd::Answers { action: Some(AnswersCmd::Forget { number: 2 }) }
        ));
        assert!(Cli::try_parse_from(["styr", "answers", "forget"]).is_err());
    }

    #[test]
    fn push_setup_accepts_one_provider_key() {
        assert!(Cli::try_parse_from(["styr", "push", "setup", "AuthKey_ABC.p8"]).is_ok());
        assert!(Cli::try_parse_from(["styr", "push", "setup", "--fcm", "firebase.json"]).is_ok());
        assert!(Cli::try_parse_from(["styr", "push", "setup"]).is_err());
        assert!(
            Cli::try_parse_from([
                "styr",
                "push",
                "setup",
                "AuthKey_ABC.p8",
                "--fcm",
                "firebase.json"
            ])
            .is_err()
        );
    }

    #[test]
    fn health_cli_accepts_plain_and_json_output() {
        assert!(matches!(
            Cli::try_parse_from(["styr", "health"]).unwrap().cmd,
            Cmd::Health { json: false }
        ));
        assert!(matches!(
            Cli::try_parse_from(["styr", "health", "--json"]).unwrap().cmd,
            Cmd::Health { json: true }
        ));
    }

    #[test]
    fn notes_cli_parses_add_rm_and_propose() {
        assert!(matches!(
            Cli::try_parse_from(["styr", "notes"]).unwrap().cmd,
            Cmd::Notes { action: None }
        ));
        assert!(matches!(
            Cli::try_parse_from(["styr", "notes", "add", "use", "fixtures", "--global", "--pin"]).unwrap().cmd,
            Cmd::Notes { action: Some(NotesCmd::Add { text, global: true, pin: true, dir: None }) }
                if text.join(" ") == "use fixtures"
        ));
        assert!(matches!(
            Cli::try_parse_from(["styr", "notes", "rm", "2"])
                .unwrap()
                .cmd,
            Cmd::Notes {
                action: Some(NotesCmd::Rm { number: 2, .. })
            }
        ));
        assert!(matches!(
            Cli::try_parse_from(["styr", "notes", "propose", "Never run hook_e2e"]).unwrap().cmd,
            Cmd::Notes { action: Some(NotesCmd::Propose { text, session: None }) }
                if text == ["Never run hook_e2e"]
        ));
        assert!(Cli::try_parse_from(["styr", "notes", "propose"]).is_err());
        // `styr rules` keeps working.
        assert!(matches!(
            Cli::try_parse_from(["styr", "rules"]).unwrap().cmd,
            Cmd::Rules { action: None }
        ));
    }

    #[test]
    fn work_set_accepts_an_outline_by_itself() {
        for text in ["a; b; c", ""] {
            let cli = Cli::try_parse_from(["styr", "work", "set", "2", "--outline", text]).unwrap();
            assert!(matches!(
                cli.cmd,
                Cmd::Work { action: Some(WorkCmd::Set { outline: Some(value), .. }), .. }
                    if value == text
            ));
        }
    }

    #[test]
    fn ideas_cli_accepts_a_folder_for_add_and_done() {
        assert!(matches!(
            Cli::try_parse_from(["styr", "work", "set", "2", "--stage", "needs-you", "--note", "x"]).unwrap().cmd,
            Cmd::Work {
                action: Some(WorkCmd::Set { item, stage: Some(styr_core::work::WorkStage::NeedsYou), note: Some(note), .. }),
                session: None,
            } if item == "2" && note == "x"
        ));
        assert!(matches!(
            Cli::try_parse_from(["styr", "work", "add", "Feature", "--session", "01ABC"]).unwrap().cmd,
            Cmd::Work { action: Some(WorkCmd::Add { title, .. }), session: Some(s) }
                if title == "Feature" && s == "01ABC"
        ));
        assert!(Cli::try_parse_from(["styr", "work", "set", "1", "--stage", "done"]).is_err());
        assert!(matches!(
            Cli::try_parse_from(["styr", "ideas"]).unwrap().cmd,
            Cmd::Ideas { action: None }
        ));
        assert!(matches!(
            Cli::try_parse_from(["styr", "ideas", "add", "new idea", "-C", "repo"]).unwrap().cmd,
            Cmd::Ideas { action: Some(IdeasCmd::Add { text, dir: Some(dir) }) }
                if text == "new idea" && dir == std::path::Path::new("repo")
        ));
        assert!(matches!(
            Cli::try_parse_from(["styr", "ideas", "done", "2", "-C", "repo"]).unwrap().cmd,
            Cmd::Ideas { action: Some(IdeasCmd::Done { idea, dir: Some(dir) }) }
                if idea == "2" && dir == std::path::Path::new("repo")
        ));
    }

    #[test]
    fn pair_output_includes_mac_link_under_manual_details() {
        let url = "ws://mac.tail.ts.net:4719/v1/ws";
        let code = "ABCDE12345";
        let host = "my-mac";
        let link = styr_core::phone::pair_link(url, code, host);
        let out = format_pair_output(host, url, code, &link, "[QR]");

        let expected_section = format!(
            "Or enter manually in the app:\n\
             \x20\x20address  {url}\n\
             \x20\x20code     ABCDE-12345\n\
             \n\
             {PAIR_LINK_LINE}\n\
             \x20\x20{link}\n\
             \n\
             The code works once and expires in 5 minutes.\n"
        );
        assert!(out.contains(&expected_section), "got:\n{out}");
        assert!(!out.contains("Tailscale was not detected"));

        let local = format_pair_output(host, "ws://127.0.0.1:4719/v1/ws", code, &link, "[QR]");
        assert!(local.contains("Tailscale was not detected"));
    }
}
