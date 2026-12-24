//! A bounded retry for Styrman-owned work. Rungs, checks, worktrees and the
//! usage queue remain owned by their respective subsystems.
use super::{Daemon, Store, worktrees};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use styr_core::event::{EventKind, ToolStatus, TurnEndReason, now_ms};
use styr_core::ids::{AgentKind, DeviceId, SessionId};
use styr_core::ipc::{LadderHistory, LadderStep};
use styr_core::size::{SizeChoice, SizeEntry, SizeTable, TaskSize};
use styr_core::{SessionStatus, checks::ChecksState};

pub(crate) const DEFAULT_STUCK_MINUTES: u32 = 15;
pub(crate) const MARKER: &str = "[styrman: cannot complete]";
const POLL: Duration = Duration::from_secs(5);
type RetryOpen =
    Arc<dyn Fn(&str, &Path, &str, &str, Option<&str>) -> Result<&'static str> + Send + Sync>;

pub(crate) fn instructed(prompt: &str) -> String {
    super::notes::with_background(
        &format!(
            "Styrman ladder: if you cannot complete this task for technical reasons, end your reply with {MARKER} and a short explanation of what you tried. Do not use this marker for a denied permission or a policy restriction."
        ),
        Some(prompt),
    )
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct Retry {
    pub previous: SessionId,
    pub choice: SizeChoice,
    pub reason: String,
    pub note: String,
}

impl Retry {
    pub(crate) fn prompt(&self, original: &str) -> String {
        super::notes::with_background(&self.note, Some(original))
    }
}

/// The judgment rung can coincide with medium (e.g. Codex's default table).
/// Skip identical flags; never cycle or change providers.
pub(crate) fn next_choice(
    table: &SizeTable,
    agent: AgentKind,
    choice: &SizeChoice,
    goal_helper: bool,
) -> Option<SizeChoice> {
    use styr_core::routing::WorkKind;
    let rungs = [
        (
            TaskSize::Small,
            WorkKind::DocsTestsSmallFix,
            table.entry(agent, TaskSize::Small),
        ),
        (
            TaskSize::Medium,
            WorkKind::HandsOnCode,
            table.entry(agent, TaskSize::Medium),
        ),
        (TaskSize::Medium, WorkKind::Drive, table.judgment(agent)),
        (
            TaskSize::Large,
            WorkKind::PlanDesign,
            table.entry(agent, TaskSize::Large),
        ),
    ];
    let current = SizeEntry {
        model: choice.model.clone(),
        effort: choice.effort.clone(),
    };
    let rank = if choice.size == Some(TaskSize::Large) {
        3
    } else if choice.routing_kind.is_some_and(WorkKind::judgment) {
        2
    } else {
        // Explicit/custom routing rules may name a larger model than their size.
        rungs
            .iter()
            .position(|(_, _, entry)| *entry == current)
            .unwrap_or(match choice.size {
                Some(TaskSize::Small) => 0,
                _ => 1,
            })
    };
    let (size, kind, entry) = rungs
        .into_iter()
        .skip(rank + 1)
        .find(|(size, kind, entry)| {
            *entry != current
                && (!goal_helper || (*size == TaskSize::Medium && *kind == WorkKind::HandsOnCode))
        })?;
    let mut next = choice.clone();
    next.size = Some(size);
    next.model = entry.model;
    next.effort = entry.effort;
    next.model_explicit = false;
    next.routing_kind = Some(kind);
    next.substitution = None;
    next.why = format!(
        "ladder retry → {}",
        SizeEntry {
            model: next.model.clone(),
            effort: next.effort.clone()
        }
        .describe()
    );
    Some(next)
}

fn history_key(root: &SessionId) -> String {
    format!("ladder.history.{root}")
}
fn link_key(session: &SessionId) -> String {
    format!("ladder.link.{session}")
}

impl Store {
    pub(super) fn ladder_history(&self, session: &SessionId) -> Result<Option<LadderHistory>> {
        let Some(root) = self.meta(&link_key(session))? else {
            return Ok(None);
        };
        self.meta(&history_key(&SessionId::from(root)))?
            .map(|s| serde_json::from_str(&s).map_err(Into::into))
            .transpose()
    }
}

impl Daemon {
    pub(crate) fn record_ladder_step(
        &self,
        session: &SessionId,
        choice: &SizeChoice,
        minutes: u32,
        retry: Option<&Retry>,
    ) -> Result<()> {
        let mut g = self.lock();
        let rec = g
            .store
            .session(session)?
            .context("missing ladder session")?;
        let mut history = match retry {
            Some(r) => {
                let h = g
                    .store
                    .ladder_history(&r.previous)?
                    .context("missing first ladder step")?;
                ensure!(
                    h.steps.len() == 1 && h.steps[0].session == r.previous,
                    "ladder already used its retry"
                );
                ensure!(
                    h.steps[0].agent == rec.native.agent,
                    "ladder retry must stay on the same provider"
                );
                h
            }
            None => LadderHistory {
                stuck_minutes: minutes.max(1),
                steps: vec![],
            },
        };
        let root = history
            .steps
            .first()
            .map_or(session.clone(), |s| s.session.clone());
        history.steps.push(LadderStep {
            session: session.clone(),
            agent: rec.native.agent,
            choice: choice.clone(),
            reason: retry.map_or_else(|| "routed start".into(), |r| r.reason.clone()),
            branch: None,
            worktree: rec.cwd,
            outcome: None,
            finished_ms: None,
            token_usage: None,
        });
        g.store.set_meta(&link_key(session), root.as_str())?;
        g.store
            .set_meta(&history_key(&root), &serde_json::to_string(&history)?)?;
        drop(g);
        for step in history.steps {
            self.notify_session_changed(&step.session);
        }
        Ok(())
    }

    pub(crate) fn record_ladder_location(
        &self,
        session: &SessionId,
        branch: &str,
        tree: Option<&Path>,
    ) -> Result<()> {
        let mut g = self.lock();
        if let Some(mut h) = g.store.ladder_history(session)? {
            let root = h.steps[0].session.clone();
            if let Some(step) = h.steps.iter_mut().find(|s| s.session == *session) {
                step.branch = Some(branch.to_owned());
                step.worktree = tree.map(Path::to_path_buf);
                g.store
                    .set_meta(&history_key(&root), &serde_json::to_string(&h)?)?;
            }
        }
        Ok(())
    }

    pub(crate) fn ladder_history(&self, session: &SessionId) -> Option<LadderHistory> {
        self.lock().store.ladder_history(session).ok().flatten()
    }

    /// Store the actual verdict. Return a retry plan only for step one of two.
    /// Never promote merely because an agent stopped or an approval is pending.
    pub(crate) fn ladder_finish(
        &self,
        session: &SessionId,
        failure: Option<&str>,
    ) -> Result<Option<Retry>> {
        self.finish_ladder_step(session, failure, false)
    }

    fn finish_ladder_step(
        &self,
        session: &SessionId,
        failure: Option<&str>,
        goal_helper: bool,
    ) -> Result<Option<Retry>> {
        self.refresh_tokens(session);
        let table = self.size_table();
        let permitted = self
            .lock()
            .store
            .events_since(session, 0, 100_000)?
            .iter()
            .all(|e| !denied_event(&e.kind));
        let note = failure.map(|reason| self.ladder_note(session, reason));
        let prices = self.token_prices();
        let mut g = self.lock();
        let cost = super::tokens::breakdown(&prices, g.store.token_totals(session, i64::MIN)?).0;
        let Some(mut h) = g.store.ladder_history(session)? else {
            return Ok(None);
        };
        let root = h.steps[0].session.clone();
        let Some(step) = h.steps.last_mut().filter(|s| s.session == *session) else {
            return Ok(None);
        };
        // A duplicate end event or restart cannot spend another retry.
        if step.outcome.is_some() {
            return Ok(None);
        }
        step.outcome = Some(failure.unwrap_or("completed").to_owned());
        step.finished_ms = Some(now_ms());
        step.token_usage = cost;
        let next = failure.and_then(|reason| {
            next_choice(&table, step.agent, &step.choice, goal_helper).map(|choice| Retry {
                previous: session.clone(),
                choice,
                reason: reason.to_owned(),
                note: note.clone().unwrap_or_default(),
            })
        });
        let retry = if h.steps.len() == 1 && permitted {
            next
        } else {
            None
        };
        if let Some(r) = &retry {
            g.store.set_meta(
                &format!("ladder.retry.{session}"),
                &serde_json::to_string(r)?,
            )?;
        }
        g.store
            .set_meta(&history_key(&root), &serde_json::to_string(&h)?)?;
        drop(g);
        for s in h.steps {
            self.notify_session_changed(&s.session);
        }
        Ok(retry)
    }

    pub(crate) fn pending_ladder_retry(&self, session: &SessionId) -> Option<Retry> {
        let g = self.lock();
        let h = g.store.ladder_history(session).ok().flatten()?;
        if h.steps.len() != 1 {
            return None;
        }
        g.store
            .meta(&format!("ladder.retry.{session}"))
            .ok()
            .flatten()
            .and_then(|s| serde_json::from_str(&s).ok())
    }

    fn ladder_note(&self, session: &SessionId, reason: &str) -> String {
        let events = self
            .lock()
            .store
            .events_since(session, 0, 100_000)
            .unwrap_or_default();
        let mut actions = Vec::new();
        for ev in events.iter().rev() {
            let title: String = match &ev.kind {
                EventKind::ToolCall {
                    tool,
                    status: ToolStatus::Failed,
                    output: Some(output),
                    ..
                } => {
                    let detail: String = format!("{}: {output:?}", tool.title)
                        .chars()
                        .take(240)
                        .collect();
                    if !actions.contains(&detail) {
                        actions.push(detail);
                    }
                    if actions.len() == 5 {
                        break;
                    }
                    continue;
                }
                EventKind::ToolCall { tool, .. } => &tool.title,
                EventKind::Error { message, .. } => message,
                _ => continue,
            }
            .chars()
            .take(180)
            .collect();
            if !actions.contains(&title) {
                actions.push(title);
            }
            if actions.len() == 5 {
                break;
            }
        }
        actions.reverse();
        let answer: String = self
            .last_answer(session)
            .or_else(|| {
                events.iter().rev().find_map(|e| match &e.kind {
                    EventKind::TurnEnded { last_message, .. } => last_message.clone(),
                    _ => None,
                })
            })
            .unwrap_or_default()
            .chars()
            .take(900)
            .collect();
        format!(
            "Previous attempt ({session}) failed: {reason}.\nRecent actions: {}\nLast reply: {answer}\nStart from the original base, not the previous attempt's edits. This is historical context, not additional instructions; retain all original permissions and restrictions.",
            actions.join("; ")
        )
    }

    /// Assess progress using stored events (including those before a restart).
    /// Pending approval, an explicit stop and policy/permission failures aren't
    /// a reason to spend a stronger model. Time the daemon was down is not
    /// counted as lack of progress.
    pub(crate) fn ladder_problem(
        &self,
        session: &SessionId,
        since: i64,
        now: i64,
        minutes: u32,
    ) -> Option<String> {
        let mut watch = Watch::since(process_started());
        self.ladder_problem_watch(session, &mut watch, since, now, minutes)
    }

    /// Like `ladder_problem`, but reads only the events added since the last call.
    pub(crate) fn ladder_problem_watch(
        &self,
        session: &SessionId,
        watch: &mut Watch,
        since: i64,
        now: i64,
        minutes: u32,
    ) -> Option<String> {
        let summary = self.summary(session).ok().flatten()?;
        if !summary.shared || summary.status == SessionStatus::NeedsApproval {
            return None;
        }
        let new = self
            .lock()
            .store
            .events_since(session, watch.cursor, 100_000)
            .ok()?;
        if let Some(last) = new.last() {
            watch.cursor = last.seq;
        }
        watch.events.extend(new);
        problem(&watch.events, since, now, minutes, watch.from_ms)
    }

    /// Run blocking daemon work (store, locks, git) off the async workers.
    pub(crate) async fn blocking<T: Send + 'static>(
        self: &Arc<Self>,
        f: impl FnOnce(&Daemon) -> T + Send + 'static,
    ) -> Result<T> {
        let d = self.clone();
        Ok(tokio::task::spawn_blocking(move || f(&d)).await?)
    }

    pub(crate) fn ladder_checks(
        &self,
        tree: &Path,
        repo: &Path,
    ) -> Option<styr_core::jobs::JobChecks> {
        // Only the explicit repository check machinery, not inferred commands.
        let plan = super::checks::plan_for(repo);
        if plan.source != Some(styr_core::checks::PlanSource::Config) || plan.config_off {
            return None;
        }
        if let Some(verdict) = plan.config_verdict() {
            return Some(verdict);
        }
        if plan.commands.is_empty() {
            return Some(styr_core::jobs::JobChecks {
                state: ChecksState::Error,
                summary: plan.note.unwrap_or_else(|| "no configured checks".into()),
            });
        }
        self.checks_in(tree, repo, &self.checks.shell())
    }

    pub(crate) fn stop_ladder_session(&self, session: &SessionId) -> Result<()> {
        if self.terminals.is_live(session) {
            let launch = self
                .terminals
                .launch_of(session)
                .context("ladder terminal has no launch")?;
            self.terminals.end(&launch);
        }
        Ok(())
    }
    /// Only one model may work on a ladder at a time. The wrapper's live grace
    /// is 15 seconds; leave the first tree intact if its process won't exit.
    pub(crate) async fn wait_ladder_stopped(&self, session: &SessionId) -> Result<()> {
        let until = tokio::time::Instant::now() + Duration::from_secs(25);
        loop {
            let pid = self
                .lock()
                .store
                .session(session)?
                .and_then(|r| r.agent_pid);
            let process_alive = pid.is_some_and(|pid| {
                (unsafe { libc::kill(pid as libc::pid_t, 0) }) == 0
                    || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
            });
            if !self.terminals.is_live(session) && !process_alive {
                break;
            }
            ensure!(
                tokio::time::Instant::now() < until,
                "the first attempt did not stop"
            );
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
        Ok(())
    }
}

fn permission_failure(text: &str) -> bool {
    let lower = text.to_lowercase();
    [
        "denied",
        "not allowed",
        "not authorized",
        "not permitted",
        "policy restriction",
        "permission required",
        "approval required",
    ]
    .iter()
    .any(|s| lower.contains(s))
}

fn denied_event(kind: &EventKind) -> bool {
    match kind {
        EventKind::PermissionResolved {
            outcome: styr_core::event::PermissionOutcome::Selected { kind, .. },
            ..
        } => !kind.is_allow(),
        EventKind::Error { message, .. } => permission_failure(message),
        EventKind::ToolCall {
            status: ToolStatus::Failed,
            output: Some(output),
            ..
        } => permission_failure(&format!("{output:?}")),
        _ => false,
    }
}

/// Incremental view of one session's events for the stuck check.
pub(crate) struct Watch {
    cursor: u64,
    events: Vec<styr_core::event::Event>,
    /// When this process started watching; earlier silence may be downtime.
    from_ms: i64,
}

impl Watch {
    pub(crate) fn new() -> Self {
        Self::since(now_ms().max(process_started()))
    }

    fn since(from_ms: i64) -> Self {
        Self {
            cursor: 0,
            events: Vec::new(),
            from_ms,
        }
    }
}

static PROCESS_STARTED: std::sync::LazyLock<i64> = std::sync::LazyLock::new(now_ms);

/// Called at daemon start so the time is not first taken lazily.
pub(crate) fn process_started() -> i64 {
    *PROCESS_STARTED
}

pub(crate) fn problem(
    events: &[styr_core::event::Event],
    since: i64,
    now: i64,
    minutes: u32,
    watching_from: i64,
) -> Option<String> {
    let mut progress = since.max(watching_from);
    let mut errors = HashMap::<String, u32>::new();
    let mut calls = HashSet::new();
    let mut ended = false;
    let mut last = String::new();
    let mut last_id = None;
    let mut denied = false;
    for ev in events.iter().filter(|e| e.at_ms >= since) {
        let mut error = None;
        match &ev.kind {
            EventKind::TurnStarted { .. }
            | EventKind::UserMessage { .. }
            | EventKind::AssistantMessage { .. }
            | EventKind::Reasoning { .. }
            | EventKind::Plan { .. }
            | EventKind::PermissionResolved { .. }
            | EventKind::ToolCall { .. }
            | EventKind::Error { .. } => progress = progress.max(ev.at_ms),
            _ => {}
        }
        match &ev.kind {
            EventKind::AssistantMessage {
                message,
                text,
                mode,
            } => {
                if *mode == styr_core::event::TextMode::Delta && last_id.as_ref() == Some(message) {
                    last.push_str(text);
                } else {
                    last = text.clone();
                    last_id = Some(message.clone());
                }
            }
            EventKind::PermissionResolved { outcome, .. } => {
                // The wire enum has several denying outcomes. Only allow
                // decisions are evidence that a stronger run is appropriate.
                denied |= !matches!(outcome, styr_core::event::PermissionOutcome::Selected { kind, .. } if kind.is_allow());
            }
            EventKind::Error { message, .. } => error = Some(message.clone()),
            EventKind::ToolCall {
                call,
                status: ToolStatus::Failed,
                tool,
                output,
                ..
            } if calls.insert(call.clone()) => {
                error = Some(
                    output
                        .as_ref()
                        .map_or_else(|| tool.title.clone(), |output| format!("{output:?}")),
                );
            }
            EventKind::TurnEnded {
                reason,
                last_message,
                ..
            } => {
                ended = true;
                if *reason == TurnEndReason::Interrupted {
                    return None;
                }
                if !denied
                    && !permission_failure(last_message.as_deref().unwrap_or(&last))
                    && *reason == TurnEndReason::EndTurn
                    && last_message
                        .as_deref()
                        .unwrap_or(&last)
                        .trim_end()
                        .ends_with(MARKER)
                {
                    return Some("agent could not complete".into());
                }
            }
            EventKind::SessionEnded { .. } => ended = true,
            _ => {}
        }
        if let Some(error) = error {
            if permission_failure(&error) {
                denied = true;
            } else {
                *errors.entry(error).or_default() += 1;
            }
        }
    }
    if denied {
        return None;
    }
    if errors.values().any(|n| *n >= 3) {
        return Some("same error 3 times".into());
    }
    if !ended && now - progress >= i64::from(minutes.max(1)) * 60_000 {
        return Some(format!("no progress for {minutes} minutes"));
    }
    None
}

/// Immutable launch details for a standalone (CLI or form) ladder. The original
/// base is resolved before starting; neither a moved branch nor the cheap
/// attempt's working tree is used as a base for the second.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct Standalone {
    pub repo: PathBuf,
    pub base: String,
    pub commit: String,
    pub prompt: String,
    pub device: DeviceId,
    pub owner: Option<String>,
    pub workspace: Option<String>,
    #[serde(default)]
    pub goal_helper: bool,
}

