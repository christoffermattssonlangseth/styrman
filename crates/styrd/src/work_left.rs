//! What's left and time left on Work items: completion conditions checked against
//! their named evidence, and the current stage's usual length from history.
//! See docs/guide.md, "Work strip".

use super::*;
use serde::{Deserialize, Serialize};
use styr_core::checks::{ChecksFreshness, ChecksState};
use styr_core::work::{ConditionKind, ConditionState, WorkCondition, WorkStep, WorkTime};

const CONDITIONS_MAX: usize = 8;
/// With fewer past stages than this there is no estimate.
const SAMPLES_MIN: usize = 5;
/// Shorter is a stage marked in passing, longer one left overnight: neither
/// says how long the work takes.
const SAMPLE_MIN_MS: i64 = 30_000;
const SAMPLE_MAX_MS: i64 = 12 * HOUR_MS;
const SLOW_MARGIN_MS: i64 = 5 * 60_000;
/// Steps read to add up a stage that was interrupted.
const STEPS_READ: usize = 64;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct Stored {
    text: String,
    kind: ConditionKind,
    #[serde(default)]
    report: Option<Mark>,
    #[serde(default)]
    confirmed: Option<Mark>,
}

/// Something said about a condition: when, and at which commit of the item.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Mark {
    text: String,
    at_ms: i64,
    #[serde(default)]
    commit: Option<String>,
}

fn stored(g: &Inner, item: &str) -> Vec<Stored> {
    g.store
        .work_conditions(item)
        .ok()
        .flatten()
        .and_then(|data| serde_json::from_str(&data).ok())
        .unwrap_or_default()
}

/// The item was worked on again, or moved to another commit, after `mark`.
fn outdated(mark: &Mark, commit: Option<&str>, steps: &[WorkStep]) -> bool {
    mark.commit.as_deref() != commit
        || steps.iter().any(|s| {
            s.at_ms > mark.at_ms && matches!(s.stage, WorkStage::Writing | WorkStage::Fixing)
        })
}

/// The conditions with their state. A passing checks run stays `Missing` until
/// `settle_conditions` has compared it with the checkout (git, so not here).
pub(super) fn conditions(g: &Inner, item: &WorkItem) -> Vec<WorkCondition> {
    let all = stored(g, &item.id);
    if all.is_empty() {
        return vec![];
    }
    let steps = g.store.work_steps(&item.id, STEPS_READ).unwrap_or_default();
    all.into_iter()
        .map(|c| {
            let mut out = WorkCondition {
                text: c.text,
                kind: c.kind,
                state: ConditionState::Missing,
                evidence: None,
                claim: c.report.as_ref().map(|m| m.text.clone()),
                at_ms: None,
            };
            if let Some(report) = &c.report {
                out.state = if outdated(report, item.commit.as_deref(), &steps) {
                    ConditionState::Stale
                } else {
                    ConditionState::Reported
                };
                out.at_ms = Some(report.at_ms);
            }
            match c.kind {
                ConditionKind::Owner => {
                    if let Some(mark) = &c.confirmed {
                        out.at_ms = Some(mark.at_ms);
                        if outdated(mark, item.commit.as_deref(), &steps) {
                            out.state = ConditionState::Stale;
                            out.evidence = Some("Confirmed before the latest changes".into());
                        } else {
                            out.state = ConditionState::Verified;
                            out.evidence = Some("Confirmed by you".into());
                        }
                    }
                }
                ConditionKind::Checks => {
                    if let Some(run) = &item.derived.checks {
                        out.at_ms = Some(run.started_ms);
                        out.evidence = Some(format!("Checks: {}", run.summary));
                        match run.state {
                            ChecksState::Failed => out.state = ConditionState::Failed,
                            ChecksState::Passed => out.state = ConditionState::Missing,
                            _ => {}
                        }
                    }
                }
            }
            out
        })
        .collect()
}

