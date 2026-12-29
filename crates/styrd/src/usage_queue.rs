use super::{Daemon, now_ms, sizes};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;
use styr_core::budget::{AgentBudget, Budget};
use styr_core::event::{OptionKind, PermissionOutcome};
use styr_core::ids::{AgentKind, DeviceId, RequestId, SessionId};
use styr_core::jobs::RunTrigger;
use styr_core::size::{SizeChoice, TaskSize};
use styr_core::usage::{QueuedStart, StartChoice, StartState};

const KEY: &str = "usage_queue";
const KEEP_MS: i64 = 86_400_000;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct SessionLaunch {
    pub agent: AgentKind,
    pub cwd: String,
    pub prompt: Option<String>,
    pub parent: Option<SessionId>,
    pub workspace: Option<String>,
    pub worktree: bool,
    pub base: Option<String>,
    #[serde(default)]
    pub ladder_minutes: Option<u32>,
    #[serde(default)]
    pub ladder_commit: Option<String>,
    pub size: sizes::SizeRequest,
    pub size_prompt: Option<String>,
    #[serde(default)]
    pub routed: Option<(AgentKind, SizeChoice)>,
    pub device: DeviceId,
    pub owner: Option<String>,
    pub goal: bool,
    pub compare: Option<AgentKind>,
    #[serde(default)]
    pub area: Option<String>,
    #[serde(default)]
    pub include_handoffs: bool,
    #[serde(default)]
    pub background: Option<String>,
    /// A failed pack is a launch notice, not injected context. Keep it on retries.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pack_notice: Option<String>,
    #[serde(default)]
    pub detached: bool,
    #[serde(default)]
    pub read_only: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<styr_core::ipc::SessionRole>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lead_name: Option<String>,
    /// An agent session verifiably caused this start (not the owner): it takes a
    /// goal helper slot. Set by the entry point, never inferred from `device`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub agent_origin: bool,
    /// Start Claude even if it is signed in with an API key (claude_login.rs).
    /// Set only from the owner's own terminal or phone.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub allow_api_billing: bool,
}

impl SessionLaunch {
    fn origin(&self) -> super::goal_limits::LaunchOrigin {
        match &self.parent {
            Some(parent)
                if self.agent_origin && self.role != Some(styr_core::ipc::SessionRole::Lead) =>
            {
                super::goal_limits::LaunchOrigin::Agent {
                    parent: parent.clone(),
                }
            }
            _ => super::goal_limits::LaunchOrigin::Owner,
        }
    }

    fn is_helper(&self) -> bool {
        self.device
            .as_str()
            .starts_with(crate::peers::AGENT_DEVICE_PREFIX)
    }

    fn task_prompt(&self) -> Option<&str> {
        // The Lead playbook is standing context. Its wording should not size
        // the start or trigger budget-based substitution of the chosen agent.
        if self.role == Some(styr_core::ipc::SessionRole::Lead) {
            return None;
        }
        self.size_prompt.as_deref().or(self.prompt.as_deref())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) enum Target {
    Session(SessionLaunch),
    Job {
        repo: String,
        name: String,
        trigger: RunTrigger,
        files: Vec<String>,
        actor: Option<String>,
        config: String,
        #[serde(default)]
        routed: Option<(AgentKind, SizeChoice)>,
    },
    /// A retry whose owning runner must launch it with the original restrictions.
    Ladder {
        previous: SessionId,
        owner: Option<String>,
    },
    Night {
        id: String,
        index: u32,
        #[serde(default)]
        routed: Option<(AgentKind, SizeChoice)>,
    },
}

impl Target {
    fn runner_owned(&self) -> bool {
        matches!(self, Self::Night { .. } | Self::Ladder { .. })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Entry {
    start: QueuedStart,
    target: Target,
    updated_ms: i64,
    actual: AgentKind,
    unattended: bool,
    #[serde(default)]
    terminal: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    goal_gate: Option<GoalGate>,
}

/// Why a review-reserve card, or the start waiting on it, no longer applies: the
/// goal ended, or its brief, limit or reserve changed since the card was asked.
fn goal_moved(store: &super::Store, gate: &GoalGate) -> Result<Option<&'static str>> {
    let lead = &gate.lead;
    let shared = store.session(lead)?.is_some_and(|s| s.shared);
    let budget = store
        .goal_budget(lead)?
        .filter(|budget| budget.limit_cents.is_some());
    let revision = store.brief_revision(lead)?.map(|(_, rev)| rev);
    let (Some(budget), Some(_), true) = (budget, revision, shared) else {
        return Ok(Some("the goal ended"));
    };
    if gate.revision.is_some_and(|asked| Some(asked) != revision) {
        return Ok(Some("the goal changed"));
    }
    if gate.limit_cents.is_some_and(|limit| Some(limit) != budget.limit_cents)
        || gate
            .reserve_percent
            .is_some_and(|reserve| reserve != budget.reserve_percent)
    {
        return Ok(Some("the goal's limit or reserve changed"));
    }
    Ok(None)
}

/// Why an approved reserve no longer covers its start: the goal moved, or its spend
/// is back under the reserve line.
fn reserve_moved(
    store: &mut super::Store,
    snap: &super::briefs::GoalSnapshot,
    gate: &GoalGate,
) -> Result<Option<&'static str>> {
    if let Some(why) = goal_moved(store, gate)? {
        return Ok(Some(why));
    }
    let budget = store
        .goal_budget(&gate.lead)?
        .context("goal budget vanished")?;
    let limit = budget.limit_cents.context("goal limit vanished")?;
    let spend = Daemon::goal_usage(
        store,
        &snap.prices,
        &gate.lead,
        &snap.parents,
        &snap.sessions,
    )?;
    let used = spend.estimated_usd.unwrap_or_default();
    if super::briefs::reserve_needed(used, spend.has_unpriced_models, limit, budget.reserve_percent) {
        Ok(None)
    } else {
        Ok(Some("the spend is back under the reserve"))
    }
}

/// Keys of review-reserve cards still waiting for the owner. Startup keeps them open.
pub(crate) fn parked_goal_cards(store: &super::Store) -> Result<Vec<(SessionId, RequestId)>> {
    let queue: BTreeMap<String, Entry> = store
        .meta(KEY)?
        .map(|json| serde_json::from_str(&json))
        .transpose()?
        .unwrap_or_default();
    Ok(queue
        .values()
        .filter(|e| e.start.awaiting_goal_approval)
        .filter_map(|e| e.goal_gate.as_ref())
        .map(|gate| (gate.lead.clone(), gate.request.clone()))
        .collect())
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct GoalGate {
    lead: SessionId,
    request: RequestId,
    /// Some(wait_ok) when routing still has to happen after approval.
    resume_request: Option<bool>,
    /// The goal's brief revision when the card was asked. An answer after the goal
    /// changed no longer covers the start.
    #[serde(default)]
    revision: Option<u32>,
    /// The goal's limit and reserve when the card was asked.
    #[serde(default)]
    limit_cents: Option<i64>,
    #[serde(default)]
    reserve_percent: Option<u8>,
}

impl Entry {
    fn choose(&mut self, choice: StartChoice, now: i64, timed_out: bool) -> Result<()> {
        self.actual = self.start.agent;
        self.start.state = match choice {
            StartChoice::Wait => match self.start.reset_ms {
                Some(at) if at > now => StartState::Waiting,
                Some(_) => StartState::Ready,
                None => anyhow::bail!("The agent did not report a reset time."),
            },
            StartChoice::Substitute => {
                self.actual = self
                    .start
                    .substitute
                    .context("No substitute is available.")?;
                StartState::Ready
            }
            StartChoice::Cancel => StartState::Canceled,
        };
        self.start.deadline_ms = None;
        self.updated_ms = now;
        let action = match choice {
            StartChoice::Wait => format!("wait for {}", label(self.actual)),
            StartChoice::Substitute => format!("use {}", label(self.actual)),
            StartChoice::Cancel => "cancel the start".into(),
        };
        self.start.note = Some(if timed_out {
            format!("Decision timed out. Styrman chose to {action}.")
        } else {
            format!("Decision saved. Styrman will {action}.")
        });
        Ok(())
    }
}

/// How often a start held by the keep-free rule looks at the meters again.
const HOLD_RECHECK_MS: i64 = 5 * 60_000;

/// An unattended start the keep-free rule holds: it waits in the queue and is rechecked,
/// and goes when the room is back or the rule has ended.
#[derive(Debug)]
pub(crate) struct KeepFreeHold {
    pub until_ms: i64,
    pub why: String,
}

impl std::fmt::Display for KeepFreeHold {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Held. {}", self.why)
    }
}

impl std::error::Error for KeepFreeHold {}

pub(crate) fn label(agent: AgentKind) -> &'static str {
    crate::budget::display_name(crate::budget::agent_name(agent))
}

fn hard_limit(budget: &AgentBudget, now: i64) -> Option<(Option<i64>, String)> {
    if let Some(out) = &budget.out {
        return Some((out.until_ms, out.message.clone()));
    }
    let full: Vec<_> = budget
        .windows
        .iter()
        .filter(|w| {
            w.used_fraction >= 1.0
                && w.resets_at_ms
                    .is_none_or(|at| at > now || w.observed_at_ms >= at)
                && !budget.probe_confirms_availability(w, now)
        })
        .collect();
    let first = full.first()?;
    let reset = full
        .iter()
        .map(|w| w.resets_at_ms.filter(|at| *at > now))
        .collect::<Option<Vec<_>>>()
        .and_then(|times| times.into_iter().max());
    Some((
        reset,
        format!(
            "{} reached 100% in its {} window",
            label(budget.agent.parse().ok()?),
            first.kind
        ),
    ))
}

impl Daemon {
    /// The keep-free rule's hold on `agent` now: when the rule ends, and why.
    pub(crate) fn keep_free_hold(&self, agent: AgentKind, budget: &Budget) -> Option<KeepFreeHold> {
        let settings = self.usage_settings();
        let rule = settings.free.filter(|r| r.until_ms > budget.at_ms)?;
        let name = crate::budget::agent_name(agent);
        let reading = budget.agents.iter().find(|a| a.agent == name)?;
        settings
            .free_reason(reading, budget.at_ms)
            .map(|why| KeepFreeHold { until_ms: rule.until_ms, why })
    }

    pub(crate) fn usage_limit_reason(&self, agent: AgentKind, budget: &Budget) -> Option<String> {
        budget
            .agents
            .iter()
            .find(|r| r.agent == crate::budget::agent_name(agent))
            .and_then(|r| hard_limit(r, budget.at_ms))
            .map(|(_, reason)| reason)
    }

    fn edit_starts<T>(
        &self,
        edit: impl FnOnce(&mut BTreeMap<String, Entry>) -> Result<T>,
    ) -> Result<T> {
        Self::edit_starts_in(&mut self.lock().store, edit)
    }

    fn edit_starts_in<T>(
        store: &mut super::Store,
        edit: impl FnOnce(&mut BTreeMap<String, Entry>) -> Result<T>,
    ) -> Result<T> {
        let mut queue = Self::read_starts(store)?;
        let result = edit(&mut queue)?;
        store.set_meta(KEY, &serde_json::to_string(&queue)?)?;
        Ok(result)
    }

    fn read_starts(store: &super::Store) -> Result<BTreeMap<String, Entry>> {
        Ok(store
            .meta(KEY)?
            .map(|json| serde_json::from_str(&json))
            .transpose()?
            .unwrap_or_default())
    }

    fn starts(&self) -> Result<BTreeMap<String, Entry>> {
        Self::read_starts(&self.lock().store)
    }

    /// Whether a launch for `lead`'s goal, or for one of its `members`, is
    /// waiting in the usage queue.
    pub(crate) fn goal_launch_pending(
        &self,
        lead: &super::SessionId,
        members: &std::collections::HashSet<super::SessionId>,
    ) -> Result<bool> {
        Ok(self.starts()?.values().any(|e| {
            (e.start.state.pending() || e.start.state == StartState::Launching)
                && (e.goal_gate.as_ref().is_some_and(|g| g.lead == *lead)
                    || matches!(&e.target, Target::Session(l)
                        if l.parent.as_ref().is_some_and(|p| members.contains(p))))
        }))
    }

