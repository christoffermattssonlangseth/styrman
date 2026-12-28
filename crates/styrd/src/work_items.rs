//! Work items: the features a session is working on, for the app's Work strip.
//!
//! styrd creates one when a session starts a helper (titled from the brief's GOAL
//! line or first line) and adds later helpers to it when their brief names the same
//! title or they work in the same worktree. A read-only reviewer of an item's
//! worktree or commit moves it to `review`; a new writing helper on an item past
//! writing moves it to `fixing`. Nothing else is stored: when the helpers stop,
//! the item says so (`helpers_finished`) and stays where it is until the agent
//! marks it with `styr work set`. What is shown is read live (`derive`): a title
//! styrd took from a brief shows as the feature name (branch, folder), a stage the
//! lead left at writing moves on commits, passing checks and a merge into main,
//! an empty outline is filled from the helper's first prompt, and an item quiet
//! for a day says how long it has been idle. See docs/guide.md, "Work strip".

use super::{BusMsg, Daemon, Inner, caller::LocalCaller};
use crate::api::Need;
use crate::store::SessionRecord;
use crate::store::work_store::WorkOutline;
use crate::workload::Gate;
use anyhow::{Context, Result, bail, ensure};
use regex::Regex;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

#[path = "work_card.rs"]
mod work_card;
#[path = "work_left.rs"]
mod work_left;
use styr_core::SessionStatus;
use styr_core::checks::{ChecksBrief, ChecksState};
use styr_core::event::now_ms;
use styr_core::ids::SessionId;
use styr_core::ipc::Response;
use styr_core::night::NightState;
use styr_core::work::{
    self, WorkAction, WorkCounts, WorkDerived, WorkEntry, WorkGroup, WorkItem, WorkLatest,
    WorkOverview, WorkStage,
};

/// Longest title or note an agent can set (notes are one line).
const TITLE_MAX: usize = 120;
const NOTE_MAX: usize = 200;
/// A title written into a brief this long or longer counts as naming that item.
const NAMED_TITLE_MIN: usize = 16;
const HOUR_MS: i64 = 60 * 60 * 1000;
/// Phones hide dropped items at once and installed ones after local midnight;
/// styrd stops sending them a while later, so the list doesn't grow for ever.
const PHONE_KEEPS_DROPPED_MS: i64 = 24 * HOUR_MS;
const PHONE_KEEPS_INSTALLED_MS: i64 = 48 * HOUR_MS;
/// The Work list across sessions: at most this many rows.
const OVERVIEW_MAX: usize = 40;
/// Finished things (installed items, job and night runs) stay this long.
const RECENT_MS: i64 = 24 * HOUR_MS;
/// An open item nobody touched for this long leaves the list (not its strip).
const STALE_MS: i64 = 72 * HOUR_MS;
/// What one recompute reads at most: items, job runs and nights considered for
/// the Work list, items in a strip, and per item the helpers and steps sent.
const OVERVIEW_ITEMS: usize = 60;
const OVERVIEW_JOBS: usize = 60;
const OVERVIEW_NIGHTS: usize = 30;
const STRIP_MAX: usize = 30;
const HELPERS_SHOWN: usize = 8;
/// The title shown instead of a folder name the viewer may not see.
const NEUTRAL_TITLE: &str = "Helper task";
const STEPS_SHOWN: usize = 16;
/// Helpers remembered per item (the oldest go first).
const HELPERS_KEPT: usize = 50;
/// `styr work list` from the owner's terminal, across sessions.
const LIST_MAX: usize = 200;

/// Ordered, counted and bounded (see `WorkOverview`).
pub(crate) fn overview_of(mut entries: Vec<WorkEntry>) -> WorkOverview {
    let mut counts = WorkCounts::default();
    for entry in &entries {
        match entry.group() {
            WorkGroup::NeedsYou => counts.needs_you += 1,
            WorkGroup::Active => counts.active += 1,
            WorkGroup::Recent => {}
        }
        let ready = match entry {
            WorkEntry::Feature { item, .. } => item.shown_stage() == WorkStage::Ready,
            WorkEntry::Night { state, group, .. } => {
                *group == WorkGroup::Recent && state == NightState::Reported.as_str()
            }
            WorkEntry::Job { .. } => false,
        };
        counts.ready += u32::from(ready);
    }
    entries.sort_by(|a, b| a.group().cmp(&b.group()).then(b.at_ms().cmp(&a.at_ms())));
    let more = entries.len().saturating_sub(OVERVIEW_MAX) as u32;
    entries.truncate(OVERVIEW_MAX);
    WorkOverview {
        counts,
        entries,
        more,
    }
}

fn one_line(text: &str, max: usize) -> Option<String> {
    let line = work::shorten(text, max);
    (!line.is_empty()).then_some(line)
}

/// Turn the helper's instructions into prose once, before saving the item.
/// Ignore file lists, constraints and acceptance checks, including continuations.
fn outline_from_brief(brief: &str) -> Vec<String> {
    static STEP: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?m)(?:(?:^|\s)\d+[.)]|^[-*•])[ \t]+").unwrap());
    static SENTENCE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"[^.!?\n]+(?:[.!?]+|$|\n)").unwrap());

    static LABEL: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
            r"^[#>*_` -]*((?i:goal|objective|context|files|do|dont|don't|done|rules)|[A-Z][A-Z0-9 _'-]*)[*_`]*:[*_`]*",
        )
        .unwrap()
    });

    let mut goal = "";
    let mut prose = String::new();
    let mut steps = String::new();
    let mut section = Some(&mut prose);
    let mut fenced = false;
    for line in brief.lines().map(str::trim) {
        if line.starts_with("```") {
            fenced = !fenced;
            continue;
        }
        if fenced || line.is_empty() {
            continue;
        }
        let mut text = line;
        if let Some(label) = LABEL.captures(line) {
            text = line[label[0].len()..].trim();
            section = match label[1].to_ascii_lowercase().as_str() {
                "goal" | "objective" => {
                    goal = text;
                    text = "";
                    Some(&mut prose)
                }
                "context" => Some(&mut prose),
                "do" => Some(&mut steps),
                _ => None,
            };
        }
        if let Some(dest) = &mut section {
            dest.push_str(text);
            dest.push('\n');
        }
    }
    let steps = steps.trim();
    // Discard any introduction before a list. A plain DO is itself one step.
    let bullets = outline_lines(STEP.split(steps).skip(usize::from(STEP.is_match(steps))));
    if !bullets.is_empty() {
        return bullets;
    }

    // Without a list, keep the goal and up to two sentences of context.
    let prose = clean_outline(&prose);
    let context = SENTENCE
        .find_iter(&prose)
        .map(|m| m.as_str().trim())
        .filter(|s| s.chars().any(char::is_alphanumeric))
        .take(2);
    outline_lines(std::iter::once(goal).chain(context))
}

fn clean_outline(text: &str) -> String {
    static LINK: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\[([^\]]+)\]\([^)]*\)").unwrap());
    // A command must start a line or a backticked span. In ordinary prose
    // names such as "git" and "styr" say what the feature is about.
    static COMMAND: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(concat!(
            r"(?m)(?:^[ \t]*|(?:[Rr]un[ \t]+)?`)(?:\$[ \t]+|",
            r"(?:cargo|git|styr|xcodebuild|xcrun|npm|pnpm|yarn|bash|zsh|sh|python3?|",
            r"curl|sudo|cd|rm|ls|echo|scripts/check|rustfmt|swift|pytest|make test)",
            r"(?:[ \t]+|$)|(?:\./|~/|/)[^\s`]+[ \t]+-)[^`\n]*`?",
        ))
        .unwrap()
    });
    static PATH: LazyLock<Regex> = LazyLock::new(|| {
        // A single slash between words also occurs in iOS/Mac and and/or.
        Regex::new(concat!(
            r"(?:^|[\s`(])(?:[.~]?[\\/]|\.\./|[\w.-]+/[\w.-]+/|(?:crates|src|ios|docs|scripts)/)\S+",
            r"|(?:[\w.-]+/)*[\w.-]+\.(?:rs|swift|toml|json|md|sh|yml|png)\b",
        )).unwrap()
    });
    let text = LINK.replace_all(text, "$1");
    let text = COMMAND.replace_all(&text, " ");
    let text = PATH.replace_all(&text, " ");
    text.replace(['`', '#', '>', '~'], "")
        .replace("__", "")
        .replace("**", "")
}

fn outline_lines<'a>(lines: impl Iterator<Item = &'a str>) -> Vec<String> {
    lines
        .filter_map(|text| {
            let cleaned = clean_outline(text);
            let line = cleaned
                .trim_matches(|c: char| c.is_whitespace() || "-,;:_".contains(c))
                .split_whitespace()
                .map(|word| {
                    if word == "*" {
                        word
                    } else {
                        word.trim_matches('*')
                    }
                })
                .collect::<Vec<_>>()
                .join(" ");
            let line = work::outline_prefix(&line);
            line.chars()
                .any(char::is_alphanumeric)
                .then(|| line.to_owned())
        })
        .take(work::OUTLINE_LINES)
        .collect()
}

fn new_id() -> String {
    ulid::Ulid::generate().to_string().to_lowercase()
}

/// Who is looking, and what they may see: worked out under the daemon lock that
/// also reads the items, so a share or workspace change can't slip between.
pub(crate) struct Viewer {
    /// The repos they see (`jobs_scope`): `None` for all.
    scope: Option<Vec<PathBuf>>,
    /// A phone sees shared sessions only.
    phone: bool,
}

impl Viewer {
    /// The owner at the Mac (`styr work`).
    const OWNER: Viewer = Viewer {
        scope: None,
        phone: false,
    };

    /// A phone that may still read, with its workspaces; `None` if it may not.
    pub(super) fn of_phone(g: &Inner, device: &str) -> Option<Viewer> {
        let (person, _) =
            Daemon::check_phone_targets_in(g, device, [(Need::Read, None)], "").ok()?;
        let scope = Daemon::jobs_scope_in(g, person.as_ref()).ok()?;
        Some(Viewer { scope, phone: true })
    }

    /// No workspace limits what they see.
    pub(super) fn sees_all(&self) -> bool {
        self.scope.is_none()
    }

    pub(super) fn sees_path(&self, path: &Path) -> bool {
        if self.scope.is_none() {
            return true;
        }
        let path = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
        super::jobs::in_scope(&self.scope, &path.to_string_lossy())
    }

    /// A session they may see: (for a phone) shared, and in their workspaces.
    pub(super) fn session(&self, g: &Inner, id: &SessionId) -> Option<SessionRecord> {
        let record = g.store.session(id).ok().flatten()?;
        if self.phone && !record.shared {
            return None;
        }
        if self.scope.is_some() && !record.cwd.as_deref().is_some_and(|c| self.sees_path(c)) {
            return None;
        }
        Some(record)
    }
}

/// Every helper has stopped: its session ended, or its turn ended after it said
/// something (a helper that hasn't started yet also waits, with nothing said).
fn helpers_finished(g: &Inner, helpers: &[SessionId]) -> bool {
    !helpers.is_empty()
        && helpers.iter().all(|h| {
            g.trackers.get(h).is_some_and(|t| match t.status() {
                SessionStatus::Done => true,
                SessionStatus::Waiting | SessionStatus::Error => t.activity().is_some(),
                SessionStatus::Working | SessionStatus::NeedsApproval => false,
            })
        })
}