/// The repository a folder belongs to (a worktree's main checkout), from the
/// files alone: no git process under the daemon lock.
fn main_repo(dir: &Path) -> PathBuf {
    for up in dir.ancestors() {
        let dot_git = up.join(".git");
        if dot_git.is_dir() {
            return up.to_path_buf();
        }
        if let Ok(text) = std::fs::read_to_string(&dot_git)
            && let Some(git_dir) = text.trim().strip_prefix("gitdir:")
        {
            // <repo>/.git/worktrees/<name>
            let git_dir = Path::new(git_dir.trim());
            return match git_dir.ancestors().nth(3) {
                Some(repo) if git_dir.parent().is_some_and(|p| p.ends_with("worktrees")) => {
                    repo.to_path_buf()
                }
                _ => up.to_path_buf(),
            };
        }
    }
    dir.to_path_buf()
}

/// What an item's history is filed under: repository and task size ("" when its
/// first helper had none).
fn history_key(g: &Inner, item: &WorkItem, helpers: &[SessionId]) -> Option<(String, String)> {
    let cwd = |id: &SessionId| g.store.session(id).ok().flatten().and_then(|r| r.cwd);
    let first = helpers.first();
    let record = first.and_then(|h| g.store.size_record(h).ok().flatten());
    let size = record
        .as_ref()
        .and_then(|r| r.choice.size)
        .and_then(|s| serde_json::to_value(s).ok())
        .and_then(|v| v.as_str().map(str::to_owned))
        .unwrap_or_default();
    let dir = record
        .map(|r| PathBuf::from(r.repo))
        .or_else(|| first.and_then(cwd))
        .or_else(|| cwd(&item.session))?;
    Some((main_repo(&dir).to_string_lossy().into_owned(), size))
}

fn timed(stage: WorkStage) -> bool {
    matches!(
        stage,
        WorkStage::Writing | WorkStage::Review | WorkStage::Fixing | WorkStage::Checks
    )
}

/// The stretches spent in `stage` up to `now`, newest first, across pauses
/// where it needed you.
fn stretches(steps: &[WorkStep], stage: WorkStage, now: i64) -> Vec<(i64, i64)> {
    let mut end = now;
    let mut out = vec![];
    for step in steps.iter().rev() {
        if step.stage == stage {
            out.push((step.at_ms, end));
        } else if step.stage != WorkStage::NeedsYou {
            break;
        }
        end = step.at_ms;
    }
    out
}

/// The length of `stretches` without what `waits` covers.
fn active_ms(stretches: &[(i64, i64)], mut waits: Vec<(i64, i64)>) -> i64 {
    waits.sort_unstable();
    stretches
        .iter()
        .map(|&(from, to)| {
            let mut covered = from;
            let mut waited = 0;
            for &(a, b) in &waits {
                let (a, b) = (a.max(covered), b.min(to));
                if b > a {
                    waited += b - a;
                    covered = b;
                }
            }
            (to - from - waited).max(0)
        })
        .sum()
}

/// Time worked in `stage`, leaving out waits for you and for the build queue.
fn worked_ms(
    g: &Inner,
    workload: &Gate,
    item: &WorkItem,
    helpers: &[SessionId],
    steps: &[WorkStep],
    stage: WorkStage,
    now: i64,
) -> i64 {
    let stretches = stretches(steps, stage, now);
    let Some(&(from, _)) = stretches.last() else {
        return 0;
    };
    // The lead runs the checks itself; the other stages are the helpers'.
    let lead = (stage == WorkStage::Checks).then_some(&item.session);
    let mut waits = vec![];
    for session in helpers.iter().chain(lead) {
        waits.extend(
            g.store
                .permission_waits(session, from, now)
                .unwrap_or_default(),
        );
        waits.extend(workload.waits_of(session, now));
    }
    active_ms(&stretches, waits)
}