    pub(crate) fn job_start_pending(&self, repo: &str, name: &str) -> Result<bool> {
        Ok(self.starts()?.values().any(|e| {
            (e.start.state.pending() || e.start.state == StartState::Launching)
                && matches!(&e.target, Target::Job { repo: r, name: n, .. } if r == repo && n == name)
        }))
    }

    pub(crate) fn starts_for(&self, device: Option<&str>) -> Result<Vec<QueuedStart>> {
        let mut starts: Vec<_> = self
            .starts()?
            .into_values()
            .filter(|entry| self.start_visible(&entry.target, device))
            .map(|entry| entry.start)
            .collect();
        starts.sort_by(|a, b| (b.state.pending(), &b.id).cmp(&(a.state.pending(), &a.id)));
        Ok(starts)
    }

    fn start_visible(&self, target: &Target, device: Option<&str>) -> bool {
        let Some(device) = device else {
            return true;
        };
        let personal = self.lock().store.team_mode().ok() == Some(crate::policy::Mode::Personal);
        if personal || self.can_receive_admin(device) {
            return true;
        }
        let actor = self.person_for_device(device);
        match target {
            Target::Session(s) => s
                .owner
                .as_ref()
                .is_some_and(|owner| actor.as_ref().is_some_and(|p| p.id == *owner)),
            Target::Job { repo, .. } => self.may_act_on_jobs(actor.as_ref(), repo).is_ok(),
            Target::Night { .. } => false,
            Target::Ladder { owner, .. } => owner
                .as_ref()
                .is_some_and(|owner| actor.as_ref().is_some_and(|p| p.id == *owner)),
        }
    }

    pub(crate) fn usage_start(&self, id: &str, device: Option<&str>) -> Result<QueuedStart> {
        self.starts()?
            .remove(id)
            .filter(|row| self.start_visible(&row.target, device))
            .map(|row| row.start)
            .context("No such queued start.")
    }

    pub(crate) fn decide_start(
        &self,
        id: &str,
        device: Option<&str>,
        choice: StartChoice,
        now: i64,
    ) -> Result<QueuedStart> {
        let entry = self.starts()?.remove(id).context("No such queued start.")?;
        ensure!(
            self.start_visible(&entry.target, device),
            "No such queued start."
        );
        if let (Some(device), Target::Session(launch)) = (device, &entry.target)
            && choice != StartChoice::Cancel
        {
            self.check_phone_targets(device, [(crate::api::Need::Start, None)], &launch.cwd)
                .map_err(|(_, _, reason)| anyhow::anyhow!("{reason}"))?;
        }
        let (start, gate) = self.edit_starts(|queue| {
            let row = queue.get_mut(id).context("No such queued start.")?;
            ensure!(
                row.start.state == StartState::Asking
                    || (row.start.state.pending() && choice == StartChoice::Cancel),
                "This start has already been decided."
            );
            ensure!(
                choice == StartChoice::Cancel || row.start.deadline_ms.is_none_or(|at| at > now),
                "The decision deadline has passed."
            );
            let gate = if row.start.awaiting_goal_approval {
                row.start.awaiting_goal_approval = false;
                row.goal_gate.clone()
            } else {
                None
            };
            row.choose(choice, now, false)?;
            Ok((row.start.clone(), gate))
        })?;
        self.sync_queued_job_history(&start, now)?;
        self.usage_queue_changed();
        if let Some(gate) = gate {
            self.broker.close(&gate.lead, &gate.request);
        }
        Ok(start)
    }

    fn usage_queue_changed(&self) {
        let _ = self.bus.send(super::BusMsg::UsageQueueChanged);
    }

    /// Decide whether a large request can start normally. A hard limit gets an
    /// explicit persisted decision. Near-limit routing remains available for
    /// medium and small starts.
    pub(crate) fn defer_start(
        self: &Arc<Self>,
        id: String,
        title: String,
        requested: AgentKind,
        target: Target,
        unattended: bool,
        wait_ok: bool,
        terminal: bool,
        budget: &Budget,
    ) -> Result<Option<QueuedStart>> {
        let now = budget.at_ms;
        let limit = budget
            .agents
            .iter()
            .find(|r| r.agent == crate::budget::agent_name(requested))
            .and_then(|r| hard_limit(r, now));
        // Unattended starts the keep-free rule holds wait here and are rechecked.
        let hold = limit
            .is_none()
            .then(|| unattended.then(|| self.keep_free_hold(requested, budget)).flatten())
            .flatten();
        let held = hold.is_some();
        let Some((reset_ms, reason)) = limit.or(hold.map(|h| {
            (Some(now + HOLD_RECHECK_MS), h.why)
        })) else {
            return Ok(None);
        };
        let app = match &target {
            Target::Session(launch) => self.app_of_launch(launch)?,
            _ => None,
        };
        let settings = self.usage_settings();
        let wait_now = held
            || wait_ok
                && reset_ms.is_some_and(|at| {
                at > now && at - now <= i64::from(settings.wait_minutes) * 60_000
            });
        let substitute = (!wait_now)
            .then(|| {
                if matches!(&target, Target::Session(launch) if launch.read_only) {
                    self.pick_for_start_for(requested, unattended, true, budget, |agent| {
                        matches!(agent, AgentKind::Claude | AgentKind::Codex)
                    })
                } else if let Some(app) = &app {
                    // Never offer an agent the app's token may not run.
                    self.pick_for_start_for(requested, unattended, true, budget, |agent| {
                        app.agents.contains(&agent)
                    })
                } else {
                    self.pick_for_start(requested, unattended, true, budget)
                }
            })
            .flatten();
        let suggested = if wait_now {
            StartChoice::Wait
        } else if !terminal && substitute.is_some() {
            StartChoice::Substitute
        } else if reset_ms.is_some() {
            StartChoice::Wait
        } else {
            StartChoice::Cancel
        };
        let routing_reason = match &target {
            Target::Session(launch) if launch.size.auto_agent || launch.read_only => launch
                .routed
                .as_ref()
                .and_then(|(_, choice)| choice.routing_reason.clone()),
            _ => None,
        };
        let mut row = Entry {
            start: QueuedStart {
                id: id.clone(),
                title,
                agent: requested,
                substitute,
                reset_ms,
                deadline_ms: (!wait_now)
                    .then_some(now + i64::from(settings.timeout_minutes) * 60_000),
                state: StartState::Asking,
                suggested,
                reason,
                routing_reason,
                awaiting_goal_approval: false,
                note: None,
                session: None,
            },
            actual: requested,
            target,
            updated_ms: now,
            unattended,
            terminal,
            goal_gate: None,
        };
        if wait_now {
            row.choose(StartChoice::Wait, now, false)?;
        }
        let (start, inserted) = self.edit_starts(|queue| {
            if let Target::Job { repo, name, .. } = &row.target
                && let Some(same) = queue.values().find(|e| {
                    (e.start.state.pending() || e.start.state == StartState::Launching)
                        && matches!(&e.target, Target::Job { repo: r, name: n, .. } if r == repo && n == name)
                })
            {
                return Ok((same.start.clone(), false));
            }
            if let Some(existing) = queue.get(&id) {
                let Some(gate) = &existing.goal_gate else {
                    return Ok((existing.start.clone(), false));
                };
                if existing.start.state != StartState::Launching || gate.resume_request.is_none() {
                    return Ok((existing.start.clone(), false));
                }
                row.goal_gate = Some(GoalGate { resume_request: None, ..gate.clone() });
            }
            let start = row.start.clone();
            queue.insert(id, row);
            Ok((start, true))
        })?;
        if inserted {
            self.usage_queue_changed();
            if !terminal && start.state == StartState::Asking {
                self.push_usage_decision(&start);
            }
        }
        Ok(Some(start))
    }

    fn push_usage_decision(self: &Arc<Self>, start: &QueuedStart) {
        let note = crate::push::Notification {
            title: format!("{} is out of usage", label(start.agent)),
            body: format!("Choose what to do with {}.", start.title),
            session: None,
            category: Some("USAGE_DECISION"),
            request: Some(start.id.clone()),
            collapse_id: Some(start.id.clone()),
        };
        let daemon = self.clone();
        tokio::spawn(async move {
            daemon.push_to_devices(&note, true).await;
        });
    }

    pub(crate) fn can_receive_usage(&self, device: &str, id: Option<&str>) -> bool {
        id.is_some_and(|id| self.usage_start(id, Some(device)).is_ok())
    }

    pub(crate) fn submit_usage_session(
        self: &Arc<Self>,
        mut launch: SessionLaunch,
        wait_ok: bool,
        terminal: bool,
    ) -> Result<std::result::Result<SessionId, QueuedStart>> {
        // Early, friendly refusal; the launcher reserves the slot at dispatch.
        self.admit_goal_launch(&launch.origin(), false)?;
        let cwd = if launch.role == Some(styr_core::ipc::SessionRole::Lead) {
            self.lead_start_folder(Path::new(&launch.cwd))?
        } else {
            crate::launcher::inside_home(Path::new(&launch.cwd))?
        };
        if launch.ladder_minutes.is_some() && launch.ladder_commit.is_none() {
            let spec = super::ladder::Standalone::resolve(
                &cwd,
                launch.base.as_deref(),
                launch
                    .prompt
                    .clone()
                    .filter(|s| !s.trim().is_empty())
                    .context("ladder needs a task prompt")?,
                launch.device.clone(),
                launch.owner.clone(),
                launch.workspace.clone(),
            )?;
            launch.cwd = spec.repo.to_string_lossy().into_owned();
            launch.base = Some(spec.base);
            launch.ladder_commit = Some(spec.commit);
        }
        if let Some(area) = &launch.area
            && let Err(error) = super::context_packs::scope(&cwd, Some(area))
        {
            if let Some(notice) = &mut launch.pack_notice {
                // A failed pack must not prevent the ordinary start just
                // because its requested area could not be resolved either.
                notice.push_str(&format!(" Area was unavailable: {error:#}."));
                launch.area = None;
            } else {
                return Err(error);
            }
        }
        if let Some(parent) = &launch.parent {
            let now = now_ms();
            let entry = Entry {
                start: QueuedStart {
                    id: ulid::Ulid::generate().to_string(),
                    title: Path::new(&launch.cwd)
                        .file_name()
                        .map(|name| name.to_string_lossy().into_owned())
                        .unwrap_or_else(|| "helper".into()),
                    agent: launch.agent,
                    substitute: None,
                    reset_ms: None,
                    deadline_ms: None,
                    state: StartState::Waiting,
                    suggested: StartChoice::Cancel,
                    reason: String::new(),
                    routing_reason: None,
                    awaiting_goal_approval: false,
                    note: None,
                    session: None,
                },
                target: Target::Session(launch.clone()),
                updated_ms: now,
                actual: launch.agent,
                unattended: launch.is_helper(),
                terminal,
                goal_gate: None,
            };
            if let Some(start) = self.queue_goal_reserve(parent, &entry, Some(wait_ok))? {
                return Ok(Err(start));
            }
        }
        self.submit_routed_session(launch, wait_ok, terminal, None)
    }

    fn goal_helper(&self, launch: &SessionLaunch) -> Result<bool> {
        Ok(match launch.parent.as_ref() {
            Some(parent) => self.goal_lead_for(parent)?.is_some(),
            _ => false,
        })
    }

