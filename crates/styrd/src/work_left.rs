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
/// Removed conditions kept for a report alone (confirmed ones are all kept).
const RETIRED_KEPT: usize = 16;
const GIT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct Stored {
    text: String,
    kind: ConditionKind,
    /// The check a `checks(name):` condition needs.
    #[serde(default)]
    check: Option<String>,
    /// Off the list, kept so that listing it again brings its evidence back.
    #[serde(default)]
    removed: bool,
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
    let run = item
        .derived
        .checks
        .as_ref()
        .and_then(|brief| g.store.checks_run(&brief.run).ok().flatten());
    all.into_iter()
        .filter(|c| !c.removed)
        .map(|c| {
            let mut out = WorkCondition {
                text: c.text,
                kind: c.kind,
                check: c.check,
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
                    let name = out.check.as_deref().unwrap_or_default();
                    if let Some(brief) = &item.derived.checks {
                        out.at_ms = Some(brief.started_ms);
                        if run
                            .as_ref()
                            .is_some_and(|s| s.run.commands.iter().any(|c| c.name == name))
                        {
                            out.evidence = Some(format!("Checks ({name}): {}", brief.summary));
                            match brief.state {
                                ChecksState::Failed => out.state = ConditionState::Failed,
                                // Until `settle_conditions` has looked at git.
                                ChecksState::Passed => out.state = ConditionState::Missing,
                                _ => {}
                            }
                        } else {
                            out.evidence = Some(format!("The latest run has no {name:?} check"));
                        }
                    }
                }
            }
            out
        })
        .collect()
}