pub(super) fn estimate(
    g: &Inner,
    workload: &Gate,
    item: &WorkItem,
    helpers: &[SessionId],
    now: i64,
) -> Option<WorkTime> {
    let stage = item.shown_stage();
    let idle = item.derived.helpers_finished && stage != WorkStage::Checks;
    if !timed(stage) || idle {
        return None;
    }
    let (repo, size) = history_key(g, item, helpers)?;
    let times = g.store.stage_times(&repo, &size, stage).ok()?;
    if times.len() < SAMPLES_MIN {
        return None;
    }
    let steps = g.store.work_steps(&item.id, STEPS_READ).ok()?;
    let worked = worked_ms(g, workload, item, helpers, &steps, stage, now);
    let median = times[times.len() / 2];
    let slow = times[(times.len() * 9 / 10).min(times.len() - 1)]
        .max(median * 3 / 2)
        .max(median + SLOW_MARGIN_MS);
    // Whole minutes, so the same estimate isn't sent again and again.
    let at = |length: i64| (now - worked + length) / 60_000 * 60_000;
    Some(WorkTime {
        due_ms: at(median),
        slow_ms: at(slow),
    })
}

/// `"Tests pass"`, `"checks: Tests pass"` or a number from the list.
fn find_condition(all: &[Stored], wanted: &str) -> Result<usize> {
    let wanted = wanted.trim();
    if let Some(i) = all.iter().position(|c| c.text.eq_ignore_ascii_case(wanted)) {
        return Ok(i);
    }
    wanted
        .parse::<usize>()
        .ok()
        .filter(|n| (1..=all.len()).contains(n))
        .map(|n| n - 1)
        .with_context(|| format!("no condition {wanted:?} on this item (see `styr work list`)"))
}

/// The new list from `"a; checks: b"`, keeping what was said about a condition
/// that stays.
fn parse_conditions(text: &str, old: &[Stored]) -> Result<Vec<Stored>> {
    let mut out: Vec<Stored> = vec![];
    for part in text.split(';').map(str::trim).filter(|p| !p.is_empty()) {
        let (kind, text) = match part.split_once(':') {
            Some((kind, rest)) if kind.trim().eq_ignore_ascii_case("checks") => {
                (ConditionKind::Checks, rest)
            }
            _ => (ConditionKind::Owner, part),
        };
        let text = one_line(text, work::OUTLINE_CHARS).context("a condition is empty")?;
        ensure!(
            !out.iter().any(|c| c.text.eq_ignore_ascii_case(&text)),
            "{text:?} is listed twice"
        );
        let kept = old.iter().find(|c| c.kind == kind && c.text == text);
        out.push(kept.cloned().unwrap_or(Stored {
            text,
            kind,
            report: None,
            confirmed: None,
        }));
    }
    ensure!(
        out.len() <= CONDITIONS_MAX,
        "at most {CONDITIONS_MAX} conditions"
    );
    // One run can't be evidence for two different things.
    ensure!(
        out.iter()
            .filter(|c| c.kind == ConditionKind::Checks)
            .count()
            <= 1,
        "only one `checks:` condition: a checks run can't prove two different things"
    );
    Ok(out)
}

impl Daemon {
    /// Save `item`; when that ends a timed stage, remember how long it took.
    pub(super) fn save_timed(
        &self,
        g: &Inner,
        item: &WorkItem,
        outline: Option<WorkOutline>,
    ) -> Result<()> {
        let steps = g.store.work_steps(&item.id, STEPS_READ)?;
        g.store.save_work_item_and_outline(item, outline)?;
        let Some(left) = steps.iter().rev().find(|s| s.stage != WorkStage::NeedsYou) else {
            return Ok(());
        };
        let left = left.stage;
        if !timed(left)
            || matches!(item.stage, WorkStage::NeedsYou | WorkStage::Dropped)
            || item.stage == left
        {
            return Ok(());
        }
        let now = item.updated_ms;
        let worked = worked_ms(g, &self.workload, item, &item.helpers, &steps, left, now);
        if (SAMPLE_MIN_MS..=SAMPLE_MAX_MS).contains(&worked)
            && let Some((repo, size)) = history_key(g, item, &item.helpers)
        {
            g.store.add_stage_time(&repo, &size, left, worked, now)?;
        }
        Ok(())
    }

