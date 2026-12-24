//! Picking the model by task size (see `styr_core::size`): the size table in
//! styrd's settings, turning a size into a model and effort for the agent that
//! will run (after any budget fallback), and what each sized session got and how
//! it went.

use super::{Daemon, now_ms};
use crate::store::size_store::SizeRecord;
use anyhow::Result;
use std::collections::BTreeMap;
use std::path::Path;
use styr_core::budget::{FreeRule, Gear, GearMode};
use styr_core::checks::ChecksState;
use styr_core::event::{EventKind, TurnEndReason};
use styr_core::ids::{AgentKind, SessionId};
use styr_core::routing::{RoutingTable, SizeBias, WorkKind, classify, confident_named_route};
use styr_core::size::{SizeAsk, SizeChoice, SizeStat, SizeTable, TaskSize, resolve};

const TABLE_KEY: &str = "size_table";
/// A bigger size asked by the same asker in the same repo within this long
/// counts as the earlier run being re-asked bigger.
const RESIZE_WINDOW_MS: i64 = 6 * 3600 * 1000;
/// The stats look this far back.
const STATS_DAYS: i64 = 90;
const STATS_MAX: usize = 500;

/// What a start asked for: a size and/or a model and effort by name.
#[derive(Debug, Clone, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct SizeRequest {
    pub size: Option<SizeAsk>,
    pub model: Option<String>,
    pub effort: Option<String>,
    #[serde(default)]
    pub auto_agent: bool,
    #[serde(default)]
    pub pin_agent: bool,
}

impl SizeRequest {
    pub fn sized(size: Option<SizeAsk>) -> Self {
        Self {
            size,
            pin_agent: true,
            ..Default::default()
        }
    }
}

/// Resolve a model's provider before resolving any rule. A conflicting named
/// provider is an error, not a silent change to what the user requested.
fn requested_agent(agent: AgentKind, req: &SizeRequest) -> Result<AgentKind> {
    if let Some(model) = req.model.as_deref() {
        let owner = styr_core::routing::model_agent(model);
        if req.auto_agent && !req.pin_agent {
            return owner.ok_or_else(|| {
                anyhow::anyhow!("unknown provider for model '{model}'; name the agent explicitly")
            });
        }
        anyhow::ensure!(
            owner.is_none_or(|owner| owner == agent),
            "model '{model}' belongs to {}, not {agent}",
            owner.unwrap_or(agent)
        );
    }
    Ok(agent)
}

fn work_kind(
    routing: &RoutingTable,
    req: &SizeRequest,
    prompt: Option<&str>,
) -> (WorkKind, String) {
    let (kind, signals) = classify(prompt, routing.bias);
    (
        req.size
            .and_then(SizeAsk::size)
            .map(WorkKind::for_size)
            .unwrap_or(kind),
        signals,
    )
}

fn explicit_only(req: &SizeRequest, prompt: Option<&str>) -> bool {
    req.size.is_none()
        && (req.model.is_some()
            || req.effort.is_some()
            || prompt.is_none_or(|p| p.trim().is_empty()))
}

/// Resolve the work kind before reading usage. Only auto starts can select
/// another provider via a rule; an explicit model always pins its provider.
pub(crate) fn routed_choice(
    table: &SizeTable,
    routing: &RoutingTable,
    agent: AgentKind,
    req: &SizeRequest,
    prompt: Option<&str>,
) -> Result<(AgentKind, SizeChoice)> {
    let safe = |v: &Option<String>| v.as_deref().is_none_or(styr_core::size::safe_name);
    anyhow::ensure!(
        safe(&req.model) && safe(&req.effort),
        "that isn't a model or effort name"
    );
    let agent = requested_agent(agent, req)?;
    if explicit_only(req, prompt) {
        return Ok((
            agent,
            SizeChoice::explicit(agent, req.model.as_deref(), req.effort.as_deref()),
        ));
    }
    let explicit = req.size.and_then(SizeAsk::size);
    let (kind, signals) = work_kind(routing, req, prompt);
    if (!req.auto_agent || req.pin_agent)
        && explicit.is_none()
        && req.model.is_none()
        && req.effort.is_none()
        && prompt.is_none_or(|p| !confident_named_route(p, kind))
    {
        let mut choice = SizeChoice::explicit(agent, None, None);
        choice.routing_reason = Some("unsure: agent default".into());
        return Ok((agent, choice));
    }
    let rule = routing.overrides.get(&kind);
    let picked = if req.auto_agent && !req.pin_agent && req.model.is_none() {
        rule.map_or(agent, |r| r.agent)
    } else {
        agent
    };
    let entry = rule
        .filter(|r| r.agent == picked)
        .map(|r| r.choice.clone())
        .unwrap_or_else(|| routing.entry(kind, picked, table));
    let size = explicit.unwrap_or(kind.size());
    let model = req.model.clone().or(entry.model);
    if let Some(model) = model.as_deref()
        && let Some(owner) = styr_core::routing::model_agent(model)
    {
        anyhow::ensure!(
            owner == picked,
            "configured model '{model}' belongs to {owner}, not {picked}"
        );
    }
    let effort = req.effort.clone().or(entry.effort);
    let mut choice = resolve(
        table,
        picked,
        size,
        explicit.is_none().then_some(signals.as_str()),
        model.as_deref(),
        effort.as_deref(),
        None,
    );
    choice.model = model;
    choice.model_explicit = req.model.is_some();
    choice.effort = effort;
    let model = choice.model.as_deref().unwrap_or("default model");
    let effort = choice
        .effort
        .as_deref()
        .map(|e| format!(" ({e} effort)"))
        .unwrap_or_default();
    choice.why = if explicit.is_none() {
        format!("guessed {size} task ({signals}) → {model}{effort}")
    } else {
        format!("{size} task → {model}{effort}")
    };
    let description = styr_core::size::SizeEntry {
        model: choice.model.clone(),
        effort: choice.effort.clone(),
    }
    .describe();
    choice.routing_kind = Some(kind);
    choice.routing_reason = Some(format!(
        "{} → {} {}",
        kind.name(),
        styr_core::size::short_agent(picked),
        description
    ));
    Ok((picked, choice))
}

/// Apply a capacity substitution *after* routing. Never pass model names
/// from one provider to another; retain the original decision separately.
pub(crate) fn substitute_choice(
    table: &SizeTable,
    requested: AgentKind,
    actual: AgentKind,
    mut choice: SizeChoice,
    reason: &str,
) -> SizeChoice {
    if actual != requested {
        let old_model = choice.model.clone();
        let model_explicit = choice.model_explicit;
        choice.model_explicit = false;
        let entry = if choice.size.is_none() {
            // An unsized default launch remains a default launch on substitute.
            styr_core::size::SizeEntry {
                model: None,
                effort: choice.effort.clone(),
            }
        } else if choice.routing_kind.is_some_and(WorkKind::judgment) {
            table.judgment(actual)
        } else {
            table.entry(actual, choice.size.unwrap_or(TaskSize::Medium))
        };
        choice.model = entry.model.filter(|model| {
            let compatible = styr_core::routing::model_agent(model).is_none_or(|owner| owner == actual);
            if !compatible {
                tracing::warn!(%actual, %model, "substitution size table contains a model for another agent; using default model");
            }
            compatible
        });
        let mut reason = reason.to_owned();
        choice.effort = entry.effort.filter(|effort| {
            let valid = match actual {
                AgentKind::Claude => styr_core::size::CLAUDE_EFFORTS.contains(&effort.as_str()),
                AgentKind::Codex => {
                    ["minimal", "low", "medium", "high", "xhigh"].contains(&effort.as_str())
                }
                AgentKind::Antigravity => ["low", "medium", "high"].contains(&effort.as_str()),
                AgentKind::Pty => false,
            };
            if !valid {
                reason.push_str(&format!(
                    "; {effort} effort is not supported on {}; using its default effort",
                    styr_core::size::short_agent(actual)
                ));
            }
            valid
        });
        choice.why = format!(
            "{}; now {} ({}) because {reason}",
            choice.why,
            styr_core::size::short_agent(actual),
            entry_description(&choice)
        );
        let earlier = choice.substitution.take();
        let reason = match old_model {
            Some(model) => format!(
                "{reason}; {} {model} cannot be used on {}",
                if model_explicit {
                    "your model"
                } else {
                    "the rule's model"
                },
                styr_core::size::short_agent(actual)
            ),
            None => reason,
        };
        choice.record_substitution(requested, actual, &reason);
        if let Some(earlier) = earlier {
            choice.substitution = Some(format!("{earlier} {}", choice.substitution.unwrap()));
        }
    }
    choice
}