/// Fill in what styrd reads live, from the helpers `viewer` may see (the newest
/// few; the others aren't sent or read): finished or asking helpers, and the
/// latest checks run of a helper's session or of its own worktree (not the lead's
/// folder, which every item shares). Moves a stage only forward, on evidence the
/// lead has not already passed (`work_card::lifted`), and never in the store.
fn derive(g: &Inner, workload: &Gate, viewer: &Viewer, item: &mut WorkItem) {
    let all_helpers = item.helpers.clone();
    // A brief is visible only to viewers of its helper. A manual outline is
    // the lead's, just like a note, even after the original helper is hidden.
    item.outline = g
        .store
        .work_outline(&item.id)
        .ok()
        .flatten()
        .filter(|outline| {
            outline
                .helper
                .as_ref()
                .is_none_or(|h| viewer.session(g, h).is_some())
        })
        .map(|outline| outline.bullets)
        .unwrap_or_default();
    // A title that is a helper's folder name goes only to those who see that helper.
    if let Ok(Some(source)) = g.store.work_title_source(&item.id)
        && viewer.session(g, &source).is_none()
    {
        item.title = NEUTRAL_TITLE.into();
    }
    let mut helpers: Vec<(SessionId, SessionRecord)> = item
        .helpers
        .iter()
        .filter_map(|h| Some((h.clone(), viewer.session(g, h)?)))
        .collect();
    // Over the cap the newest go on showing, but the first (the builder) stays.
    let extra = helpers.len().saturating_sub(HELPERS_SHOWN);
    if extra > 0 {
        helpers.drain(1..=extra);
    }
    item.helpers = helpers.iter().map(|(h, _)| h.clone()).collect();
    let lead_cwd = g
        .store
        .session(&item.session)
        .ok()
        .flatten()
        .and_then(|r| r.cwd);
    // The first helper this viewer may see (the brief is theirs to read).
    let first_visible = all_helpers
        .iter()
        .find_map(|h| viewer.session(g, h).map(|r| (h.clone(), r)));
    // A title styrd took from the brief (never one the lead set) becomes a short
    // feature name: the helper's branch, else its worktree folder (a GOAL title
    // only yields to a branch), else the first line without its "Context:" label.
    let (title_set, stage_set_ms, reached) = g
        .store
        .work_marks(&item.id)
        .unwrap_or((false, 0, None));
    if !title_set
        && item.title != NEUTRAL_TITLE
        && g.store.work_title_source(&item.id).ok().flatten().is_none()
    {
        let noted = g.store.work_title_auto(&item.id).ok().flatten();
        if noted.is_some() || work_card::looks_like_brief(&item.title) {
            let goal = noted.as_ref().is_some_and(|(_, goal)| *goal);
            let live = first_visible
                .as_ref()
                .and_then(|(_, record)| own_feature_name(record, lead_cwd.as_deref(), goal));
            // The name noted at filing belongs to the first helper: only for
            // those who see that helper.
            let filed_by_visible = first_visible
                .as_ref()
                .is_some_and(|(h, _)| all_helpers.first() == Some(h));
            let stored = noted
                .map(|(name, _)| name)
                .filter(|name| !name.is_empty() && filed_by_visible);
            item.title = live
                .or(stored)
                .unwrap_or_else(|| work_card::strip_label(&item.title));
        }
    }
    // No outline yet: a short one from the helper's first prompt (not for an
    // outline the lead cleared on purpose, and only for those who see the helper).
    if item.outline.is_empty() && g.store.work_outline(&item.id).ok().flatten().is_none() {
        let prompt = all_helpers
            .iter()
            .filter(|h| viewer.session(g, h).is_some())
            .take(HELPERS_SHOWN)
            .find_map(|h| g.store.first_user_prompt(h).ok().flatten());
        if let Some(prompt) = prompt {
            item.outline = outline_from_brief(&prompt);
        }
    }
    let asking = helpers
        .iter()
        .find(|(h, _)| {
            g.trackers
                .get(h)
                .is_some_and(|t| t.status() == SessionStatus::NeedsApproval)
        })
        .map(|(h, _)| h.clone());
    let mut checks: Option<ChecksBrief> = None;
    for (helper, record) in &helpers {
        let own = g.store.latest_checks_of_session(helper).ok().flatten();
        let tree = record
            .cwd
            .as_ref()
            .filter(|tree| Some(*tree) != lead_cwd.as_ref())
            .and_then(|tree| g.store.latest_checks_of_root(tree).ok().flatten())
            .map(|stored| stored.run.brief);
        for run in own.into_iter().chain(tree) {
            if checks
                .as_ref()
                .is_none_or(|best| run.started_ms > best.started_ms)
            {
                checks = Some(run);
            }
        }
    }
    // The newest of: a helper's status line, the note, a checks run.
    let mut latest: Option<WorkLatest> = item.note.clone().map(|text| WorkLatest {
        text,
        at_ms: item.updated_ms,
    });
    let mut consider = |text: String, at_ms: i64| {
        if latest.as_ref().is_none_or(|l| at_ms > l.at_ms) {
            latest = Some(WorkLatest { text, at_ms });
        }
    };
    for (helper, record) in &helpers {
        let Some(activity) = g.trackers.get(helper).and_then(|t| t.activity()) else {
            continue;
        };
        let agent = super::usage_queue::label(record.native.agent);
        consider(format!("{agent}: {activity}"), record.updated_ms);
    }
    if let Some(run) = &checks {
        let finished = run.started_ms + run.duration_ms.unwrap_or(0) as i64;
        consider(format!("Checks: {}", run.summary), finished);
    }
    // What was said last, by any helper.
    let status = helpers
        .iter()
        .filter_map(|(helper, _)| {
            let tracker = g.trackers.get(helper)?;
            Some((tracker.said_at(), tracker.said()?.to_owned()))
        })
        .max_by_key(|(at_ms, _)| *at_ms)
        .map(|(_, said)| said);
    let steps = g
        .store
        .work_steps(&item.id, STEPS_SHOWN)
        .unwrap_or_default();
    let now = now_ms();
    // Stage from evidence after the item started: commits on, and a merge of, the
    // helpers' branches (git's files, read earlier outside the lock), and a
    // passing checks run. Never over a stage the lead set, and what was reached
    // stays reached.
    let since = steps
        .first()
        .map(|s| s.at_ms)
        .or_else(|| helpers.first().map(|(_, r)| r.created_ms));
    let mut git_ms = 0;
    let mut evidence = work_card::Evidence::default();
    for (_, record) in &helpers {
        let Some(facts) = record
            .cwd
            .as_ref()
            .filter(|c| Some(*c) != lead_cwd.as_ref())
            .and_then(|cwd| work_card::cached(cwd))
        else {
            continue;
        };
        git_ms = git_ms
            .max(facts.commit_ms.unwrap_or(0))
            .max(facts.merged_ms.unwrap_or(0));
        if let Some(since) = since {
            evidence.committed |= facts.commit_ms.is_some_and(|at| at > since);
            evidence.merged |= facts.merged_ms.is_some_and(|at| at > since);
        }
    }
    if let Some(since) = since {
        evidence.checks_passed = checks
            .as_ref()
            .is_some_and(|c| c.state == ChecksState::Passed && c.started_ms >= since);
        if stage_set_ms == 0 && rank_open(item.stage) {
            let (shown, now_reached) = work_card::settled(item.stage, reached, evidence);
            if now_reached != reached
                && let Some(stage) = now_reached
            {
                let _ = g.store.set_work_reached(&item.id, stage);
            }
            item.stage = shown;
        }
    }
    // Quiet for over a day with no helper working (any of them, seen or not):
    // say so.
    let working = all_helpers.iter().any(|h| {
        g.trackers.get(h).is_some_and(|t| {
            matches!(
                t.status(),
                SessionStatus::Working | SessionStatus::NeedsApproval
            )
        })
    });
    let states: Vec<SessionStatus> = helpers
        .iter()
        .filter_map(|(h, _)| g.trackers.get(h).map(|t| t.status()))
        .collect();
    let idle = if working || item.stage.is_closed() {
        None
    } else {
        let touched = latest
            .as_ref()
            .map_or(item.updated_ms, |l| l.at_ms.max(item.updated_ms))
            .max(git_ms);
        let helper = if states.contains(&SessionStatus::Waiting) {
            Some("waiting")
        } else if states.contains(&SessionStatus::Error) {
            Some("stopped with an error")
        } else if !states.is_empty() {
            Some("done")
        } else {
            None
        };
        work_card::idle_text(now, touched, helper)
    };
    item.derived = WorkDerived {
        helpers_finished: helpers_finished(g, &item.helpers),
        asking,
        checks,
        steps,
        latest,
        status,
        conditions: vec![],
        time: None,
        idle,
    };
    item.derived.conditions = work_left::conditions(g, item);
    item.derived.time = work_left::estimate(g, workload, item, &all_helpers, now);
}

/// Stages evidence may still move forward.
fn rank_open(stage: WorkStage) -> bool {
    matches!(
        stage,
        WorkStage::Writing | WorkStage::Review | WorkStage::Fixing | WorkStage::Checks
    )
}

/// The feature a helper in a checkout of its own works on: its branch, else the
/// folder (not with `branch_only`). `None` in the lead's own folder, which every
/// item shares. The branch is what `work_card::refresh` last read: no file I/O.
fn own_feature_name(
    record: &SessionRecord,
    lead_cwd: Option<&Path>,
    branch_only: bool,
) -> Option<String> {
    let cwd = record.cwd.as_deref().filter(|c| Some(*c) != lead_cwd)?;
    work_card::cached(cwd)
        .and_then(|facts| facts.branch)
        .and_then(|branch| work_card::feature_name(&branch))
        .or_else(|| {
            if branch_only {
                return None;
            }
            work_card::feature_name(&cwd.file_name()?.to_string_lossy())
        })
}

/// `wanted` among `items`: an id, a number from `styr work list` (1 = oldest), a
/// title, or a unique start of an id or part of a title.
fn find<'a>(items: &'a [WorkItem], wanted: &str) -> Result<&'a WorkItem> {
    let wanted = wanted.trim();
    ensure!(!wanted.is_empty(), "name the item: its id, number or title");
    if let Some(item) = items.iter().find(|i| i.id == wanted) {
        return Ok(item);
    }
    if let Ok(n) = wanted.parse::<usize>()
        && n >= 1
        && let Some(item) = items.get(n - 1)
    {
        return Ok(item);
    }
    if let Some(item) = items.iter().find(|i| i.title.eq_ignore_ascii_case(wanted)) {
        return Ok(item);
    }
    let lower = wanted.to_lowercase();
    let hits: Vec<_> = items
        .iter()
        .filter(|i| {
            (wanted.len() >= 4 && i.id.starts_with(&lower))
                || i.title.to_lowercase().contains(&lower)
        })
        .collect();
    match hits.as_slice() {
        [one] => Ok(one),
        [] => bail!("no work item {wanted:?} in this session (see `styr work list`)"),
        _ => bail!(
            "{wanted:?} matches {} work items; use the id or number from `styr work list`",
            hits.len()
        ),
    }
}

impl Daemon {
    /// Read git's files for the helpers of `session`'s items (or of the recent
    /// items of all sessions) into `work_card`'s cache. File I/O, so call it
    /// before taking the lock to derive, never while holding it.
    fn warm_work_git(&self, session: Option<&SessionId>) {
        let cwds: Vec<PathBuf> = {
            let g = self.lock();
            let items = match session {
                Some(s) => g.store.work_items(s),
                None => g.store.recent_work_items(now_ms() - STALE_MS, OVERVIEW_ITEMS),
            }
            .unwrap_or_default();
            items
                .iter()
                .flat_map(|i| {
                    // The newest shown, and the first (the builder) kept over the cap.
                    let n = i.helpers.len();
                    let newest = i.helpers.iter().skip(n.saturating_sub(HELPERS_SHOWN - 1));
                    i.helpers.first().into_iter().chain(newest)
                })
                .filter_map(|h| g.store.session(h).ok().flatten().and_then(|r| r.cwd))
                .collect()
        };
        work_card::refresh(&cwds);
    }

    /// A session's work items, oldest first, with their live part filled in
    /// (`styr work list`).
    pub(crate) fn work_items(&self, session: &SessionId) -> Result<Vec<WorkItem>> {
        self.warm_work_git(Some(session));
        let g = self.lock();
        let mut items = g.store.work_items(session)?;
        for item in &mut items {
            derive(&g, &self.workload, &Viewer::OWNER, item);
        }
        drop(g);
        self.settle_conditions(items.iter_mut());
        Ok(items)
    }

    /// A session's strip as `device` may see it: `None` unless it may read and
    /// the session is shared and in its workspaces. Its newest items, without
    /// long-closed ones (the app hides closed ones itself).
    pub(crate) fn phone_work_items(
        &self,
        device: &str,
        session: &SessionId,
    ) -> Option<Vec<WorkItem>> {
        self.warm_work_git(Some(session));
        let now = now_ms();
        let g = self.lock();
        let viewer = Viewer::of_phone(&g, device)?;
        viewer.session(&g, session)?;
        let mut items = g
            .store
            .strip_work_items(session, now - PHONE_KEEPS_INSTALLED_MS, STRIP_MAX)
            .ok()?;
        items.retain(|i| {
            i.stage != WorkStage::Dropped || now - i.updated_ms < PHONE_KEEPS_DROPPED_MS
        });
        for item in &mut items {
            derive(&g, &self.workload, &viewer, item);
        }
        drop(g);
        self.settle_conditions(items.iter_mut());
        Some(items)
    }

    /// The Work list as `device` may see it, and the sessions whose changes
    /// redraw it; `None` unless it may read. Features of shared sessions in its
    /// workspaces, job runs and nights in them; each from a bounded query.
    pub(crate) fn work_overview(&self, device: &str) -> Option<(WorkOverview, HashSet<SessionId>)> {
        self.warm_work_git(None);
        let now = now_ms();
        let g = self.lock();
        let viewer = Viewer::of_phone(&g, device)?;
        let mut entries = vec![];
        let mut related = HashSet::new();
        for mut item in g
            .store
            .recent_work_items(now - STALE_MS, OVERVIEW_ITEMS)
            .ok()?
        {
            let Some(record) = viewer.session(&g, &item.session) else {
                continue;
            };
            derive(&g, &self.workload, &viewer, &mut item);
            let touched = item
                .derived
                .latest
                .as_ref()
                .map_or(item.updated_ms, |l| l.at_ms.max(item.updated_ms));
            let group = match item.shown_stage() {
                WorkStage::Dropped => continue,
                WorkStage::NeedsYou => WorkGroup::NeedsYou,
                WorkStage::Installed if now - item.updated_ms < RECENT_MS => WorkGroup::Recent,
                WorkStage::Installed => continue,
                _ if now - touched > STALE_MS => continue,
                WorkStage::Ready => WorkGroup::Recent,
                _ => WorkGroup::Active,
            };
            related.insert(item.session.clone());
            related.extend(item.helpers.iter().cloned());
            let repo = record
                .cwd
                .as_deref()
                .and_then(|c| c.file_name())
                .map(|n| n.to_string_lossy().into_owned());
            entries.push(WorkEntry::Feature { group, item, repo });
        }
        for run in g
            .store
            .work_job_runs(now - RECENT_MS, OVERVIEW_JOBS)
            .unwrap_or_default()
        {
            use styr_core::jobs::JobOutcome;
            if !super::jobs::in_scope(&viewer.scope, &run.repo) {
                continue;
            }
            let at = run.finished_ms.unwrap_or(run.started_ms);
            let (group, waiting) = match run.outcome {
                JobOutcome::Running | JobOutcome::Queued => match &run.waiting {
                    Some(w) => (WorkGroup::NeedsYou, Some(w.clone())),
                    None => (WorkGroup::Active, None),
                },
                _ if run.waiting() => (WorkGroup::NeedsYou, Some("Waiting for your review".into())),
                _ if now - at < RECENT_MS => (WorkGroup::Recent, None),
                _ => continue,
            };
            entries.push(WorkEntry::Job {
                group,
                run: run.id,
                repo: run.repo,
                repo_name: run.repo_name,
                job: run.job,
                outcome: run.outcome.as_str().into(),
                waiting,
                summary: run.summary,
                at_ms: at,
            });
        }
        for n in g
            .store
            .work_nights(now - RECENT_MS, OVERVIEW_NIGHTS)
            .unwrap_or_default()
        {
            if !viewer.sees_path(Path::new(&n.folder)) {
                continue;
            }
            let group = if n.state.is_done() {
                WorkGroup::Recent
            } else {
                WorkGroup::Active
            };
            entries.push(WorkEntry::Night {
                group,
                id: n.id,
                title: n.title,
                state: n.state.as_str().into(),
                folder: n.folder,
                error: n.error,
                at_ms: n.at_ms,
            });
        }
        drop(g);
        self.settle_conditions(entries.iter_mut().filter_map(|e| match e {
            WorkEntry::Feature { item, .. } => Some(item),
            _ => None,
        }));
        Some((overview_of(entries), related))
    }