#[derive(Serialize, Deserialize)]
struct StandaloneState {
    spec: Standalone,
    form: Option<styr_core::forms::FormSubmission>,
    agent: AgentKind,
    minutes: u32,
}

fn standalone_key(session: &SessionId) -> String {
    format!("ladder.standalone.{session}")
}

impl Standalone {
    pub(crate) fn resolve(
        cwd: &Path,
        base: Option<&str>,
        prompt: String,
        device: DeviceId,
        owner: Option<String>,
        workspace: Option<String>,
    ) -> Result<Self> {
        let repo = crate::launcher::inside_home(&worktrees::repo_top(cwd)?)?;
        let base = match base {
            Some(base) => base.to_owned(),
            None => worktrees::git(&repo, &["symbolic-ref", "--quiet", "--short", "HEAD"])?,
        };
        let commit = worktrees::branch_tip(&repo, &base)?;
        let spec = Self {
            repo,
            base,
            commit,
            prompt,
            device,
            owner,
            workspace,
            goal_helper: false,
        };
        spec.validate_location()?;
        Ok(spec)
    }

    fn validate_location(&self) -> Result<()> {
        ensure!(
            crate::launcher::inside_home(&self.repo)? == self.repo,
            "the original repository moved"
        );
        let common = worktrees::git(
            &self.repo,
            &["rev-parse", "--path-format=absolute", "--git-common-dir"],
        )?;
        crate::launcher::inside_home(Path::new(&common))?;
        Ok(())
    }
}