/// Compare with the configured flags. Claude has ordered model families.
/// Other providers have no stable ordering for arbitrary named models, so only
/// the configured Small and Medium models are accepted as within the ceiling.
pub(super) fn exceeds_goal_helper_cap(
    table: &SizeTable,
    agent: AgentKind,
    choice: &SizeChoice,
) -> bool {
    let medium = table.entry(agent, TaskSize::Medium);
    let small = table.entry(agent, TaskSize::Small);
    let family_rank = |name: &str| {
        let name = name.to_ascii_lowercase();
        let name = name.split('[').next().unwrap_or(&name);
        ["haiku", "sonnet", "opus"].iter().position(|family| {
            name == *family
                || (name.starts_with("claude-") && name.split('-').any(|p| p == *family))
        })
    };
    let allowed_model = choice.model == medium.model
        || (choice.model.is_some()
            && choice.model == small.model
            && small.model != table.entry(agent, TaskSize::Large).model)
        || (agent == AgentKind::Claude
            && matches!(
                (choice.model.as_deref().and_then(family_rank), medium.model.as_deref().and_then(family_rank)),
                (Some(model), Some(ceiling)) if model <= ceiling
            ));
    let effort_rank = |effort: &str| {
        ["minimal", "low", "medium", "high", "xhigh", "max"]
            .iter()
            .position(|level| effort.eq_ignore_ascii_case(level))
    };
    let allowed_effort = choice.effort.is_none()
        || choice.effort == medium.effort
        || match (choice.effort.as_deref(), medium.effort.as_deref()) {
            (Some(effort), Some(ceiling)) => {
                matches!((effort_rank(effort), effort_rank(ceiling)), (Some(e), Some(c)) if e <= c)
            }
            _ => false,
        };
    choice.size == Some(TaskSize::Large) || !allowed_model || !allowed_effort
}

pub(super) const GOAL_HELPER_CAP_NOTICE: &str = "Goal helper capped at medium.";

pub(super) fn cap_goal_helper(table: &SizeTable, agent: AgentKind, choice: &mut SizeChoice) {
    if !exceeds_goal_helper_cap(table, agent, choice) {
        return;
    }
    let entry = table.entry(agent, TaskSize::Medium);
    choice.size = Some(TaskSize::Medium);
    choice.why = format!("medium task → {}", entry.describe());
    choice.routing_kind = Some(WorkKind::HandsOnCode);
    choice.routing_reason = Some(format!(
        "medium → {} {}",
        styr_core::size::short_agent(agent),
        entry.describe()
    ));
    choice.model = entry.model;
    choice.effort = entry.effort;
    choice.model_explicit = false;
    choice.substitution = Some(GOAL_HELPER_CAP_NOTICE.into());
}

pub(super) const ECO_NOTICE: &str = "Eco gear: helper one size smaller.";

/// Eco gear: a helper's size goes one step down (large → medium → small), with that
/// size's model and effort for `agent`. False when it can't (small, or no size).
pub(super) fn eco_step_down(table: &SizeTable, agent: AgentKind, choice: &mut SizeChoice) -> bool {
    let smaller = match choice.size {
        Some(TaskSize::Large) => TaskSize::Medium,
        Some(TaskSize::Medium) => TaskSize::Small,
        _ => return false,
    };
    let entry = table.entry(agent, smaller);
    choice.size = Some(smaller);
    choice.why = format!("{smaller} task → {}", entry.describe());
    choice.routing_reason = Some(format!(
        "{smaller} → {} {} (eco)",
        styr_core::size::short_agent(agent),
        entry.describe()
    ));
    choice.model = entry.model;
    choice.effort = entry.effort;
    choice.model_explicit = false;
    choice.substitution = Some(ECO_NOTICE.into());
    true
}

/// Default starts have neither flags nor a size record.
pub(crate) fn launch_choice(choice: SizeChoice) -> Option<SizeChoice> {
    (choice.size.is_some()
        || choice.model.is_some()
        || choice.effort.is_some()
        || choice.substitution.is_some()
        || choice.routing_reason.is_some())
    .then_some(choice)
}

fn warn_corrupt_routing(error: serde_json::Error) {
    tracing::warn!(%error, "stored routing_table is corrupt; using defaults (an explicit routing edit will replace it)");
}

fn read_routing(
    json: Option<&str>,
    warned: &std::sync::Once,
    warn: impl FnOnce(serde_json::Error),
) -> RoutingTable {
    match json.map(serde_json::from_str) {
        Some(Ok(table)) => table,
        Some(Err(error)) => {
            warned.call_once(|| warn(error));
            RoutingTable::default()
        }
        None => RoutingTable::default(),
    }
}

fn entry_description(choice: &SizeChoice) -> String {
    styr_core::size::SizeEntry {
        model: choice.model.clone(),
        effort: choice.effort.clone(),
    }
    .describe()
}

fn same_launch_model(agent: AgentKind, chosen: &str, actual: &str) -> bool {
    fn family(model: &str) -> &str {
        model
            .trim_start_matches("models/")
            .trim_start_matches("claude-")
            .trim_end_matches("-latest")
            .trim_end_matches("-preview")
    }
    let normalize = |model: &str| {
        model
            .to_ascii_lowercase()
            .split(|c: char| !(c.is_ascii_alphanumeric() || c == '.'))
            .filter(|part| !part.is_empty())
            .collect::<Vec<_>>()
            .join("-")
    };
    let chosen = normalize(chosen.trim_start_matches("models/"));
    let actual = normalize(actual.trim_start_matches("models/"));
    let (chosen, actual) = (family(&chosen), family(&actual));
    if chosen == actual {
        return true;
    }
    match agent {
        AgentKind::Claude => ["haiku", "sonnet", "opus"].iter().any(|name| {
            chosen.split('-').any(|part| part == *name)
                && actual.split('-').any(|part| part == *name)
        }),
        AgentKind::Codex | AgentKind::Antigravity => {
            // Provider aliases may expand to a dated or preview variant.
            [(chosen, actual), (actual, chosen)]
                .iter()
                .any(|(short, long)| {
                    long.strip_prefix(short)
                        .is_some_and(|suffix| suffix.starts_with('-'))
                })
        }
        _ => false,
    }
}

/// `~/work/app` for a path in the home directory.
fn tilde(p: &str) -> String {
    match std::env::var("HOME") {
        Ok(h) if !h.is_empty() && p.starts_with(&h) => format!("~{}", &p[h.len()..]),
        _ => p.to_owned(),
    }
}

/// How sized runs went, per repo, agent and size (pure).
pub(crate) fn stats(rows: &[(SizeRecord, Outcome)]) -> Vec<SizeStat> {
    #[derive(Default)]
    struct Acc {
        runs: u32,
        checked: u32,
        failed: u32,
        errors: u32,
        resized: u32,
        turns: u32,
        inferred: u32,
        models: BTreeMap<String, u32>,
    }
    let order = |a: AgentKind| {
        styr_core::size::SIZED_AGENTS
            .iter()
            .position(|x| *x == a)
            .unwrap_or(9)
    };
    let mut groups: BTreeMap<(String, usize, TaskSize), (AgentKind, Acc)> = BTreeMap::new();
    for (r, o) in rows {
        let Some(size) = r.choice.size else { continue };
        let (_, acc) = groups
            .entry((tilde(&r.repo), order(r.agent), size))
            .or_insert_with(|| (r.agent, Acc::default()));
        acc.runs += 1;
        if let Some(passed) = o.checks_passed {
            acc.checked += 1;
            if !passed {
                acc.failed += 1;
            }
        }
        acc.errors += o.error as u32;
        acc.resized += r.resized_up as u32;
        acc.turns += o.turns;
        acc.inferred += r.choice.inferred as u32;
        *acc.models
            .entry(r.choice.model.clone().unwrap_or_else(|| "default".into()))
            .or_default() += 1;
    }
    groups
        .into_iter()
        .map(|((repo, _, size), (agent, a))| SizeStat {
            repo,
            agent,
            size,
            model: a
                .models
                .iter()
                .max_by_key(|(_, n)| **n)
                .map(|(m, _)| m.clone())
                .unwrap_or_default(),
            runs: a.runs,
            checked: a.checked,
            checks_failed: a.failed,
            errors: a.errors,
            resized_up: a.resized,
            avg_turns: if a.runs == 0 {
                0.0
            } else {
                a.turns as f32 / a.runs as f32
            },
            inferred: a.inferred,
        })
        .collect()
}

/// The outcome signals Styrman already has for a session.
#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct Outcome {
    pub turns: u32,
    pub error: bool,
    /// Its latest checks: passed or not (None: none ran, or still running).
    pub checks_passed: Option<bool>,
}