    fn submit_routed_session(
        self: &Arc<Self>,
        mut launch: SessionLaunch,
        wait_ok: bool,
        terminal: bool,
        queued: Option<&str>,
    ) -> Result<std::result::Result<SessionId, QueuedStart>> {
        if !launch.size.auto_agent || launch.compare.is_some() {
            launch.size.pin_agent = true;
        }
        let (picked, mut choice) = match launch.routed.take() {
            Some(routed) => routed,
            None => self.route_start(launch.agent, &launch.size, launch.task_prompt())?,
        };
        if self.goal_helper(&launch)? {
            sizes::cap_goal_helper(&self.size_table(), picked, &mut choice);
        }
        let large = choice.size == Some(TaskSize::Large);
        launch.routed = Some((picked, choice));
        let budget = self.budget_for_start(picked, true);
        let held = launch.is_helper() && self.keep_free_hold(picked, &budget).is_some();
        if large || launch.read_only || held {
            let name = Path::new(&launch.cwd)
                .file_name()
                .map(|n| n.to_string_lossy())
                .unwrap_or("session".into());
            if let Some(start) = self.defer_start(
                queued
                    .map(str::to_owned)
                    .unwrap_or_else(|| ulid::Ulid::generate().to_string()),
                name.into(),
                picked,
                Target::Session(SessionLaunch {
                    include_handoffs: false,
                    background: None,
                    ..launch.clone()
                }),
                launch.is_helper(),
                wait_ok,
                terminal,
                &budget,
            )? {
                return Ok(Err(start));
            }
        }
        self.launch_usage_session(launch, None).map(Ok)
    }

    fn launch_usage_session(
        self: &Arc<Self>,
        launch: SessionLaunch,
        approved: Option<(AgentKind, &str)>,
    ) -> Result<SessionId> {
        self.launch_usage_session_with(
            launch,
            approved,
            |agent, launch, prompt, size, include_handoffs| {
                let is_lead = launch.role == Some(styr_core::ipc::SessionRole::Lead);
                #[cfg(not(feature = "testkit"))]
                let test_opener: Option<crate::launcher::TerminalOpener> = None;
                #[cfg(feature = "testkit")]
                let test_opener = self.lead_test_terminal.get().copied();
                let open = if let Some(open) = test_opener {
                    open
                } else {
                    ensure!(
                        crate::launcher::launchable_agents().contains(&agent),
                        "{agent} isn't set up on the machine (run `styr setup`)"
                    );
                    if launch.detached {
                        crate::launcher::open_detached
                    } else {
                        crate::launcher::open_terminal
                    }
                };
                let cwd = if is_lead {
                    self.lead_start_folder(Path::new(&launch.cwd))?
                } else {
                    let real = crate::launcher::inside_home(Path::new(&launch.cwd))?;
                    ensure!(
                        !launch.device.as_str().starts_with(super::apps::APP_DEVICE_PREFIX)
                            || real == Path::new(&launch.cwd),
                        "the app's folder now leads somewhere else"
                    );
                    real
                };
                self.launch_at_with_role(
                    agent,
                    cwd,
                    prompt,
                    launch.device.clone(),
                    launch.workspace.as_deref(),
                    launch.owner.as_deref(),
                    crate::launcher::random_hex(),
                    size,
                    None,
                    launch.area.as_deref(),
                    include_handoffs,
                    launch.role,
                    launch.lead_name.as_deref(),
                    |title, cwd, command, id, workspace| {
                        let command = if launch.read_only {
                            crate::launcher::read_only_command(agent, command)?
                        } else {
                            command.to_owned()
                        };
                        open(title, cwd, &command, id, workspace)
                    },
                )
            },
        )
    }

    pub(super) fn launch_usage_session_with(
        self: &Arc<Self>,
        launch: SessionLaunch,
        approved: Option<(AgentKind, &str)>,
        open: impl FnOnce(
            AgentKind,
            &SessionLaunch,
            Option<String>,
            Option<SizeChoice>,
            bool,
        ) -> Result<SessionId>,
    ) -> Result<SessionId> {
        super::goal_limits::scoped(launch.origin(), || {
            let by_owner = !(launch.agent_origin || launch.is_helper());
            super::claude_login::asked(launch.allow_api_billing, by_owner, || {
                self.launch_usage_session_scoped(launch, approved, open)
            })
        })
    }

    fn launch_usage_session_scoped(
        self: &Arc<Self>,
        mut launch: SessionLaunch,
        approved: Option<(AgentKind, &str)>,
        open: impl FnOnce(
            AgentKind,
            &SessionLaunch,
            Option<String>,
            Option<SizeChoice>,
            bool,
        ) -> Result<SessionId>,
    ) -> Result<SessionId> {
        let app = self.app_of_launch(&launch)?;
        let (picked, mut choice) = match launch.routed.take() {
            Some(routed) => routed,
            None => self.route_start(launch.agent, &launch.size, launch.task_prompt())?,
        };
        // Older queued choices omitted provenance; the original request is still stored.
        choice.model_explicit |= launch.size.model.is_some() && launch.size.model == choice.model;
        let goal_helper = self.goal_helper(&launch)?;
        if goal_helper {
            sizes::cap_goal_helper(&self.size_table(), picked, &mut choice);
        }
        let named_model = launch.size.model.is_some() && (!goal_helper || choice.model_explicit);
        let (agent, mut size) = if let Some((actual, reason)) = approved {
            (
                actual,
                Some(sizes::substitute_choice(
                    &self.size_table(),
                    picked,
                    actual,
                    choice,
                    reason,
                )),
            )
        } else {
            self.balance_route_for(picked, choice, named_model, launch.is_helper(), |agent| {
                (!launch.read_only || matches!(agent, AgentKind::Claude | AgentKind::Codex))
                    && app.as_ref().is_none_or(|app| app.agents.contains(&agent))
            })?
        };
        // Every start of another app passes here, at once or from the queue: its token,
        // its person's rights, its folder and the agent that will really run.
        if let Some(app) = &app {
            self.admit_app_launch(app, &launch, agent)?;
        }
        if goal_helper && let Some(choice) = &mut size {
            sizes::cap_goal_helper(&self.size_table(), agent, choice);
        }
        // Refused before a worktree or ladder is set up for it.
        self.admit_claude_login(agent)?;
        let capped = size
            .as_ref()
            .and_then(|choice| choice.substitution.as_deref())
            .is_some_and(|notice| notice.contains(sizes::GOAL_HELPER_CAP_NOTICE));
        let include_handoffs = launch.include_handoffs && approved.is_none();
        let first = launch
            .prompt
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let comparison = launch
            .compare
            .filter(|_| first.is_some())
            .map(|other| SessionLaunch {
                agent: other,
                size: sizes::SizeRequest {
                    model: None,
                    pin_agent: true,
                    auto_agent: false,
                    ..launch.size.clone()
                },
                compare: None,
                routed: None,
                goal: false,
                include_handoffs,
                ..launch.clone()
            });
        let brief = first.clone();
        let read_only = launch.read_only;
        let goal = first.filter(|_| launch.goal || comparison.is_some());
        let id = if let Some(minutes) = launch.ladder_minutes {
            let spec = super::ladder::Standalone {
                repo: Path::new(&launch.cwd).to_path_buf(),
                base: launch.base.clone().context("ladder base missing")?,
                commit: launch
                    .ladder_commit
                    .clone()
                    .context("ladder commit missing")?,
                prompt: launch.prompt.clone().context("ladder prompt missing")?,
                device: launch.device.clone(),
                owner: launch.owner.clone(),
                workspace: launch.workspace.clone(),
                goal_helper,
            };
            ensure!(
                crate::launcher::launchable_agents().contains(&agent),
                "{agent} is not installed"
            );
            let choice = size.context("ladder needs a routed model size")?;
            self.start_standalone_ladder(
                agent,
                choice,
                minutes,
                spec,
                None,
                true,
                include_handoffs,
                crate::launcher::open_terminal,
            )?
        } else if launch.worktree {
            // A goal's helper starts under the goal's permit, if the owner granted one.
            let (permit, without) = match launch.parent.as_ref() {
                Some(parent) if !launch.read_only => match self.permit_start(parent, agent)? {
                    Some(Ok(start)) => (Some(start), None),
                    Some(Err(why)) => (None, Some(why)),
                    None => (None, None),
                },
                _ => (None, None),
            };
            // A Codex under the permit hears about its sandbox in its first prompt.
            if let Some(note) = permit.as_ref().and_then(|p| p.codex_prompt_note()) {
                launch.prompt = Some(match launch.prompt.take() {
                    Some(prompt) => format!("{prompt}\n\n{note}"),
                    None => note,
                });
            }
            let id = self.start_worktree_session(
                agent,
                &launch.cwd,
                launch.base.as_deref(),
                launch.prompt,
                launch.device,
                launch.workspace.as_deref(),
                launch.owner.as_deref(),
                size,
                include_handoffs,
                permit.as_ref(),
            )?;
            if let Some(text) = permit.as_ref().and_then(|p| p.codex_notice()) {
                self.record_notice(&id, styr_core::event::Level::Info, text);
            }
            if let Some(why) = without {
                self.record_launch_notice(
                    &id,
                    format!("Started without the goal permit, so it asks as usual: {why}."),
                );
            }
            id
        } else if include_handoffs
            || launch.detached
            || launch.read_only
            || launch.area.is_some()
            || launch.role.is_some()
            // Queued or not, `open` checks that the app's folder still is that folder.
            || app.is_some()
        {
            let prompt = if include_handoffs {
                match launch.background.as_deref() {
                    Some(context) => Some(super::notes::with_background(
                        context,
                        launch.prompt.as_deref(),
                    )),
                    None => launch.prompt.take(),
                }
            } else {
                launch.prompt.take()
            };
            open(agent, &launch, prompt, size, include_handoffs)?
        } else if launch.owner.is_some() {
            self.start_session(
                agent,
                &launch.cwd,
                launch.prompt,
                launch.device,
                launch.owner.as_deref(),
                size,
            )?
        } else {
            self.start_session_in(
                agent,
                &launch.cwd,
                launch.prompt,
                launch.device,
                launch.workspace.as_deref(),
                size,
            )?
        };
        if let Some(text) = launch.pack_notice {
            self.record_launch_notice(&id, text);
        }
        if let Some(parent) = launch.parent {
            self.remember_helper(&parent, agent, &id);
            if read_only {
                self.mark_circles_read_only(&id);
            }
            self.note_helper_work(&parent, &id, brief.as_deref(), read_only);
            if capped {
                self.record_launch_notice(&parent, sizes::GOAL_HELPER_CAP_NOTICE.into());
            }
        }
        let mut members = vec![id.clone()];
        if let Some(comparison) = comparison {
            match self.submit_usage_session(comparison, false, false) {
                Ok(Ok(other)) => members.push(other),
                Ok(Err(_)) => {}
                Err(error) => tracing::warn!(%error, %id, "could not start comparison session"),
            }
        }
        if let Some(goal) = goal
            && let Err(error) = self.brief_from_start(&id, &goal, &members)
        {
            tracing::warn!(%error, %id, "could not save goal for session");
        }
        Ok(id)
    }

    fn queue_goal_reserve(
        self: &Arc<Self>,
        parent: &SessionId,
        entry: &Entry,
        resume_request: Option<bool>,
    ) -> Result<Option<QueuedStart>> {
        let id = &entry.start.id;
        let mut stored = false;
        let staged = self.stage_goal_reserve(parent, |store, lead, request, reason| {
            let mut row = entry.clone();
            row.goal_gate = Some(GoalGate {
                lead: lead.clone(),
                request: request.clone(),
                resume_request,
                revision: store.brief_revision(lead)?.map(|(_, rev)| rev),
                limit_cents: store
                    .goal_budget(lead)?
                    .and_then(|budget| budget.limit_cents),
                reserve_percent: store
                    .goal_budget(lead)?
                    .map(|budget| budget.reserve_percent),
            });
            row.start.state = StartState::Waiting;
            row.start.awaiting_goal_approval = true;
            if resume_request.is_some() {
                row.start.reason = reason.into();
            }
            row.start.deadline_ms = None;
            row.start.reset_ms = None;
            row.updated_ms = now_ms();
            Self::edit_starts_in(store, |queue| {
                queue.insert(id.clone(), row.clone());
                Ok(())
            })?;
            stored = true;
            Ok(row.start)
        });
        let Some((start, wait)) = (match staged {
            Ok(staged) => staged,
            Err(error) => {
                if stored {
                    self.complete_usage_start(id, now_ms(), Err(anyhow::anyhow!("{error:#}")))?;
                }
                return Err(error);
            }
        }) else {
            return Ok(None);
        };
        tokio::spawn(wait);
        self.usage_queue_changed();
        Ok(Some(start))
    }