/// The checkout is `commit` itself, with nothing changed on top.
fn at_commit(root: &Path, commit: &str) -> bool {
    let git = |args: &[&str]| {
        let args = [&["-c", "core.fsmonitor=false"], args].concat();
        crate::changes::git_for(root, &args, GIT_TIMEOUT)
            .ok()
            .map(|out| out.trim().to_owned())
    };
    let parse = |rev: &str| git(&["rev-parse", "--verify", "-q", "--end-of-options", rev]);
    let wanted = parse(&format!("{commit}^{{commit}}"));
    wanted.is_some()
        && wanted == parse("HEAD")
        && git(&["status", "--porcelain"]).is_some_and(|s| s.is_empty())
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

/// The parts of `from..to` not covered by any of `cut`.
fn without((from, to): (i64, i64), cut: &[(i64, i64)]) -> Vec<(i64, i64)> {
    let mut cut = cut.to_vec();
    cut.sort_unstable();
    let mut at = from;
    let mut out = vec![];
    for (a, b) in cut {
        if a.min(to) > at {
            out.push((at, a.min(to)));
        }
        at = at.max(b);
    }
    if to > at {
        out.push((at, to));
    }
    out
}

/// When nobody was working: each session's waits, less the time another one
/// was busy. Each entry is (first to last sign of work, waits).
pub(super) fn idle_waits(sessions: &[(Option<(i64, i64)>, Vec<(i64, i64)>)]) -> Vec<(i64, i64)> {
    let busy: Vec<Vec<(i64, i64)>> = sessions
        .iter()
        .map(|(span, waits)| span.map_or_else(Vec::new, |span| without(span, waits)))
        .collect();
    let mut out = vec![];
    for (i, (_, waits)) in sessions.iter().enumerate() {
        let others: Vec<_> = busy
            .iter()
            .enumerate()
            .filter(|(j, _)| *j != i)
            .flat_map(|(_, b)| b.iter().copied())
            .collect();
        out.extend(waits.iter().flat_map(|&wait| without(wait, &others)));
    }
    out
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
    let mut sessions = vec![];
    for session in helpers.iter().chain(lead) {
        let mut waits = g
            .store
            .permission_waits(session, from, now)
            .unwrap_or_default();
        waits.extend(workload.waits_of(session, now));
        let mut span = g.store.event_span(session, from, now).ok().flatten();
        // A long command says nothing until it ends.
        if g.trackers
            .get(session)
            .is_some_and(|t| t.status() == SessionStatus::Working)
        {
            span = span.map(|(first, _)| (first, now));
        }
        sessions.push((span, waits));
    }
    active_ms(&stretches, idle_waits(&sessions))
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
    // The listed conditions come first; removed ones follow them.
    let all = &all[..all.iter().take_while(|c| !c.removed).count()];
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

/// The new list from `"a; checks(tests): b"`, keeping what was said about a
/// condition that stays, followed by the removed ones that had evidence.
fn parse_conditions(text: &str, old: &[Stored]) -> Result<Vec<Stored>> {
    let mut out: Vec<Stored> = vec![];
    for part in text.split(';').map(str::trim).filter(|p| !p.is_empty()) {
        let (kind, check, text) = match part.split_once(':') {
            Some((head, rest)) if head.trim().to_ascii_lowercase().starts_with("checks") => {
                let name = head.trim()["checks".len()..]
                    .trim()
                    .strip_prefix('(')
                    .and_then(|n| n.strip_suffix(')'))
                    .map(str::trim)
                    .filter(|n| !n.is_empty())
                    .context(
                        "name the check that proves it: `checks(tests): …`, \
                         with a name from .styrman/checks.toml",
                    )?;
                (ConditionKind::Checks, Some(name.to_owned()), rest)
            }
            _ => (ConditionKind::Owner, None, part),
        };
        let text = one_line(text, work::OUTLINE_CHARS).context("a condition is empty")?;
        ensure!(
            !out.iter().any(|c| c.text.eq_ignore_ascii_case(&text)),
            "{text:?} is listed twice"
        );
        // One check can't be evidence for two different things.
        ensure!(
            check.is_none() || !out.iter().any(|c| c.check == check),
            "only one condition per check"
        );
        let kept = old
            .iter()
            .find(|c| c.kind == kind && c.check == check && c.text == text);
        let mut condition = kept.cloned().unwrap_or(Stored {
            text,
            kind,
            check,
            removed: false,
            report: None,
            confirmed: None,
        });
        condition.removed = false;
        out.push(condition);
    }
    ensure!(
        out.len() <= CONDITIONS_MAX,
        "at most {CONDITIONS_MAX} conditions"
    );
    let listed = out.len();
    let mut reported = 0;
    for c in old {
        let relisted = out[..listed]
            .iter()
            .any(|n| n.kind == c.kind && n.check == c.check && n.text == c.text);
        let keep = c.confirmed.is_some()
            || (c.report.is_some() && {
                reported += 1;
                reported <= RETIRED_KEPT
            });
        if !relisted && keep {
            let mut c = c.clone();
            c.removed = true;
            out.push(c);
        }
    }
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
            if !item.derived.conditions.iter().any(|c| c.check.is_some()) {
                continue;
            }
            let Some(stored) = self.lock().store.checks_run(&run.run).ok().flatten() else {
                continue;
            };
            let root = &stored.run.root;
            let freshness =
                crate::daemon::checks::checkout_freshness(root, stored.baseline.as_deref());
            let elsewhere = item
                .commit
                .as_deref()
                .filter(|commit| !at_commit(root, commit));
            for condition in &mut item.derived.conditions {
                let Some(name) = &condition.check else {
                    continue;
                };
                if !stored.run.commands.iter().any(|c| &c.name == name) {
                    continue;
                }
                let (state, why) = match (freshness, elsewhere) {
                    (ChecksFreshness::Matches, None) => (ConditionState::Verified, None),
                    (ChecksFreshness::Matches, Some(commit)) => (
                        ConditionState::Stale,
                        Some(format!("not a run of commit {commit}")),
                    ),
                    (ChecksFreshness::Changed, _) => {
                        (ConditionState::Stale, Some(freshness.label().into()))
                    }
                    (ChecksFreshness::Unknown, _) => {
                        (ConditionState::Missing, Some(freshness.label().into()))
                    }
                };
                condition.state = state;
                if let Some(why) = why {
                    condition.evidence = Some(format!("Checks ({name}): {} · {why}", run.summary));
                }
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
                    all.iter().any(|c| !c.removed) || conditions.is_empty(),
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

    /// The owner confirms from a phone (owner only).
    pub(crate) fn phone_work_confirm(
        &self,
        device: &str,
        session: &SessionId,
        id: &str,
        condition: String,
        undo: bool,
        commit: Option<String>,
    ) -> Result<()> {
        {
            let g = self.lock();
            // Checked again here: the role may have changed since the message arrived.
            let owner = [(crate::api::Need::Manage, Some(session))];
            Self::check_phone_targets_in(&g, device, owner, "")
                .map_err(|_| anyhow::anyhow!("only the owner can confirm a condition"))?;
            let viewer = Viewer::of_phone(&g, device).context("not permitted")?;
            viewer.session(&g, session).context("unknown session")?;
            let mut item = g
                .store
                .work_item(id)?
                .filter(|i| &i.session == session)
                .context("that work item is gone")?;
            ensure!(
                undo || item.commit == commit,
                "the item is at another commit now; look again before confirming"
            );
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