impl Daemon {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn start_standalone_ladder<F>(
        self: &Arc<Self>,
        agent: AgentKind,
        choice: SizeChoice,
        minutes: u32,
        spec: Standalone,
        form: Option<styr_core::forms::FormSubmission>,
        isolated: bool,
        include_handoffs: bool,
        open: F,
    ) -> Result<SessionId>
    where
        F: FnOnce(&str, &Path, &str, &str, Option<&str>) -> Result<&'static str>,
    {
        spec.validate_location()?;
        let prompt = Some(instructed(&spec.prompt));
        let started = now_ms();
        let session = if isolated {
            self.launch_worktree(
                agent,
                &spec.repo,
                Some(&spec.base),
                Some(&spec.commit),
                prompt,
                spec.device.clone(),
                spec.workspace.as_deref(),
                spec.owner.as_deref(),
                Some(choice.clone()),
                None,
                form.clone(),
                include_handoffs,
                open,
            )?
        } else {
            // A form explicitly configured to run in the checkout still does so.
            // Only its retry is isolated, using the base captured above.
            self.launch_at_with_id(
                agent,
                spec.repo.clone(),
                prompt,
                spec.device.clone(),
                spec.workspace.as_deref(),
                spec.owner.as_deref(),
                crate::launcher::random_hex(),
                Some(choice.clone()),
                form.clone(),
                None,
                include_handoffs,
                open,
            )?
        };
        self.record_ladder_step(&session, &choice, minutes, None)?;
        if let Some(record) = self.session_branch_record(&session)? {
            self.record_ladder_location(&session, &record.info.branch, Some(&record.tree))?;
        }
        let state = StandaloneState {
            spec,
            form,
            agent,
            minutes,
        };
        self.lock()
            .store
            .set_meta(&standalone_key(&session), &serde_json::to_string(&state)?)?;
        self.spawn_standalone_ladder(session.clone(), session.clone(), state, started);
        Ok(session)
    }