pub(crate) fn outcome(kinds: &[EventKind], checks: Option<ChecksState>) -> Outcome {
    let mut o = Outcome::default();
    for k in kinds {
        match k {
            EventKind::TurnEnded { reason, .. } => {
                o.turns += 1;
                if *reason == TurnEndReason::Failed {
                    o.error = true;
                }
            }
            EventKind::Error { fatal: true, .. } => o.error = true,
            _ => {}
        }
    }
    o.checks_passed = match checks {
        Some(ChecksState::Passed) => Some(true),
        Some(ChecksState::Failed | ChecksState::TimedOut) => Some(false),
        _ => None,
    };
    o
}

impl Daemon {
    pub fn usage_settings(&self) -> styr_core::budget::UsageSettings {
        self.lock()
            .store
            .meta("usage_settings")
            .ok()
            .flatten()
            .and_then(|json| serde_json::from_str(&json).ok())
            .unwrap_or_default()
    }

    /// Replace the keep-free rule whole: both floors and the expiry in one write.
    pub fn set_free_rule(&self, rule: Option<FreeRule>) -> anyhow::Result<()> {
        anyhow::ensure!(
            rule.is_none_or(|r| r.claude_percent <= 100 && r.codex_percent <= 100),
            "floors are 0–100 percent"
        );
        let mut g = self.lock();
        let mut settings: styr_core::budget::UsageSettings = g
            .store
            .meta("usage_settings")?
            .and_then(|json| serde_json::from_str(&json).ok())
            .unwrap_or_default();
        settings.free = rule;
        g.store
            .set_meta("usage_settings", &serde_json::to_string(&settings)?)
    }

    pub fn set_usage_setting(&self, key: &str, value: u32) -> anyhow::Result<()> {
        let mut g = self.lock();
        let mut settings: styr_core::budget::UsageSettings = g
            .store
            .meta("usage_settings")?
            .and_then(|json| serde_json::from_str(&json).ok())
            .unwrap_or_default();
        match key {
            "reserve" if value <= 100 => settings.reserve_percent = value as u8,
            "wait-minutes" if value <= 7 * 24 * 60 => settings.wait_minutes = value,
            "timeout-minutes" if (1..=1440).contains(&value) => settings.timeout_minutes = value,
            // 0 normal, 1 eco, 2 auto.
            "gear" if value <= 2 => {
                settings.gear = [GearMode::Normal, GearMode::Eco, GearMode::Auto][value as usize]
            }
            _ => anyhow::bail!(
                "usage settings: reserve 0–100, wait-minutes 0–10080, timeout-minutes 1–1440, \
                 gear 0–2"
            ),
        }
        g.store
            .set_meta("usage_settings", &serde_json::to_string(&settings)?)
    }

    pub fn routing_table(&self) -> RoutingTable {
        let json = self.lock().store.meta("routing_table").ok().flatten();
        read_routing(
            json.as_deref(),
            &self.routing_corrupt_warned,
            warn_corrupt_routing,
        )
    }

    pub fn configure_routing(
        &self,
        set: Option<(WorkKind, AgentKind, String, String)>,
        reset: bool,
        bias: Option<SizeBias>,
    ) -> Result<RoutingTable> {
        let mut g = self.lock();
        let json = g.store.meta("routing_table")?;
        let mut routing = read_routing(
            json.as_deref(),
            &self.routing_corrupt_warned,
            warn_corrupt_routing,
        );
        if !reset && set.is_none() && bias.is_none() {
            return Ok(routing);
        }
        if reset {
            routing.overrides.clear();
        }
        if let Some((kind, agent, model, effort)) = set {
            routing
                .set(kind, agent, &model, &effort)
                .map_err(anyhow::Error::msg)?;
        }
        if let Some(bias) = bias {
            routing.bias = bias;
        }
        g.store
            .set_meta("routing_table", &serde_json::to_string(&routing)?)?;
        Ok(routing)
    }

    pub(crate) fn route_start(
        &self,
        agent: AgentKind,
        req: &SizeRequest,
        prompt: Option<&str>,
    ) -> Result<(AgentKind, SizeChoice)> {
        let table = self.size_table();
        let routing = self.routing_table();
        let auto = req.auto_agent && !req.pin_agent && req.model.is_none();
        let (kind, _) = work_kind(&routing, req, prompt);
        let overridden = !explicit_only(req, prompt) && routing.overrides.contains_key(&kind);
        // Same installed/verified, most-room selection as PickAgent /
        // PickAgentWithProbe when no rule explicitly chooses the provider.
        let mut pick_reason = None;
        let agent = if auto && !overridden {
            let probe = req.size.is_some_and(|ask| {
                ask.size().unwrap_or_else(|| {
                    prompt.map_or(TaskSize::Medium, |text| styr_core::size::infer(text).0)
                }) >= TaskSize::Medium
            });
            let (agent, why) = self.pick_agent_for_size(None, probe)?;
            let prefix = format!("{}: ", crate::budget::agent_name(agent));
            pick_reason = Some(why.strip_prefix(&prefix).unwrap_or(&why).to_owned());
            agent
        } else {
            agent
        };
        let (picked, mut choice) = routed_choice(&table, &routing, agent, req, prompt)?;
        if req.auto_agent && !req.pin_agent {
            if let Some(why) = pick_reason {
                choice.routing_reason = Some(match choice.routing_reason.take() {
                    Some(route) => format!("{route}; {why}"),
                    None => why,
                });
            } else if choice.routing_reason.is_none() {
                choice.routing_reason = Some(choice.why.clone());
            }
        }
        if auto && overridden {
            let installed = crate::launcher::launchable_agents().contains(&picked);
            let verified = self
                .handoff_candidates(None)
                .iter()
                .any(|a| a == crate::budget::agent_name(picked));
            if installed && verified {
                return Ok((picked, choice));
            }
            let actual = self
                .pick_agent_for_size(None, choice.size.is_some_and(|s| s >= TaskSize::Medium))?
                .0;
            return Ok((
                actual,
                substitute_choice(
                    &table,
                    picked,
                    actual,
                    choice,
                    if !installed {
                        "rule's agent is not installed"
                    } else {
                        "rule's agent is not verified"
                    },
                ),
            ));
        }
        Ok((picked, choice))
    }

    pub fn size_table(&self) -> SizeTable {
        let json = self.lock().store.meta(TABLE_KEY).ok().flatten();
        SizeTable::from_stored(json.as_deref())
    }

    /// Change one cell of the table (`styr config size …`, the app's Settings).
    pub fn set_size_entry(
        &self,
        agent: AgentKind,
        size: TaskSize,
        model: &str,
        effort: Option<&str>,
    ) -> Result<SizeTable> {
        let mut t = self.size_table();
        t.set(agent, size, model, effort)
            .map_err(|e| anyhow::anyhow!(e))?;
        self.save_size_table(&t)?;
        Ok(t)
    }

    pub fn reset_size_table(&self, agent: Option<AgentKind>) -> Result<SizeTable> {
        let mut t = self.size_table();
        t.reset(agent);
        self.save_size_table(&t)?;
        Ok(t)
    }

    fn save_size_table(&self, t: &SizeTable) -> Result<()> {
        self.lock()
            .store
            .set_meta(TABLE_KEY, &serde_json::to_string(t)?)
    }

    /// The agent to start and its model and effort for `req` (None: as before,
    /// the agent's own default). Sized starts move to another agent when this one
    /// is near its limit.
    pub(crate) fn choose_size(
        &self,
        agent: AgentKind,
        req: &SizeRequest,
        prompt: Option<&str>,
    ) -> Result<(AgentKind, Option<SizeChoice>)> {
        self.choose_size_for(agent, req, prompt, false)
    }

    pub(crate) fn choose_size_for(
        &self,
        agent: AgentKind,
        req: &SizeRequest,
        prompt: Option<&str>,
        helper: bool,
    ) -> Result<(AgentKind, Option<SizeChoice>)> {
        let (agent, choice) = self.route_start(agent, req, prompt)?;
        self.balance_route(agent, choice, req.model.is_some(), helper)
    }

    pub(crate) fn balance_route(
        &self,
        agent: AgentKind,
        choice: SizeChoice,
        named_model: bool,
        helper: bool,
    ) -> Result<(AgentKind, Option<SizeChoice>)> {
        self.balance_route_for(agent, choice, named_model, helper, |_| true)
    }

