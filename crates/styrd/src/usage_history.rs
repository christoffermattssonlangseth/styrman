use super::Daemon;
use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use styr_core::budget::{Budget, BudgetWindow};
use styr_core::ids::{AgentKind, SessionId};
use styr_core::size::TaskSize;
use styr_core::usage::UsageAverage;

const MAX_READING_AGE_MS: i64 = 2 * 3_600_000;

#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct CostRecord {
    pub session: SessionId,
    pub agent: AgentKind,
    pub model: Option<String>,
    pub size: Option<TaskSize>,
    pub started_ms: i64,
    pub ended_ms: Option<i64>,
    pub approximate: bool,
    pub changes: BTreeMap<String, f64>,
    before: Vec<BudgetWindow>,
}

impl CostRecord {
    fn end(&mut self, model: Option<&str>, at: i64, windows: &[BudgetWindow]) {
        self.ended_ms = Some(at);
        if let Some(model) = model {
            self.model = Some(model.to_owned());
        }
        for before in &self.before {
            let after = windows.iter().find(|after| {
                after.kind == before.kind
                    && after.source == before.source
                    && after.resets_at_ms == before.resets_at_ms
                    && after.observed_at_ms > before.observed_at_ms
                    && at.abs_diff(after.observed_at_ms) <= MAX_READING_AGE_MS as u64
                    && after.used_fraction >= before.used_fraction
            });
            if let Some(after) = after {
                self.changes.insert(
                    before.kind.clone(),
                    (after.used_fraction - before.used_fraction) * 100.0,
                );
            }
        }
        self.before.clear();
    }
}

fn windows(b: &Budget, agent: AgentKind) -> &[BudgetWindow] {
    b.agents
        .iter()
        .find(|a| a.agent == crate::budget::agent_name(agent))
        .map_or(&[], |a| &a.windows)
}

impl Daemon {
    pub(crate) fn usage_lifecycle(
        &self,
        session: &SessionId,
        agent: AgentKind,
        model: Option<&str>,
        start: bool,
        end: bool,
        at: i64,
    ) {
        if agent == AgentKind::Pty || (!start && !end) {
            return;
        }
        if let Err(error) = self.record_usage_lifecycle(session, agent, model, start, end, at) {
            tracing::warn!(%error, %session, "could not record usage history");
        }
    }

    fn record_usage_lifecycle(
        &self,
        session: &SessionId,
        agent: AgentKind,
        model: Option<&str>,
        start: bool,
        end: bool,
        at: i64,
    ) -> Result<()> {
        let existing = self.lock().store.cost_record(session)?;
        if existing.as_ref().is_some_and(|r| r.ended_ms.is_some())
            || (!end && (!start || existing.is_some()))
            || (!start && existing.is_none())
        {
            return Ok(());
        }
        let budget = self.budget();
        let readings = windows(&budget, agent);
        let mut g = self.lock();
        // Another lifecycle event can arrive while reading the meters.
        let mut record = match g.store.cost_record(session)? {
            Some(r) if r.ended_ms.is_none() && end => r,
            Some(_) => return Ok(()),
            None if start => CostRecord {
                session: session.clone(),
                agent,
                model: model.map(str::to_owned),
                size: None,
                started_ms: at,
                ended_ms: None,
                approximate: true,
                changes: BTreeMap::new(),
                before: readings
                    .iter()
                    .filter(|w| {
                        w.source != "assumed"
                            && at.abs_diff(w.observed_at_ms) <= MAX_READING_AGE_MS as u64
                    })
                    .cloned()
                    .collect(),
            },
            None => return Ok(()),
        };
        if end {
            record.end(model, at, readings);
        }
        g.store.save_cost_record(&record)
    }