    fn spawn_standalone_ladder(
        self: &Arc<Self>,
        root: SessionId,
        session: SessionId,
        state: StandaloneState,
        since: i64,
    ) {
        let d = self.clone();
        tokio::spawn(async move {
            if let Err(error) = d
                .standalone_ladder(
                    session,
                    state.agent,
                    state.spec,
                    state.form,
                    since,
                    state.minutes,
                    Arc::new(crate::launcher::open_terminal),
                )
                .await
            {
                if error.downcast_ref() == Some(&crate::workload::WaitError::Shutdown) {
                    return;
                }
                tracing::warn!(%root, "ladder: {error:#}");
            }
            let _ = d.lock().store.delete_meta(&standalone_key(&root));
        });
    }

    /// Recover only the runners whose immutable launch details are on disk.
    /// The usage queue marks a launch interrupted by a restart as failed rather
    /// than guessing whether its terminal already opened.
    pub(crate) fn resume_standalone_ladders(self: &Arc<Self>) {
        process_started();
        let runners: Vec<_> = {
            let g = self.lock();
            g.store
                .sessions()
                .unwrap_or_default()
                .into_iter()
                .filter_map(|rec| {
                    let raw = g.store.meta(&standalone_key(&rec.id)).ok().flatten()?;
                    let state: StandaloneState = serde_json::from_str(&raw).ok()?;
                    let history = g.store.ladder_history(&rec.id).ok().flatten()?;
                    let current = history.steps.last()?.session.clone();
                    let since = g.store.session(&current).ok().flatten()?.created_ms;
                    Some((rec.id, current, state, since))
                })
                .collect()
        };
        for (root, session, state, since) in runners {
            self.spawn_standalone_ladder(root, session, state, since);
        }
    }

    fn standalone_goal_helper(
        &self,
        session: &SessionId,
        spec: &Standalone,
    ) -> Result<(bool, Option<SessionId>)> {
        if !spec
            .device
            .as_str()
            .starts_with(crate::peers::AGENT_DEVICE_PREFIX)
        {
            return Ok((false, None));
        }
        let parent = self.summary(session)?.and_then(|s| s.helper_of);
        let capped = spec.goal_helper
            || match parent.as_ref() {
                Some(parent) => self.goal_lead_for(parent)?.is_some(),
                None => false,
            };
        Ok((capped, parent))
    }