    /// Allow a launcher with restricted provider support (such as read-only
    /// review) to use the same metering and substitution policy.
    pub(super) fn balance_route_for(
        &self,
        agent: AgentKind,
        choice: SizeChoice,
        named_model: bool,
        helper: bool,
        eligible: impl Fn(AgentKind) -> bool,
    ) -> Result<(AgentKind, Option<SizeChoice>)> {
        if choice.size.is_none() && !helper {
            return Ok((agent, launch_choice(choice)));
        }
        let mut choice = choice;
        let probe = choice.size.is_some_and(|s| s >= TaskSize::Medium);
        let budget = self.budget_for_start(agent, probe);
        // Eco gear (off unless turned on): helpers one size smaller, and the agent with
        // more room this week when it has clearly more. Named models are left alone.
        let eco = helper
            && !named_model
            && choice.size.is_some()
            && self.usage_settings().gear_now(&budget) == Gear::Eco;
        if eco && !choice.model_explicit {
            eco_step_down(&self.size_table(), agent, &mut choice);
        }
        let near = helper
            .then(|| self.reserve_reason(agent, &budget))
            .flatten()
            .or_else(|| {
                budget
                    .agents
                    .iter()
                    .find(|r| r.agent == crate::budget::agent_name(agent))
                    .and_then(|r| super::jobs::near_limit_at(r, budget.at_ms, 0.90))
            })
            .or_else(|| {
                if !eco {
                    return None;
                }
                let per_day = |a: AgentKind| {
                    let name = crate::budget::agent_name(a);
                    budget
                        .agents
                        .iter()
                        .find(|r| r.agent == name)
                        .map(|r| r.per_day(budget.at_ms))
                };
                let other = self.pick_for_start_for(agent, helper, false, &budget, &eligible)?;
                (per_day(other)? > per_day(agent)? * 1.25).then(|| {
                    format!(
                        "eco gear: {} has more room this week",
                        styr_core::size::short_agent(other)
                    )
                })
            });
        let (actual, choice) = if let Some(why) =
            near.filter(|_| !named_model && choice.size.is_some())
        {
            if let Some(actual) = self.pick_for_start_for(agent, helper, probe, &budget, eligible) {
                (
                    actual,
                    substitute_choice(&self.size_table(), agent, actual, choice, &why),
                )
            } else {
                (agent, choice)
            }
        } else {
            (agent, choice)
        };
        if helper && let Some(reason) = self.reserve_reason(actual, &budget) {
            anyhow::bail!("Cannot start a helper. {reason}.");
        }
        Ok((actual, launch_choice(choice)))
    }

    pub(crate) fn pick_for_start(
        &self,
        requested: AgentKind,
        unattended: bool,
        probe: bool,
        budget: &styr_core::budget::Budget,
    ) -> Option<AgentKind> {
        self.pick_for_start_for(requested, unattended, probe, budget, |_| true)
    }

    pub(super) fn pick_for_start_for(
        &self,
        requested: AgentKind,
        unattended: bool,
        probe: bool,
        budget: &styr_core::budget::Budget,
        eligible: impl Fn(AgentKind) -> bool,
    ) -> Option<AgentKind> {
        let launchable = crate::launcher::launchable_agents();
        let mut budget = budget.clone();
        let candidates: Vec<_> = launchable
            .iter()
            .copied()
            .filter(|a| {
                *a != requested
                    && eligible(*a)
                    && (!unattended || self.reserve_reason(*a, &budget).is_none())
            })
            .map(crate::budget::agent_name)
            .collect();
        if probe {
            let mut changed = false;
            for reading in budget
                .agents
                .iter()
                .filter(|r| candidates.contains(&r.agent.as_str()))
            {
                changed |= self.probe_if_unsure(reading, budget.at_ms);
            }
            if changed {
                budget = self.budget();
            }
        }
        let candidates: Vec<_> = candidates
            .into_iter()
            .filter(|name| {
                budget.agents.iter().any(|r| {
                    r.agent == *name
                        && r.verified
                        && (!unattended
                            || self.usage_settings().reserve_reason_at(r, budget.at_ms).is_none())
                })
            })
            .collect();
        styr_core::budget::pick(&budget, &candidates, budget.at_ms)?
            .0
            .parse()
            .ok()
    }

    /// Keep what `session` was started with. A bigger size from the same asker in
    /// the same repo shortly after marks the earlier run as re-asked bigger.
    pub(crate) fn record_size(
        &self,
        session: &SessionId,
        agent: AgentKind,
        choice: &SizeChoice,
        cwd: &Path,
        asker: Option<&SessionId>,
    ) {
        let repo = super::worktrees::repo_top(cwd)
            .unwrap_or_else(|_| cwd.to_path_buf())
            .to_string_lossy()
            .into_owned();
        let now = now_ms();
        let record = SizeRecord {
            session: session.clone(),
            agent,
            choice: choice.clone(),
            reported_model: None,
            repo,
            started_ms: now,
            asker: asker.cloned(),
            resized_up: false,
        };
        let mut g = self.lock();
        if let Some(size) = choice.size
            && let Ok(earlier) = g.store.size_records(now - RESIZE_WINDOW_MS)
            && let Some(mut prev) = earlier.into_iter().rev().find(|r| {
                r.repo == record.repo
                    && r.asker == record.asker
                    && r.session != record.session
                    && r.choice.size.is_some_and(|s| s < size)
            })
            && !prev.resized_up
        {
            prev.resized_up = true;
            let _ = g.store.save_size_record(&prev);
        }
        if let Err(error) = g.store.save_size_record(&record) {
            tracing::warn!(%error, %session, "couldn't save the session's size");
        }
        drop(g);
        if let Err(error) = self.update_usage_size(session, choice) {
            tracing::warn!(%error, %session, "couldn't save usage history size");
        }
    }

    pub(crate) fn record_reported_launch_model(
        &self,
        session: &SessionId,
        actual: &str,
    ) -> Result<()> {
        let mut g = self.lock();
        let Some(mut record) = g.store.size_record(session)? else {
            return Ok(());
        };
        if record.reported_model.is_some() {
            return Ok(());
        }
        record.reported_model = Some(actual.into());
        if let Some(chosen) = record.choice.model.as_deref()
            && !same_launch_model(record.agent, chosen, actual)
        {
            let mismatch = format!(
                "Requested model {chosen}. {} reported starting on {actual}.",
                crate::budget::display_name(crate::budget::agent_name(record.agent)),
            );
            let note = record.choice.substitution.get_or_insert_with(String::new);
            if !note.is_empty() {
                note.push(' ');
            }
            note.push_str(&mismatch);
        }
        g.store.save_size_record(&record)
    }

    pub fn size_of(&self, session: &SessionId) -> Option<SizeChoice> {
        self.lock()
            .store
            .size_record(session)
            .ok()
            .flatten()
            .map(|r| r.choice)
    }