    fn refresh_goal_reserves(&self, now: i64) -> Result<()> {
        let mut g = self.lock();
        let mut queue = Self::read_starts(&g.store)?;
        let mut changed = false;
        let mut close = Vec::new();
        for row in queue
            .values_mut()
            .filter(|row| row.start.awaiting_goal_approval)
        {
            let gate = row
                .goal_gate
                .as_ref()
                .context("missing goal reserve request")?;
            let outcome = g.store.goal_permission_outcome(&gate.lead, &gate.request)?;
            let moved = goal_moved(&g.store, gate)?;
            // No timer: the card waits for the owner until the goal moves on.
            if outcome.is_none() && moved.is_none() {
                continue;
            }
            row.start.awaiting_goal_approval = false;
            row.start.deadline_ms = None;
            row.updated_ms = now;
            changed = true;
            if outcome.is_none() {
                close.push((gate.lead.clone(), gate.request.clone()));
            }
            match outcome {
                // Revalidated against the goal and spend when it dispatches.
                Some(PermissionOutcome::Selected {
                    kind: OptionKind::AllowOnce,
                    ..
                }) => {
                    row.start.state = StartState::Ready;
                }
                other => {
                    row.start.state = StartState::Canceled;
                    row.start.note = Some(match (other, moved) {
                        (Some(PermissionOutcome::Selected { kind: OptionKind::RejectOnce, .. }), _) =>
                            "Helper start refused. The owner denied spending the goal's review reserve.".into(),
                        (_, Some(why)) => format!(
                            "Helper start canceled. Since the reserve card was asked, {why}."
                        ),
                        _ => "Helper start canceled. Approval to spend the goal's review reserve expired or closed.".into(),
                    });
                }
            }
        }
        if changed {
            g.store.set_meta(KEY, &serde_json::to_string(&queue)?)?;
            drop(g);
            for (lead, request) in close {
                self.broker.close(&lead, &request);
            }
            self.usage_queue_changed();
        }
        Ok(())
    }

    /// Cancels approved starts whose goal or spend moved since the owner's answer.
    /// Runs under the store lock with the dispatch edit, so a brief change can't slip in between.
    fn revalidate_reserves(
        store: &mut super::Store,
        queue: &mut BTreeMap<String, Entry>,
        snap: &super::briefs::GoalSnapshot,
        now: i64,
    ) -> Result<bool> {
        let mut changed = false;
        for e in queue
            .values_mut()
            .filter(|e| e.start.state == StartState::Ready)
        {
            let Some(gate) = e.goal_gate.clone() else {
                continue;
            };
            if let Some(why) = reserve_moved(store, snap, &gate)? {
                e.start.state = StartState::Canceled;
                e.start.note = Some(format!(
                    "Helper start canceled. Since the owner answered the reserve card, {why}."
                ));
                e.updated_ms = now;
                changed = true;
            }
        }
        Ok(changed)
    }

    fn launch_queued_session(self: &Arc<Self>, entry: &Entry, now: i64) -> Result<()> {
        let Target::Session(launch) = &entry.target else {
            unreachable!()
        };
        let result = (|| {
            if let Some(wait_ok) = entry
                .goal_gate
                .as_ref()
                .and_then(|gate| gate.resume_request)
            {
                return self.submit_routed_session(
                    launch.clone(),
                    wait_ok,
                    entry.terminal,
                    Some(&entry.start.id),
                );
            }
            if entry.goal_gate.is_none()
                && let Some(parent) = &launch.parent
                && let Some(pending) = self.queue_goal_reserve(parent, entry, None)?
            {
                return Ok(Err(pending));
            }
            self.perform_queued(entry, None).map(Ok)
        })();
        match result {
            Ok(Err(_)) => Ok(()), // Waiting for a reserve or provider-usage decision.
            Ok(Ok(session)) => self.complete_usage_start(&entry.start.id, now, Ok(session)),
            Err(error) => self.complete_usage_start(&entry.start.id, now, Err(error)),
        }
    }

    fn tick_usage_queue(self: &Arc<Self>, now: i64) -> Result<()> {
        self.dispatch_usage_queue(now, |entry| {
            if let Target::Job { name, .. } = &entry.target {
                let ticket = self.queue_job(&entry.start.id, name);
                let d = self.clone();
                tokio::spawn(async move {
                    let admission = ticket.wait().await;
                    let result = tokio::task::spawn_blocking(move || match admission {
                        Ok(permit) => {
                            let result = d.perform_queued(&entry, Some(permit));
                            match result {
                                Err(error) if error.is::<super::jobs::JobConfigChanged>() => {
                                    d.cancel_dispatched_job(&entry.start.id, error.to_string())
                                }
                                result => d.complete_usage_start(&entry.start.id, now_ms(), result),
                            }
                        }
                        Err(error) => d.cancel_dispatched_job(&entry.start.id, error.to_string()),
                    })
                    .await;
                    if let Err(error) = result.map_err(anyhow::Error::from).and_then(|r| r) {
                        tracing::warn!(%error, "finishing a queued usage job");
                    }
                });
                Ok(())
            } else if matches!(entry.target, Target::Session(_)) {
                self.launch_queued_session(&entry, now)
            } else {
                let result = self.perform_queued(&entry, None);
                self.complete_usage_start(&entry.start.id, now, result)
            }
        })
    }

    #[cfg(test)]
    fn tick_usage_queue_with(
        self: &Arc<Self>,
        now: i64,
        launch: impl Fn(&Entry) -> Result<SessionId>,
    ) -> Result<()> {
        self.dispatch_usage_queue(now, |entry| {
            let result = launch(&entry);
            self.complete_usage_start(&entry.start.id, now, result)
        })
    }

    fn dispatch_usage_queue(
        self: &Arc<Self>,
        now: i64,
        dispatch: impl Fn(Entry) -> Result<()>,
    ) -> Result<()> {
        let mut starts = self.starts()?;
        if starts.values().any(|e| e.start.awaiting_goal_approval) {
            self.refresh_goal_reserves(now)?;
            starts = self.starts()?;
        }
        let snapshot = if starts
            .values()
            .any(|e| e.start.state == StartState::Ready && e.goal_gate.is_some())
        {
            Some(self.goal_snapshot()?)
        } else {
            None
        };
        let pending = starts.into_values().any(|e| match e.start.state {
            StartState::Asking => e.start.deadline_ms.is_some_and(|at| at <= now),
            StartState::Waiting => e.start.reset_ms.is_some_and(|at| at <= now),
            StartState::Ready => !e.target.runner_owned(),
            StartState::Launching => false,
            _ => now - e.updated_ms >= KEEP_MS,
        });
        if !pending {
            return Ok(());
        }
        let edit = |queue: &mut BTreeMap<String, Entry>| -> Result<(Vec<Entry>, bool, Vec<QueuedStart>)> {
            let mut ready = Vec::new();
            let mut changed = false;
            let mut timed_out = Vec::new();
            queue.retain(|_, e| {
                e.start.state.pending()
                    || e.start.state == StartState::Launching
                    || now - e.updated_ms < KEEP_MS
            });
            for e in queue.values_mut() {
                if e.start.state == StartState::Asking
                    && e.start.deadline_ms.is_some_and(|t| t <= now)
                {
                    let choice = if e.terminal && e.start.suggested == StartChoice::Substitute {
                        if e.start.reset_ms.is_some() {
                            StartChoice::Wait
                        } else {
                            StartChoice::Cancel
                        }
                    } else {
                        e.start.suggested
                    };
                    e.choose(choice, now, true)?;
                    timed_out.push(e.start.clone());
                    changed = true;
                }
                if e.start.state == StartState::Waiting
                    && e.start.reset_ms.is_some_and(|t| t <= now)
                {
                    e.start.state = StartState::Ready;
                    e.updated_ms = now;
                    changed = true;
                }
                if e.start.state == StartState::Ready && !e.target.runner_owned() {
                    e.start.state = StartState::Launching;
                    e.updated_ms = now;
                    ready.push(e.clone());
                    changed = true;
                }
            }
            Ok((ready, changed, timed_out))
        };
        let (ready, changed, timed_out, reserve_changed) = {
            let mut g = self.lock();
            let mut queue = Self::read_starts(&g.store)?;
            let reserve_changed = match &snapshot {
                Some(snap) => Self::revalidate_reserves(&mut g.store, &mut queue, snap, now)?,
                None => false,
            };
            let (ready, changed, timed_out) = edit(&mut queue)?;
            g.store.set_meta(KEY, &serde_json::to_string(&queue)?)?;
            (ready, changed, timed_out, reserve_changed)
        };
        let changed = changed || reserve_changed;
        if changed {
            self.usage_queue_changed();
        }
        for start in timed_out {
            self.sync_queued_job_history(&start, now)?;
            let note = crate::push::Notification {
                title: format!("Usage decision · {}", start.title),
                body: start.note.unwrap_or_default(),
                session: None,
                category: Some("USAGE_RESULT"),
                collapse_id: Some(start.id.clone()),
                request: Some(start.id),
            };
            let daemon = self.clone();
            tokio::spawn(async move {
                daemon.push_to_devices(&note, true).await;
            });
        }
        for e in ready {
            dispatch(e)?;
        }
        Ok(())
    }

    fn perform_queued(
        self: &Arc<Self>,
        e: &Entry,
        permit: Option<crate::workload::Permit>,
    ) -> Result<SessionId> {
        let automatic_job =
            matches!(&e.target, Target::Job { trigger, .. } if *trigger != RunTrigger::Manual);
        if !automatic_job {
            let budget = self.budget_for_start(e.actual, true);
            if e.unattended
                && !matches!(e.target, Target::Job { .. })
                && let Some(hold) = self.keep_free_hold(e.actual, &budget)
            {
                return Err(hold.into());
            }
            if e.unattended
                && !matches!(e.target, Target::Job { .. })
                && let Some(why) = self.reserve_reason(e.actual, &budget)
            {
                anyhow::bail!("{why}");
            }
            if let Some((_, why)) = budget
                .agents
                .iter()
                .find(|b| b.agent == crate::budget::agent_name(e.actual))
                .and_then(|b| hard_limit(b, budget.at_ms))
            {
                anyhow::bail!("{} is still out of usage. {why}", label(e.actual));
            }
        }
        // Automatic jobs recheck usage after workload admission in the job runner,
        // which records the skip and keeps watch files pending.
        match &e.target {
            Target::Session(launch) => {
                let device = launch.device.as_str();
                // Another app's start (docs/apps.md) is checked like a phone's here, and
                // against its token's scope in `launch_usage_session_scoped`.
                if device != "cli" && !device.starts_with(crate::peers::AGENT_DEVICE_PREFIX) {
                    let (person, _) = self
                        .check_phone_targets(device, [(crate::api::Need::Start, None)], &launch.cwd)
                        .map_err(|(_, _, reason)| anyhow::anyhow!("{reason}"))?;
                    ensure!(
                        person.as_ref().map(|p| p.id.as_str()) == launch.owner.as_deref(),
                        "The device no longer has access."
                    );
                }
                self.launch_usage_session(launch.clone(), Some((e.actual, &e.start.reason)))
            }
            Target::Job {
                repo,
                name,
                trigger,
                files,
                actor,
                config,
                routed,
            } => self.launch_deferred_job(
                &e.start.id,
                repo,
                name,
                *trigger,
                files.clone(),
                actor.as_deref(),
                config,
                e.actual,
                &e.start.reason,
                routed.as_ref(),
                permit.context("missing workload permit for job")?,
            ),
            Target::Night { .. } | Target::Ladder { .. } => {
                unreachable!("the owning runner launches these starts")
            }
        }
    }

    fn cancel_dispatched_job(&self, id: &str, reason: String) -> Result<()> {
        let now = now_ms();
        let start = self.edit_starts(|queue| {
            let entry = queue.get_mut(id).context("No such queued start.")?;
            entry.start.state = StartState::Canceled;
            entry.start.note = Some(reason);
            entry.updated_ms = now;
            Ok(entry.start.clone())
        })?;
        self.sync_queued_job_history(&start, now)?;
        self.usage_queue_changed();
        Ok(())
    }