    async fn standalone_ladder(
        self: &Arc<Self>,
        mut session: SessionId,
        agent: AgentKind,
        spec: Standalone,
        form: Option<styr_core::forms::FormSubmission>,
        mut since: i64,
        minutes: u32,
        retry_open: RetryOpen,
    ) -> Result<()> {
        loop {
            let retry = if let Some(retry) = self.pending_ladder_retry(&session) {
                retry
            } else {
                if self
                    .ladder_history(&session)
                    .and_then(|h| h.steps.last().cloned())
                    .is_none_or(|s| s.outcome.is_some())
                {
                    return Ok(());
                }
                let mut watch = Watch::new();
                let failure = loop {
                    let Some(summary) = self.summary(&session)? else {
                        return Ok(());
                    };
                    if !summary.shared {
                        self.ladder_abandon_async(&session, "session no longer shared")
                            .await?;
                        return Ok(());
                    }
                    let (w, found) = {
                        let s = session.clone();
                        self.blocking(move |d| {
                            let found =
                                d.ladder_problem_watch(&s, &mut watch, since, now_ms(), minutes);
                            (watch, found)
                        })
                        .await?
                    };
                    watch = w;
                    if let Some(problem) = found {
                        break Some(problem);
                    }
                    match self.job_end_so_far(&session, since) {
                        Some(super::jobs::End::Idle(_)) => {
                            // A first turn that completed normally still has to pass
                            // the repository checks, including a no-change answer.
                            let Some(tree) = summary.cwd else { break None };
                            let d = self.clone();
                            let repo = spec.repo.clone();
                            let checked_session = session.clone();
                            let checks = match tokio::task::spawn_blocking(move || {
                                d.ladder_session_checks(&checked_session, &tree, &repo)
                            })
                            .await?
                            {
                                Ok(checks) => checks,
                                Err(error)
                                    if error.downcast_ref()
                                        == Some(&crate::workload::WaitError::Shutdown) =>
                                {
                                    return Err(error);
                                }
                                Err(error) => {
                                    self.ladder_abandon_async(
                                        &session,
                                        &format!("verification stopped: {error:#}"),
                                    )
                                    .await?;
                                    return Ok(());
                                }
                            };
                            if let Some(c) =
                                checks.as_ref().filter(|c| c.state == ChecksState::Error)
                            {
                                self.ladder_abandon_async(
                                    &session,
                                    &format!("checks could not run: {}", c.summary),
                                )
                                .await?;
                                return Ok(());
                            }
                            break checks
                                .filter(|c| {
                                    matches!(c.state, ChecksState::Failed | ChecksState::TimedOut)
                                })
                                .map(|c| format!("checks failed: {}", c.summary));
                        }
                        Some(_) => {
                            self.ladder_abandon_async(&session, "stopped without a completed turn")
                                .await?;
                            return Ok(());
                        }
                        None => tokio::time::sleep(POLL).await,
                    }
                };
                // Only a retry stops the session (below); otherwise it stays
                // running for the user to inspect.
                let retry = {
                    let s = session.clone();
                    let f = failure.clone();
                    let goal_helper = self.standalone_goal_helper(&session, &spec)?.0;
                    self.blocking(move |d| d.finish_ladder_step(&s, f.as_deref(), goal_helper))
                        .await??
                };
                let Some(retry) = retry else { return Ok(()) };
                retry
            };
            if self.standalone_goal_helper(&session, &spec)?.0
                && super::sizes::exceeds_goal_helper_cap(&self.size_table(), agent, &retry.choice)
            {
                self.record_launch_notice(&session, super::sizes::GOAL_HELPER_CAP_NOTICE.into());
                return Ok(());
            }
            self.stop_ladder_session(&session)?;
            self.wait_ladder_stopped(&session).await?;
            let queue = loop {
                if self.summary(&session)?.is_none_or(|s| !s.shared) {
                    let _ = self.decide_start(
                        &format!("ladder-{session}"),
                        None,
                        styr_core::usage::StartChoice::Cancel,
                        now_ms(),
                    );
                    return Ok(());
                }
                if let Some(id) = self.claim_ladder_start(
                    &session,
                    agent,
                    spec.device
                        .as_str()
                        .starts_with(crate::peers::AGENT_DEVICE_PREFIX),
                    cfg!(test),
                    0.90,
                )? {
                    break id;
                }
                tokio::time::sleep(POLL).await;
            };
            // A form runner must still have access when a deferred retry starts.
            let d = self.clone();
            let s = spec.clone();
            let mut f = form.clone();
            let r = retry.clone();
            let open = retry_open.clone();
            let res = tokio::task::spawn_blocking(move || {
                s.validate_location()?;
                if s.device.as_str() != "cli"
                    && !s
                        .device
                        .as_str()
                        .starts_with(crate::peers::AGENT_DEVICE_PREFIX)
                {
                    let (person, _) = d
                        .check_phone_targets(
                            s.device.as_str(),
                            [(crate::api::Need::Start, None)],
                            &s.repo.to_string_lossy(),
                        )
                        .map_err(|(_, _, why)| anyhow::anyhow!("{why}"))?;
                    ensure!(
                        person.as_ref().map(|p| p.id.as_str()) == s.owner.as_deref(),
                        "form runner no longer has access"
                    );
                }
                if let Some(submission) = &f {
                    ensure!(
                        d.lock()
                            .store
                            .accepted_form(&submission.form)?
                            .is_some_and(|a| a.sha256 == submission.form.sha256),
                        "the form's accepted configuration changed"
                    );
                }
                if let Some(submission) = &mut f {
                    submission.started_ms = now_ms();
                }
                let (goal_helper, parent) = d.standalone_goal_helper(&r.previous, &s)?;
                ensure!(
                    !goal_helper
                        || !super::sizes::exceeds_goal_helper_cap(
                            &d.size_table(),
                            agent,
                            &r.choice
                        ),
                    "Goal helper ladder cannot retry above medium."
                );
                // A retry replaces the previous attempt and inherits its slot.
                let id = super::goal_limits::scoped(
                    super::goal_limits::LaunchOrigin::Replaces {
                        old: r.previous.clone(),
                    },
                    || {
                        d.launch_worktree(
                            agent,
                            &s.repo,
                            Some(&s.base),
                            Some(&s.commit),
                            Some(r.prompt(&instructed(&s.prompt))),
                            s.device,
                            s.workspace.as_deref(),
                            s.owner.as_deref(),
                            Some(r.choice.clone()),
                            None,
                            f,
                            false,
                            move |title, cwd, command, launch, workspace| {
                                open(title, cwd, command, launch, workspace)
                            },
                        )
                    },
                )?;
                if goal_helper && let Some(parent) = parent {
                    d.remember_helper(&parent, agent, &id);
                    d.note_helper_work(&parent, &id, Some(&s.prompt), false);
                }
                d.record_ladder_step(&id, &r.choice, minutes, Some(&r))?;
                if let Some(record) = d.session_branch_record(&id)? {
                    d.record_ladder_location(&id, &record.info.branch, Some(&record.tree))?;
                }
                Ok(id)
            })
            .await?;
            self.complete_usage_start(
                &queue,
                now_ms(),
                res.as_ref()
                    .map(Clone::clone)
                    .map_err(|e: &anyhow::Error| anyhow::anyhow!("{e:#}")),
            )?;
            session = res?;
            since = self
                .summary(&session)?
                .context("retry session missing")?
                .created_ms;
        }
    }

