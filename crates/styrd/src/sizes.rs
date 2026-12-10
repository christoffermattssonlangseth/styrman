//! Picking the model by task size (see `styr_core::size`): the size table in
//! styrd's settings, turning a size into a model and effort for the agent that
//! will run (after any budget fallback), and what each sized session got and how
//! it went.

use super::{Daemon, now_ms};
use crate::store::size_store::SizeRecord;
use anyhow::Result;
use std::collections::BTreeMap;
use std::path::Path;
use styr_core::checks::ChecksState;
use styr_core::event::{EventKind, TurnEndReason};
use styr_core::ids::{AgentKind, SessionId};
use styr_core::routing::{RoutingTable, SizeBias, WorkKind, classify};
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
            ..Default::default()
        }
    }
}

/// Resolve the work kind before reading usage. A named model keeps the
/// requested provider. An explicit size selects the corresponding work kind.
/// Configured rules may select another provider; named agents otherwise use
/// their equivalent size rung.
pub(crate) fn routed_choice(
    table: &SizeTable,
    routing: &RoutingTable,
    agent: AgentKind,
    req: &SizeRequest,
    prompt: Option<&str>,
) -> Result<(AgentKind, SizeChoice)> {
    let explicit = req.size.and_then(SizeAsk::size);
    let (kind, signals) = classify(prompt, routing.bias);
    let kind = explicit.map(WorkKind::for_size).unwrap_or(kind);
    let rule = routing.rule(kind, table);
    let pinned = req.model.is_some() && !req.auto_agent;
    let picked =
        if req.pin_agent || pinned || (!req.auto_agent && !routing.overrides.contains_key(&kind)) {
            agent
        } else {
            rule.agent
        };
    let entry = if !pinned && picked == rule.agent {
        rule.choice
    } else {
        routing.entry(kind, picked, table)
    };
    let safe = |v: &Option<String>| v.as_deref().is_none_or(styr_core::size::safe_name);
    anyhow::ensure!(
        safe(&req.model) && safe(&req.effort),
        "that isn't a model or effort name"
    );
    if req.size.is_none() && req.model.is_some() {
        let mut choice = SizeChoice::explicit(picked, req.model.as_deref(), req.effort.as_deref());
        choice.routing_kind = Some(kind);
        choice.routing_reason = Some(format!(
            "{} → {} (explicit model: {})",
            kind.name(),
            styr_core::size::short_agent(picked),
            choice.why
        ));
        return Ok((picked, choice));
    }
    let size = explicit.unwrap_or(kind.size());
    let model = req.model.clone().or(entry.model);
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
        let entry = if choice.routing_kind.is_some_and(WorkKind::judgment) {
            table.judgment(actual)
        } else {
            table.entry(actual, choice.size.unwrap_or(TaskSize::Medium))
        };
        choice.model = entry.model;
        choice.effort = entry.effort;
        choice.why = format!(
            "{}; now {} ({}) because {reason}",
            choice.why,
            styr_core::size::short_agent(actual),
            entry_description(&choice)
        );
        let earlier = choice.substitution.take();
        choice.record_substitution(requested, actual, reason);
        if let Some(earlier) = earlier {
            choice.substitution = Some(format!("{earlier} {}", choice.substitution.unwrap()));
        }
    }
    choice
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
            _ => anyhow::bail!(
                "usage settings: reserve 0–100, wait-minutes 0–10080, timeout-minutes 1–1440"
            ),
        }
        g.store
            .set_meta("usage_settings", &serde_json::to_string(&settings)?)
    }

    pub fn routing_table(&self) -> RoutingTable {
        self.lock()
            .store
            .meta("routing_table")
            .ok()
            .flatten()
            .and_then(|json| serde_json::from_str(&json).ok())
            .unwrap_or_default()
    }

    pub fn configure_routing(
        &self,
        set: Option<(WorkKind, AgentKind, String, String)>,
        reset: bool,
        bias: Option<SizeBias>,
    ) -> Result<RoutingTable> {
        let mut g = self.lock();
        let mut routing: RoutingTable = g
            .store
            .meta("routing_table")?
            .and_then(|json| serde_json::from_str(&json).ok())
            .unwrap_or_default();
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
        let (picked, choice) = routed_choice(&table, &routing, agent, req, prompt)?;
        if req.auto_agent && req.model.is_none() {
            let available = crate::launcher::launchable_agents();
            if !available.is_empty() && !available.contains(&picked) {
                let actual = available[0];
                return Ok((
                    actual,
                    substitute_choice(
                        &table,
                        picked,
                        actual,
                        choice,
                        "rule's agent is not installed",
                    ),
                ));
            }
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
        let probe = choice.size.is_some_and(|s| s >= TaskSize::Medium);
        let budget = self.budget_for_start(agent, probe);
        let near = helper
            .then(|| self.reserve_reason(agent, &budget))
            .flatten()
            .or_else(|| {
                budget
                    .agents
                    .iter()
                    .find(|r| r.agent == crate::budget::agent_name(agent))
                    .and_then(|r| super::jobs::near_limit_at(r, budget.at_ms, 0.90))
            });
        let (actual, choice) = if let Some(why) = near.filter(|_| !named_model) {
            if let Some(actual) = self.pick_for_start(agent, helper, probe, &budget) {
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
        Ok((actual, Some(choice)))
    }

    pub(crate) fn pick_for_start(
        &self,
        requested: AgentKind,
        unattended: bool,
        probe: bool,
        budget: &styr_core::budget::Budget,
    ) -> Option<AgentKind> {
        let launchable = crate::launcher::launchable_agents();
        let mut budget = budget.clone();
        let candidates: Vec<_> = launchable
            .iter()
            .copied()
            .filter(|a| {
                *a != requested && (!unattended || self.reserve_reason(*a, &budget).is_none())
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
                        && (!unattended || self.usage_settings().reserve_reason(r).is_none())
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
                "gpt-test",
                "medium",
            )
            .unwrap();
        let (agent, choice) = routed_choice(
            &sizes,
            &rules,
            AgentKind::Claude,
            &req("auto"),
            Some("Implement a feature spanning the parser and the serializer"),
        )
        .unwrap();
        assert_eq!(agent, AgentKind::Codex);
        assert_eq!(choice.model.as_deref(), Some("gpt-test"));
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
    fn near_limit_balances_the_rule_provider_not_the_original_request() {
        use styr_core::budget::{AgentBudget, Budget, BudgetWindow};
        let d = Daemon::open(Store::open_in_memory().unwrap(), vec![]).unwrap();
        d.configure_routing(
            Some((
                WorkKind::HandsOnCode,
                AgentKind::Codex,
                "fixture-model".into(),
                "medium".into(),
            )),
            false,
            None,
        )
        .unwrap();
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
                &SizeRequest::default(),
                Some("Implement a parser option"),
            )
            .unwrap();
        assert_eq!(actual, AgentKind::Claude);
        let choice = choice.unwrap();
        assert_eq!(choice.model.as_deref(), Some("sonnet"));
        assert_eq!(choice.routing_kind, Some(WorkKind::HandsOnCode));
        assert!(
            choice
                .routing_reason
                .unwrap()
                .contains("codex fixture-model")
        );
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
            &SizeRequest::default(),
            None,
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
                "fixture",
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
        assert_eq!(picked, AgentKind::Codex);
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