    pub(crate) fn complete_usage_start(
        &self,
        id: &str,
        now: i64,
        result: Result<SessionId>,
    ) -> Result<()> {
        let start = self.edit_starts(|queue| {
            let e = queue.get_mut(id).context("No such queued start.")?;
            e.start.awaiting_goal_approval = false;
            match result {
                Ok(session) => {
                    e.start.session = Some(session);
                    e.start.state = StartState::Started;
                    if e.actual != e.start.agent {
                        let mut switched = format!(
                            "Requested {}. Started {} because {}.",
                            label(e.start.agent),
                            label(e.actual),
                            e.start.reason
                        );
                        if let Target::Session(launch) = &e.target {
                            let (model, explicit) = match &launch.routed {
                                Some((_, choice)) => (
                                    choice.model.as_deref(),
                                    choice.model_explicit || launch.size.model == choice.model,
                                ),
                                None => (launch.size.model.as_deref(), true),
                            };
                            if let Some(model) = model {
                                let source = if explicit {
                                    "Your model"
                                } else {
                                    "The rule's model"
                                };
                                switched.push_str(&format!(
                                    " {source} {model} cannot be used on {}.",
                                    label(e.actual)
                                ));
                            }
                        }
                        let note = e.start.note.get_or_insert_with(String::new);
                        if !note.is_empty() {
                            note.push(' ');
                        }
                        note.push_str(&switched);
                    }
                }
                Err(error) if error.downcast_ref::<KeepFreeHold>().is_some() => {
                    let hold = error.downcast_ref::<KeepFreeHold>().expect("checked");
                    e.start.state = StartState::Waiting;
                    e.start.reset_ms = Some(hold.until_ms.min(now + HOLD_RECHECK_MS));
                    e.start.note = Some(format!("{error:#}"));
                }
                Err(error) => {
                    e.start.state = StartState::Failed;
                    let note = e.start.note.get_or_insert_with(String::new);
                    if !note.is_empty() {
                        note.push(' ');
                    }
                    note.push_str(&format!("Start failed. {error:#}"));
                }
            }
            e.updated_ms = now;
            Ok(e.start.clone())
        })?;
        self.sync_queued_job_history(&start, now)?;
        self.usage_queue_changed();
        Ok(())
    }

    /// Claim a ladder retry, or leave it waiting for usage room. Unlike the
    /// ordinary substitution path, a ladder's next rung is on the same agent.
    /// Recheck at reset (including near-limit and reserve windows). Unknown
    /// reset times are polled, never treated as permission to start.
    pub(crate) fn claim_ladder_start(
        &self,
        previous: &SessionId,
        agent: AgentKind,
        unattended: bool,
        fake: bool,
        share: f64,
    ) -> Result<Option<String>> {
        let id = format!("ladder-{previous}");
        let claim_key = format!("ladder.claimed.{previous}");
        let already_claimed = self.lock().store.meta(&claim_key)?.is_some();
        ensure!(!already_claimed, "ladder retry already claimed");
        // A known reset is a real wait, not a reason to keep rereading the
        // provider's logs on every owning-runner poll.
        if self.usage_start(&id, None).is_ok_and(|s| {
            s.state == StartState::Waiting && s.reset_ms.is_some_and(|t| t > now_ms())
        }) {
            return Ok(None);
        }
        let budget = if fake {
            None
        } else {
            Some(self.budget_for_start(agent, false))
        };
        let now = now_ms();
        let blocked = budget.as_ref().and_then(|b| {
            let reading = b
                .agents
                .iter()
                .find(|r| r.agent == crate::budget::agent_name(agent))?;
            let reason = self
                .usage_limit_reason(agent, b)
                .or_else(|| unattended.then(|| self.reserve_reason(agent, b)).flatten())
                .or_else(|| super::jobs::near_limit_at(reading, b.at_ms, share))?;
            let reset = reading
                .out
                .as_ref()
                .and_then(|o| o.until_ms)
                .into_iter()
                .chain(reading.windows.iter().filter_map(|w| w.resets_at_ms))
                .filter(|t| *t > now)
                .min()
                .unwrap_or(now + 60_000);
            Some((reason, reset))
        });
        let owner = self.session_owner(previous);
        let (claim, changed) = self.edit_starts(|queue| {
            if let Some(e) = queue.get_mut(&id) {
                match e.start.state {
                    StartState::Waiting if e.start.reset_ms.is_some_and(|t| t > now) => {
                        return Ok((None, false));
                    }
                    StartState::Waiting | StartState::Ready => {}
                    _ => anyhow::bail!("ladder retry already decided: {:?}", e.start.state),
                }
                e.updated_ms = now;
                if let Some((reason, reset)) = blocked {
                    e.start.state = StartState::Waiting;
                    e.start.reason = reason;
                    e.start.reset_ms = Some(reset);
                    return Ok((None, true));
                }
                e.start.state = StartState::Launching;
                return Ok((Some(id.clone()), true));
            }
            let (reason, reset_ms, state) = match blocked {
                Some((reason, reset)) => (reason, Some(reset), StartState::Waiting),
                None => ("ladder: next rung".into(), None, StartState::Launching),
            };
            let ready = state == StartState::Launching;
            queue.insert(
                id.clone(),
                Entry {
                    start: QueuedStart {
                        id: id.clone(),
                        title: format!("Escalation ladder retry · {}", previous),
                        agent,
                        substitute: None,
                        reset_ms,
                        deadline_ms: None,
                        state,
                        suggested: StartChoice::Wait,
                        reason,
                        routing_reason: None,
                        awaiting_goal_approval: false,
                        note: None,
                        session: None,
                    },
                    target: Target::Ladder {
                        previous: previous.clone(),
                        owner,
                    },
                    updated_ms: now,
                    actual: agent,
                    unattended,
                    terminal: false,
                    goal_gate: None,
                },
            );
            Ok((ready.then_some(id.clone()), true))
        })?;
        if claim.is_some() {
            // Written before opening a terminal. A pruned queue entry may not
            // authorize another launch, even after a crash.
            self.lock().store.set_meta(&claim_key, "yes")?;
        }
        if changed {
            self.usage_queue_changed();
        }
        Ok(claim)
    }

    pub(crate) fn claim_night_start(
        &self,
        id: &str,
    ) -> Result<Option<(AgentKind, String, Option<(AgentKind, SizeChoice)>)>> {
        let claimed = self.edit_starts(|queue| {
            let e = queue.get_mut(id).context("No such queued start.")?;
            if e.start.state != StartState::Ready {
                return Ok(None);
            }
            e.start.state = StartState::Launching;
            let routed = match &e.target {
                Target::Night { routed, .. } => routed.clone(),
                _ => None,
            };
            Ok(Some((e.actual, e.start.reason.clone(), routed)))
        })?;
        if claimed.is_some() {
            self.usage_queue_changed();
        }
        Ok(claimed)
    }

    /// Re-arms the answer waiters of parked review-reserve cards, so a late answer
    /// still reaches a start that survived a restart.
    fn rearm_goal_reserves(self: &Arc<Self>) -> Result<()> {
        let gates: Vec<GoalGate> = Self::read_starts(&self.lock().store)?
            .into_values()
            .filter(|e| e.start.awaiting_goal_approval)
            .filter_map(|e| e.goal_gate)
            .collect();
        for gate in gates {
            let wait = self.register_permission_wait(
                gate.lead,
                gate.request,
                super::briefs::reserve_options(),
                None,
                PermissionOutcome::Cancelled,
            );
            tokio::spawn(wait);
        }
        Ok(())
    }

    pub(crate) fn recover_usage_queue(self: &Arc<Self>) -> Result<()> {
        self.rearm_goal_reserves()?;
        self.refresh_goal_reserves(now_ms())?;
        let starts = self.edit_starts(|queue| {
            for e in queue
                .values_mut()
                .filter(|e| e.start.state == StartState::Launching)
            {
                e.start.state = StartState::Failed;
                if matches!(e.target, Target::Ladder { .. }) {
                    e.updated_ms = now_ms();
                }
                e.start.note = Some(
                    "The daemon restarted during launch. Check existing sessions before retrying."
                        .into(),
                );
            }
            for e in queue.values_mut().filter(|e| {
                e.start.state.pending()
                    && matches!(&e.target, Target::Session(launch) if launch.detached)
            }) {
                e.start.state = StartState::Canceled;
                e.start.deadline_ms = None;
                e.start.note = Some("Context pack request interrupted by daemon restart.".into());
                e.updated_ms = now_ms();
            }
            Ok(queue.values().map(|e| e.start.clone()).collect::<Vec<_>>())
        })?;
        for start in starts {
            self.sync_queued_job_history(&start, now_ms())?;
        }
        Ok(())
    }
}