    /// `styr config sizes --stats`.
    pub fn size_stats(&self) -> Result<Vec<SizeStat>> {
        let since = now_ms() - STATS_DAYS * 86_400_000;
        let mut records = self.lock().store.size_records(since)?;
        let skip = records.len().saturating_sub(STATS_MAX);
        records.drain(..skip);
        let rows: Vec<(SizeRecord, Outcome)> = records
            .into_iter()
            .map(|r| {
                let kinds = self
                    .lock()
                    .store
                    .event_kinds(&r.session)
                    .unwrap_or_default();
                let checks = self.checks_brief(&r.session).map(|c| c.state);
                let o = outcome(&kinds, checks);
                (r, o)
            })
            .collect();
        Ok(stats(&rows))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::Store;

    fn req(size: &str) -> SizeRequest {
        SizeRequest::sized(Some(size.parse().unwrap()))
    }

    #[test]
    fn goal_helper_cap_checks_model_and_effort_independently() {
        let table = SizeTable::default();
        for (agent, model, effort, capped) in [
            (
                AgentKind::Claude,
                Some("claude-opus-4-6"),
                Some("medium"),
                true,
            ),
            (AgentKind::Claude, Some("sonnet"), Some("high"), true),
            (AgentKind::Claude, Some("haiku"), Some("low"), false),
            (AgentKind::Codex, Some("gpt-6.2-sol"), Some("medium"), true),
            (AgentKind::Codex, None, Some("xhigh"), true),
            (AgentKind::Codex, None, Some("low"), false),
            (AgentKind::Codex, None, None, false),
            (AgentKind::Claude, Some("sonnet"), None, false),
        ] {
            let mut choice = SizeChoice::explicit(agent, model, effort);
            cap_goal_helper(&table, agent, &mut choice);
            assert_eq!(choice.substitution.is_some(), capped, "{choice:?}");
            if capped {
                assert_eq!(choice.size, Some(TaskSize::Medium));
                let medium = table.entry(agent, TaskSize::Medium);
                assert_eq!((choice.model, choice.effort), (medium.model, medium.effort));
            }
        }
    }

    #[test]
    fn model_aliases_do_not_report_substitutions() {
        assert!(same_launch_model(
            AgentKind::Codex,
            "gpt-5.4",
            "gpt-5.4-2026-03-05"
        ));
        assert!(same_launch_model(
            AgentKind::Antigravity,
            "gemini-3-pro",
            "models/gemini-3-pro-preview"
        ));
        assert!(same_launch_model(
            AgentKind::Antigravity,
            "gemini-4-neon-high",
            "Gemini 4 Neon (High)"
        ));
        assert!(!same_launch_model(AgentKind::Codex, "gpt-5.4", "gpt-5.3"));
        assert!(!same_launch_model(
            AgentKind::Antigravity,
            "gemini-3-pro",
            "gemini-3-flash"
        ));
    }

    #[test]
    fn rule_selection_and_capacity_substitution_are_separate() {
        let sizes = SizeTable::default();
        let mut rules = RoutingTable::default();
        let (agent, choice) = routed_choice(
            &sizes,
            &rules,
            AgentKind::Claude,
            &SizeRequest::default(),
            Some("rename the typo"),
        )
        .unwrap();
        assert_eq!(agent, AgentKind::Claude);
        assert_eq!(choice.model.as_deref(), Some("haiku"));
        assert_eq!(choice.size, Some(TaskSize::Small));
        assert!(
            choice
                .routing_reason
                .as_deref()
                .unwrap()
                .contains("docs-tests-small-fix")
        );
        rules
            .set(
                WorkKind::HandsOnCode,
                AgentKind::Codex,
                "gpt-6.2-sol",
                "medium",
            )
            .unwrap();
        let (agent, choice) = routed_choice(
            &sizes,
            &rules,
            AgentKind::Claude,
            &SizeRequest {
                auto_agent: true,
                size: Some(SizeAsk::Auto),
                ..Default::default()
            },
            Some("Implement a feature spanning the parser and the serializer"),
        )
        .unwrap();
        assert_eq!(agent, AgentKind::Codex);
        assert_eq!(choice.model.as_deref(), Some("gpt-6.2-sol"));
        let reason = choice.routing_reason.clone();
        let actual = substitute_choice(&sizes, agent, AgentKind::Claude, choice, "usage limit");
        assert_eq!(actual.model.as_deref(), Some("sonnet"));
        assert_eq!(actual.routing_reason, reason);
        assert!(actual.substitution.unwrap().contains("usage limit"));
        let (agent, choice) = routed_choice(
            &sizes,
            &rules,
            AgentKind::Claude,
            &SizeRequest {
                model: Some("opus".into()),
                ..Default::default()
            },
            Some("implement a feature"),
        )
        .unwrap();
        assert_eq!(agent, AgentKind::Claude);
        assert_eq!(choice.model.as_deref(), Some("opus"));
        assert_eq!(choice.size, None);
    }

    #[test]
    fn uncertain_named_briefs_keep_agent_defaults_without_launch_flags() {
        let sizes = SizeTable::default();
        let routing = RoutingTable::default();
        for agent in styr_core::size::SIZED_AGENTS {
            for size in [None, Some(SizeAsk::Auto)] {
                for brief in [
                    "look into the login flow",
                    "fix typo in the auth redirect",
                    "rename every field",
                    "run tests and debug flaky failures",
                    "Review and implement the parser changes",
                    "Implement a parser option",
                ] {
                    let (actual, choice) = routed_choice(
                        &sizes,
                        &routing,
                        agent,
                        &SizeRequest {
                            size,
                            pin_agent: true,
                            ..Default::default()
                        },
                        Some(brief),
                    )
                    .unwrap();
                    assert_eq!(actual, agent);
                    assert_eq!(choice.size, None, "{brief}");
                    assert_eq!(choice.model, None, "{brief}");
                    assert_eq!(choice.effort, None, "{brief}");
                    assert_eq!(
                        choice.routing_reason.as_deref(),
                        Some("unsure: agent default")
                    );
                    assert!(
                        styr_core::size::launch_args(
                            agent,
                            choice.model.as_deref(),
                            choice.effort.as_deref()
                        )
                        .is_empty()
                    );
                }
            }
        }
        for (brief, model, effort) in [
            ("fix typo in README", "haiku", "low"),
            ("rename the local variable", "haiku", "low"),
            ("run the tests", "haiku", "low"),
            ("format src/main.rs", "haiku", "low"),
            ("bump version to 2", "haiku", "low"),
            ("update docs for this option", "haiku", "low"),
            ("add a log line after startup", "haiku", "low"),
            ("Design a new architecture", "opus", "high"),
            ("Audit permissions", "opus", "high"),
        ] {
            let (_, choice) = routed_choice(
                &sizes,
                &routing,
                AgentKind::Claude,
                &SizeRequest::default(),
                Some(brief),
            )
            .unwrap();
            assert_eq!(choice.model.as_deref(), Some(model), "{brief}");
            assert_eq!(choice.effort.as_deref(), Some(effort), "{brief}");
        }
        let (_, choice) = routed_choice(
            &sizes,
            &routing,
            AgentKind::Claude,
            &SizeRequest::sized(Some(SizeAsk::Small)),
            Some("look into the login flow"),
        )
        .unwrap();
        assert_eq!(choice.model.as_deref(), Some("haiku"));
        let (_, choice) = routed_choice(
            &sizes,
            &routing,
            AgentKind::Claude,
            &SizeRequest::sized(Some(SizeAsk::Auto)),
            None,
        )
        .unwrap();
        assert_eq!(choice.model, None);
        assert_eq!(choice.effort, None);
        assert_eq!(
            choice.routing_reason.as_deref(),
            Some("unsure: agent default")
        );
    }

    #[tokio::test]
    async fn immediate_auto_start_response_carries_routing_reason() {
        use styr_core::ipc::Response;
        let d = Daemon::open(Store::open_in_memory().unwrap(), vec![]).unwrap();
        d.lock().store.set_meta("seen.codex", "fixture").unwrap();
        d.mark_verified(AgentKind::Codex, "fixture").unwrap();
        let (agent, choice) = d
            .choose_size(
                AgentKind::Claude,
                &SizeRequest {
                    auto_agent: true,
                    ..Default::default()
                },
                Some("fix typo in README"),
            )
            .unwrap();
        let reason = choice.as_ref().unwrap().routing_reason.clone();
        let session = d
            .start_session_with(
                agent,
                env!("CARGO_MANIFEST_DIR"),
                Some("fix typo in README".into()),
                "cli".into(),
                None,
                None,
                choice,
                |_, _, _, _, _| Ok("fake"),
            )
            .unwrap();
        assert!(matches!(
            d.session_start_response(session),
            Response::SessionStarting { agent: Some(AgentKind::Codex), routing_reason, .. }
                if routing_reason == reason && reason.is_some()
        ));
    }

    #[test]
    fn substitution_validates_effort_and_identifies_model_source() {
        let sizes = SizeTable::default();
        for (requested, actual, effort) in [
            (AgentKind::Claude, AgentKind::Codex, "max"),
            (AgentKind::Codex, AgentKind::Claude, "minimal"),
            (AgentKind::Codex, AgentKind::Antigravity, "xhigh"),
        ] {
            let choice = SizeChoice::explicit(requested, None, Some(effort));
            let actual_choice = substitute_choice(&sizes, requested, actual, choice, "usage limit");
            assert_eq!(actual_choice.effort, None);
            let note = actual_choice.substitution.unwrap();
            assert!(
                note.contains(effort) && note.contains("default effort"),
                "{note}"
            );
            let choice = SizeChoice::explicit(requested, None, Some("medium"));
            assert_eq!(
                substitute_choice(&sizes, requested, actual, choice, "usage limit")
                    .effort
                    .as_deref(),
                Some("medium")
            );
        }
        for model in [None, Some("sonnet")] {
            let (_, choice) = routed_choice(
                &sizes,
                &RoutingTable::default(),
                AgentKind::Claude,
                &SizeRequest {
                    size: Some(SizeAsk::Medium),
                    model: model.map(str::to_owned),
                    ..Default::default()
                },
                None,
            )
            .unwrap();
            // Provenance must survive a queued start being persisted and reloaded.
            let choice = serde_json::from_str(&serde_json::to_string(&choice).unwrap()).unwrap();
            let actual = substitute_choice(
                &sizes,
                AgentKind::Claude,
                AgentKind::Codex,
                choice,
                "usage limit",
            );
            let note = actual.substitution.unwrap();
            let expected = if model.is_some() {
                "your model sonnet"
            } else {
                "the rule's model sonnet"
            };
            assert!(note.contains(expected), "{note}");
            assert!(!actual.model_explicit);
        }
    }

    #[test]
    fn near_limit_balances_the_rule_provider_not_the_original_request() {
        use styr_core::budget::{AgentBudget, Budget, BudgetWindow};
        let d = Daemon::open(Store::open_in_memory().unwrap(), vec![]).unwrap();
        d.configure_routing(
            Some((
                WorkKind::HandsOnCode,
                AgentKind::Codex,
                "gpt-6.2-sol".into(),
                "medium".into(),
            )),
            false,
            None,
        )
        .unwrap();
        d.lock().store.set_meta("seen.codex", "fixture").unwrap();
        d.mark_verified(AgentKind::Codex, "fixture").unwrap();
        let now = now_ms();
        let reading = |name, fraction| {
            let mut agent = AgentBudget::new(name);
            agent.verified = true;
            agent.add(BudgetWindow {
                kind: "5h".into(),
                used_fraction: fraction,
                resets_at_ms: Some(now + 60_000),
                source: "fixture".into(),
                observed_at_ms: now,
                confidence: Default::default(),
            });
            agent
        };
        d.budget.lock().unwrap().fixture = Some(Budget {
            at_ms: now,
            agents: vec![reading("codex", 0.95), reading("claude", 0.1)],
        });
        let (actual, choice) = d
            .choose_size(
                AgentKind::Claude,
                &SizeRequest {
                    auto_agent: true,
                    ..Default::default()
                },
                Some("Implement a parser option"),
            )
            .unwrap();
        assert_eq!(actual, AgentKind::Claude);
        let choice = choice.unwrap();
        assert_eq!(choice.model.as_deref(), Some("sonnet"));
        assert_eq!(choice.routing_kind, Some(WorkKind::HandsOnCode));
        assert!(choice.routing_reason.unwrap().contains("codex gpt-6.2-sol"));
        let note = choice.substitution.unwrap();
        assert!(note.contains("Requested codex") && note.contains("near its limit"));
    }

    #[test]
    fn judgment_rung_survives_provider_changes_and_old_tables() {
        let mut sizes = SizeTable::default();
        // Simulate user settings saved before judgment was added.
        for agent in &mut sizes.agents {
            agent.judgment = None;
        }
        let sizes = SizeTable::from_stored(Some(&serde_json::to_string(&sizes).unwrap()));
        let mut rules = RoutingTable::default();
        rules
            .set(WorkKind::Drive, AgentKind::Codex, "default", "medium")
            .unwrap();
        let (agent, choice) = routed_choice(
            &sizes,
            &rules,
            AgentKind::Claude,
            &SizeRequest {
                auto_agent: true,
                ..Default::default()
            },
            Some("Coordinate agents on this task"),
        )
        .unwrap();
        assert_eq!(agent, AgentKind::Codex);
        assert_eq!(choice.routing_kind, Some(WorkKind::Drive));
        let original = choice.routing_reason.clone();
        let fallback = substitute_choice(&sizes, agent, AgentKind::Claude, choice, "usage limit");
        assert_eq!(fallback.model.as_deref(), Some("opus"));
        assert_eq!(fallback.effort.as_deref(), Some("medium"));
        assert_eq!(fallback.routing_reason, original);
        let again = substitute_choice(
            &sizes,
            AgentKind::Claude,
            AgentKind::Antigravity,
            fallback,
            "second limit",
        );
        assert_eq!(again.routing_reason, original);
        let note = again.substitution.unwrap();
        assert!(note.contains("usage limit") && note.contains("second limit"));
    }

    #[test]
    fn explicit_size_model_and_comparison_are_respected() {
        let sizes = SizeTable::default();
        let mut rules = RoutingTable::default();
        rules
            .set(
                WorkKind::DocsTestsSmallFix,
                AgentKind::Codex,
                "gpt-6.2-sol",
                "low",
            )
            .unwrap();
        let (picked, choice) = routed_choice(
            &sizes,
            &rules,
            AgentKind::Claude,
            &req("small"),
            Some("Design a new architecture"),
        )
        .unwrap();
        assert_eq!(picked, AgentKind::Claude);
        assert_eq!(choice.model.as_deref(), Some("haiku"));
        assert_eq!(choice.routing_kind, Some(WorkKind::DocsTestsSmallFix));
        assert!(!choice.inferred);
        let (picked, choice) = routed_choice(
            &sizes,
            &rules,
            AgentKind::Claude,
            &SizeRequest {
                pin_agent: true,
                size: Some(SizeAsk::Small),
                ..Default::default()
            },
            None,
        )
        .unwrap();
        assert_eq!(picked, AgentKind::Claude);
        assert_eq!(choice.model.as_deref(), Some("haiku"));
        let (picked, choice) = routed_choice(
            &sizes,
            &rules,
            AgentKind::Claude,
            &SizeRequest {
                size: Some(SizeAsk::Small),
                model: Some("sonnet".into()),
                effort: Some("high".into()),
                ..Default::default()
            },
            None,
        )
        .unwrap();
        assert_eq!(picked, AgentKind::Claude);
        assert_eq!(choice.model.as_deref(), Some("sonnet"));
        assert_eq!(choice.effort.as_deref(), Some("high"));
        assert!(
            rules
                .set(WorkKind::Drive, AgentKind::Pty, "default", "low")
                .is_err()
        );
        assert!(
            rules
                .set(WorkKind::Drive, AgentKind::Claude, "bad name", "low")
                .is_err()
        );
    }

    #[test]
    fn plain_and_effort_only_starts_use_agent_defaults() {
        let d = Daemon::open(Store::open_in_memory().unwrap(), vec![]).unwrap();
        d.configure_routing(
            Some((
                WorkKind::Drive,
                AgentKind::Codex,
                "gpt-6.2-sol".into(),
                "high".into(),
            )),
            false,
            None,
        )
        .unwrap();
        for prompt in [None, Some("  ")] {
            let (agent, choice) = d
                .choose_size(AgentKind::Claude, &SizeRequest::default(), prompt)
                .unwrap();
            assert_eq!(agent, AgentKind::Claude);
            assert!(choice.is_none());
            assert_eq!(
                crate::launcher::agent_command(agent, "claude", "fixture", choice.as_ref()),
                "STYR_PRESET_LAUNCH_ID=fixture claude"
            );
        }
        d.configure_routing(
            Some((
                WorkKind::PlanDesign,
                AgentKind::Claude,
                "opus".into(),
                "max".into(),
            )),
            false,
            None,
        )
        .unwrap();
        let (agent, choice) = d
            .choose_size(
                AgentKind::Claude,
                &SizeRequest {
                    effort: Some("high".into()),
                    pin_agent: true,
                    ..Default::default()
                },
                Some("Design a new architecture"),
            )
            .unwrap();
        assert_eq!(agent, AgentKind::Claude);
        let choice = choice.unwrap();
        assert_eq!(choice.size, None);
        assert_eq!(choice.model, None);
        assert_eq!(choice.routing_kind, None);
        assert_eq!(
            crate::launcher::agent_command(agent, "claude", "fixture", Some(&choice)),
            "STYR_PRESET_LAUNCH_ID=fixture claude '--effort' 'high'"
        );
    }

    #[test]
    fn model_pins_auto_and_rejects_conflicting_named_agent() {
        let d = Daemon::open(Store::open_in_memory().unwrap(), vec![]).unwrap();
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
        for size in [None, Some(SizeAsk::Large)] {
            let req = SizeRequest {
                size,
                auto_agent: true,
                model: Some("opus".into()),
                ..Default::default()
            };
            let (agent, choice) = d
                .route_start(AgentKind::Codex, &req, Some("Design architecture"))
                .unwrap();
            assert_eq!(agent, AgentKind::Claude);
            assert_eq!(choice.model.as_deref(), Some("opus"));
            let substituted = substitute_choice(
                &d.size_table(),
                agent,
                AgentKind::Codex,
                choice,
                "usage limit",
            );
            assert_ne!(substituted.model.as_deref(), Some("opus"));
            assert!(
                substituted
                    .substitution
                    .unwrap()
                    .contains("your model opus cannot be used")
            );
            let named = SizeRequest {
                auto_agent: false,
                pin_agent: true,
                ..req
            };
            assert!(
                d.route_start(AgentKind::Codex, &named, Some("Design architecture"))
                    .is_err()
            );
        }
    }

    #[test]
    fn auto_without_an_override_picks_most_room() {
        use styr_core::budget::{AgentBudget, Budget, BudgetWindow};
        let d = Daemon::open(Store::open_in_memory().unwrap(), vec![]).unwrap();
        for agent in [AgentKind::Claude, AgentKind::Codex] {
            d.lock()
                .store
                .set_meta(&format!("seen.{agent}"), "fixture")
                .unwrap();
            d.mark_verified(agent, "fixture").unwrap();
        }
        let now = now_ms();
        let reading = |name, fraction| {
            let mut a = AgentBudget::new(name);
            a.verified = true;
            a.installed = true;
            a.add(BudgetWindow {
                kind: "5h".into(),
                used_fraction: fraction,
                resets_at_ms: Some(now + 60_000),
                source: "fixture".into(),
                observed_at_ms: now,
                confidence: Default::default(),
            });
            a
        };
        d.budget.lock().unwrap().fixture = Some(Budget {
            at_ms: now,
            agents: vec![reading("claude", 0.7), reading("codex", 0.1)],
        });
        for size in [None, Some(SizeAsk::Medium)] {
            let req = SizeRequest {
                auto_agent: true,
                size,
                ..Default::default()
            };
            let (agent, _) = d
                .route_start(AgentKind::Claude, &req, Some("Implement a parser option"))
                .unwrap();
            assert_eq!(agent, AgentKind::Codex);
        }
        d.configure_routing(
            Some((
                WorkKind::Drive,
                AgentKind::Claude,
                "opus".into(),
                "medium".into(),
            )),
            false,
            None,
        )
        .unwrap();
        let (agent, choice) = d
            .choose_size(
                AgentKind::Claude,
                &SizeRequest {
                    auto_agent: true,
                    ..Default::default()
                },
                None,
            )
            .unwrap();
        assert_eq!(agent, AgentKind::Codex);
        let choice = choice.unwrap();
        assert!(choice.routing_reason.is_some());
        assert!(choice.size.is_none() && choice.model.is_none() && choice.effort.is_none());
        d.configure_routing(
            Some((
                WorkKind::HandsOnCode,
                AgentKind::Claude,
                "opus".into(),
                "low".into(),
            )),
            false,
            None,
        )
        .unwrap();
        let (agent, choice) = d
            .route_start(
                AgentKind::Codex,
                &SizeRequest {
                    auto_agent: true,
                    ..Default::default()
                },
                Some("Implement a parser option"),
            )
            .unwrap();
        assert_eq!(agent, AgentKind::Claude);
        assert_eq!(choice.model.as_deref(), Some("opus"));
    }

    #[test]
    fn auto_rule_requires_verified_agent_and_falls_back() {
        let d = Daemon::open(Store::open_in_memory().unwrap(), vec![]).unwrap();
        for agent in [AgentKind::Claude, AgentKind::Codex] {
            d.lock()
                .store
                .set_meta(&format!("seen.{agent}"), "fixture")
                .unwrap();
        }
        d.mark_verified(AgentKind::Claude, "fixture").unwrap();
        d.configure_routing(
            Some((
                WorkKind::HandsOnCode,
                AgentKind::Codex,
                "gpt-6.2-sol".into(),
                "high".into(),
            )),
            false,
            None,
        )
        .unwrap();
        let req = SizeRequest {
            auto_agent: true,
            ..Default::default()
        };
        let prompt = Some("Implement a parser option");
        let (agent, choice) = d.route_start(AgentKind::Claude, &req, prompt).unwrap();
        assert_eq!(agent, AgentKind::Claude);
        assert_eq!(choice.model.as_deref(), Some("sonnet"));
        assert!(
            choice
                .substitution
                .unwrap()
                .contains("rule's agent is not verified")
        );
        d.mark_verified(AgentKind::Codex, "fixture").unwrap();
        let (agent, choice) = d.route_start(AgentKind::Claude, &req, prompt).unwrap();
        assert_eq!(agent, AgentKind::Codex);
        assert_eq!(choice.model.as_deref(), Some("gpt-6.2-sol"));
        assert!(choice.substitution.is_none());
    }

    #[test]
    fn corrupt_routing_warns_only_once_per_daemon() {
        let mut warnings = 0;
        for expected in 1..=2 {
            let d = Daemon::open(Store::open_in_memory().unwrap(), vec![]).unwrap();
            assert_eq!(d.routing_table(), RoutingTable::default());
            assert!(!d.routing_corrupt_warned.is_completed());
            d.lock()
                .store
                .set_meta("routing_table", "{bad json")
                .unwrap();
            let json = d.lock().store.meta("routing_table").unwrap();
            for _ in 0..3 {
                assert_eq!(
                    read_routing(json.as_deref(), &d.routing_corrupt_warned, |_| warnings +=
                        1),
                    RoutingTable::default()
                );
                assert_eq!(d.routing_table(), RoutingTable::default());
                assert_eq!(
                    d.configure_routing(None, false, None).unwrap(),
                    RoutingTable::default()
                );
            }
            assert_eq!(warnings, expected);
        }
    }

    #[test]
    fn invalid_routing_edits_do_not_save_and_corrupt_json_is_not_changed_on_read() {
        let d = Daemon::open(Store::open_in_memory().unwrap(), vec![]).unwrap();
        let edit = |agent, model: &str, effort: &str| {
            d.configure_routing(
                Some((WorkKind::Drive, agent, model.into(), effort.into())),
                false,
                None,
            )
        };
        edit(AgentKind::Claude, "opus", "medium").unwrap();
        let before = d.lock().store.meta("routing_table").unwrap();
        for (agent, model, effort) in [
            (AgentKind::Pty, "default", "low"),
            (AgentKind::Claude, "gpt-6.2-sol", "medium"),
            (AgentKind::Codex, "opus", "low"),
            (AgentKind::Codex, "not-a-model", "low"),
            (AgentKind::Antigravity, "gemini-4-neon-low", "xhigh"),
            (AgentKind::Codex, "gpt-6.2-sol", "max"),
            (AgentKind::Claude, "sonnet", "minimal"),
        ] {
            assert!(
                edit(agent, model, effort).is_err(),
                "{agent} {model} {effort}"
            );
            assert_eq!(d.lock().store.meta("routing_table").unwrap(), before);
        }
        d.lock()
            .store
            .set_meta("routing_table", "{bad json")
            .unwrap();
        assert_eq!(d.routing_table(), RoutingTable::default());
        assert!(edit(AgentKind::Claude, "bad", "low").is_err());
        assert_eq!(
            d.lock().store.meta("routing_table").unwrap().as_deref(),
            Some("{bad json")
        );
        assert!(edit(AgentKind::Antigravity, "gemini-4-neon-low", "low").is_ok());
    }

    #[test]
    fn routing_edits_are_persisted_and_reset() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("store.db");
        let d = Daemon::open(Store::open(&path).unwrap(), vec![]).unwrap();
        d.configure_routing(
            Some((
                WorkKind::DocsTestsSmallFix,
                AgentKind::Codex,
                "default".into(),
                "low".into(),
            )),
            false,
            Some(SizeBias::Strong),
        )
        .unwrap();
        drop(d);
        let d = Daemon::open(Store::open(&path).unwrap(), vec![]).unwrap();
        let rules = d.routing_table();
        assert_eq!(rules.bias, SizeBias::Strong);
        assert_eq!(
            rules
                .rule(WorkKind::DocsTestsSmallFix, &d.size_table())
                .agent,
            AgentKind::Codex
        );
        d.configure_routing(None, true, None).unwrap();
        assert!(d.routing_table().overrides.is_empty());
        assert_eq!(d.routing_table().bias, SizeBias::Strong);
        assert_eq!(
            d.routing_table()
                .rule(WorkKind::DocsTestsSmallFix, &d.size_table())
                .choice
                .model
                .as_deref(),
            Some("haiku")
        );
    }