    /// Items marked ready in sessions `device` may see, with their session's folder.
    pub(crate) fn ready_work_items(&self, device: &str) -> Option<Vec<(WorkItem, PathBuf)>> {
        let g = self.lock();
        let viewer = Viewer::of_phone(&g, device)?;
        let mut out = vec![];
        for mut item in g.store.ready_work_items(LIST_MAX).ok()? {
            let Some(cwd) = viewer.session(&g, &item.session).and_then(|r| r.cwd) else {
                continue;
            };
            derive(&g, &self.workload, &viewer, &mut item);
            out.push((item, cwd));
        }
        Some(out)
    }

    /// The owner shipped this item: Installed, unless it moved on meanwhile.
    pub(crate) fn mark_work_installed(&self, id: &str, commit: &str) -> Result<()> {
        let session = {
            let g = self.lock();
            let Some(mut item) = g.store.work_item(id)? else {
                return Ok(());
            };
            if item.stage != WorkStage::Ready || item.commit.as_deref() != Some(commit) {
                return Ok(());
            }
            item.stage = WorkStage::Installed;
            item.updated_ms = now_ms();
            g.store.save_work_item(&item)?;
            item.session
        };
        self.work_changed(&session);
        Ok(())

    }

    /// Which of these sessions (each with the folder it is in now) this phone may
    /// see: the Work list's rule, for what is read out of them elsewhere.
    pub(crate) fn phone_visible_sessions<'a>(
        &self,
        device: &str,
        sessions: impl Iterator<Item = (&'a SessionId, Option<&'a Path>)>,
    ) -> HashSet<SessionId> {
        let g = self.lock();
        let Some(viewer) = Viewer::of_phone(&g, device) else {
            return HashSet::new();
        };
        sessions
            .filter(|(id, cwd)| {
                viewer.session(&g, id).is_some() && cwd.is_none_or(|c| viewer.sees_path(c))
            })
            .map(|(id, _)| id.clone())
            .collect()
    }

    fn work_changed(&self, session: &SessionId) {
        let _ = self.bus.send(BusMsg::WorkItemsChanged(session.clone()));
    }

    /// `parent` started `helper` with `brief`: file it under one of the parent's
    /// work items (a new one, or the one it continues). Never fails the start.
    pub(crate) fn note_helper_work(
        &self,
        parent: &SessionId,
        helper: &SessionId,
        brief: Option<&str>,
        read_only: bool,
    ) {
        // The helper's branch, read before the lock that files the item.
        let cwd = self
            .lock()
            .store
            .session(helper)
            .ok()
            .flatten()
            .and_then(|r| r.cwd);
        work_card::refresh(&cwd.into_iter().collect::<Vec<_>>());
        match self.file_helper_work(parent, helper, brief, read_only) {
            Ok(Some(owner)) => self.work_changed(&owner),
            Ok(None) => {}
            Err(error) => tracing::warn!(%error, %helper, "couldn't record the helper's work item"),
        }
    }

    fn file_helper_work(
        &self,
        parent: &SessionId,
        helper: &SessionId,
        brief: Option<&str>,
        read_only: bool,
    ) -> Result<Option<SessionId>> {
        let parent = self.fresh_successor(parent);
        if &parent == helper {
            return Ok(None);
        }
        let now = now_ms();
        let g = self.lock();
        let cwd_of = |id: &SessionId| -> Option<PathBuf> {
            let cwd = g.store.session(id).ok().flatten().and_then(|r| r.cwd)?;
            Some(std::fs::canonicalize(&cwd).unwrap_or(cwd))
        };
        let mut items = g.store.work_items(&parent)?;
        if items.iter().any(|i| i.helpers.contains(helper)) {
            return Ok(None);
        }
        // Only a checkout of its own says which item a helper is on: helpers in the
        // lead's own folder share it with everything else.
        let parent_cwd = cwd_of(&parent);
        let own_tree = cwd_of(helper).filter(|cwd| Some(cwd) != parent_cwd.as_ref());
        let same_tree = |item: &WorkItem| {
            own_tree.as_ref().is_some_and(|tree| {
                item.helpers
                    .iter()
                    .any(|h| cwd_of(h).as_ref() == Some(tree))
            })
        };
        // A helper's folder (its worktree) is a display name only ("menufix"): it
        // titles an item but never says which item a helper belongs to.
        let folder_of = |id: &SessionId| -> Option<String> {
            let name = cwd_of(id)?.file_name()?.to_string_lossy().into_owned();
            (!name.is_empty()).then_some(name)
        };
        // The repository a checkout belongs to: the git dir its worktrees share
        // (else its parent folder).
        let family_of = |id: &SessionId| -> Option<PathBuf> {
            let cwd = cwd_of(id)?;
            let dot_git = cwd.join(".git");
            if dot_git.is_dir() {
                return Some(dot_git);
            }
            if let Ok(text) = std::fs::read_to_string(&dot_git)
                && let Some(dir) = text.trim().strip_prefix("gitdir:")
            {
                let dir = PathBuf::from(dir.trim());
                // <repo>/.git/worktrees/<name> -> <repo>/.git
                return Some(
                    dir.parent()
                        .and_then(Path::parent)
                        .map(Path::to_path_buf)
                        .unwrap_or(dir),
                );
            }
            cwd.parent().map(Path::to_path_buf)
        };
        // A reviewer in "rev-<name>" joins the one item that has a helper in <name>
        // of the same repository; if that isn't exactly one item, it joins none.
        let reviewed = folder_of(helper)
            .and_then(|f| f.strip_prefix("rev-").map(str::to_owned))
            .filter(|name| !name.is_empty());
        let review_target = || -> Option<usize> {
            let name = reviewed.as_deref()?;
            let family = family_of(helper)?;
            let mut hits = items.iter().enumerate().filter(|(_, i)| {
                !i.stage.is_closed()
                    && i.helpers.iter().any(|h| {
                        folder_of(h).is_some_and(|f| f.eq_ignore_ascii_case(name))
                            && family_of(h).as_ref() == Some(&family)
                    })
            });
            let first = hits.next()?.0;
            hits.next().is_none().then_some(first)
        };
        // An item titled by a folder name isn't matched by its title.
        let by_folder_title: std::collections::HashSet<String> = items
            .iter()
            .filter(|i| g.store.work_title_source(&i.id).ok().flatten().is_some())
            .map(|i| i.id.clone())
            .collect();
        let brief = brief.unwrap_or_default();
        let index = if read_only {
            // A reviewer: of an item's worktree, of its commit or (rev-<name>) of
            // the one item it names. Anything else (a question, another review)
            // isn't work of its own.
            let names_commit = |item: &WorkItem| {
                item.commit
                    .as_deref()
                    .is_some_and(|c| c.len() >= 7 && brief.contains(c))
            };
            let Some(index) = items
                .iter()
                .rposition(|i| !i.stage.is_closed() && (same_tree(i) || names_commit(i)))
                .or_else(review_target)
            else {
                return Ok(None);
            };
            let item = &mut items[index];
            if matches!(item.stage, WorkStage::Writing | WorkStage::Fixing) {
                item.stage = WorkStage::Review;
            }
            index
        } else {
            let title = work::title_from_brief(brief);
            let words: Vec<_> = brief.split_whitespace().collect();
            let lower_brief = words.join(" ").to_lowercase();
            let continues = |item: &WorkItem| {
                // A title cut short is matched on what's left of it (also the
                // longer ones stored before titles became this short).
                let stem = item.title.trim_end_matches('…').to_lowercase();
                same_tree(item)
                    || (!by_folder_title.contains(&item.id)
                        && (title
                            .as_deref()
                            .is_some_and(|t| t.eq_ignore_ascii_case(&item.title))
                            || (stem.chars().count() >= NAMED_TITLE_MIN
                                && lower_brief.contains(&stem))))
            };
            let found = items
                .iter()
                .rposition(|i| !i.stage.is_closed() && continues(i))
                .or_else(review_target);
            match found {
                Some(index) => {
                    let item = &mut items[index];
                    if reviewed.is_some() {
                        // A reviewer never sends an item back to fixing.
                        if matches!(item.stage, WorkStage::Writing | WorkStage::Fixing) {
                            item.stage = WorkStage::Review;
                        }
                    } else if matches!(
                        item.stage,
                        WorkStage::Review
                            | WorkStage::Checks
                            | WorkStage::Ready
                            | WorkStage::NeedsYou
                    ) {
                        item.stage = WorkStage::Fixing;
                    }
                    index
                }
                None => {
                    // A "rev-<name>" reviewer that names nothing unique stays unattached.
                    if reviewed.is_some() {
                        return Ok(None);
                    }
                    let item = WorkItem {
                        id: new_id(),
                        session: parent.clone(),
                        title: title.unwrap_or_else(|| "Helper work".into()),
                        stage: WorkStage::Writing,
                        note: None,
                        outline: vec![],
                        helpers: vec![],
                        commit: None,
                        updated_ms: now,
                        derived: Default::default(),
                    };
                    // Styrd's title, not the lead's: shown as the feature name.
                    let goal = work_card::has_goal(brief);
                    let name = g
                        .store
                        .session(helper)
                        .ok()
                        .flatten()
                        .filter(|_| own_tree.is_some())
                        .and_then(|r| own_feature_name(&r, parent_cwd.as_deref(), goal))
                        .unwrap_or_default();
                    g.store.set_work_title_auto(&item.id, Some((&name, goal)))?;
                    items.push(item);
                    items.len() - 1
                }
            }
        };
        let item = &mut items[index];
        // This also covers a manually added item. An explicit clear is a saved
        // empty outline, so it wins even when it predates the first helper.
        let outline = if item.helpers.is_empty() && g.store.work_outline(&item.id)?.is_none() {
            let bullets = outline_from_brief(brief);
            (!bullets.is_empty()).then(|| WorkOutline {
                bullets,
                helper: Some(helper.clone()),
            })
        } else {
            None
        };
        item.helpers.push(helper.clone());
        let extra = item.helpers.len().saturating_sub(HELPERS_KEPT);
        item.helpers.drain(..extra);
        item.updated_ms = now;
        self.save_timed(&g, item, outline)?;
        Ok(Some(parent))
    }

    /// `wanted` by the stored title (and id, number) first; failing that, by the
    /// short title the card shows. Derived from cached facts only (no git reads),
    /// and only when the first lookup found nothing.
    fn find_stored_or_derived(
        &self,
        g: &Inner,
        session: &SessionId,
        wanted: &str,
    ) -> Result<WorkItem> {
        let stored = g.store.work_items(session)?;
        match find(&stored, wanted) {
            Ok(item) => Ok(item.clone()),
            Err(first) => {
                let mut shown = stored.clone();
                for item in &mut shown {
                    derive(g, &self.workload, &Viewer::OWNER, item);
                }
                let wanted = wanted.trim();
                let hit = shown
                    .iter()
                    .position(|i| i.title.eq_ignore_ascii_case(wanted))
                    .or_else(|| {
                        let lower = wanted.to_lowercase();
                        let mut hits = shown
                            .iter()
                            .enumerate()
                            .filter(|(_, i)| i.title.to_lowercase().contains(&lower));
                        match (hits.next(), hits.next()) {
                            (Some((n, _)), None) => Some(n),
                            _ => None,
                        }
                    });
                hit.map(|n| stored[n].clone()).ok_or(first)
            }
        }
    }

    /// `styr work`: agents act on their own session's items; the owner on any.
    pub(super) fn handle_work(
        &self,
        caller: LocalCaller<'_>,
        session: Option<SessionId>,
        action: WorkAction,
    ) -> Result<Response> {
        let own = caller
            .launch()?
            .and_then(|launch| self.session_of_launch(launch))
            .map(|s| s.id);
        let target = match (session, own) {
            (Some(session), own) => {
                ensure!(
                    caller.is_owner() || own.as_ref() == Some(&session),
                    "only the owner can change another session's work items; run this from that session"
                );
                Some(session)
            }
            (None, Some(own)) => Some(own),
            (None, None) => {
                ensure!(
                    caller.is_owner(),
                    "run this from a shared Styrman agent session, or use --session from your own terminal"
                );
                None
            }
        };
        let needs_session = || {
            target.clone().context(
                "name the session with --session <id> (see `styr status`), or run this from the agent's own session",
            )
        };
        // Each action reads, changes and saves under one lock, so a helper filed
        // meanwhile (or another edit) isn't lost.
        self.warm_work_git(target.as_ref());
        let mut items = match action {
            WorkAction::List => match &target {
                Some(session) => self.work_items(session)?,
                None => {
                    let g = self.lock();
                    let mut items = g.store.all_work_items(LIST_MAX)?;
                    for item in &mut items {
                        derive(&g, &self.workload, &Viewer::OWNER, item);
                    }
                    items
                }
            },
            WorkAction::Add { title, stage, note } => {
                let session = needs_session()?;
                let title = one_line(&title, TITLE_MAX).context("the title is empty")?;
                let mut item = WorkItem {
                    id: new_id(),
                    session: session.clone(),
                    title,
                    stage: stage.unwrap_or(WorkStage::Writing),
                    note: note.as_deref().and_then(|n| one_line(n, NOTE_MAX)),
                    outline: vec![],
                    helpers: vec![],
                    commit: None,
                    updated_ms: now_ms(),
                    derived: Default::default(),
                };
                {
                    let g = self.lock();
                    ensure!(
                        g.store.session(&session)?.is_some(),
                        "unknown session {session}"
                    );
                    g.store.save_work_item(&item)?;
                    g.store.mark_work_title_set(&item.id)?;
                    if stage.is_some() {
                        g.store.mark_work_stage_set(&item.id, now_ms())?;
                    }
                    derive(&g, &self.workload, &Viewer::OWNER, &mut item);
                }
                self.work_changed(&session);
                vec![item]
            }
            WorkAction::Set {
                item,
                stage,
                note,
                outline,
                title,
                commit,
            } => {
                ensure!(
                    stage.is_some()
                        || note.is_some()
                        || outline.is_some()
                        || title.is_some()
                        || commit.is_some(),
                    "say what to change: --stage, --note, --outline, --title or --commit"
                );
                let outline = outline
                    .as_deref()
                    .map(work::parse_outline)
                    .transpose()
                    .map_err(anyhow::Error::msg)?
                    .map(|(bullets, _)| WorkOutline {
                        bullets,
                        helper: None,
                    });
                let note = note.map(|n| one_line(&n, NOTE_MAX));
                let title = match title {
                    Some(t) => Some(one_line(&t, TITLE_MAX).context("the title is empty")?),
                    None => None,
                };
                let found = {
                    let g = self.lock();
                    let mut found = match &target {
                        Some(session) => self.find_stored_or_derived(&g, session, &item)?,
                        // The owner's own terminal: an item id from any session.
                        None => g.store.work_item(item.trim())?.context(
                            "name the session with --session <id>, or give the item's full id",
                        )?,
                    };
                    if let Some(stage) = stage {
                        found.stage = stage;
                        // Even the same stage again: the lead has spoken.
                        g.store.mark_work_stage_set(&found.id, now_ms())?;
                    }
                    if let Some(note) = note {
                        found.note = note;
                    }
                    if let Some(title) = title {
                        found.title = title;
                        g.store.set_work_title_source(&found.id, None)?;
                        g.store.set_work_title_auto(&found.id, None)?;
                        g.store.mark_work_title_set(&found.id)?;
                    }
                    if let Some(commit) = commit {
                        found.commit = one_line(&commit, 64);
                    }
                    found.updated_ms = now_ms();
                    self.save_timed(&g, &found, outline)?;
                    derive(&g, &self.workload, &Viewer::OWNER, &mut found);
                    found
                };
                self.work_changed(&found.session);
                vec![found]
            }
            WorkAction::Need { ref item, .. }
            | WorkAction::Report { ref item, .. }
            | WorkAction::Confirm { ref item, .. } => {
                ensure!(
                    !matches!(action, WorkAction::Confirm { .. }) || caller.is_owner(),
                    "only the owner can confirm a condition; report what you saw with `styr work report`"
                );
                let found = {
                    let g = self.lock();
                    let mut found = match &target {
                        Some(session) => self.find_stored_or_derived(&g, session, item)?,
                        None => g.store.work_item(item.trim())?.context(
                            "name the session with --session <id>, or give the item's full id",
                        )?,
                    };
                    Self::change_conditions(&g, &mut found, action.clone())?;
                    derive(&g, &self.workload, &Viewer::OWNER, &mut found);
                    found
                };
                self.work_changed(&found.session);
                vec![found]
            }
        };
        self.settle_conditions(items.iter_mut());
        Ok(Response::WorkItems { items })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::Store;
    use std::{path::Path, sync::Arc};
    use styr_core::checks::{ChecksRun, ChecksState};
    use styr_core::event::{EventKind, EventSource, ToolInfo, ToolKind, TurnEndReason};
    use styr_core::ids::{AgentKind, NativeSessionRef};
    use styr_core::ipc::{Request, SessionUpdate};

    const OWNER: u32 = 4_300_001;
    const WRAPPER: u32 = 4_300_002;
    const AGENT: u32 = 4_300_003;
    const OTHER_WRAPPER: u32 = 4_300_004;
    const OTHER_AGENT: u32 = 4_300_005;
    const HUMAN_SHELL: u32 = 4_300_006;
    const LOGIN: u32 = 4_300_007;

    fn daemon() -> Arc<Daemon> {
        let d = Daemon::open(Store::open_in_memory().unwrap(), vec![]).unwrap();
        d.set_test_processes(&[
            (OWNER, HUMAN_SHELL, "styr", false),
            (HUMAN_SHELL, LOGIN, "zsh", false),
            (LOGIN, 1, "login", false),
            (WRAPPER, 1, "styr", true),
            (AGENT, WRAPPER, "styr", false),
            (OTHER_WRAPPER, 1, "styr", true),
            (OTHER_AGENT, OTHER_WRAPPER, "styr", false),
        ]);
        d.callers.note_wrapper("lead", Some(WRAPPER));
        d.callers.note_wrapper("other", Some(OTHER_WRAPPER));
        d
    }

    /// A shared fake session in `cwd`, linked to wrapper launch `launch`.
    fn session(d: &Daemon, launch: &str, cwd: &str) -> SessionId {
        let native = NativeSessionRef::new(AgentKind::Claude, launch);
        d.ingest(
            &SessionUpdate {
                cwd: Some(cwd.into()),
                ..SessionUpdate::for_native(native.clone())
            },
            EventSource::Daemon,
            vec![],
        )
        .unwrap();
        let id = d.set_sharing(&native, true).unwrap();
        d.terminals.link_pending(&id, launch);
        id
    }

    fn work(action: WorkAction, session: Option<SessionId>, launch: Option<&str>) -> Request {
        Request::Work {
            action,
            session,
            launch_id: launch.map(str::to_owned),
        }
    }

    fn set_stage(item: &str, stage: WorkStage) -> WorkAction {
        WorkAction::Set {
            item: item.into(),
            stage: Some(stage),
            note: None,
            outline: None,
            title: None,
            commit: None,
        }
    }

    fn items(response: Response) -> Vec<WorkItem> {
        match response {
            Response::WorkItems { items } => items,
            other => panic!("expected work items, got {other:?}"),
        }
    }

    /// A helper started through the ordinary launcher (only the terminal is fake).
    fn start_helper(
        d: &Arc<Daemon>,
        parent: &SessionId,
        cwd: &Path,
        brief: &str,
        read_only: bool,
    ) -> SessionId {
        let mut launch = super::super::context_packs::pack_launch(AgentKind::Claude, cwd, brief);
        launch.parent = Some(parent.clone());
        launch.read_only = read_only;
        d.launch_usage_session_with(
            launch,
            None,
            |agent, launch, prompt, size, include_handoffs| {
                d.launch_at_with_id(
                    agent,
                    PathBuf::from(&launch.cwd),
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
        .unwrap()
    }

    #[test]
    fn outlines_prefer_the_do_steps_of_a_five_line_brief() {
        let brief = "GOAL: A compact work summary\n\
                         FILES: ios/Styrman/Views/WorkList.swift\n\
                         DO: 1) **Save** the `outline` 2) Show [progress](https://example.net) 3) Run `cargo test -p styrd`\n\
                         DONT: 1) Change settings\n\
                         DONE: 1) Tests pass";
        assert_eq!(
            outline_from_brief(brief),
            ["Save the outline", "Show progress"]
        );
        let brief = "GOAL: Fallback\n**DO:**\n- Update /tmp/test.rs carefully\n- Keep\n  the title\n- git status\n- Three\n- Four\n- Five\nDONE: checks";
        assert_eq!(
            outline_from_brief(brief),
            ["Update carefully", "Keep the title", "Three", "Four"]
        );
    }

    #[test]
    fn outlines_keep_command_words_and_slashes_in_prose() {
        let brief = "DO: 1) Make styr send retry on timeout 2) Show git branch in the row\n\
                     3) Support iOS/Mac and/or Linux 4) Check `git status` before saving";
        assert_eq!(
            outline_from_brief(brief),
            [
                "Make styr send retry on timeout",
                "Show git branch in the row",
                "Support iOS/Mac and/or Linux",
                "Check before saving"
            ]
        );
        assert_eq!(
            outline_from_brief("DO: Fix git status in the UI"),
            ["Fix git status in the UI"]
        );
        assert_eq!(
            outline_from_brief("DO: - Save\n* git status\n• Review"),
            ["Save", "Review"]
        );
    }

    #[test]
    fn outlines_accept_dotted_steps_and_stop_at_any_uppercase_label() {
        for label in ["DO NOT", "CHECK", "TESTS", "OUTPUT", "OTHER LIMITS"] {
            let brief = format!("DO: 1. Show status - needs you 2. Save\n{label}: skip\n- Hidden");
            assert_eq!(
                outline_from_brief(&brief),
                ["Show status - needs you", "Save"]
            );
        }
        assert_eq!(
            outline_from_brief("DO:\n  1. Save\n  2. Show * and • inline\n  - Three"),
            ["Save", "Show * and • inline", "Three"]
        );
    }

    #[test]
    fn outlines_keep_plain_prompts_and_limit_context_at_words() {
        assert_eq!(
            outline_from_brief("Fix the login bug"),
            ["Fix the login bug"]
        );
        assert_eq!(
            outline_from_brief("GOAL: Fix login\nFILES: /tmp/key\nDONE: tests"),
            ["Fix login"]
        );
        let context = format!(
            "Context: {}end. Keep the PIN. Ignore this.\nGOAL: Fix login",
            "åäö ".repeat(50)
        );
        let lines = outline_from_brief(&context);
        assert_eq!(
            lines,
            ["Fix login", "åäö ".repeat(20).trim_end(), "Keep the PIN."]
        );
        assert_eq!(
            outline_from_brief("Context: First. Second? Third."),
            ["First.", "Second?"]
        );
        assert!(outline_from_brief("Run `cargo test`\n```sh\ngit status\n```").is_empty());
    }

    #[tokio::test]
    async fn work_outline_is_set_once_and_explicit_edits_win() {
        let d = daemon();
        let lead = session(&d, "lead", "/tmp/work-lead");
        let file = |name, brief| {
            let helper = session(&d, name, "/tmp/work-feature");
            d.note_helper_work(&lead, &helper, Some(brief), false);
        };
        file("first", "GOAL: Original\nDO: 1) Save 2) Show");
        file("second", "GOAL: Follow up\nDO: 1) Rewrite");
        assert_eq!(d.work_items(&lead).unwrap()[0].outline, ["Save", "Show"]);

        let edit = |text: &str| {
            work(
                WorkAction::Set {
                    item: "1".into(),
                    stage: None,
                    note: None,
                    outline: Some(text.into()),
                    title: None,
                    commit: None,
                },
                None,
                Some("lead"),
            )
        };
        let reply = items(d.handle_from_peer(edit("a; b; ; c"), Some(AGENT)).await);
        assert_eq!(reply[0].outline, ["a", "b", "c"]);
        file("third", "DO: 1) Replace the edit");
        assert_eq!(d.work_items(&lead).unwrap()[0].outline, ["a", "b", "c"]);
        items(d.handle_from_peer(edit(""), Some(AGENT)).await);
        file("fourth", "DO: 1) Restore it");
        assert!(d.work_items(&lead).unwrap()[0].outline.is_empty());
    }

    #[tokio::test]
    async fn first_helper_fills_an_added_item_unless_the_agent_already_edited_it() {
        let d = daemon();
        let lead = session(&d, "lead", "/tmp/work-lead");
        for (n, edit) in [None, Some("styr doctor checks"), Some("")]
            .into_iter()
            .enumerate()
        {
            let title = format!("Manual work item {n}");
            let add = WorkAction::Add {
                title: title.clone(),
                stage: None,
                note: None,
            };
            let added = items(
                d.handle_from_peer(work(add, None, Some("lead")), Some(AGENT))
                    .await,
            );
            let id = &added[0].id;
            if let Some(text) = edit {
                let set = WorkAction::Set {
                    item: id.clone(),
                    stage: None,
                    note: None,
                    outline: Some(text.into()),
                    title: None,
                    commit: None,
                };
                items(
                    d.handle_from_peer(work(set, None, Some("lead")), Some(AGENT))
                        .await,
                );
            }
            let helper = session(&d, &format!("h{n}"), &format!("/tmp/work-tree-{n}"));
            d.note_helper_work(&lead, &helper, Some(&format!("{title}\nDO: Save")), false);
            let all = d.work_items(&lead).unwrap();
            let item = all.iter().find(|i| &i.id == id).unwrap();
            assert_eq!(item.helpers, [helper]);
            let expected = match edit {
                None => vec!["Save"],
                Some("") => vec![],
                Some(text) => vec![text],
            };
            assert_eq!(item.outline, expected);
        }
    }

    #[tokio::test]
    async fn starting_a_helper_creates_an_item_and_a_follow_up_joins_it() {
        let d = daemon();
        let repo = tempfile::tempdir().unwrap();
        let tree = tempfile::tempdir().unwrap();
        // The helpers' own worktree, which the GOAL title must win over.
        let menu = repo.path().join("menufix");
        std::fs::create_dir_all(&menu).unwrap();
        let lead = session(&d, "lead", &repo.path().to_string_lossy());
        let mut bus = d.subscribe();

        let first = start_helper(
            &d,
            &lead,
            &menu,
            "GOAL: A Work strip in the session's conversation view\n\nFILES: …",
            false,
        );
        let changed = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                if let Ok(BusMsg::WorkItemsChanged(s)) = bus.recv().await {
                    break s;
                }
            }
        })
        .await
        .expect("a work items change on the bus");
        assert_eq!(changed, lead, "phones of the lead hear about it");
        let list = d.work_items(&lead).unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(
            list[0].title, "A Work strip in the session's conversation view",
            "the goal names the item, not the folder"
        );
        assert_eq!(list[0].stage, WorkStage::Writing);
        assert_eq!(list[0].helpers, vec![first.clone()]);
        assert!(
            !list[0].derived.helpers_finished,
            "it hasn't said anything yet"
        );

        // The brief names the item: same item. Something else: a new one.
        let again = start_helper(
            &d,
            &lead,
            &menu,
            "Fix the review findings in: A Work strip in the session's conversation view",
            false,
        );
        let other = start_helper(&d, &lead, tree.path(), "Speed up the night chart", false);
        let list = d.work_items(&lead).unwrap();
        assert_eq!(list.len(), 2);
        assert_eq!(list[0].helpers, vec![first.clone(), again]);
        // Not a GOAL title, so shown as the feature: the helper's folder.
        let folder = tree.path().file_name().unwrap().to_string_lossy().into_owned();
        assert_eq!(
            Some(list[1].title.clone()),
            work_card::feature_name(&folder),
        );
        assert_eq!(list[1].helpers, vec![other.clone()]);

        // A reviewer of the second item's worktree moves it to review; a reviewer
        // of nothing known (the lead's own folder) files nothing.
        let reviewer = start_helper(&d, &lead, tree.path(), "Perform a read-only review", true);
        start_helper(&d, &lead, repo.path(), "Perform a read-only review", true);
        let list = d.work_items(&lead).unwrap();
        assert_eq!(list.len(), 2);
        assert_eq!(list[1].stage, WorkStage::Review);
        assert_eq!(list[1].helpers.last(), Some(&reviewer));
        assert_eq!(list[0].stage, WorkStage::Writing);

        // Helpers stopping are reported, not turned into a stage.
        for helper in &list[0].helpers {
            let native = d.lock().store.session(helper).unwrap().unwrap().native;
            d.ingest(
                &SessionUpdate::for_native(native),
                EventSource::Hook,
                vec![EventKind::TurnEnded {
                    turn: None,
                    reason: TurnEndReason::EndTurn,
                    last_message: Some("Done: committed abc1234".into()),
                }],
            )
            .unwrap();
        }
        let list = d.work_items(&lead).unwrap();
        assert!(list[0].derived.helpers_finished);
        assert_eq!(
            list[0].derived.status.as_deref(),
            Some("Done: committed abc1234")
        );
        assert_eq!(list[0].stage, WorkStage::Writing);
        assert!(list[0].derived.checks.is_none());

        // A helper with an open question: the item needs you, its stage untouched.
        let native = d.lock().store.session(&other).unwrap().unwrap().native;
        d.ingest(
            &SessionUpdate::for_native(native.clone()),
            EventSource::Hook,
            vec![EventKind::PermissionRequested {
                request: "Q1".into(),
                call: None,
                tool: ToolInfo {
                    name: "AskUserQuestion".into(),
                    kind: ToolKind::Other,
                    title: "Which colour?".into(),
                    input: serde_json::Value::Null,
                    locations: vec![],
                },
                reason: None,
                options: vec![],
                expires_at_ms: None,
                decided_by: None,
                command_comparison: None,
            }],
        )
        .unwrap();
        let list = d.work_items(&lead).unwrap();
        assert_eq!(list[1].derived.asking.as_ref(), Some(&other));
        assert_eq!(list[1].shown_stage(), WorkStage::NeedsYou);
        assert_eq!(list[1].stage, WorkStage::Review, "stored stage unchanged");
        assert_eq!(list[0].shown_stage(), WorkStage::Writing);

        // Checks attach by helper session, and by the helper's own worktree; the
        // lead's folder is shared by everything, so a run there attaches to nothing.
        let run =
            |id: &str, session: Option<&SessionId>, root: PathBuf, at: i64, state| ChecksRun {
                brief: ChecksBrief {
                    run: id.into(),
                    state,
                    summary: format!("{id} summary"),
                    passed: None,
                    failed: None,
                    started_ms: at,
                    duration_ms: None,
                    inferred: false,
                    failure: None,
                    rehearsed: false,
                    by_command: None,
                },
                session: session.cloned(),
                root,
                commands: vec![],
                output: String::new(),
                truncated: false,
                freshness: None,
                rehearsal: None,
            };
        let tree_root = d
            .lock()
            .store
            .session(&other)
            .unwrap()
            .unwrap()
            .cwd
            .unwrap();
        let lead_root = d.lock().store.session(&lead).unwrap().unwrap().cwd.unwrap();
        {
            let mut g = d.lock();
            g.store
                .save_checks_run(
                    &run(
                        "by-session",
                        Some(&first),
                        lead_root.clone(),
                        10,
                        ChecksState::Passed,
                    ),
                    None,
                    None,
                )
                .unwrap();
            g.store
                .save_checks_run(
                    &run("by-tree", None, tree_root, 20, ChecksState::Failed),
                    None,
                    None,
                )
                .unwrap();
            g.store
                .save_checks_run(
                    &run("in-lead-folder", None, lead_root, 30, ChecksState::Passed),
                    None,
                    None,
                )
                .unwrap();
        }
        let list = d.work_items(&lead).unwrap();
        assert_eq!(
            list[0].derived.checks.as_ref().map(|c| c.run.as_str()),
            Some("by-session")
        );
        assert_eq!(
            list[1].derived.checks.as_ref().map(|c| c.run.as_str()),
            Some("by-tree")
        );
        assert_eq!(
            list[1].derived.checks.as_ref().unwrap().state,
            ChecksState::Failed
        );
        assert_eq!(
            list[0].stage,
            WorkStage::Writing,
            "a passing run is not Ready"
        );

        // Progress: the stages it went through, and the newest status.
        let stages: Vec<_> = list[1].derived.steps.iter().map(|s| s.stage).collect();
        assert_eq!(stages, [WorkStage::Writing, WorkStage::Review]);
        assert!(list[1].derived.steps[0].at_ms <= list[1].derived.steps[1].at_ms);
        let latest = list[1].derived.latest.as_ref().unwrap();
        assert!(latest.text.contains("Which colour?"), "{latest:?}");
    }

    /// A "rev-<name>" review helper joins the item named <name> (not a new item),
    /// and a GOAL brief in a folder is titled by its goal.
    #[tokio::test]
    async fn a_review_helper_joins_the_item_it_reviews() {
        let d = daemon();
        let base = tempfile::tempdir().unwrap();
        let repo = tempfile::tempdir().unwrap();
        let menu = base.path().join("menufix");
        let review = base.path().join("rev-menufix");
        std::fs::create_dir_all(&menu).unwrap();
        std::fs::create_dir_all(&review).unwrap();
        let lead = session(&d, "lead", &repo.path().to_string_lossy());

        let fixer = start_helper(&d, &lead, &menu, "GOAL: Make the menu fit the screen\n\nFILES: …", false);
        let list = d.work_items(&lead).unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].title, "Make the menu fit the screen");

        let reviewer = start_helper(&d, &lead, &review, "Review the change for bugs", false);
        let list = d.work_items(&lead).unwrap();
        assert_eq!(list.len(), 1, "the review joins the item it reviews, no item of its own");
        assert_eq!(list[0].helpers, vec![fixer, reviewer]);
        assert_eq!(list[0].stage, WorkStage::Review);
    }

    /// Folder names are display only: the same folder name in two repositories is
    /// two items, and a reviewer joins only a unique target in its own repository.
    #[tokio::test]
    async fn folder_names_are_not_identity() {
        let d = daemon();
        let a = tempfile::tempdir().unwrap();
        let b = tempfile::tempdir().unwrap();
        let repo = tempfile::tempdir().unwrap();
        let (menu_a, menu_b) = (a.path().join("menu"), b.path().join("menu"));
        std::fs::create_dir_all(&menu_a).unwrap();
        std::fs::create_dir_all(&menu_b).unwrap();
        let lead = session(&d, "lead", &repo.path().to_string_lossy());

        start_helper(&d, &lead, &menu_a, "GOAL: Fix the menu\n", false);
        start_helper(&d, &lead, &menu_b, "GOAL: Fix the other menu\n", false);
        let list = d.work_items(&lead).unwrap();
        assert_eq!(list.len(), 2, "/a/menu and /b/menu are two items");

        // A reviewer next to /b/menu joins that one only.
        let rev_b = b.path().join("rev-menu");
        std::fs::create_dir_all(&rev_b).unwrap();
        let reviewer = start_helper(&d, &lead, &rev_b, "Review it", true);
        let list = d.work_items(&lead).unwrap();
        assert_eq!(list.len(), 2);
        assert!(list[1].helpers.contains(&reviewer) && !list[0].helpers.contains(&reviewer));
        assert_eq!(list[1].stage, WorkStage::Review);

        // A reviewer whose <name> matches nothing in its repository stays unattached,
        // and makes no item of its own (a writer-style launch too).
        let c = tempfile::tempdir().unwrap();
        let rev_c = c.path().join("rev-menu");
        std::fs::create_dir_all(&rev_c).unwrap();
        start_helper(&d, &lead, &rev_c, "Review it", true);
        let rev_c2 = c.path().join("rev-menu2");
        std::fs::create_dir_all(&rev_c2).unwrap();
        start_helper(&d, &lead, &rev_c2, "Check the menu", false);
        assert_eq!(d.work_items(&lead).unwrap().len(), 2);
    }

    #[tokio::test]
    async fn an_ambiguous_reviewer_stays_unattached() {
        let d = daemon();
        let base = tempfile::tempdir().unwrap();
        let repo = tempfile::tempdir().unwrap();
        let lead = session(&d, "lead", &repo.path().to_string_lossy());
        // Two open items, each with a helper in a folder called "menu" of the same
        // repository (two checkouts nested one level apart share a parent here).
        let one = base.path().join("menu");
        std::fs::create_dir_all(&one).unwrap();
        start_helper(&d, &lead, &one, "GOAL: First\n", false);
        // Same folder name and parent, so the same checkout: one item, not ambiguous.
        // Make a second item in the same parent with another folder, then give it a
        // second helper named menu through the item's own tree.
        let two = base.path().join("menu2");
        std::fs::create_dir_all(&two).unwrap();
        start_helper(&d, &lead, &two, "GOAL: Second\n", false);
        let rev = base.path().join("rev-menu2");
        std::fs::create_dir_all(&rev).unwrap();
        let r = start_helper(&d, &lead, &rev, "Review", true);
        let list = d.work_items(&lead).unwrap();
        assert_eq!(list.len(), 2);
        assert!(list[1].helpers.contains(&r), "unique: joins menu2");
        // Now "menu" exists twice among open items: make item 2 also hold a "menu".
        let item2 = list[1].clone();
        {
            let g = d.lock();
            let mut it = item2.clone();
            it.helpers.push(list[0].helpers[0].clone());
            g.store.save_work_item(&it).unwrap();
        }
        let rev_menu = base.path().join("rev-menu");
        std::fs::create_dir_all(&rev_menu).unwrap();
        let amb = start_helper(&d, &lead, &rev_menu, "Review", true);
        let list = d.work_items(&lead).unwrap();
        assert_eq!(list.len(), 2);
        assert!(list.iter().all(|i| !i.helpers.contains(&amb)), "two targets: unattached");
    }

    #[tokio::test]
    async fn a_matched_reviewer_never_moves_review_to_fixing() {
        let d = daemon();
        let base = tempfile::tempdir().unwrap();
        let repo = tempfile::tempdir().unwrap();
        let menu = base.path().join("menufix");
        let review = base.path().join("rev-menufix");
        std::fs::create_dir_all(&menu).unwrap();
        std::fs::create_dir_all(&review).unwrap();
        let lead = session(&d, "lead", &repo.path().to_string_lossy());
        start_helper(&d, &lead, &menu, "GOAL: Fix\n", false);
        start_helper(&d, &lead, &review, "Review the change", true);
        assert_eq!(d.work_items(&lead).unwrap()[0].stage, WorkStage::Review);
        // A second reviewer without the read-only flag leaves it in Review.
        let again = base.path().join("rev-menufix");
        start_helper(&d, &lead, &again, "Review again", false);
        let list = d.work_items(&lead).unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].stage, WorkStage::Review);
    }

    #[tokio::test]
    async fn a_hidden_helpers_folder_is_not_the_title_for_phones() {
        let d = daemon();
        let base = tempfile::tempdir().unwrap();
        let repo = tempfile::tempdir().unwrap();
        let secret = base.path().join("secret-project");
        std::fs::create_dir_all(&secret).unwrap();
        let lead = session(&d, "lead", &repo.path().to_string_lossy());
        let helper = start_helper(&d, &lead, &secret, "GOAL: Do it\n", false);
        // An item an older styrd titled by the folder.
        {
            let g = d.lock();
            let mut item = g.store.work_items(&lead).unwrap().remove(0);
            item.title = "secret-project".into();
            g.store.save_work_item(&item).unwrap();
            g.store
                .set_work_title_source(&item.id, Some(&helper))
                .unwrap();
        }
        let list = d.work_items(&lead).unwrap();
        assert_eq!(list[0].title, "secret-project", "the owner sees the folder");
        // Shared, a phone sees the folder too; unshared, it gets the neutral title.
        let native = d.lock().store.session(&helper).unwrap().unwrap().native;
        d.set_sharing(&native, true).unwrap();
        {
            let g = d.lock();
            let mut item = g.store.work_items(&lead).unwrap().remove(0);
            derive(
                &g,
                &d.workload,
                &Viewer {
                    scope: None,
                    phone: true,
                },
                &mut item,
            );
            assert_eq!(item.title, "secret-project");
            assert_eq!(item.outline, ["Do it"]);
        }
        d.set_sharing(&native, false).unwrap();
        let g = d.lock();
        let mut item = g.store.work_items(&lead).unwrap().remove(0);
        derive(
            &g,
            &d.workload,
            &Viewer {
                scope: None,
                phone: true,
            },
            &mut item,
        );
        assert_eq!(item.title, NEUTRAL_TITLE);
        assert!(item.outline.is_empty());
    }

    #[tokio::test]
    async fn a_brief_repeated_after_the_upgrade_joins_its_long_titled_item() {
        let d = daemon();
        let base = tempfile::tempdir().unwrap();
        let repo = tempfile::tempdir().unwrap();
        let (one, two) = (base.path().join("one"), base.path().join("two"));
        std::fs::create_dir_all(&one).unwrap();
        std::fs::create_dir_all(&two).unwrap();
        let lead = session(&d, "lead", &repo.path().to_string_lossy());
        let brief = "The import sheet of the reference manager keeps  duplicating PDFs when \
                     a file is added twice, please look into it.";
        start_helper(&d, &lead, &one, brief, false);
        // As stored before: cut at about 60 characters.
        {
            let g = d.lock();
            let mut item = g.store.work_items(&lead).unwrap().remove(0);
            item.title = work::shorten(brief, 60);
            assert!(item.title.ends_with('…'));
            g.store.save_work_item(&item).unwrap();
        }
        start_helper(&d, &lead, &two, brief, false);
        let list = d.work_items(&lead).unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].helpers.len(), 2);
    }

    #[tokio::test]
    async fn the_status_is_what_was_said_last_not_who_moved_last() {
        let d = daemon();
        let base = tempfile::tempdir().unwrap();
        let repo = tempfile::tempdir().unwrap();
        let tree = base.path().join("menu");
        std::fs::create_dir_all(&tree).unwrap();
        let lead = session(&d, "lead", &repo.path().to_string_lossy());
        let a = start_helper(&d, &lead, &tree, "Fix the menu", false);
        let b = start_helper(&d, &lead, &tree, "Fix the menu", false);
        let say = |helper: &SessionId, kind: EventKind| {
            std::thread::sleep(std::time::Duration::from_millis(5));
            let native = d.lock().store.session(helper).unwrap().unwrap().native;
            d.ingest(
                &SessionUpdate::for_native(native),
                EventSource::Hook,
                vec![kind],
            )
            .unwrap();
        };
        let ended = |text: &str| EventKind::TurnEnded {
            turn: None,
            reason: TurnEndReason::EndTurn,
            last_message: Some(text.into()),
        };
        say(&a, ended("Writing tests."));
        say(&b, ended("Tests passed."));
        say(&a, EventKind::TurnStarted { turn: None });
        let list = d.work_items(&lead).unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].derived.status.as_deref(), Some("Tests passed"));
    }

    #[tokio::test]
    async fn the_agent_sets_its_own_items_and_no_one_elses() {
        let d = daemon();
        let lead = session(&d, "lead", "/tmp/work-lead");
        let other = session(&d, "other", "/tmp/work-other");

        let added = items(
            d.handle_from_peer(
                work(
                    WorkAction::Add {
                        title: "Mail caller check".into(),
                        stage: None,
                        note: None,
                    },
                    None,
                    Some("lead"),
                ),
                Some(AGENT),
            )
            .await,
        );
        assert_eq!(added[0].session, lead);
        let id = added[0].id.clone();

        // By number, with a note and a commit.
        let set = items(
            d.handle_from_peer(
                work(
                    WorkAction::Set {
                        item: "1".into(),
                        stage: Some(WorkStage::Ready),
                        note: Some("checks green,\n ready to install".into()),
                        outline: None,
                        title: Some("Mail: caller check".into()),
                        commit: Some("16fc9c29".into()),
                    },
                    None,
                    Some("lead"),
                ),
                Some(AGENT),
            )
            .await,
        );
        assert_eq!(set[0].id, id);
        assert_eq!(set[0].stage, WorkStage::Ready);
        assert_eq!(
            set[0].note.as_deref(),
            Some("checks green, ready to install")
        );
        assert_eq!(set[0].title, "Mail: caller check");
        assert_eq!(set[0].commit.as_deref(), Some("16fc9c29"));

        // Another agent: not with --session, not with the lead's launch id.
        let refused = |r: Response, why: &str| {
            assert!(
                matches!(&r, Response::Error { message } if message.contains(why)),
                "{r:?} should say {why}"
            )
        };
        refused(
            d.handle_from_peer(
                work(
                    set_stage(&id, WorkStage::Dropped),
                    Some(lead.clone()),
                    Some("other"),
                ),
                Some(OTHER_AGENT),
            )
            .await,
            "only the owner",
        );
        refused(
            d.handle_from_peer(
                work(set_stage(&id, WorkStage::Dropped), None, Some("lead")),
                Some(OTHER_AGENT),
            )
            .await,
            "does not belong",
        );
        // Its own session doesn't have the item.
        refused(
            d.handle_from_peer(
                work(set_stage(&id, WorkStage::Dropped), None, Some("other")),
                Some(OTHER_AGENT),
            )
            .await,
            "no work item",
        );
        assert!(
            items(
                d.handle_from_peer(
                    work(WorkAction::List, None, Some("other")),
                    Some(OTHER_AGENT)
                )
                .await
            )
            .is_empty()
        );
        assert_eq!(d.work_items(&lead).unwrap()[0].stage, WorkStage::Ready);

        // The owner may edit any session's items, by title too.
        let owner = items(
            d.handle_from_peer(
                work(
                    set_stage("mail: caller CHECK", WorkStage::Installed),
                    Some(lead.clone()),
                    None,
                ),
                Some(OWNER),
            )
            .await,
        );
        assert_eq!(owner[0].stage, WorkStage::Installed);
        assert_eq!(
            items(
                d.handle_from_peer(work(WorkAction::List, None, None), Some(OWNER))
                    .await
            )
            .len(),
            1
        );
        let _ = other;
    }

    #[test]
    fn the_work_list_groups_counts_and_bounds() {
        let mut store = Store::open_in_memory().unwrap();
        store.insert_device("fake-phone", "Phone", b"h", 1).unwrap();
        let d = Daemon::open(store, vec![]).unwrap();
        let lead = session(&d, "lead", "/tmp/harbor");
        let now = now_ms();
        let save = |id: &str, stage, age: i64| {
            d.lock()
                .store
                .save_work_item(&WorkItem {
                    id: id.into(),
                    session: lead.clone(),
                    title: id.into(),
                    stage,
                    note: None,
                    outline: vec![],
                    helpers: vec![],
                    commit: None,
                    updated_ms: now - age,
                    derived: Default::default(),
                })
                .unwrap();
        };
        save("writing", WorkStage::Writing, 5 * 60_000);
        save("fixing-newer", WorkStage::Fixing, 60_000);
        save("ready", WorkStage::Ready, 30 * 60_000);
        save("needs", WorkStage::NeedsYou, 2 * HOUR_MS);
        save("installed-today", WorkStage::Installed, HOUR_MS);
        save("installed-old", WorkStage::Installed, 30 * HOUR_MS);
        save("dropped", WorkStage::Dropped, 0);
        save("stale", WorkStage::Writing, 80 * HOUR_MS);
        // An item of a session this styrd no longer knows.
        d.lock()
            .store
            .save_work_item(&WorkItem {
                id: "orphan".into(),
                session: "GONE".into(),
                title: "orphan".into(),
                stage: WorkStage::Writing,
                note: None,
                outline: vec![],
                helpers: vec![],
                commit: None,
                updated_ms: now,
                derived: Default::default(),
            })
            .unwrap();
        let overview = d.work_overview("fake-phone").unwrap().0;
        let rows: Vec<_> = overview
            .entries
            .iter()
            .map(|e| match e {
                WorkEntry::Feature { item, group, repo } => {
                    assert_eq!(repo.as_deref(), Some("harbor"));
                    (item.id.as_str(), *group)
                }
                _ => unreachable!(),
            })
            .collect();
        assert_eq!(
            rows,
            [
                ("needs", WorkGroup::NeedsYou),
                ("fixing-newer", WorkGroup::Active),
                ("writing", WorkGroup::Active),
                ("ready", WorkGroup::Recent),
                ("installed-today", WorkGroup::Recent),
            ],
            "needs you, active, then ready and recent; newest first in each"
        );
        assert_eq!(
            overview.counts,
            WorkCounts {
                needs_you: 1,
                active: 2,
                ready: 1
            }
        );
        assert_eq!(overview.more, 0);

        // Bounded: the rest is counted, never sent.
        let many: Vec<_> = (0..OVERVIEW_MAX + 5)
            .map(|n| WorkEntry::Night {
                group: WorkGroup::Active,
                id: n.to_string(),
                title: "night".into(),
                state: "building".into(),
                folder: "/tmp".into(),
                error: None,
                at_ms: n as i64,
            })
            .collect();
        let bounded = overview_of(many);
        assert_eq!(bounded.entries.len(), OVERVIEW_MAX);
        assert_eq!(bounded.more, 5);
        assert_eq!(
            bounded.counts.active,
            (OVERVIEW_MAX + 5) as u32,
            "counts cover everything"
        );
    }

    #[test]
    fn phones_stop_getting_long_closed_items() {
        let mut store = Store::open_in_memory().unwrap();
        store.insert_device("fake-phone", "Phone", b"h", 1).unwrap();
        let d = Daemon::open(store, vec![]).unwrap();
        let s = session(&d, "lead", "/tmp/harbor");
        let now = now_ms();
        for (id, stage, age) in [
            ("open", WorkStage::Writing, 90 * 24 * HOUR_MS),
            ("dropped-now", WorkStage::Dropped, HOUR_MS),
            ("dropped-old", WorkStage::Dropped, 25 * HOUR_MS),
            ("installed-old", WorkStage::Installed, 49 * HOUR_MS),
        ] {
            d.lock()
                .store
                .save_work_item(&WorkItem {
                    id: id.into(),
                    session: s.clone(),
                    title: id.into(),
                    stage,
                    note: None,
                    outline: vec![],
                    helpers: vec![],
                    commit: None,
                    updated_ms: now - age,
                    derived: Default::default(),
                })
                .unwrap();
        }
        let ids: Vec<_> = d
            .phone_work_items("fake-phone", &s)
            .unwrap()
            .into_iter()
            .map(|i| i.id)
            .collect();
        assert_eq!(ids, ["open", "dropped-now"]);
    }

    fn item_of(session: &SessionId, id: &str, helpers: &[&SessionId]) -> WorkItem {
        WorkItem {
            id: id.into(),
            session: session.clone(),
            title: id.into(),
            stage: WorkStage::Writing,
            note: None,
            outline: vec![],
            helpers: helpers.iter().map(|h| (*h).clone()).collect(),
            commit: None,
            updated_ms: now_ms(),
            derived: Default::default(),
        }
    }

    fn ask(d: &Daemon, session: &SessionId) {
        let native = d.lock().store.session(session).unwrap().unwrap().native;
        d.ingest(
            &SessionUpdate::for_native(native),
            EventSource::Hook,
            vec![EventKind::PermissionRequested {
                request: "Q".into(),
                call: None,
                tool: ToolInfo {
                    name: "AskUserQuestion".into(),
                    kind: ToolKind::Other,
                    title: "Private question".into(),
                    input: serde_json::Value::Null,
                    locations: vec![],
                },
                reason: None,
                options: vec![],
                expires_at_ms: None,
                decided_by: None,
                command_comparison: None,
            }],
        )
        .unwrap();
    }

    fn feature_ids(overview: &WorkOverview) -> Vec<String> {
        overview
            .entries
            .iter()
            .filter_map(|e| match e {
                WorkEntry::Feature { item, .. } => Some(item.id.clone()),
                _ => None,
            })
            .collect()
    }

    /// Phones see shared sessions only, and of an item's helpers only shared ones:
    /// an unshared helper's question, status and checks don't reach them.
    #[test]
    fn phones_see_only_shared_sessions_and_helpers() {
        let mut store = Store::open_in_memory().unwrap();
        store.insert_device("fake-phone", "Phone", b"h", 1).unwrap();
        let d = Daemon::open(store, vec![]).unwrap();
        let lead = session(&d, "lead", "/tmp/harbor");
        let shown = session(&d, "h1", "/tmp/harbor-h1");
        let private = session(&d, "h2", "/tmp/harbor-h2");
        let private_lead = session(&d, "p", "/tmp/private");
        for launch in ["h2", "p"] {
            d.set_sharing(&NativeSessionRef::new(AgentKind::Claude, launch), false)
                .unwrap();
        }
        ask(&d, &private);
        {
            let g = d.lock();
            g.store
                .save_work_item(&item_of(&lead, "shared", &[&shown, &private]))
                .unwrap();
            g.store
                .save_work_item(&item_of(&private_lead, "unshared", &[]))
                .unwrap();
        }
        let strip = d.phone_work_items("fake-phone", &lead).unwrap();
        assert_eq!(
            strip[0].helpers,
            vec![shown.clone()],
            "the unshared helper isn't sent"
        );
        assert_eq!(strip[0].derived.asking, None, "nor is its question");
        assert_eq!(strip[0].shown_stage(), WorkStage::Writing);
        assert!(
            d.phone_work_items("fake-phone", &private_lead).is_none(),
            "an unshared session has no strip on phones"
        );
        let (overview, related) = d.work_overview("fake-phone").unwrap();
        assert_eq!(feature_ids(&overview), ["shared"]);
        assert!(!related.contains(&private));
        // The owner at the Mac still sees all of it.
        let own = d.work_items(&lead).unwrap();
        assert_eq!(own[0].derived.asking.as_ref(), Some(&private));
        // A device that is gone sees nothing.
        assert!(d.work_overview("unknown-phone").is_none());
        assert!(d.phone_work_items("unknown-phone", &lead).is_none());
    }

    /// In team mode a person sees features, helpers, jobs and nights of their own
    /// workspaces only (as in Jobs).
    #[test]
    fn team_phones_see_their_workspaces_only() {
        use crate::policy::{Mode, Role};
        use crate::store::night_store::NightRow;
        use styr_core::night::NightKind;
        let ours = tempfile::tempdir().unwrap();
        let theirs = tempfile::tempdir().unwrap();
        let ours_path = ours.path().canonicalize().unwrap();
        let theirs_path = theirs.path().canonicalize().unwrap();
        let mut store = Store::open_in_memory().unwrap();
        store.set_team_mode(Mode::Team).unwrap();
        store.add_person("ann", "Ann", Role::Approver, 0).unwrap();
        store.insert_device("ann-phone", "Ann", b"h", 0).unwrap();
        store
            .link_device_to_person("ann-phone", Some("ann"))
            .unwrap();
        store.add_workspace("ours", "Ours", &ours_path, 0).unwrap();
        store
            .set_workspace_person("ours", "ann", true, false)
            .unwrap();
        let d = Daemon::open(store, vec![]).unwrap();
        let lead = session(&d, "lead", ours_path.to_str().unwrap());
        let our_helper = session(&d, "h1", ours_path.join("tree").to_str().unwrap());
        let their_helper = session(&d, "h2", theirs_path.to_str().unwrap());
        let their_lead = session(&d, "t", theirs_path.to_str().unwrap());
        let now = now_ms();
        let night = |id: &str, folder: &Path| NightRow {
            id: id.into(),
            name: id.into(),
            folder: folder.to_string_lossy().into_owned(),
            kind: NightKind::Confirm,
            title: id.into(),
            state: NightState::Building,
            machine: "mac".into(),
            plan_yaml: String::new(),
            plan_sha256: String::new(),
            tasks_text: None,
            tasks_sha256: None,
            created_ms: now,
            locked_ms: Some(now),
            start_at_ms: None,
            stop_at_ms: None,
            started_ms: Some(now),
            finished_ms: None,
            variants: vec![],
            stages: vec![],
            holdout: vec![],
            flaky_tasks: 0,
            report_md: None,
            report_result_id: None,
            chart_result_id: None,
            error: None,
        };
        {
            let g = d.lock();
            g.store
                .save_work_item(&item_of(&lead, "ours", &[&our_helper, &their_helper]))
                .unwrap();
            g.store
                .save_work_item(&item_of(&their_lead, "theirs", &[]))
                .unwrap();
            g.store.save_night(&night("our-night", &ours_path)).unwrap();
            g.store
                .save_night(&night("their-night", &theirs_path))
                .unwrap();
        }
        let (overview, _) = d.work_overview("ann-phone").unwrap();
        assert_eq!(feature_ids(&overview), ["ours"]);
        let nights: Vec<_> = overview
            .entries
            .iter()
            .filter_map(|e| match e {
                WorkEntry::Night { id, .. } => Some(id.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(nights, ["our-night"]);
        assert_eq!(overview.counts.active, 2, "counts leave the rest out too");
        let strip = d.phone_work_items("ann-phone", &lead).unwrap();
        assert_eq!(
            strip[0].helpers,
            vec![our_helper],
            "a helper outside the workspace isn't sent"
        );
        assert!(d.phone_work_items("ann-phone", &their_lead).is_none());

        // Taken off the workspace: nothing.
        d.lock()
            .store
            .set_workspace_person("ours", "ann", true, true)
            .unwrap();
        let (overview, _) = d.work_overview("ann-phone").unwrap();
        assert!(overview.entries.is_empty(), "{overview:?}");
        assert!(d.phone_work_items("ann-phone", &lead).is_none());
    }

    /// An edit and helpers filed at the same time: no helper is lost and the edit
    /// stays (read, change and save happen under one lock).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn concurrent_edits_and_helpers_lose_nothing() {
        let d = daemon();
        let lead = session(&d, "lead", "/tmp/harbor");
        d.handle_from_peer(
            work(
                WorkAction::Add {
                    title: "Busy item".into(),
                    stage: None,
                    note: None,
                },
                Some(lead.clone()),
                None,
            ),
            Some(OWNER),
        )
        .await;
        let filer = {
            let (d, lead) = (d.clone(), lead.clone());
            std::thread::spawn(move || {
                for n in 0..40 {
                    d.note_helper_work(
                        &lead,
                        &format!("H{n}").as_str().into(),
                        Some("Busy item"),
                        false,
                    );
                }
            })
        };
        let editor = {
            let (d, lead) = (d.clone(), lead.clone());
            std::thread::spawn(move || {
                let rt = tokio::runtime::Builder::new_current_thread()
                    .build()
                    .unwrap();
                for n in 0..40 {
                    let set = WorkAction::Set {
                        item: "busy item".into(),
                        stage: None,
                        note: Some(format!("edit {n}")),
                        outline: None,
                        title: None,
                        commit: None,
                    };
                    let reply = rt.block_on(
                        d.handle_from_peer(work(set, Some(lead.clone()), None), Some(OWNER)),
                    );
                    items(reply);
                }
            })
        };
        filer.join().unwrap();
        editor.join().unwrap();
        let stored = d.lock().store.work_items(&lead).unwrap();
        assert_eq!(stored.len(), 1);
        assert_eq!(stored[0].helpers.len(), 40, "every helper kept");
        assert_eq!(stored[0].note.as_deref(), Some("edit 39"));
    }

    #[tokio::test]
    async fn conditions_need_their_named_evidence() {
        use styr_core::work::ConditionState;
        let d = daemon();
        let lead = session(&d, "lead", "/tmp/work-lead");
        let add = WorkAction::Add {
            title: "Menu".into(),
            stage: None,
            note: None,
        };
        items(
            d.handle_from_peer(work(add, None, Some("lead")), Some(AGENT))
                .await,
        );
        let need = WorkAction::Need {
            item: "1".into(),
            conditions: "checks(tests): Tests pass; device tap test".into(),
        };
        items(
            d.handle_from_peer(work(need, None, Some("lead")), Some(AGENT))
                .await,
        );
        let report = WorkAction::Report {
            item: "1".into(),
            condition: "device tap test".into(),
            text: "tapped it".into(),
        };
        let list = items(
            d.handle_from_peer(work(report, None, Some("lead")), Some(AGENT))
                .await,
        );
        assert_eq!(
            list[0].derived.conditions[1].state,
            ConditionState::Reported
        );

        // An agent can't confirm; the owner can, but not in place of a checks run.
        let confirm = |condition: &str| WorkAction::Confirm {
            item: "1".into(),
            condition: condition.into(),
            undo: false,
        };
        let refused = d
            .handle_from_peer(work(confirm("2"), None, Some("lead")), Some(AGENT))
            .await;
        assert!(matches!(refused, Response::Error { .. }), "{refused:?}");
        let owner = |action| work(action, Some(lead.clone()), None);
        let refused = d.handle_from_peer(owner(confirm("1")), Some(OWNER)).await;
        assert!(matches!(refused, Response::Error { .. }), "{refused:?}");
        let list = items(d.handle_from_peer(owner(confirm("2")), Some(OWNER)).await);
        assert_eq!(list[0].derived.conditions[0].state, ConditionState::Missing);
        assert_eq!(
            list[0].derived.conditions[1].state,
            ConditionState::Verified
        );

        // Worked on again: the confirmation is out of date.
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        for stage in [WorkStage::Review, WorkStage::Fixing] {
            items(
                d.handle_from_peer(work(set_stage("1", stage), None, Some("lead")), Some(AGENT))
                    .await,
            );
        }
        let list = d.work_items(&lead).unwrap();
        assert_eq!(list[0].derived.conditions[1].state, ConditionState::Stale);
    }

    /// In team mode an approver sees the item but can't confirm for the owner,
    /// and a phone showing an older commit can't confirm the newer one.
    #[tokio::test]
    async fn phone_confirm_is_the_owners_and_for_the_shown_commit() {
        use crate::policy::{Mode, Role};
        use styr_core::work::ConditionState;
        let folder = tempfile::tempdir().unwrap();
        let folder = folder.path().canonicalize().unwrap();
        let mut store = Store::open_in_memory().unwrap();
        store.set_team_mode(Mode::Team).unwrap();
        store.add_workspace("ours", "Ours", &folder, 0).unwrap();
        for (person, role) in [("ann", Role::Approver), ("olle", Role::Owner)] {
            let device = format!("{person}-phone");
            store.add_person(person, person, role, 0).unwrap();
            store
                .insert_device(&device, person, device.as_bytes(), 0)
                .unwrap();
            store
                .link_device_to_person(&device, Some(person))
                .unwrap();
            store
                .set_workspace_person("ours", person, true, false)
                .unwrap();
        }
        let d = Daemon::open(store, vec![]).unwrap();
        let lead = session(&d, "lead", folder.to_str().unwrap());
        let mut item = item_of(&lead, "menu", &[]);
        item.commit = Some("bbb".into());
        {
            let g = d.lock();
            g.store.save_work_item(&item).unwrap();
            let need = WorkAction::Need {
                item: "menu".into(),
                conditions: "device tap test".into(),
            };
            Daemon::change_conditions(&g, &mut item, need).unwrap();
        }
        let confirm = |device: &str, commit: &str| {
            d.phone_work_confirm(
                device,
                &lead,
                "menu",
                "device tap test".into(),
                false,
                Some(commit.into()),
            )
        };
        let state = || d.work_items(&lead).unwrap()[0].derived.conditions[0].state;
        assert!(d.phone_work_items("ann-phone", &lead).is_some());
        assert!(confirm("ann-phone", "bbb").is_err());
        assert!(confirm("olle-phone", "aaa").is_err());
        assert_eq!(state(), ConditionState::Missing);
        confirm("olle-phone", "bbb").unwrap();
        assert_eq!(state(), ConditionState::Verified);
    }

    /// A passing run proves only the condition that names one of its checks, and
    /// only at the item's commit.
    #[test]
    fn checks_condition_needs_its_named_check_at_the_items_commit() {
        use styr_core::checks::{CheckCommand, ChecksBrief};
        use styr_core::work::ConditionState;
        let tree = tempfile::tempdir().unwrap();
        let root = tree.path().canonicalize().unwrap();
        let git = |args: &[&str]| {
            let out = std::process::Command::new("git")
                .arg("-C")
                .arg(&root)
                .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
                .args(["-c", "commit.gpgsign=false"])
                .args(args)
                .output()
                .unwrap();
            assert!(out.status.success(), "git {args:?}");
            String::from_utf8(out.stdout).unwrap().trim().to_owned()
        };
        git(&["init", "-q"]);
        git(&["commit", "-q", "--allow-empty", "-m", "one"]);
        let first = git(&["rev-parse", "HEAD"]);

        let d = daemon();
        let lead = session(&d, "lead", "/tmp/work-lead");
        let helper = session(&d, "h1", root.to_str().unwrap());
        let mut item = item_of(&lead, "menu", &[&helper]);
        let baseline = crate::daemon::checks::fingerprint(&root)
            .and_then(|f| f.complete())
            .unwrap();
        {
            let mut g = d.lock();
            let run = ChecksRun {
                rehearsal: None,
                brief: ChecksBrief {
                    rehearsed: false,
                    by_command: None,
                    run: "r".into(),
                    state: ChecksState::Passed,
                    summary: "3 tests pass".into(),
                    passed: Some(3),
                    failed: None,
                    started_ms: 1,
                    duration_ms: None,
                    inferred: false,
                    failure: None,
                },
                session: Some(helper.clone()),
                root: root.clone(),
                commands: vec![CheckCommand {
                    name: "tests".into(),
                    run: "true".into(),
                }],
                output: String::new(),
                truncated: false,
                freshness: None,
            };
            g.store
                .save_checks_run(&run, None, Some(&baseline))
                .unwrap();
            g.store.save_work_item(&item).unwrap();
            let need = WorkAction::Need {
                item: "menu".into(),
                conditions: "checks(tests): Tests pass; checks(ui): iPhone UI tap test".into(),
            };
            Daemon::change_conditions(&g, &mut item, need).unwrap();
            let unnamed = WorkAction::Need {
                item: "menu".into(),
                conditions: "checks: Tests pass".into(),
            };
            assert!(Daemon::change_conditions(&g, &mut item, unnamed).is_err());
        }
        let states = |commit: Option<&str>| {
            let mut item = item.clone();
            item.commit = commit.map(str::to_owned);
            derive(&d.lock(), &d.workload, &Viewer::OWNER, &mut item);
            d.settle_conditions([&mut item].into_iter());
            item.derived
                .conditions
                .iter()
                .map(|c| c.state)
                .collect::<Vec<_>>()
        };
        use ConditionState::{Missing, Stale, Verified};
        assert_eq!(states(None), [Verified, Missing]);
        assert_eq!(states(Some(&first[..10])), [Verified, Missing]);
        assert_eq!(states(Some("0123abc")), [Stale, Missing]);
    }

    #[test]
    fn removed_conditions_keep_their_evidence() {
        use styr_core::work::ConditionState;
        let d = daemon();
        let lead = session(&d, "lead", "/tmp/work-lead");
        let mut item = item_of(&lead, "menu", &[]);
        let g = d.lock();
        g.store.save_work_item(&item).unwrap();
        let mut need = |conditions: &str| {
            let action = WorkAction::Need {
                item: "menu".into(),
                conditions: conditions.into(),
            };
            Daemon::change_conditions(&g, &mut item, action).unwrap();
            let mut item = item.clone();
            derive(&g, &d.workload, &Viewer::OWNER, &mut item);
            item.derived.conditions
        };
        need("tap test");
        let mut confirmed = item_of(&lead, "menu", &[]);
        let action = WorkAction::Confirm {
            item: "menu".into(),
            condition: "1".into(),
            undo: false,
        };
        Daemon::change_conditions(&g, &mut confirmed, action).unwrap();
        let mut need = |conditions: &str| {
            let action = WorkAction::Need {
                item: "menu".into(),
                conditions: conditions.into(),
            };
            Daemon::change_conditions(&g, &mut confirmed, action).unwrap();
            let mut item = confirmed.clone();
            derive(&g, &d.workload, &Viewer::OWNER, &mut item);
            item.derived.conditions
        };
        assert_eq!(need("renamed").len(), 1);
        assert_eq!(need(""), vec![]);
        let back = need("other; tap test");
        assert_eq!(back[0].state, ConditionState::Missing);
        assert_eq!(back[1].state, ConditionState::Verified);
    }

    #[test]
    fn waits_count_only_while_nobody_works_and_survive_a_restart() {
        use super::work_left::idle_waits;
        // One helper: its own wait. Two at once: only where both stood still.
        let one = idle_waits(&[(Some((0, 100)), vec![(10, 40)])]);
        assert_eq!(one, [(10, 40)]);
        let two = idle_waits(&[
            (Some((0, 100)), vec![(10, 40)]),
            (Some((0, 30)), vec![]),
        ]);
        assert_eq!(two, [(30, 40)]);

        let dir = tempfile::tempdir().unwrap();
        let waiter = SessionId::from("waiter");
        let gate = Arc::new(Gate::default());
        gate.configure(dir.path());
        drop(gate.enqueue(
            "c".into(),
            styr_core::workload::WorkloadKind::Checks,
            "Repo".into(),
            Some(waiter.clone()),
        ));
        let after = Arc::new(Gate::default());
        after.configure(dir.path());
        assert_eq!(after.waits_of(&waiter, now_ms()).len(), 1);
    }

    #[test]
    fn time_left_needs_history_and_leaves_out_waiting() {
        const MIN: i64 = 60_000;
        let d = daemon();
        let lead = session(&d, "lead", "/tmp/work-lead");
        let now = now_ms();
        let mut item = WorkItem {
            id: "w".into(),
            session: lead.clone(),
            title: "Menu".into(),
            stage: WorkStage::Writing,
            note: None,
            outline: vec![],
            helpers: vec![],
            commit: None,
            updated_ms: now - 100 * MIN,
            derived: Default::default(),
        };
        let g = d.lock();
        d.save_timed(&g, &item, None).unwrap();
        // Ten minutes writing, an hour needing you, five more writing: 15.
        for (stage, at) in [
            (WorkStage::NeedsYou, now - 90 * MIN),
            (WorkStage::Writing, now - 30 * MIN),
            (WorkStage::Review, now - 25 * MIN),
        ] {
            item.stage = stage;
            item.updated_ms = at;
            d.save_timed(&g, &item, None).unwrap();
        }
        let repo = "/tmp/work-lead";
        assert_eq!(
            g.store.stage_times(repo, "", WorkStage::Writing).unwrap(),
            [15 * MIN]
        );

        let estimate = |item: &WorkItem| {
            let mut item = item.clone();
            derive(&g, &d.workload, &Viewer::OWNER, &mut item);
            item.derived.time
        };
        for n in 0..4 {
            g.store
                .add_stage_time(repo, "", WorkStage::Review, 30 * MIN, n)
                .unwrap();
            assert!(estimate(&item).is_none(), "thin history says nothing");
        }
        g.store
            .add_stage_time(repo, "", WorkStage::Review, 30 * MIN, 4)
            .unwrap();
        let time = estimate(&item).unwrap();
        // 25 minutes in, of about 30.
        assert!((time.due_ms - (now + 5 * MIN)).abs() <= MIN, "{time:?}");
        assert!((time.slow_ms - (now + 20 * MIN)).abs() <= MIN, "{time:?}");
    }

    /// A checkout of a worktree made of git's files only: `name` under `base`, on
    /// `branch`, with a commit at `commit_s` and a merge into main at `merge_s`
    /// (seconds since the epoch).
    fn fake_worktree(
        base: &Path,
        name: &str,
        branch: &str,
        commit_s: Option<i64>,
        merge_s: Option<i64>,
    ) -> PathBuf {
        let repo = base.join("repo/.git");
        let git = repo.join("worktrees").join(name);
        std::fs::create_dir_all(&git).unwrap();
        std::fs::write(git.join("HEAD"), format!("ref: refs/heads/{branch}\n")).unwrap();
        std::fs::write(git.join("commondir"), "../..\n").unwrap();
        let line = |new: &str, at: i64, msg: &str| {
            format!("{} {new} A <a@b> {at} +0000\t{msg}\n", "0".repeat(40))
        };
        // A tip of its own per worktree, so one merge doesn't count for another.
        let hex: String = name.bytes().map(|b| format!("{b:02x}")).collect();
        let tip = format!("{hex:0>40}");
        let log = repo.join("logs/refs/heads").join(branch);
        std::fs::create_dir_all(log.parent().unwrap()).unwrap();
        let mut text = line(&"b".repeat(40), 1, "branch: Created from HEAD");
        if let Some(at) = commit_s {
            text += &line(&tip, at, "commit: work");
        }
        std::fs::write(log, text).unwrap();
        if let Some(at) = merge_s {
            std::fs::write(
                repo.join("logs/refs/heads/main"),
                line(&tip, at, &format!("merge {branch}: Fast-forward")),
            )
            .unwrap();
        }
        let tree = base.join(name);
        std::fs::create_dir_all(&tree).unwrap();
        std::fs::write(tree.join(".git"), format!("gitdir: {}\n", git.display())).unwrap();
        tree
    }

    #[tokio::test]
    async fn a_brief_title_shows_as_the_feature_name_and_the_leads_stays() {
        let d = daemon();
        let base = tempfile::tempdir().unwrap();
        let repo = tempfile::tempdir().unwrap();
        let tree = fake_worktree(base.path(), "edge", "styrman/p2-edge-turn-pace", None, None);
        let lead = session(&d, "lead", &repo.path().to_string_lossy());
        let helper = session(&d, "h1", &tree.to_string_lossy());
        d.note_helper_work(
            &lead,
            &helper,
            Some("Context: Lunta is a reference manager for scientific papers.\nDO: Fix the pace"),
            false,
        );
        let list = d.work_items(&lead).unwrap();
        assert_eq!(list[0].title, "Edge turn pace");

        // Without a checkout of its own: the first line, without its label.
        let other = session(&d, "h2", &repo.path().to_string_lossy());
        d.note_helper_work(
            &lead,
            &other,
            Some("Context: Lunta is a reference manager for scientific papers."),
            false,
        );
        let list = d.work_items(&lead).unwrap();
        assert_eq!(list.len(), 2);
        assert!(!list[1].title.starts_with("Context:"), "{}", list[1].title);

        // The lead's own title is never changed.
        let set = WorkAction::Set {
            item: list[0].id.clone(),
            stage: None,
            note: None,
            outline: None,
            title: Some("Task: Release plan".into()),
            commit: None,
        };
        items(
            d.handle_from_peer(work(set, None, Some("lead")), Some(AGENT))
                .await,
        );
        assert_eq!(d.work_items(&lead).unwrap()[0].title, "Task: Release plan");
    }

    /// `styr work set "Edge turn pace"` finds the item by the title the card
    /// shows, while the stored title still works.
    #[tokio::test]
    async fn work_set_finds_an_item_by_its_shown_title() {
        let d = daemon();
        let base = tempfile::tempdir().unwrap();
        let repo = tempfile::tempdir().unwrap();
        let tree = fake_worktree(base.path(), "edge", "styrman/p2-edge-turn-pace", None, None);
        let lead = session(&d, "lead", &repo.path().to_string_lossy());
        let helper = session(&d, "h1", &tree.to_string_lossy());
        d.note_helper_work(
            &lead,
            &helper,
            Some("Context: Lunta is a reference manager for scientific papers.\nDO: Fix the pace"),
            false,
        );
        let list = d.work_items(&lead).unwrap();
        assert_eq!(list[0].title, "Edge turn pace");
        for name in ["Edge turn pace", "edge turn pace"] {
            let reply = d
                .handle_from_peer(
                    work(set_stage(name, WorkStage::Review), None, Some("lead")),
                    Some(AGENT),
                )
                .await;
            let found = items(reply);
            assert_eq!(found[0].id, list[0].id, "{name}");
        }
        let reply = d
            .handle_from_peer(
                work(set_stage("No such thing", WorkStage::Review), None, Some("lead")),
                Some(AGENT),
            )
            .await;
        assert!(!matches!(reply, Response::WorkItems { .. }));
    }

    /// Over the cap the builder (first helper) stays, with the newest after it.
    #[tokio::test]
    async fn the_builder_is_never_dropped_from_the_shown_helpers() {
        let d = daemon();
        let repo = tempfile::tempdir().unwrap();
        let lead = session(&d, "lead", &repo.path().to_string_lossy());
        let builder = session(&d, "builder", "/tmp/work-builder");
        d.note_helper_work(&lead, &builder, Some("GOAL: Build it"), false);
        let mut all = vec![builder.clone()];
        for n in 0..10 {
            let r = session(&d, &format!("rev{n}"), &format!("/tmp/work-rev{n}"));
            d.note_helper_work(&lead, &r, Some("GOAL: Build it"), false);
            all.push(r);
        }
        let list = d.work_items(&lead).unwrap();
        assert_eq!(list.len(), 1);
        let shown = &list[0].helpers;
        assert_eq!(shown.len(), HELPERS_SHOWN);
        assert_eq!(shown[0], builder);
        assert_eq!(shown[1..], all[all.len() - (HELPERS_SHOWN - 1)..]);
    }

    #[tokio::test]
    async fn a_stage_follows_commits_and_merges_but_never_goes_back() {
        let d = daemon();
        let base = tempfile::tempdir().unwrap();
        let repo = tempfile::tempdir().unwrap();
        let later = now_ms() / 1000 + 600;
        let lead = session(&d, "lead", &repo.path().to_string_lossy());
        let file = |name: &str, commit: Option<i64>, merge: Option<i64>| {
            let tree = fake_worktree(base.path(), name, &format!("styrman/{name}-x"), commit, merge);
            let helper = session(&d, name, &tree.to_string_lossy());
            d.note_helper_work(&lead, &helper, Some(&format!("Build {name} please")), false);
        };
        // A commit before the item started proves nothing.
        file("old", Some(1), None);
        file("committed", Some(later), None);
        file("merged", Some(later), Some(later + 60));
        file("pinned", Some(later), None);
        let stages = || -> Vec<WorkStage> {
            d.work_items(&lead).unwrap().iter().map(|i| i.stage).collect()
        };
        assert_eq!(
            stages(),
            [WorkStage::Writing, WorkStage::Fixing, WorkStage::Ready, WorkStage::Fixing]
        );

        // A stage the lead set past the evidence stays; a closed one too.
        let ids: Vec<_> = d.work_items(&lead).unwrap().into_iter().map(|i| i.id).collect();
        // Also the stage the card already had: the lead said it.
        for (id, stage) in [
            (&ids[1], WorkStage::Review),
            (&ids[2], WorkStage::Dropped),
            (&ids[3], WorkStage::Writing),
        ] {
            items(
                d.handle_from_peer(work(set_stage(id, stage), None, Some("lead")), Some(AGENT))
                    .await,
            );
        }
        assert_eq!(
            stages(),
            [WorkStage::Writing, WorkStage::Review, WorkStage::Dropped, WorkStage::Writing]
        );
        // Derived only: the stored stage is untouched.
        let stored = d.lock().store.work_items(&lead).unwrap();
        assert_eq!(stored[0].stage, WorkStage::Writing);
    }

    #[tokio::test]
    async fn a_quiet_item_says_how_long_it_has_been_idle() {
        let d = daemon();
        let lead = session(&d, "lead", "/tmp/work-lead");
        let helper = session(&d, "h1", "/tmp/work-tree-idle");
        d.note_helper_work(&lead, &helper, Some("Fix the menu"), false);
        assert_eq!(d.work_items(&lead).unwrap()[0].derived.idle, None);
        {
            let g = d.lock();
            let mut item = g.store.work_items(&lead).unwrap().remove(0);
            item.updated_ms = now_ms() - 75 * HOUR_MS;
            g.store.save_work_item(&item).unwrap();
        }
        let idle = d.work_items(&lead).unwrap()[0].derived.idle.clone();
        assert!(
            idle.as_deref().is_some_and(|t| t.starts_with("Idle 3 days")),
            "{idle:?}"
        );
    }

    #[tokio::test]
    async fn an_empty_outline_is_filled_from_the_prompt_for_those_who_see_the_helper() {
        let d = daemon();
        let lead = session(&d, "lead", "/tmp/work-lead");
        let helper = session(&d, "h1", "/tmp/work-tree-outline");
        // Filed without a brief, so there is no outline yet.
        d.note_helper_work(&lead, &helper, None, false);
        assert!(d.work_items(&lead).unwrap()[0].outline.is_empty());
        let native = d.lock().store.session(&helper).unwrap().unwrap().native;
        d.ingest(
            &SessionUpdate::for_native(native.clone()),
            EventSource::Hook,
            vec![EventKind::UserMessage {
                text: "GOAL: Pace\nDO: 1. Read the timeline 2. Write the fix 3. Run the tests".into(),
                origin: styr_core::event::Origin::Terminal,
                prompt_id: None,
            }],
        )
        .unwrap();
        let outline = d.work_items(&lead).unwrap()[0].outline.clone();
        assert!(
            outline.len() >= 2 && outline.len() <= 4 && outline[0].starts_with("Read"),
            "{outline:?}"
        );

        // A phone that can't see the helper gets none of it.
        d.set_sharing(&native, false).unwrap();
        let g = d.lock();
        let mut item = g.store.work_items(&lead).unwrap().remove(0);
        derive(&g, &d.workload, &Viewer { scope: None, phone: true }, &mut item);
        assert!(item.outline.is_empty(), "{:?}", item.outline);
    }
}