pub(crate) async fn run(daemon: Arc<Daemon>, mut stop: tokio::sync::watch::Receiver<bool>) {
    let mut tick = tokio::time::interval(std::time::Duration::from_secs(2));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            _ = stop.wait_for(|v| *v) => return,
            _ = tick.tick() => {}
        }
        let d = daemon.clone();
        if let Ok(Err(error)) =
            tokio::task::spawn_blocking(move || d.tick_usage_queue(now_ms())).await
        {
            tracing::warn!(%error, "could not process queued usage starts");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::Store;
    use std::cell::Cell;
    use styr_core::budget::BudgetOut;

    fn queue(
        d: &Arc<Daemon>,
        now: i64,
        reset_ms: Option<i64>,
        wait_ok: bool,
        terminal: bool,
    ) -> QueuedStart {
        let mut agent = AgentBudget::new("codex");
        agent.out = Some(BudgetOut {
            until_ms: reset_ms,
            seen_at_ms: now,
            message: "usage limit reached".into(),
            source: "agent error".into(),
        });
        queue_for(d, now, agent, false, wait_ok, terminal).unwrap()
    }

    fn queue_for(
        d: &Arc<Daemon>,
        now: i64,
        agent: AgentBudget,
        unattended: bool,
        wait_ok: bool,
        terminal: bool,
    ) -> Option<QueuedStart> {
        d.defer_start(
            "start-1".into(),
            "fixture".into(),
            AgentKind::Codex,
            Target::Session(SessionLaunch {
                agent: AgentKind::Codex,
                cwd: "/tmp".into(),
                prompt: Some("example".into()),
                parent: None,
                workspace: None,
                worktree: false,
                base: None,
                ladder_minutes: None,
                ladder_commit: None,
                size: sizes::SizeRequest::default(),
                size_prompt: None,
                routed: None,
                device: DeviceId::from("cli"),
                owner: None,
                goal: false,
                compare: None,
                area: None,
                include_handoffs: false,
                background: None,
                pack_notice: None,
                detached: false,
                read_only: false,
                role: None,
                lead_name: None,
                agent_origin: false,
                allow_api_billing: false,
            }),
            unattended,
            wait_ok,
            terminal,
            &Budget {
                at_ms: now,
                agents: vec![agent],
            },
        )
        .unwrap()
    }

    #[tokio::test]
    async fn keep_free_rule_holds_unattended_starts_in_the_queue_and_rechecks() {
        use styr_core::budget::{BudgetWindow, FreeRule};
        let d = Daemon::open(Store::open_in_memory().unwrap(), vec![]).unwrap();
        let now = now_ms();
        d.set_free_rule(Some(FreeRule {
            claude_percent: 0,
            codex_percent: 25,
            until_ms: now + 3_600_000,
        }))
        .unwrap();
        let mut codex = AgentBudget::new("codex");
        codex.add(BudgetWindow {
            kind: "5h".into(),
            used_fraction: 0.9,
            resets_at_ms: Some(now + 3_600_000),
            source: "fixture".into(),
            observed_at_ms: now,
            confidence: Default::default(),
        });
        // An attended start is never held.
        assert!(queue_for(&d, now, codex.clone(), false, true, false).is_none());
        // An unattended one waits instead of failing, and is rechecked in minutes.
        let start = queue_for(&d, now, codex, true, false, false).unwrap();
        assert_eq!(start.state, StartState::Waiting);
        assert_eq!(start.reset_ms, Some(now + HOLD_RECHECK_MS));
        assert!(start.reason.contains("10% of its 5h window free"), "{}", start.reason);
        // Released early but still short of room: back to waiting, never failed.
        let hold = KeepFreeHold { until_ms: now + 3_600_000, why: "no room".into() };
        d.complete_usage_start(&start.id, now + 1, Err(hold.into())).unwrap();
        let again = d.usage_start(&start.id, None).unwrap();
        assert_eq!(again.state, StartState::Waiting);
        assert_eq!(again.reset_ms, Some(now + 1 + HOLD_RECHECK_MS));
        // The rule ending releases it at once.
        let hold = KeepFreeHold { until_ms: now, why: "no room".into() };
        d.complete_usage_start(&start.id, now + 2, Err(hold.into())).unwrap();
        assert!(d.usage_start(&start.id, None).unwrap().reset_ms.unwrap() <= now + 2);
    }

    #[tokio::test]
    async fn goal_budget_waits_in_the_queue_without_delaying_other_starts() {
        use crate::daemon::tokens::{Cursor, Sample};
        use styr_core::event::{EventKind, EventSource, TurnEndReason};
        use styr_core::ids::NativeSessionRef;
        use styr_core::ipc::SessionUpdate;
        use styr_core::usage::Tokens;

        let d = Daemon::open(Store::open_in_memory().unwrap(), vec![]).unwrap();
        let native = NativeSessionRef::new(AgentKind::Claude, "goal-lead");
        let lead = d.set_sharing(&native, true).unwrap();
        let helper = d
            .set_sharing(
                &NativeSessionRef::new(AgentKind::Codex, "goal-helper"),
                true,
            )
            .unwrap();
        d.remember_helper(&lead, AgentKind::Codex, &helper);
        d.brief_from_start(&lead, "Ship it", std::slice::from_ref(&lead))
            .unwrap();
        d.lock()
            .store
            .save_token_samples(
                &lead,
                &Cursor::default(),
                &[Sample {
                    key: "usage".into(),
                    turn: 1,
                    model: Some("claude-haiku".into()),
                    at: 1,
                    tokens: Tokens {
                        input: 4_200_000,
                        ..Default::default()
                    },
                }],
            )
            .unwrap();
        let cwd = Path::new(env!("CARGO_MANIFEST_DIR")).to_path_buf();
        let mut launch =
            super::super::context_packs::pack_launch(AgentKind::Claude, &cwd, "helper task");
        launch.parent = Some(helper.clone());
        launch.detached = false;
        launch.size = Default::default();
        let blocked = |limit| {
            d.set_goal_budget(&lead, limit, None).unwrap();
            d.stage_goal_reserve(&helper, |_, _, _, _| -> Result<()> {
                panic!("should start without asking")
            })
            .unwrap()
            .is_some()
        };
        assert!(!blocked(None));
        assert!(!blocked(Some(600)));
        assert!(!blocked(Some(525)));
        d.set_goal_budget(&lead, Some(500), None).unwrap();
        let approved = d
            .submit_usage_session(launch.clone(), false, false)
            .unwrap()
            .unwrap_err();
        let denied = d
            .submit_usage_session(launch.clone(), false, false)
            .unwrap()
            .unwrap_err();
        let parked = d
            .submit_usage_session(launch.clone(), false, false)
            .unwrap()
            .unwrap_err();
        assert!(approved.awaiting_goal_approval);
        assert!(
            approved
                .reason
                .contains("Goal Ship it has used $4.20 of $5.00")
        );
        let now = now_ms();
        let unrelated = queue(&d, now, Some(now + 100), true, false);
        assert!(
            d.starts().unwrap()[&approved.id]
                .goal_gate
                .as_ref()
                .unwrap()
                .resume_request
                .is_some()
        );
        let launches = std::cell::RefCell::new(Vec::new());
        d.tick_usage_queue_with(now + 100, |e| {
            launches.borrow_mut().push(e.start.id.clone());
            Ok(SessionId::new("other-session"))
        })
        .unwrap();
        assert_eq!(&*launches.borrow(), &[unrelated.id.clone()]);
        assert!(
            d.usage_start(&approved.id, None)
                .unwrap()
                .awaiting_goal_approval
        );

        d.ingest(
            &SessionUpdate::for_native(native),
            EventSource::Hook,
            vec![EventKind::TurnEnded {
                turn: None,
                reason: TurnEndReason::EndTurn,
                last_message: None,
            }],
        )
        .unwrap();
        for (start, answer) in [(&approved, "allow"), (&denied, "deny")] {
            let entries = d.starts().unwrap();
            let gate = entries[&start.id].goal_gate.as_ref().unwrap();
            assert_eq!(gate.lead, lead);
            d.answer_permission(&lead, &gate.request, answer, "fake-phone".into())
                .await
                .unwrap();
        }
        // No timer: the parked start waits for the owner after the old 90 s point.
        assert!(parked.deadline_ms.is_none());
        let later = now + 20 * 60_000;
        d.tick_usage_queue_with(later, |e| {
            assert!(e.goal_gate.is_some());
            launches.borrow_mut().push(e.start.id.clone());
            Ok(SessionId::new("approved-helper"))
        })
        .unwrap();
        assert_eq!(&*launches.borrow(), &[unrelated.id, approved.id.clone()]);
        assert_eq!(
            d.usage_start(&approved.id, None).unwrap().state,
            StartState::Started
        );
        assert!(
            d.usage_start(&denied.id, None)
                .unwrap()
                .note
                .unwrap()
                .contains("owner denied")
        );
        assert!(d.usage_start(&parked.id, None).unwrap().awaiting_goal_approval);

        // A late "Start anyway" still starts the parked helper.
        let card = d.starts().unwrap()[&parked.id]
            .goal_gate
            .as_ref()
            .unwrap()
            .request
            .clone();
        d.answer_permission(&lead, &card, "allow", "fake-phone".into())
            .await
            .unwrap();
        d.tick_usage_queue_with(later + 1, |e| {
            launches.borrow_mut().push(e.start.id.clone());
            Ok(SessionId::new("late-helper"))
        })
        .unwrap();
        assert_eq!(launches.borrow().last(), Some(&parked.id));

        // A brief change closes an unanswered card and cancels its start, without launching it.
        let changed = d
            .submit_usage_session(launch.clone(), false, false)
            .unwrap()
            .unwrap_err();
        assert!(changed.awaiting_goal_approval);
        // An approved start whose goal changes before dispatch is revalidated, not launched.
        let stale = d
            .submit_usage_session(launch.clone(), false, false)
            .unwrap()
            .unwrap_err();
        let stale_card = d.starts().unwrap()[&stale.id]
            .goal_gate
            .as_ref()
            .unwrap()
            .request
            .clone();
        d.answer_permission(&lead, &stale_card, "allow", "fake-phone".into())
            .await
            .unwrap();
        d.set_brief(&lead, "Ship it, differently", &[], "fake-phone".into(), None)
            .unwrap();
        d.tick_usage_queue_with(later + 2, |_| panic!("changed goal launched"))
            .unwrap();
        for id in [&changed.id, &stale.id] {
            let note = d.usage_start(id, None).unwrap().note.unwrap();
            assert!(note.contains("the goal changed"), "{note}");
        }

        // Clearing the goal's limit ends the goal: the open card closes and its start is canceled.
        let ended = d
            .submit_usage_session(launch, false, false)
            .unwrap()
            .unwrap_err();
        assert!(ended.awaiting_goal_approval);
        d.set_goal_budget(&lead, None, None).unwrap();
        d.tick_usage_queue_with(later + 3, |_| panic!("ended goal launched"))
            .unwrap();
        let note = d.usage_start(&ended.id, None).unwrap().note.unwrap();
        assert!(note.contains("the goal ended"), "{note}");
    }

    /// A goal over its reserve line (limit $5.00), with one lead and one helper.
    fn reserve_goal(d: &Arc<Daemon>) -> (SessionId, SessionLaunch) {
        use crate::daemon::tokens::{Cursor, Sample};
        use styr_core::ids::NativeSessionRef;
        use styr_core::usage::Tokens;

        let lead = d
            .set_sharing(&NativeSessionRef::new(AgentKind::Claude, "goal-lead"), true)
            .unwrap();
        let helper = d
            .set_sharing(&NativeSessionRef::new(AgentKind::Codex, "goal-helper"), true)
            .unwrap();
        d.remember_helper(&lead, AgentKind::Codex, &helper);
        d.brief_from_start(&lead, "Ship it", std::slice::from_ref(&lead))
            .unwrap();
        d.lock()
            .store
            .save_token_samples(
                &lead,
                &Cursor::default(),
                &[Sample {
                    key: "usage".into(),
                    turn: 1,
                    model: Some("claude-haiku".into()),
                    at: 1,
                    tokens: Tokens {
                        input: 4_200_000,
                        ..Default::default()
                    },
                }],
            )
            .unwrap();
        d.set_goal_budget(&lead, Some(500), None).unwrap();
        let cwd = Path::new(env!("CARGO_MANIFEST_DIR")).to_path_buf();
        let mut launch =
            super::super::context_packs::pack_launch(AgentKind::Claude, &cwd, "helper task");
        launch.parent = Some(helper);
        launch.detached = false;
        launch.size = Default::default();
        (lead, launch)
    }

    fn card_of(d: &Arc<Daemon>, start: &str) -> RequestId {
        d.starts().unwrap()[start]
            .goal_gate
            .as_ref()
            .unwrap()
            .request
            .clone()
    }

    #[tokio::test]
    async fn parked_reserve_card_survives_a_restart() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("store.db");
        let open = || Daemon::open(Store::open(&db).unwrap(), vec![]).unwrap();
        let d = open();
        let (lead, launch) = reserve_goal(&d);
        let parked = d
            .submit_usage_session(launch, false, false)
            .unwrap()
            .unwrap_err();
        assert!(parked.awaiting_goal_approval);
        drop(d);

        // Opening the daemon replays history; the parked card must stay open.
        let d = open();
        assert!(d.usage_start(&parked.id, None).unwrap().awaiting_goal_approval);
        d.recover_usage_queue().unwrap();
        let card = card_of(&d, &parked.id);
        d.answer_permission(&lead, &card, "allow", "fake-phone".into())
            .await
            .unwrap();
        let launches = std::cell::RefCell::new(Vec::new());
        d.tick_usage_queue_with(now_ms() + 1, |e| {
            launches.borrow_mut().push(e.start.id.clone());
            Ok(SessionId::new("late-helper"))
        })
        .unwrap();
        assert_eq!(&*launches.borrow(), &[parked.id.clone()]);
    }

    #[tokio::test]
    async fn approved_reserve_is_rechecked_after_a_restart() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("store.db");
        let open = || Daemon::open(Store::open(&db).unwrap(), vec![]).unwrap();
        let d = open();
        let (lead, launch) = reserve_goal(&d);
        let approved = d
            .submit_usage_session(launch, false, false)
            .unwrap()
            .unwrap_err();
        let card = card_of(&d, &approved.id);
        d.answer_permission(&lead, &card, "allow", "fake-phone".into())
            .await
            .unwrap();
        d.set_brief(&lead, "Ship it, differently", &[], "fake-phone".into(), None)
            .unwrap();
        drop(d);

        let d = open();
        d.recover_usage_queue().unwrap();
        d.tick_usage_queue_with(now_ms() + 1, |_| panic!("stale approval launched"))
            .unwrap();
        let note = d.usage_start(&approved.id, None).unwrap().note.unwrap();
        assert!(note.contains("the goal changed"), "{note}");
    }

    #[tokio::test]
    async fn ladder_near_limit_waits_without_substitution_and_rechecks() {
        use styr_core::budget::BudgetWindow;
        let d = Daemon::open(Store::open_in_memory().unwrap(), vec![]).unwrap();
        let now = now_ms();
        let mut claude = AgentBudget::new("claude");
        claude.add(BudgetWindow {
            kind: "5h".into(),
            used_fraction: 0.95,
            resets_at_ms: Some(now + 60_000),
            source: "fixture".into(),
            observed_at_ms: now,
            confidence: Default::default(),
        });
        d.budget.lock().unwrap().fixture = Some(Budget {
            at_ms: now,
            agents: vec![claude],
        });
        let session = SessionId::from("fake-first");
        assert!(
            d.claim_ladder_start(&session, AgentKind::Claude, false, false, 0.90)
                .unwrap()
                .is_none()
        );
        let key = format!("ladder-{session}");
        let start = d.usage_start(&key, None).unwrap();
        assert_eq!(start.state, StartState::Waiting);
        assert!(start.substitute.is_none());
        d.tick_usage_queue_with(now + 60_001, |_| panic!("the runner owns ladder launches"))
            .unwrap();
        assert!(
            d.claim_ladder_start(&session, AgentKind::Claude, false, false, 0.90)
                .unwrap()
                .is_none()
        );
        d.budget.lock().unwrap().fixture = Some(Budget {
            at_ms: now,
            agents: vec![AgentBudget::new("claude")],
        });
        d.tick_usage_queue_with(now + 60_002, |_| panic!("the runner owns ladder launches"))
            .unwrap();
        assert_eq!(
            d.claim_ladder_start(&session, AgentKind::Claude, false, false, 0.90)
                .unwrap(),
            Some(key.clone())
        );
        assert!(
            d.claim_ladder_start(&session, AgentKind::Claude, false, false, 0.90)
                .is_err()
        );
    }

    #[tokio::test]
    async fn cli_and_phone_pin_named_agents_and_auto_uses_rule() {
        use styr_core::routing::WorkKind;
        let d = Daemon::open(Store::open_in_memory().unwrap(), vec![]).unwrap();
        d.lock().store.set_meta("seen.codex", "fixture").unwrap();
        d.mark_verified(AgentKind::Codex, "fixture").unwrap();
        let now = now_ms();
        let mut codex = AgentBudget::new("codex");
        codex.out = Some(BudgetOut {
            until_ms: Some(now + 60_000),
            seen_at_ms: now,
            message: "usage limit reached".into(),
            source: "fixture".into(),
        });
        let mut claude = codex.clone();
        claude.agent = "claude".into();
        d.budget.lock().unwrap().fixture = Some(Budget {
            at_ms: now,
            agents: vec![codex, claude],
        });
        d.configure_routing(
            Some((
                WorkKind::PlanDesign,
                AgentKind::Codex,
                "gpt-6.2-sol".into(),
                "high".into(),
            )),
            false,
            None,
        )
        .unwrap();
        use styr_core::ipc::{Request, Response};
        use styr_core::phone::{ClientMsg, ServerMsg};
        let cwd = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        let prompt = Some("Design a new architecture".into());
        let mut ids = vec![];
        for request in [
            Request::StartSession {
                read_only: false,
                area: None,
                pack: false,
                agent: AgentKind::Claude,
                auto_agent: false,
                cwd: cwd.clone(),
                prompt: prompt.clone(),
                cmux_workspace: None,
                launch_id: None,
                size: None,
                model: None,
                effort: None,
                wait_ok: true,
                terminal: false,
                allow_api_billing: false,
            },
            Request::StartWorktreeSession {
                ladder_minutes: None,
                agent: AgentKind::Claude,
                auto_agent: false,
                cwd: cwd.clone(),
                prompt: prompt.clone(),
                cmux_workspace: None,
                launch_id: None,
                base: None,
                size: Some(styr_core::size::SizeAsk::Auto),
                model: None,
                effort: None,
                wait_ok: true,
                terminal: false,
                allow_api_billing: false,
            },
        ] {
            let Response::QueuedStart { start } = d.handle_as_test_owner(request).await else {
                panic!("CLI start must be queued before it launches");
            };
            assert_eq!(start.agent, AgentKind::Claude);
            ids.push(start.id);
        }
        let reply = crate::api::submit_phone_start(
            &d,
            ClientMsg::StartSession {
                agent: AgentKind::Claude,
                cwd: cwd.to_string_lossy().into_owned(),
                prompt,
                compare: None,
                goal: false,
                worktree: false,
                size: None,
                model: None,
                effort: None,
                allow_api_billing: false,
            },
            "phone-fixture",
            None,
        );
        let ServerMsg::StartQueued { start } = reply else {
            panic!("phone start must be queued before it launches: {reply:?}");
        };
        assert_eq!(start.agent, AgentKind::Claude);
        ids.push(start.id);
        let Response::QueuedStart { start } = d
            .handle_as_test_owner(Request::StartSession {
                read_only: false,
                area: None,
                pack: false,
                agent: AgentKind::Claude,
                auto_agent: true,
                cwd: cwd.clone(),
                prompt: Some("Design a new architecture".into()),
                cmux_workspace: None,
                launch_id: None,
                size: None,
                model: None,
                effort: None,
                wait_ok: true,
                terminal: false,
                allow_api_billing: false,
            })
            .await
        else {
            panic!("auto start must be queued")
        };
        assert_eq!(start.agent, AgentKind::Codex);
        assert!(
            start
                .routing_reason
                .as_deref()
                .unwrap()
                .contains("plan-design → codex")
        );
        let auto_id = start.id;
        // Already queued decisions survive edits/reset and retain their original rule.
        d.configure_routing(None, true, None).unwrap();
        let entries = d.starts().unwrap();
        for (id, expected_agent, expected_model) in ids
            .into_iter()
            .map(|id| (id, AgentKind::Claude, "opus"))
            .chain([(auto_id, AgentKind::Codex, "gpt-6.2-sol")])
        {
            let Target::Session(launch) = &entries[&id].target else {
                panic!()
            };
            let (agent, choice) = launch.routed.as_ref().unwrap();
            assert_eq!(*agent, expected_agent);
            assert_eq!(choice.model.as_deref(), Some(expected_model));
            assert_eq!(choice.routing_kind, Some(WorkKind::PlanDesign));
            assert!(
                choice
                    .routing_reason
                    .as_deref()
                    .unwrap()
                    .contains("plan-design")
            );
        }
    }

    #[tokio::test]
    async fn queued_auto_named_model_is_pinned_and_substitution_explains_model_loss() {
        use styr_core::ipc::{Request, Response};
        let d = Daemon::open(Store::open_in_memory().unwrap(), vec![]).unwrap();
        let now = now_ms();
        let mut claude = AgentBudget::new("claude");
        claude.out = Some(BudgetOut {
            until_ms: Some(now + 60_000),
            seen_at_ms: now,
            message: "usage limit reached".into(),
            source: "fixture".into(),
        });
        let mut codex = AgentBudget::new("codex");
        codex.verified = true;
        d.budget.lock().unwrap().fixture = Some(Budget {
            at_ms: now,
            agents: vec![claude, codex],
        });
        d.configure_routing(
            Some((
                styr_core::routing::WorkKind::PlanDesign,
                AgentKind::Codex,
                "gpt-6.2-sol".into(),
                "high".into(),
            )),
            false,
            None,
        )
        .unwrap();
        let Response::QueuedStart { start } = d
            .handle_as_test_owner(Request::StartSession {
                read_only: false,
                area: None,
                pack: false,
                agent: AgentKind::Codex,
                auto_agent: true,
                cwd: std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")),
                prompt: Some("Design a new architecture".into()),
                cmux_workspace: None,
                launch_id: None,
                size: Some(styr_core::size::SizeAsk::Large),
                model: Some("opus".into()),
                effort: None,
                wait_ok: false,
                terminal: true,
                allow_api_billing: false,
            })
            .await
        else {
            panic!("named model must queue on Claude")
        };
        assert_eq!(start.agent, AgentKind::Claude);
        assert_eq!(start.substitute, Some(AgentKind::Codex));
        let entries = d.starts().unwrap();
        let Target::Session(launch) = &entries[&start.id].target else {
            panic!()
        };
        let (picked, choice) = launch.routed.as_ref().unwrap();
        assert_eq!(*picked, AgentKind::Claude);
        assert_eq!(choice.model.as_deref(), Some("opus"));
        d.decide_start(&start.id, None, StartChoice::Substitute, now + 1)
            .unwrap();
        d.complete_usage_start(&start.id, now + 2, Ok("fake-session".into()))
            .unwrap();
        let note = d.usage_start(&start.id, None).unwrap().note.unwrap();
        assert!(
            note.contains("Your model opus cannot be used on Codex"),
            "{note}"
        );
    }

    #[tokio::test]
    async fn deferred_new_session_drops_all_injected_context() {
        let d = Daemon::open(Store::open_in_memory().unwrap(), vec![]).unwrap();
        let now = now_ms();
        let mut agent = AgentBudget::new("claude");
        agent.out = Some(BudgetOut {
            until_ms: Some(now + 60_000),
            seen_at_ms: now,
            message: "usage limit reached".into(),
            source: "test".into(),
        });
        d.budget.lock().unwrap().fixture = Some(Budget {
            at_ms: now,
            agents: vec![agent],
        });
        let mut launch = super::super::context_packs::pack_launch(
            AgentKind::Claude,
            Path::new(env!("CARGO_MANIFEST_DIR")),
            "real task",
        );
        launch.detached = false;
        launch.include_handoffs = true;
        launch.background = Some("must not survive the queue".into());
        let start = d
            .submit_usage_session(launch, true, true)
            .unwrap()
            .unwrap_err();
        let entry = d.starts().unwrap().remove(&start.id).unwrap();
        let Target::Session(queued) = entry.target else {
            panic!("not a session")
        };
        assert!(!queued.include_handoffs);
        assert!(queued.background.is_none());
        assert_eq!(queued.prompt.as_deref(), Some("real task"));
    }

    #[tokio::test]
    async fn start_session_with_failed_pack_keeps_fallback_notice_in_queue() {
        use styr_core::event::{EventKind, EventSource, Level};
        use styr_core::ipc::{Request, Response};
        use styr_core::size::SizeAsk;
        let d = Daemon::open(Store::open_in_memory().unwrap(), vec![]).unwrap();
        let now = now_ms();
        let mut agent = AgentBudget::new("claude");
        agent.out = Some(BudgetOut {
            until_ms: Some(now + 60_000),
            seen_at_ms: now,
            message: "usage limit reached".into(),
            source: "test".into(),
        });
        d.budget.lock().unwrap().fixture = Some(Budget {
            at_ms: now,
            agents: vec![agent],
        });
        let cwd = Path::new(env!("CARGO_MANIFEST_DIR"));
        let (repo, area, _) = super::super::context_packs::scope(cwd, Some("src")).unwrap();
        // Simulate the result of an existing helper, without opening a real agent.
        let (flight, _) = tokio::sync::watch::channel(Some(Err("fake pack helper failure".into())));
        d.pack_in_flight
            .lock()
            .unwrap()
            .insert((repo, area.clone()), flight);
        let request = |area: String, pack| Request::StartSession {
            read_only: false,
            area: Some(area),
            pack,
            auto_agent: false,
            agent: AgentKind::Claude,
            cwd: cwd.into(),
            prompt: Some("real task".into()),
            cmux_workspace: None,
            launch_id: None,
            size: Some(SizeAsk::Large),
            model: None,
            effort: None,
            wait_ok: true,
            terminal: true,
            allow_api_billing: false,
        };
        let response = d.handle_as_test_owner(request(area, true)).await;
        let Response::QueuedStart { start } = response else {
            panic!("expected a queued start, got {response:?}");
        };
        let entry = d.starts().unwrap().remove(&start.id).unwrap();
        let Target::Session(queued) = entry.target else {
            panic!("not a session")
        };
        assert!(!queued.include_handoffs);
        assert!(queued.background.is_none());
        assert_eq!(queued.prompt.as_deref(), Some("real task"));
        assert!(
            queued
                .pack_notice
                .as_deref()
                .unwrap()
                .contains("fake pack helper failure")
        );
        let (picked, choice) = queued.routed.as_ref().unwrap();
        assert_eq!(*picked, AgentKind::Claude);
        let routing_reason = choice.routing_reason.clone();
        assert!(routing_reason.is_some());
        // The persisted queued launch still records the notice and routing choice after approval.
        let id = d
            .launch_usage_session_with(
                queued,
                Some((AgentKind::Claude, "usage reset")),
                |agent, launch, prompt, size, include_handoffs| {
                    d.launch_at_with_id(
                        agent,
                        Path::new(&launch.cwd).to_owned(),
                        prompt,
                        launch.device.clone(),
                        None,
                        None,
                        crate::launcher::random_hex(),
                        size,
                        None,
                        launch.area.as_deref(),
                        include_handoffs,
                        |_, _, _, _, _| Ok("fake"),
                    )
                },
            )
            .unwrap();
        assert_eq!(
            d.summary(&id)
                .unwrap()
                .unwrap()
                .size
                .unwrap()
                .routing_reason,
            routing_reason
        );
        // The user's text, plus the `styr check` hint when the folder has checks
        // (this checkout does), never the pack's failure text.
        let text = d.terminals.take_queued(&id).unwrap().text;
        assert!(
            text == "real task" || text.starts_with("real task\n\n[Styrman note:"),
            "{text}"
        );
        assert!(d.events(&id, 0, 100).unwrap().iter().any(|ev| {
            ev.source == EventSource::Daemon
                && matches!(&ev.kind, EventKind::Notice { level: Level::Warning, text }
                    if text.contains("fake pack helper failure"))
        }));

        // A scope error is also nonfatal to a packed start. A bare --area
        // request still has its existing validation.
        let bad_area = "bad\narea".to_owned();
        assert!(matches!(
            d.handle_as_test_owner(request(bad_area.clone(), false))
                .await,
            Response::Error { .. }
        ));
        let Response::QueuedStart { start } = d.handle_as_test_owner(request(bad_area, true)).await
        else {
            panic!("scope failure should fall back to an ordinary queued start");
        };
        let entry = d.starts().unwrap().remove(&start.id).unwrap();
        let Target::Session(queued) = entry.target else {
            panic!("not a session")
        };
        assert!(queued.area.is_none());
        assert!(
            queued
                .pack_notice
                .as_deref()
                .unwrap()
                .contains("invalid area")
        );
    }

    #[tokio::test]
    async fn wait_survives_restart_and_launches_once_at_reset() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("store.db");
        let open = || Daemon::open(Store::open(&db).unwrap(), vec![]).unwrap();
        let now = 1_000_000;
        let reset = now + 60_000;
        let d = open();
        assert_eq!(
            queue(&d, now, Some(reset), true, true).state,
            StartState::Waiting
        );
        drop(d);

        let d = open();
        d.recover_usage_queue().unwrap();
        d.tick_usage_queue_with(reset - 1, |_| panic!("started before reset"))
            .unwrap();
        let launches = Cell::new(0);
        d.tick_usage_queue_with(reset, |entry| {
            assert_eq!(entry.actual, AgentKind::Codex);
            launches.set(launches.get() + 1);
            Ok("fake-session".into())
        })
        .unwrap();
        d.tick_usage_queue_with(reset + 1, |_| panic!("started twice"))
            .unwrap();
        assert_eq!(launches.get(), 1);
        assert_eq!(
            d.usage_start("start-1", None).unwrap().session,
            Some("fake-session".into())
        );
    }

    #[tokio::test]
    async fn phone_timeout_picks_suggested_agent_and_records_it() {
        let d = Daemon::open(Store::open_in_memory().unwrap(), vec![]).unwrap();
        let now = 1_000_000;
        let start = queue(&d, now, None, false, false);
        assert_eq!(start.state, StartState::Asking);
        d.edit_starts(|queue| {
            let start = &mut queue.get_mut(&start.id).unwrap().start;
            start.substitute = Some(AgentKind::Antigravity);
            start.suggested = StartChoice::Substitute;
            Ok(())
        })
        .unwrap();
        let deadline = start.deadline_ms.unwrap();
        d.tick_usage_queue_with(deadline - 1, |_| panic!("started before answer deadline"))
            .unwrap();
        d.tick_usage_queue_with(deadline, |entry| {
            assert_eq!(entry.actual, AgentKind::Antigravity);
            Ok("fake-agy".into())
        })
        .unwrap();
        let start = d.usage_start(&start.id, None).unwrap();
        assert_eq!(start.state, StartState::Started);
        assert!(
            start
                .note
                .unwrap()
                .starts_with("Decision timed out. Styrman chose to use agy.")
        );
    }

    #[tokio::test]
    async fn terminal_timeout_never_substitutes() {
        for reset in [None, Some(10_000_000)] {
            let d = Daemon::open(Store::open_in_memory().unwrap(), vec![]).unwrap();
            let start = queue(&d, 1_000_000, reset, false, true);
            assert_eq!(
                start.suggested,
                if reset.is_some() {
                    StartChoice::Wait
                } else {
                    StartChoice::Cancel
                }
            );
            d.edit_starts(|queue| {
                let start = &mut queue.get_mut(&start.id).unwrap().start;
                start.substitute = Some(AgentKind::Antigravity);
                start.suggested = StartChoice::Substitute;
                Ok(())
            })
            .unwrap();
            d.tick_usage_queue_with(start.deadline_ms.unwrap(), |_| {
                panic!("unexpected terminal launch")
            })
            .unwrap();
            assert_eq!(
                d.usage_start(&start.id, None).unwrap().state,
                if reset.is_some() {
                    StartState::Waiting
                } else {
                    StartState::Canceled
                }
            );
        }
    }

    #[tokio::test]
    async fn usage_push_only_reaches_devices_that_can_see_start() {
        let f = crate::daemon::team::tests::fixture();
        let now = 1_000_000;
        let start = queue(&f.d, now, Some(now + 60_000), true, true);
        f.d.edit_starts(|queue| {
            let entry = queue.get_mut(&start.id).unwrap();
            if let Target::Session(launch) = &mut entry.target {
                launch.owner = Some(f.sam.clone());
            }
            Ok(())
        })
        .unwrap();
        assert!(f.d.can_receive_usage(&f.ada_dev, Some(&start.id)));
        assert!(f.d.can_receive_usage(&f.sam_dev, Some(&start.id)));
        assert!(!f.d.can_receive_usage(&f.pat_dev, Some(&start.id)));
        assert!(!f.d.can_receive_usage(&f.ada_dev, None));
    }

    #[tokio::test]
    async fn canceled_wait_stays_canceled() {
        let d = Daemon::open(Store::open_in_memory().unwrap(), vec![]).unwrap();
        let now = 1_000_000;
        let reset = now + 60_000;
        let start = queue(&d, now, Some(reset), true, true);
        d.decide_start(&start.id, None, StartChoice::Cancel, now + 1)
            .unwrap();
        d.tick_usage_queue_with(reset, |_| panic!("started despite cancellation"))
            .unwrap();
        assert_eq!(
            d.usage_start(&start.id, None).unwrap().state,
            StartState::Canceled
        );
    }

    /// A daemon that last saw the subscription just now, with a Console sign-in
    /// cached, an owner's terminal and an agent bound to the launch "own".
    fn api_billing_daemon() -> (Arc<Daemon>, u32, u32) {
        use styr_core::event::EventSource;
        const OWNER: u32 = 4_300_001;
        const WRAPPER: u32 = 4_300_002;
        const AGENT: u32 = 4_300_003;
        const SHELL: u32 = 4_300_004;
        const LOGIN: u32 = 4_300_005;
        let d = Daemon::open(Store::open_in_memory().unwrap(), vec![]).unwrap();
        d.set_test_processes(&[
            (OWNER, SHELL, "styr", false),
            (SHELL, LOGIN, "zsh", false),
            (LOGIN, 1, "login", false),
            (WRAPPER, 1, "styr", true),
            (AGENT, WRAPPER, "styr", false),
        ]);
        d.callers.note_wrapper("own", Some(WRAPPER));
        let native = styr_core::ids::NativeSessionRef::new(AgentKind::Claude, "own");
        d.ingest(
            &styr_core::ipc::SessionUpdate::for_native(native.clone()),
            EventSource::Daemon,
            vec![],
        )
        .unwrap();
        let session = d.set_sharing(&native, true).unwrap();
        d.terminals.link_pending(&session, "own");
        d.fake_claude_status(
            r#"{"loggedIn":true,"authMethod":"api_key","apiProvider":"firstParty"}"#,
        );
        (d, OWNER, AGENT)
    }

    /// `styr new --read-only --allow-api-billing`.
    fn allowed_start(launch_id: Option<&str>) -> styr_core::ipc::Request {
        styr_core::ipc::Request::StartSession {
            read_only: true,
            area: None,
            pack: false,
            agent: AgentKind::Claude,
            auto_agent: false,
            cwd: env!("CARGO_MANIFEST_DIR").into(),
            prompt: Some("example".into()),
            cmux_workspace: None,
            launch_id: launch_id.map(str::to_owned),
            size: None,
            model: None,
            effort: None,
            wait_ok: true,
            terminal: false,
            allow_api_billing: true,
        }
    }

    fn claude_usage(d: &Daemon, out: bool) {
        let now = now_ms();
        let mut agent = AgentBudget::new("claude");
        agent.out = out.then(|| BudgetOut {
            until_ms: Some(now + 60_000),
            seen_at_ms: now,
            message: "usage limit reached".into(),
            source: "test".into(),
        });
        d.budget.lock().unwrap().fixture = Some(Budget {
            at_ms: now,
            agents: vec![agent],
        });
    }

    fn queued_override(d: &Daemon, id: &str) -> bool {
        let Target::Session(launch) = &d.starts().unwrap()[id].target else {
            panic!("not a session")
        };
        launch.allow_api_billing
    }

    #[tokio::test]
    async fn api_billing_override_is_ignored_from_an_agent() {
        use styr_core::ipc::Response;
        let (d, _, agent) = api_billing_daemon();
        claude_usage(&d, false);
        let mut request = allowed_start(Some("own"));
        if let styr_core::ipc::Request::StartSession { read_only, .. } = &mut request {
            *read_only = false;
        }
        let reply = d.handle_from_test_peer(request, agent).await;
        let Response::Error { message } = &reply else {
            panic!("an agent's override must not start: {reply:?}")
        };
        assert!(message.contains("only the owner"), "{message}");
        assert!(!message.contains("--allow-api-billing"), "{message}");

        // Nor does it wait in the queue with the override.
        claude_usage(&d, true);
        let reply = d
            .handle_from_test_peer(allowed_start(Some("own")), agent)
            .await;
        let Response::QueuedStart { start } = reply else {
            panic!("should queue: {reply:?}")
        };
        assert!(!queued_override(&d, &start.id));
    }

    #[tokio::test]
    async fn api_billing_override_is_kept_from_the_owners_terminal() {
        use styr_core::ipc::Response;
        let (d, owner, _) = api_billing_daemon();
        claude_usage(&d, true);
        let reply = d.handle_from_test_peer(allowed_start(None), owner).await;
        let Response::QueuedStart { start } = reply else {
            panic!("should queue: {reply:?}")
        };
        assert!(queued_override(&d, &start.id));
    }

    #[tokio::test]
    async fn api_billing_override_from_the_phone_is_the_owners_only() {
        use crate::policy::{Person, Role};
        use styr_core::phone::{ClientMsg, ServerMsg};
        let (d, _, _) = api_billing_daemon();
        claude_usage(&d, true);
        let person = |role| Person {
            id: "p".into(),
            name: "Pat".into(),
            role,
        };
        for (actor, expected) in [
            (None, true),
            (Some(person(Role::Owner)), true),
            (Some(person(Role::Member)), false),
        ] {
            let reply = crate::api::submit_phone_start(
                &d,
                ClientMsg::StartSession {
                    agent: AgentKind::Claude,
                    cwd: env!("CARGO_MANIFEST_DIR").into(),
                    prompt: Some("example".into()),
                    compare: None,
                    goal: false,
                    worktree: false,
                    size: Some(styr_core::size::SizeAsk::Large),
                    model: None,
                    effort: None,
                    allow_api_billing: true,
                },
                "phone-fixture",
                actor.as_ref(),
            );
            let ServerMsg::StartQueued { start } = reply else {
                panic!("should queue: {reply:?}")
            };
            assert_eq!(queued_override(&d, &start.id), expected);
        }
    }
}