    pub(crate) fn usage_history(&self) -> Result<Vec<UsageAverage>> {
        let prices = self.token_prices();
        let rows = self.lock().store.completed_usage()?;
        #[derive(Default)]
        struct Group {
            sessions: usize,
            windows: BTreeMap<String, (usize, f64)>,
            token_samples: usize,
            tokens: styr_core::usage::Tokens,
            dollar_samples: usize,
            dollars: f64,
            has_unpriced_models: bool,
        }
        let mut groups: BTreeMap<(&str, Option<TaskSize>), Group> = BTreeMap::new();
        for (r, counts) in rows {
            let group = groups
                .entry((crate::budget::agent_name(r.agent), r.size))
                .or_default();
            group.sessions += 1;
            if let Some(usage) = super::tokens::breakdown(&prices, counts).0 {
                group.has_unpriced_models |= usage.has_unpriced_models;
                group.token_samples += 1;
                group.tokens.accumulate(usage.tokens);
                if let Some(dollars) = usage.estimated_usd {
                    group.dollar_samples += 1;
                    group.dollars += dollars;
                }
            }
            for (window, change) in &r.changes {
                let (count, sum) = group.windows.entry(window.clone()).or_default();
                *count += 1;
                *sum += change;
            }
        }
        Ok(groups
            .into_iter()
            .map(|((agent, size), g)| UsageAverage {
                agent: agent.into(),
                size,
                sessions: g.sessions,
                approximate: true,
                token_samples: g.token_samples,
                token_average: (g.token_samples > 0).then(|| {
                    let n = g.token_samples as u64;
                    styr_core::usage::TokenUsage {
                        tokens: styr_core::usage::Tokens {
                            input: g.tokens.input / n,
                            output: g.tokens.output / n,
                            cache_read: g.tokens.cache_read / n,
                            cache_write: g.tokens.cache_write / n,
                        },
                        estimated_usd: (g.dollar_samples > 0).then(|| g.dollars / n as f64),
                        has_unpriced_models: g.has_unpriced_models,
                    }
                }),
                windows: g
                    .windows
                    .into_iter()
                    .map(
                        |(window, (samples, sum))| styr_core::usage::UsageWindowAverage {
                            window,
                            samples,
                            percentage_points: sum / samples as f64,
                        },
                    )
                    .collect(),
            })
            .collect())
    }