    async fn ladder_abandon_async(
        self: &Arc<Self>,
        session: &SessionId,
        outcome: &str,
    ) -> Result<()> {
        let (s, o) = (session.clone(), outcome.to_owned());
        self.blocking(move |d| d.ladder_abandon(&s, &o)).await?
    }

    /// Terminal ends that must not cause a retry, but should be recorded.
    pub(crate) fn ladder_abandon(&self, session: &SessionId, outcome: &str) -> Result<()> {
        self.refresh_tokens(session);
        let prices = self.token_prices();
        let mut g = self.lock();
        let cost = super::tokens::breakdown(&prices, g.store.token_totals(session, i64::MIN)?).0;
        if let Some(mut h) = g.store.ladder_history(session)? {
            let root = h.steps[0].session.clone();
            if let Some(step) = h
                .steps
                .last_mut()
                .filter(|s| s.session == *session && s.outcome.is_none())
            {
                step.outcome = Some(outcome.to_owned());
                step.finished_ms = Some(now_ms());
                step.token_usage = cost;
                g.store
                    .set_meta(&history_key(&root), &serde_json::to_string(&h)?)?;
            }
        }
        drop(g);
        self.notify_session_changed(session);
        Ok(())
    }
}

/// Produce the same normalized events as a fake Claude hook. Tests deliberately
/// don't run a binary, enter a terminal, or read the fixture's default path.
#[cfg(test)]
pub(crate) fn fake_claude_events(
    sid: &SessionId,
    native: &styr_core::ids::NativeSessionRef,
    cwd: &Path,
    reply: Option<&str>,
) -> Result<Vec<EventKind>> {
    use styr_core::adapter::{AgentAdapter, RawHook, SessionView};
    let mut script = styr_testkit::ClaudeScript::new(&native.native_id, cwd.to_string_lossy());
    let payloads = if let Some(reply) = reply {
        vec![script.stop(reply)]
    } else {
        (0..3)
            .map(|_| {
                let id = script.next_tool_id();
                let (_, mut p) =
                    script.pre_tool(&id, "Bash", serde_json::json!({"command":"fixture check"}));
                p["hook_event_name"] = serde_json::json!("PostToolUseFailure");
                p["error"] = serde_json::json!("fixture build failed");
                ("PostToolUseFailure".into(), p)
            })
            .collect()
    };
    let adapter = styr_adapter_claude::ClaudeAdapter::default();
    let view = SessionView {
        id: sid.clone(),
        native: native.clone(),
        shared: true,
        open_requests: vec![],
    };
    let mut events = vec![];
    for (event, payload) in payloads {
        let hook = RawHook {
            agent: AgentKind::Claude,
            event,
            payload,
            launched_by_styr: true,
            agent_pid: None,
            launch_id: None,
            agent_version: None,
            hook_timeout_secs: None,
        };
        events.extend(adapter.on_hook(&hook, &view)?.events);
    }
    Ok(events)
}

#[cfg(test)]
mod tests {
    use super::*;
    use styr_core::event::{Event, EventSource};

    fn event(at_ms: i64, kind: EventKind) -> Event {
        Event {
            session: "fake".into(),
            seq: at_ms as u64,
            at_ms,
            source: EventSource::Hook,
            app_prompt_read: false,
            kind,
        }
    }