    /// Verify passing checks conditions against the checkout as it is now.
    /// Runs git, so call it without the daemon lock.
    pub(super) fn settle_conditions<'a>(&self, items: impl Iterator<Item = &'a mut WorkItem>) {
        for item in items {
            let Some(run) = item
                .derived
                .checks
                .as_ref()
                .filter(|r| r.state == ChecksState::Passed)
            else {
                continue;
            };
            let waiting = |c: &&mut WorkCondition| c.kind == ConditionKind::Checks;
            let Some(condition) = item.derived.conditions.iter_mut().find(waiting) else {
                continue;
            };
            let stored = self.lock().store.checks_run(&run.run).ok().flatten();
            let freshness = stored.map_or(ChecksFreshness::Unknown, |s| {
                crate::daemon::checks::checkout_freshness(&s.run.root, s.baseline.as_deref())
            });
            condition.state = match freshness {
                ChecksFreshness::Matches => ConditionState::Verified,
                ChecksFreshness::Changed => ConditionState::Stale,
                ChecksFreshness::Unknown => ConditionState::Missing,
            };
            if freshness != ChecksFreshness::Matches {
                condition.evidence =
                    Some(format!("Checks: {} · {}", run.summary, freshness.label()));
            }
        }
    }

    /// Change the conditions of `item` (already found and permitted).
    pub(super) fn change_conditions(
        g: &Inner,
        item: &mut WorkItem,
        action: WorkAction,
    ) -> Result<()> {
        let mut all = stored(g, &item.id);
        let mark = |text: String| Mark {
            text,
            at_ms: now_ms(),
            commit: item.commit.clone(),
        };
        match action {
            WorkAction::Need { conditions, .. } => {
                all = parse_conditions(&conditions, &all)?;
                ensure!(
                    !all.is_empty() || conditions.is_empty(),
                    "no conditions given. Use \"\" to clear them"
                );
            }
            WorkAction::Report {
                condition, text, ..
            } => {
                let text = one_line(&text, NOTE_MAX).context("the report is empty")?;
                let i = find_condition(&all, &condition)?;
                all[i].report = Some(mark(text));
            }
            WorkAction::Confirm {
                condition, undo, ..
            } => {
                let i = find_condition(&all, &condition)?;
                ensure!(
                    all[i].kind == ConditionKind::Owner,
                    "a checks condition is proved by a checks run, not by confirming it"
                );
                all[i].confirmed = (!undo).then(|| mark(String::new()));
            }
            _ => bail!("not a change of conditions"),
        }
        let data = (!all.is_empty())
            .then(|| serde_json::to_string(&all))
            .transpose()?;
        g.store.set_work_conditions(&item.id, data.as_deref())?;
        item.updated_ms = now_ms();
        g.store.save_work_item(item)?;
        Ok(())
    }

    /// The owner confirms from a phone (already permitted by `need`).
    pub(crate) fn phone_work_confirm(
        &self,
        device: &str,
        session: &SessionId,
        id: &str,
        condition: String,
        undo: bool,
    ) -> Result<()> {
        {
            let g = self.lock();
            let viewer = Viewer::of_phone(&g, device).context("not permitted")?;
            viewer.session(&g, session).context("unknown session")?;
            let mut item = g
                .store
                .work_item(id)?
                .filter(|i| &i.session == session)
                .context("that work item is gone")?;
            let action = WorkAction::Confirm {
                item: id.into(),
                condition,
                undo,
            };
            Self::change_conditions(&g, &mut item, action)?;
        }
        self.work_changed(session);
        Ok(())
    }
}