    #[test]
    fn reserve_blocks_claude_helpers_but_allows_user_sessions() {
        use styr_core::budget::{AgentBudget, Budget, BudgetWindow};
        let d = Daemon::open(Store::open_in_memory().unwrap(), vec![]).unwrap();
        let mut claude = AgentBudget::new("claude");
        let now = now_ms();
        claude.add(BudgetWindow {
            kind: "weekly".into(),
            used_fraction: 0.71,
            resets_at_ms: None,
            source: "karv".into(),
            observed_at_ms: now,
            confidence: Default::default(),
        });
        d.budget.lock().unwrap().fixture = Some(Budget {
            at_ms: now,
            agents: vec![claude],
        });
        let model = SizeRequest {
            model: Some("sonnet".into()),
            ..SizeRequest::default()
        };
        assert!(
            d.choose_size_for(AgentKind::Claude, &model, None, true)
                .is_err()
        );
        assert_eq!(
            d.choose_size_for(AgentKind::Claude, &model, None, false)
                .unwrap()
                .0,
            AgentKind::Claude
        );
        d.set_usage_setting("reserve", 75).unwrap();
        assert!(
            d.choose_size_for(AgentKind::Claude, &model, None, true)
                .is_ok()
        );
    }

    fn claude_budget(now: i64, five_hour_used: f64, weekly_used: f64) -> styr_core::budget::Budget {
        use styr_core::budget::{AgentBudget, Budget, BudgetWindow};
        let mut claude = AgentBudget::new("claude");
        for (kind, used, reset) in [
            ("5h", five_hour_used, 3_600_000),
            ("weekly", weekly_used, 3 * 86_400_000),
        ] {
            claude.add(BudgetWindow {
                kind: kind.into(),
                used_fraction: used,
                resets_at_ms: Some(now + reset),
                source: "karv".into(),
                observed_at_ms: now,
                confidence: Default::default(),
            });
        }
        Budget {
            at_ms: now,
            agents: vec![claude],
        }
    }