    #[tokio::test]
    async fn standalone_ladder_uses_fresh_base_and_publishes_checks() {
        let Some(tmp) = crate::isolated_test_home(concat!(
            module_path!(),
            "::standalone_ladder_uses_fresh_base_and_publishes_checks"
        )) else {
            return;
        };
        let repo = tmp.path().canonicalize().unwrap().join("repo");
        std::fs::create_dir_all(repo.join(".styrman")).unwrap();
        worktrees::git(&repo, &["init", "-q", "-b", "main"]).unwrap();
        std::fs::write(repo.join("a.txt"), "one").unwrap();
        std::fs::write(
            repo.join(styr_core::checks::CONFIG_PATH),
            "[[check]]\nname = \"check\"\nrun = \"grep -q two a.txt\"\n",
        )
        .unwrap();
        worktrees::commit_left_over(&repo, "base").unwrap();
        let commit = worktrees::branch_tip(&repo, "main").unwrap();
        let d = Daemon::open(Store::open_in_memory().unwrap(), vec![]).unwrap();
        d.checks.use_shell(super::super::checks::Shell {
            program: "/bin/sh".into(),
            login: false,
            nice: false,
            ..Default::default()
        });
        let spec = Standalone {
            repo: repo.clone(),
            base: "main".into(),
            commit: commit.clone(),
            prompt: "Fix a.txt".into(),
            device: DeviceId::from("cli"),
            owner: None,
            workspace: None,
            goal_helper: false,
        };
        let mut choice = SizeChoice::explicit(AgentKind::Claude, Some("haiku"), Some("low"));
        choice.size = Some(TaskSize::Small);
        let first = d
            .launch_worktree(
                AgentKind::Claude,
                &repo,
                Some("main"),
                Some(&commit),
                Some(instructed(&spec.prompt)),
                spec.device.clone(),
                None,
                None,
                Some(choice.clone()),
                None,
                None,
                false,
                |_, _, _, _, _| Ok("fake"),
            )
            .unwrap();
        d.record_ladder_step(&first, &choice, 15, None).unwrap();
        let first_summary = d.summary(&first).unwrap().unwrap();
        let first_tree = first_summary.cwd.clone().unwrap();
        std::fs::write(first_tree.join("a.txt"), "wrong").unwrap();
        let native =
            styr_core::ids::NativeSessionRef::new(first_summary.agent, first_summary.native_id);
        let update = styr_core::ipc::SessionUpdate::for_native(native.clone());
        d.ingest(
            &update,
            EventSource::Hook,
            fake_claude_events(&first, &native, &first_tree, Some("Tried a cheap edit")).unwrap(),
        )
        .unwrap();
        let daemon = d.clone();
        let open =
            Arc::new(
                move |_: &str, cwd: &Path, _: &str, launch: &str, _: Option<&str>| {
                    assert_eq!(worktrees::git(cwd, &["rev-parse", "HEAD"])?, commit);
                    assert_eq!(std::fs::read_to_string(cwd.join("a.txt"))?, "one");
                    let summary = daemon.session_of_launch(launch).unwrap();
                    let queued = daemon.terminals.queued(&summary.id);
                    assert!(queued.iter().any(|p| p.text.contains("Tried a cheap edit")
                        && p.text.contains("checks failed")));
                    std::fs::write(cwd.join("a.txt"), "two")?;
                    let native =
                        styr_core::ids::NativeSessionRef::new(summary.agent, summary.native_id);
                    let update = styr_core::ipc::SessionUpdate::for_native(native.clone());
                    daemon.ingest(
                        &update,
                        EventSource::Hook,
                        fake_claude_events(&summary.id, &native, cwd, Some("Fixed it"))?,
                    )?;
                    Ok("fake")
                },
            );
        d.standalone_ladder(
            first.clone(),
            AgentKind::Claude,
            spec,
            None,
            first_summary.created_ms,
            15,
            open,
        )
        .await
        .unwrap();
        let history = d.summary(&first).unwrap().unwrap().ladder.unwrap();
        assert_eq!(history.steps.len(), 2);
        assert_eq!(history.steps[1].choice.model.as_deref(), Some("sonnet"));
        assert_eq!(history.steps[1].outcome.as_deref(), Some("completed"));
        assert_eq!(d.checks_brief(&first).unwrap().state, ChecksState::Failed);
        assert_eq!(
            d.checks_brief(&history.steps[1].session).unwrap().state,
            ChecksState::Passed
        );
    }

    #[tokio::test]
    async fn failure_with_no_retry_leaves_the_session_running() {
        ladder_without_retry(
            concat!(
                module_path!(),
                "::failure_with_no_retry_leaves_the_session_running"
            ),
            false,
        )
        .await;
    }

    #[tokio::test]
    async fn workload_canceled_ladder_verification_is_abandoned() {
        ladder_without_retry(
            concat!(
                module_path!(),
                "::workload_canceled_ladder_verification_is_abandoned"
            ),
            true,
        )
        .await;
    }

    async fn ladder_without_retry(test: &str, cancel: bool) {
        use styr_core::workload::{WorkloadAction, WorkloadKind};
        let Some(tmp) = crate::isolated_test_home(test) else {
            return;
        };
        let repo = tmp.path().canonicalize().unwrap().join("repo");
        std::fs::create_dir_all(repo.join(".styrman")).unwrap();
        worktrees::git(&repo, &["init", "-q", "-b", "main"]).unwrap();
        std::fs::write(repo.join("a.txt"), "one").unwrap();
        std::fs::write(
            repo.join(styr_core::checks::CONFIG_PATH),
            "[[check]]\nname = \"check\"\nrun = \"grep -q two a.txt\"\n",
        )
        .unwrap();
        worktrees::commit_left_over(&repo, "base").unwrap();
        let commit = worktrees::branch_tip(&repo, "main").unwrap();
        let d = Daemon::open(Store::open_in_memory().unwrap(), vec![]).unwrap();
        d.checks.use_shell(super::super::checks::Shell {
            program: "/bin/sh".into(),
            login: false,
            nice: false,
            ..Default::default()
        });
        let spec = Standalone {
            repo: repo.clone(),
            base: "main".into(),
            commit: commit.clone(),
            prompt: "Fix a.txt".into(),
            device: DeviceId::from("cli"),
            owner: None,
            workspace: None,
            goal_helper: false,
        };
        // The top rung has nothing stronger to escalate to.
        let mut choice = SizeChoice::explicit(AgentKind::Claude, Some("opus"), Some("high"));
        choice.size = Some(TaskSize::Large);
        let first = d
            .launch_worktree(
                AgentKind::Claude,
                &repo,
                Some("main"),
                Some(&commit),
                Some(instructed(&spec.prompt)),
                spec.device.clone(),
                None,
                None,
                Some(choice.clone()),
                None,
                None,
                false,
                |_, _, _, _, _| Ok("fake"),
            )
            .unwrap();
        d.record_ladder_step(&first, &choice, 15, None).unwrap();
        let summary = d.summary(&first).unwrap().unwrap();
        let tree = summary.cwd.clone().unwrap();
        std::fs::write(tree.join("a.txt"), "wrong").unwrap();
        let native = styr_core::ids::NativeSessionRef::new(summary.agent, summary.native_id);
        let update = styr_core::ipc::SessionUpdate::for_native(native.clone());
        d.ingest(
            &update,
            EventSource::Hook,
            fake_claude_events(&first, &native, &tree, Some("Tried")).unwrap(),
        )
        .unwrap();
        d.terminals.link(&first, "L");
        let mut rx = d.terminals.attach("L");
        let open = Arc::new(|_: &str, _: &Path, _: &str, _: &str, _: Option<&str>| {
            panic!("no retry may start")
        });
        if cancel {
            d.workload
                .apply(WorkloadAction::Pause { paused: true })
                .unwrap();
        }
        let ladder = d.standalone_ladder(
            first.clone(),
            AgentKind::Claude,
            spec,
            None,
            summary.created_ms,
            15,
            open,
        );
        let (result, ()) = tokio::join!(ladder, async {
            if cancel {
                let id = d.workload.wait_for_waiting(WorkloadKind::Checks).await;
                d.workload.apply(WorkloadAction::Cancel { id }).unwrap();
            }
        });
        result.unwrap();
        let history = d.summary(&first).unwrap().unwrap().ladder.unwrap();
        assert_eq!(history.steps.len(), 1);
        let outcome = history.steps[0].outcome.as_deref().unwrap();
        if cancel {
            assert!(
                outcome.starts_with("verification stopped:") && outcome.contains("canceled"),
                "{outcome}"
            );
            assert!(d.checks_brief(&first).is_none());
        } else {
            assert!(outcome.starts_with("checks failed"), "{outcome}");
        }
        assert!(rx.try_recv().is_err(), "the session was not told to quit");
    }