    pub(crate) fn update_usage_size(
        &self,
        session: &SessionId,
        choice: &styr_core::size::SizeChoice,
    ) -> Result<()> {
        let mut g = self.lock();
        if let Some(mut r) = g.store.cost_record(session)? {
            r.size = choice.size;
            if let Some(model) = &choice.model {
                r.model = Some(model.clone());
            }
            g.store.save_cost_record(&r)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use styr_core::budget::Confidence;

    #[test]
    fn history_keeps_unmeasured_sessions_and_partial_estimates() {
        use crate::daemon::tokens::{Cursor, Sample};
        use crate::store::Store;
        use styr_core::ids::NativeSessionRef;
        use styr_core::ipc::SessionUpdate;
        use styr_core::usage::Tokens;
        let mut store = Store::open_in_memory().unwrap();
        for name in ["measured", "unmeasured"] {
            let update = SessionUpdate::for_native(NativeSessionRef::new(AgentKind::Claude, name));
            let rec = store.upsert_session(&update, 1).unwrap().0;
            store
                .save_cost_record(&CostRecord {
                    session: rec.id.clone(),
                    agent: AgentKind::Claude,
                    model: None,
                    size: None,
                    started_ms: 1,
                    ended_ms: Some(2),
                    approximate: true,
                    changes: BTreeMap::new(),
                    before: vec![],
                })
                .unwrap();
            if name == "measured" {
                let samples: Vec<_> = [Some("claude-sonnet".to_owned()), None]
                    .into_iter()
                    .enumerate()
                    .map(|(i, model)| Sample {
                        key: i.to_string(),
                        turn: 1,
                        model,
                        at: 1,
                        tokens: Tokens {
                            input: 1_000_000,
                            ..Default::default()
                        },
                    })
                    .collect();
                store
                    .save_token_samples(&rec.id, &Cursor::default(), &samples)
                    .unwrap();
            }
        }
        let d = Daemon::open(store, vec![]).unwrap();
        let history = d.usage_history().unwrap();
        assert_eq!(history.len(), 1);
        assert_eq!(history[0].sessions, 2);
        assert_eq!(history[0].token_samples, 1);
        let usage = history[0].token_average.as_ref().unwrap();
        assert_eq!(usage.tokens.input, 2_000_000);
        assert_eq!(usage.estimated_usd, Some(3.));
        assert!(usage.has_unpriced_models);
        let summaries = d.summaries(true).unwrap();
        let measured = summaries.iter().find(|s| s.token_usage.is_some()).unwrap();
        assert_eq!(measured.token_usage.as_ref().unwrap(), usage);
        assert_eq!(
            d.summary(&measured.id).unwrap().unwrap().token_usage,
            measured.token_usage
        );
        assert_eq!(
            summaries.iter().filter(|s| s.token_usage.is_none()).count(),
            1
        );
    }

    #[test]
    fn grouped_usage_returns_sessions_and_models_in_stable_order() {
        use crate::daemon::tokens::{Cursor, Sample};
        use crate::store::Store;
        use styr_core::ids::NativeSessionRef;
        use styr_core::ipc::SessionUpdate;
        use styr_core::usage::Tokens;

        let mut store = Store::open_in_memory().unwrap();
        let mut ids = vec![];
        for i in 0..12 {
            let update = SessionUpdate::for_native(NativeSessionRef::new(
                AgentKind::Claude,
                format!("session-{i}"),
            ));
            ids.push(store.upsert_session(&update, 1).unwrap().0.id);
        }
        ids.sort();
        for id in ids.iter().rev() {
            store
                .save_cost_record(&CostRecord {
                    session: id.clone(),
                    agent: AgentKind::Claude,
                    model: None,
                    size: None,
                    started_ms: 1,
                    ended_ms: Some(2),
                    approximate: true,
                    changes: BTreeMap::new(),
                    before: vec![],
                })
                .unwrap();
            let samples = [Some("z".to_owned()), None, Some("a".to_owned())]
                .into_iter()
                .enumerate()
                .map(|(i, model)| Sample {
                    key: i.to_string(),
                    turn: 1,
                    model,
                    at: 1,
                    tokens: Tokens {
                        input: 1,
                        ..Default::default()
                    },
                })
                .collect::<Vec<_>>();
            store
                .save_token_samples(id, &Cursor::default(), &samples)
                .unwrap();
        }
        let completed = store.completed_usage().unwrap();
        let measured = store.measured_sessions(i64::MIN).unwrap();
        assert_eq!(
            completed
                .iter()
                .map(|r| r.0.session.clone())
                .collect::<Vec<_>>(),
            ids
        );
        assert_eq!(
            measured.iter().map(|r| r.0.id.clone()).collect::<Vec<_>>(),
            ids
        );
        for ((record, counts), (_, _, measured_counts)) in completed.iter().zip(&measured) {
            assert_eq!(counts, measured_counts);
            assert_eq!(
                *counts,
                store.token_totals(&record.session, i64::MIN).unwrap()
            );
        }
    }

    #[test]
    fn delta_requires_fresh_comparable_readings_in_one_window() {
        let at = 1_000_000;
        let window = |kind: &str, used_fraction, observed_at_ms, resets_at_ms| BudgetWindow {
            kind: kind.into(),
            used_fraction,
            observed_at_ms,
            resets_at_ms: Some(resets_at_ms),
            source: "agent log".into(),
            confidence: Confidence::High,
        };
        let mut record = CostRecord {
            session: "one".into(),
            agent: AgentKind::Codex,
            model: None,
            size: Some(TaskSize::Large),
            started_ms: at,
            ended_ms: None,
            approximate: true,
            changes: BTreeMap::new(),
            before: vec![
                window("weekly", 0.1, at, at + 100_000),
                window("5h", 0.2, at, at + 10_000),
            ],
        };
        record.end(
            Some("gpt-model"),
            at + 20_000,
            &[
                window("weekly", 0.14, at + 18_000, at + 100_000),
                window("5h", 0.02, at + 18_000, at + 100_000),
            ],
        );
        assert_eq!(record.changes.len(), 1);
        assert!((record.changes["weekly"] - 4.0).abs() < 1e-8);
        assert_eq!(record.model.as_deref(), Some("gpt-model"));
    }
}