    #[test]
    fn eco_gear_gives_helpers_a_smaller_size_and_normal_changes_nothing() {
        let d = Daemon::open(Store::open_in_memory().unwrap(), vec![]).unwrap();
        let now = now_ms();
        // 4 days into the week at 80% used: empty well before the reset.
        d.budget.lock().unwrap().fixture = Some(claude_budget(now, 0.1, 0.8));
        d.set_usage_setting("reserve", 100).unwrap(); // the old Claude weekly threshold, out of the way
        let large = SizeRequest::sized(Some(SizeAsk::Large));
        let size_of = |helper: bool| {
            let (_, choice) = d.choose_size_for(AgentKind::Claude, &large, None, helper).unwrap();
            choice.unwrap()
        };
        // Default gear (Normal): as before.
        assert_eq!(size_of(true).size, Some(TaskSize::Large));
        d.set_usage_setting("gear", 1).unwrap();
        let eco = size_of(true);
        assert_eq!(eco.size, Some(TaskSize::Medium));
        assert!(eco.why.contains("medium"), "{}", eco.why);
        assert_eq!(eco.substitution.as_deref(), Some(ECO_NOTICE));
        // Your own sessions are never slowed.
        assert_eq!(size_of(false).size, Some(TaskSize::Large));
        // A named model is left alone.
        let named = SizeRequest {
            model: Some("opus".into()),
            ..large.clone()
        };
        let (_, choice) = d.choose_size_for(AgentKind::Claude, &named, None, true).unwrap();
        assert_eq!(choice.unwrap().model.as_deref(), Some("opus"));
        // Auto follows the forecast: on track means Normal.
        d.set_usage_setting("gear", 2).unwrap();
        assert_eq!(size_of(true).size, Some(TaskSize::Medium));
        d.budget.lock().unwrap().fixture = Some(claude_budget(now, 0.1, 0.1));
        assert_eq!(size_of(true).size, Some(TaskSize::Large));
    }