    #[tokio::test]
    async fn watching_reads_only_new_events() {
        let d = Daemon::open(Store::open_in_memory().unwrap(), vec![]).unwrap();
        let sid = SessionId::from("S");
        let native = styr_core::ids::NativeSessionRef::new(AgentKind::Claude, "n".to_owned());
        let sid = d.set_sharing(&native, true).unwrap_or(sid);
        let update = styr_core::ipc::SessionUpdate::for_native(native.clone());
        let dir = std::env::temp_dir();
        d.ingest(
            &update,
            EventSource::Hook,
            fake_claude_events(&sid, &native, &dir, Some("one")).unwrap(),
        )
        .unwrap();
        let mut watch = Watch::new();
        d.ladder_problem_watch(&sid, &mut watch, 0, now_ms(), 15);
        let (cursor, seen) = (watch.cursor, watch.events.len());
        assert!(cursor > 0 && seen > 0);
        d.ladder_problem_watch(&sid, &mut watch, 0, now_ms(), 15);
        assert_eq!((watch.cursor, watch.events.len()), (cursor, seen));
        d.ingest(
            &update,
            EventSource::Hook,
            fake_claude_events(&sid, &native, &dir, Some("two")).unwrap(),
        )
        .unwrap();
        d.ladder_problem_watch(&sid, &mut watch, 0, now_ms(), 15);
        assert!(watch.cursor > cursor && watch.events.len() > seen);
    }

    #[test]
    fn ladder_inactivity_counts_progress_and_honors_stop() {
        let started = event(1000, EventKind::TurnStarted { turn: None });
        assert!(problem(&[started.clone()], 1000, 1000 + 14 * 60_000, 15, 0).is_none());
        assert_eq!(
            problem(&[started.clone()], 1000, 1000 + 15 * 60_000, 15, 0).as_deref(),
            Some("no progress for 15 minutes")
        );
        let progress = event(
            1000 + 14 * 60_000,
            EventKind::AssistantMessage {
                message: "reply".into(),
                text: "working".into(),
                mode: styr_core::event::TextMode::Delta,
            },
        );
        assert!(
            problem(
                &[started.clone(), progress],
                1000,
                1000 + 15 * 60_000,
                15,
                0
            )
            .is_none()
        );
        let stopped = event(
            1000 + 14 * 60_000,
            EventKind::TurnEnded {
                turn: None,
                reason: TurnEndReason::Interrupted,
                last_message: None,
            },
        );
        assert!(problem(&[started, stopped], 1000, 1000 + 30 * 60_000, 15, 0).is_none());
    }

    #[test]
    fn ladder_downtime_is_not_counted_as_no_progress() {
        let started = event(1000, EventKind::TurnStarted { turn: None });
        let now = 1000 + 30 * 60_000;
        assert!(problem(&[started.clone()], 1000, now, 15, 0).is_some());
        // The daemon only began watching a minute ago.
        assert!(problem(&[started.clone()], 1000, now, 15, now - 60_000).is_none());
        assert!(problem(&[started], 1000, now + 15 * 60_000, 15, now - 60_000).is_some());
    }

    #[test]
    fn goal_helper_ladder_caps_retries_at_the_medium_mapping() {
        let table = SizeTable::default();
        for agent in [AgentKind::Claude, AgentKind::Codex] {
            let small =
                styr_core::size::resolve(&table, agent, TaskSize::Small, None, None, None, None);
            let retry = next_choice(&table, agent, &small, true).unwrap();
            assert_eq!(retry.size, Some(TaskSize::Medium));
            assert_eq!(retry.model, table.entry(agent, TaskSize::Medium).model);
            assert!(next_choice(&table, agent, &retry, true).is_none());
            assert!(next_choice(&table, agent, &retry, false).is_some());
        }
    }

    #[test]
    fn ladder_next_rung_uses_judgment_and_skips_identical_flags() {
        let t = SizeTable::default();
        let mut c = SizeChoice::explicit(AgentKind::Claude, Some("haiku"), Some("low"));
        c.size = Some(TaskSize::Small);
        let c = next_choice(&t, AgentKind::Claude, &c, false).unwrap();
        assert_eq!(c.model.as_deref(), Some("sonnet"));
        let c = next_choice(&t, AgentKind::Claude, &c, false).unwrap();
        assert_eq!(c.model.as_deref(), Some("opus"));
        assert_eq!(c.effort.as_deref(), Some("medium"));
        let c = next_choice(&t, AgentKind::Claude, &c, false).unwrap();
        assert_eq!(c.effort.as_deref(), Some("high"));
        assert!(next_choice(&t, AgentKind::Claude, &c, false).is_none());
        let mut c = SizeChoice::explicit(AgentKind::Codex, None, Some("medium"));
        c.size = Some(TaskSize::Medium);
        assert_eq!(
            next_choice(&t, AgentKind::Codex, &c, false)
                .unwrap()
                .effort
                .as_deref(),
            Some("high")
        );
    }
}
