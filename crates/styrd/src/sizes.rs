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
use styr_core::size::{SizeAsk, SizeChoice, SizeStat, SizeTable, TaskSize, infer, resolve};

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
}

impl SizeRequest {
    pub fn is_empty(&self) -> bool {
        self.size.is_none() && self.model.is_none() && self.effort.is_none()
    }

    pub fn sized(size: Option<SizeAsk>) -> Self {
        Self {
            size,
            ..Default::default()
        }
    }
}

/// The agent to start and what it starts with, worked out from a request
/// (pure; `near` says whether an agent is near its limit, `other` picks another).
pub(crate) fn choose(
    table: &SizeTable,
    agent: AgentKind,
    req: &SizeRequest,
    prompt: Option<&str>,
    near: impl Fn(AgentKind) -> Option<String>,
    other: impl Fn(AgentKind) -> Option<AgentKind>,
) -> Result<(AgentKind, Option<SizeChoice>)> {
    let safe = |v: &Option<String>| v.as_deref().is_none_or(styr_core::size::safe_name);
    anyhow::ensure!(
        safe(&req.model) && safe(&req.effort),
        "that isn't a model or effort name"
    );
    let Some((size, guessed)) = task_size(req, prompt) else {
        if req.model.is_none() && req.effort.is_none() {
            return Ok((agent, None));
        }
        return Ok((
            agent,
            Some(SizeChoice::explicit(
                agent,
                req.model.as_deref(),
                req.effort.as_deref(),
            )),
        ));
    };
    // Budget routing still applies: an agent near its limit hands the work to
    // the one with most room, and the size maps through that agent's table. A
    // model asked for by name belongs to the agent asked for: no switch then.
    let route = if req.model.is_none() {
        near(agent).and_then(|why| other(agent).map(|to| (to, why)))
    } else {
        None
    };
    let actual = route.as_ref().map_or(agent, |(to, _)| *to);
    let routed = route
        .as_ref()
        .map(|(to, why)| format!("{why}, so {}", styr_core::size::short_agent(*to)));
    let mut choice = resolve(
        table,
        actual,
        size,
        guessed.as_deref(),
        req.model.as_deref(),
        req.effort.as_deref(),
        routed.as_deref(),
    );
    if let Some((_, why)) = route {
        choice.record_substitution(agent, actual, &why);
    }
    Ok((actual, Some(choice)))
}

pub(crate) fn task_size(
    req: &SizeRequest,
    prompt: Option<&str>,
) -> Option<(TaskSize, Option<String>)> {
    let ask = req.size?;
    Some(match ask.size() {
        Some(s) => (s, None),
        None => match prompt.map(str::trim).filter(|p| !p.is_empty()) {
            Some(p) => {
                let (s, signals) = infer(p);
                (s, Some(signals))
            }
            None => (TaskSize::Medium, Some("no prompt to judge".to_owned())),
        },
    })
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
        if req.is_empty() && !helper {
            return Ok((agent, None));
        }
        let probe = task_size(req, prompt).is_some_and(|(s, _)| s >= TaskSize::Medium);
        let budget = self.budget_for_start(agent, probe);
        let near = |a| {
            let reserve = helper.then(|| self.reserve_reason(a, &budget)).flatten();
            reserve.or_else(|| {
                budget
                    .agents
                    .iter()
                    .find(|r| r.agent == crate::budget::agent_name(a))
                    .and_then(|r| super::jobs::near_limit_at(r, budget.at_ms, 0.90))
            })
        };
        let other = |a| self.pick_for_start(a, helper, probe, &budget);
        let (actual, choice) = choose(&self.size_table(), agent, req, prompt, near, other)?;
        if helper && let Some(reason) = self.reserve_reason(actual, &budget) {
            anyhow::bail!("Cannot start a helper. {reason}.");
        }
        Ok((actual, choice))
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
    fn choose_maps_sizes_and_routes_by_budget() {
        let t = SizeTable::default();
        let fine = |_| None;
        let none = |_| None;
        // Nothing asked: nothing changes.
        assert_eq!(
            choose(
                &t,
                AgentKind::Claude,
                &SizeRequest::default(),
                None,
                fine,
                none
            )
            .unwrap(),
            (AgentKind::Claude, None)
        );
        let (a, c) = choose(&t, AgentKind::Claude, &req("small"), None, fine, none).unwrap();
        assert_eq!(a, AgentKind::Claude);
        assert_eq!(c.unwrap().model.as_deref(), Some("haiku"));

        // Explicit model wins over the size.
        let r = SizeRequest {
            model: Some("opus".into()),
            ..req("small")
        };
        let (_, c) = choose(&t, AgentKind::Claude, &r, None, fine, none).unwrap();
        assert_eq!(c.unwrap().model.as_deref(), Some("opus"));

        // Claude near its limit: Codex takes it, at Codex's large.
        let near = |a| (a == AgentKind::Claude).then(|| "claude near its limit (5h 95%)".into());
        let codex = |_| Some(AgentKind::Codex);
        let (a, c) = choose(&t, AgentKind::Claude, &req("large"), None, near, codex).unwrap();
        let c = c.unwrap();
        assert_eq!(a, AgentKind::Codex);
        assert_eq!((c.model, c.effort.as_deref()), (None, Some("high")));
        assert!(
            c.why.ends_with("claude near its limit (5h 95%), so codex"),
            "{}",
            c.why
        );
        assert_eq!(
            c.substitution.as_deref(),
            Some(
                "Requested claude. Started codex (default model) because claude near its limit (5h 95%)."
            )
        );
        // …unless a model was named (it belongs to the agent asked for).
        let (a, _) = choose(&t, AgentKind::Claude, &r, None, near, codex).unwrap();
        assert_eq!(a, AgentKind::Claude);
        // No other agent with room: it stays.
        let (a, _) = choose(&t, AgentKind::Claude, &req("large"), None, near, none).unwrap();
        assert_eq!(a, AgentKind::Claude);

        // auto: guessed from the prompt, and said so.
        let (_, c) = choose(
            &t,
            AgentKind::Claude,
            &req("auto"),
            Some("fix the typo in README.md"),
            fine,
            none,
        )
        .unwrap();
        let c = c.unwrap();
        assert!(c.inferred);
        assert_eq!(c.size, Some(TaskSize::Small));
        assert!(c.why.starts_with("guessed small task ("), "{}", c.why);
        let (_, c) = choose(&t, AgentKind::Codex, &req("auto"), None, fine, none).unwrap();
        assert_eq!(c.unwrap().size, Some(TaskSize::Medium));

        // Only a model: recorded without a size; bad names refused.
        let r = SizeRequest {
            model: Some("sonnet".into()),
            ..Default::default()
        };
        let (_, c) = choose(&t, AgentKind::Claude, &r, None, fine, none).unwrap();
        assert_eq!(c.unwrap().size, None);
        let bad = SizeRequest {
            model: Some("x; rm -rf".into()),
            ..Default::default()
        };
        assert!(choose(&t, AgentKind::Claude, &bad, None, fine, none).is_err());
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