    #[test]
    fn keep_free_rule_holds_helpers_until_it_ends_and_leaves_user_sessions() {
        let d = Daemon::open(Store::open_in_memory().unwrap(), vec![]).unwrap();
        let now = now_ms();
        d.budget.lock().unwrap().fixture = Some(claude_budget(now, 0.8, 0.1));
        let model = SizeRequest {
            model: Some("sonnet".into()),
            ..SizeRequest::default()
        };
        assert!(d.choose_size_for(AgentKind::Claude, &model, None, true).is_ok());
        d.set_free_rule(Some(FreeRule {
            claude_percent: 25,
            codex_percent: 15,
            until_ms: now + 3_600_000,
        }))
        .unwrap();
        // Changing an active rule replaces floors and expiry together.
        d.set_free_rule(Some(FreeRule {
            claude_percent: 25,
            codex_percent: 0,
            until_ms: now + 7_200_000,
        }))
        .unwrap();
        assert_eq!(
            d.usage_settings().free,
            Some(FreeRule { claude_percent: 25, codex_percent: 0, until_ms: now + 7_200_000 })
        );
        let err = d
            .choose_size_for(AgentKind::Claude, &model, None, true)
            .unwrap_err()
            .to_string();
        assert!(err.contains("20% of its 5h window free"), "{err}");
        assert!(d.choose_size_for(AgentKind::Claude, &model, None, false).is_ok());
        // Room above the floor releases it; removing the rule does too.
        d.budget.lock().unwrap().fixture = Some(claude_budget(now, 0.5, 0.1));
        assert!(d.choose_size_for(AgentKind::Claude, &model, None, true).is_ok());
        d.budget.lock().unwrap().fixture = Some(claude_budget(now, 0.8, 0.1));
        d.set_free_rule(None).unwrap();
        assert!(d.usage_settings().free.is_none());
        assert!(d.choose_size_for(AgentKind::Claude, &model, None, true).is_ok());
    }

    #[test]
    fn table_is_kept_in_styrds_settings() {
        let d = Daemon::open(Store::open_in_memory().unwrap(), vec![]).unwrap();
        assert_eq!(d.size_table(), SizeTable::default());
        d.set_size_entry(AgentKind::Claude, TaskSize::Small, "sonnet", Some("low"))
            .unwrap();
        assert_eq!(
            d.size_table()
                .entry(AgentKind::Claude, TaskSize::Small)
                .model
                .as_deref(),
            Some("sonnet")
        );
        assert!(
            d.set_size_entry(AgentKind::Claude, TaskSize::Small, "a b", None)
                .is_err()
        );
        d.reset_size_table(None).unwrap();
        assert_eq!(d.size_table(), SizeTable::default());
    }

    #[test]
    fn records_mark_a_bigger_re_ask_and_stats_add_up() {
        let d = Daemon::open(Store::open_in_memory().unwrap(), vec![]).unwrap();
        let dir = std::env::temp_dir();
        let t = SizeTable::default();
        let small = resolve(
            &t,
            AgentKind::Claude,
            TaskSize::Small,
            None,
            None,
            None,
            None,
        );
        let large = resolve(
            &t,
            AgentKind::Claude,
            TaskSize::Large,
            None,
            None,
            None,
            None,
        );
        let asker = SessionId::from("asker");
        d.record_size(&"s1".into(), AgentKind::Claude, &small, &dir, Some(&asker));
        d.record_size(&"s2".into(), AgentKind::Claude, &large, &dir, Some(&asker));
        let recs = d.lock().store.size_records(0).unwrap();
        assert_eq!(recs.len(), 2);
        assert!(recs[0].resized_up, "the small run was re-asked bigger");
        assert!(!recs[1].resized_up);
        assert_eq!(
            d.size_of(&"s1".into()).unwrap().model.as_deref(),
            Some("haiku")
        );
        d.record_reported_launch_model(&"s1".into(), "claude-sonnet-4-6")
            .unwrap();
        assert_eq!(
            d.size_of(&"s1".into()).unwrap().substitution.as_deref(),
            Some("Requested model haiku. Claude reported starting on claude-sonnet-4-6.")
        );
        assert!(same_launch_model(
            AgentKind::Claude,
            "sonnet",
            "claude-sonnet-4-6"
        ));

        let o = |turns, error, checks| Outcome {
            turns,
            error,
            checks_passed: checks,
        };
        let rows = vec![
            (recs[0].clone(), o(3, false, Some(false))),
            (recs[0].clone(), o(1, true, Some(true))),
            (recs[1].clone(), o(4, false, None)),
        ];
        let s = stats(&rows);
        assert_eq!(s.len(), 2);
        assert_eq!(s[0].size, TaskSize::Small);
        assert_eq!((s[0].runs, s[0].checked, s[0].checks_failed), (2, 2, 1));
        assert_eq!((s[0].errors, s[0].resized_up), (1, 2));
        assert_eq!(s[0].avg_turns, 2.0);
        assert_eq!(s[0].model, "haiku");
        assert_eq!(s[1].size, TaskSize::Large);
    }

    #[test]
    fn outcome_reads_turns_errors_and_checks() {
        let kinds = vec![
            EventKind::TurnEnded {
                turn: None,
                reason: TurnEndReason::EndTurn,
                last_message: None,
            },
            EventKind::TurnEnded {
                turn: None,
                reason: TurnEndReason::Failed,
                last_message: None,
            },
        ];
        assert_eq!(
            outcome(&kinds, Some(ChecksState::Failed)),
            Outcome {
                turns: 2,
                error: true,
                checks_passed: Some(false)
            }
        );
        assert_eq!(outcome(&[], Some(ChecksState::Running)).checks_passed, None);
    }
}
