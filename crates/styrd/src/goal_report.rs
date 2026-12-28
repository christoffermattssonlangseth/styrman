//! The Lead's end-of-goal report (`styr goal report`): one event in the Lead's
//! timeline, shown by the app as a card and pushed to the phone. The Lead writes
//! the prose; checks and cost come from what styrd recorded, so a tidy card
//! can't claim more than happened.

use super::Daemon;
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use styr_core::checks::{ChecksBrief, ChecksState};
use styr_core::event::{EventKind, EventSource};
use styr_core::goal_report::{
    GoalReport, GoalReportDraft, MAX_BULLETS, MAX_CHOICE_CHARS, MAX_CHOICES, MAX_LINE_CHARS,
    ReportImage,
};
use styr_core::ids::{DeviceId, SessionId};
use styr_core::ipc::{SessionRole, SessionUpdate};

fn line(text: &str, what: &str, max: usize) -> Result<String> {
    let text = text.trim();
    ensure!(!text.is_empty(), "{what} is empty.");
    ensure!(!text.contains(['\n', '\r']), "{what} must be one line.");
    ensure!(
        text.chars().count() <= max,
        "{what} is longer than {max} characters."
    );
    Ok(text.to_owned())
}

/// The prose, trimmed and within the fixed shape.
fn shaped(draft: &GoalReportDraft) -> Result<GoalReport> {
    let outcome = line(&draft.outcome, "The outcome", MAX_LINE_CHARS)?;
    ensure!(
        draft.bullets.len() <= MAX_BULLETS,
        "A report takes at most {MAX_BULLETS} bullets."
    );
    let bullets = draft
        .bullets
        .iter()
        .map(|b| line(b, "A bullet", MAX_LINE_CHARS))
        .collect::<Result<Vec<_>>>()?;
    let decision = draft
        .decision
        .as_deref()
        .map(|d| line(d, "The decision", MAX_LINE_CHARS))
        .transpose()?;
    let choices = draft
        .choices
        .iter()
        .map(|c| line(c, "A choice", MAX_CHOICE_CHARS))
        .collect::<Result<Vec<_>>>()?;
    ensure!(
        decision.is_some() != choices.is_empty(),
        "A decision needs choices, and choices need a decision."
    );
    ensure!(
        decision.is_none() || (2..=MAX_CHOICES).contains(&choices.len()),
        "A decision takes 2 to {MAX_CHOICES} choices."
    );
    // A tapped choice is sent as the owner's own message: it must not be able to
    // start a command or authorize a new goal.
    ensure!(
        choices.iter().all(|c| {
            !c.starts_with(['/', '!']) && !c.to_lowercase().starts_with("take this goal")
        }),
        "A choice can't be a command or start a new goal."
    );
    Ok(GoalReport {
        outcome,
        bullets,
        decision,
        choices,
        ..Default::default()
    })
}

/// The newest report of a Lead, as long as its decision and facts can change.
#[derive(Serialize, Deserialize)]
struct Filed {
    report: GoalReport,
    /// Where the removals check runs, and from which commit.
    since: Option<(PathBuf, String)>,
    #[serde(default)]
    answer: Option<String>,
    #[serde(default)]
    closed: bool,
}

fn key(lead: &SessionId) -> String {
    format!("goal_report:{lead}")
}

/// The Lead's repository and the commit it was at when the goal was set, when it
/// has a `scripts/check` to list removals with.
fn goal_start(cwd: &Path, set_ms: i64) -> Option<(PathBuf, String)> {
    let root = super::checks::repo_root(cwd)?;
    if !root.join("scripts/check").is_file() {
        return None;
    }
    let before = format!("--before=@{}", set_ms / 1000);
    let out = std::process::Command::new("git")
        .arg("-C")
        .arg(&root)
        .args(["rev-list", "-1", &before, "HEAD"])
        .output()
        .ok()?;
    let base = String::from_utf8(out.stdout).ok()?.trim().to_owned();
    (out.status.success() && !base.is_empty()).then_some((root, base))
}

/// The count on the last line of `scripts/check removals`.
fn removals_count(since: &(PathBuf, String)) -> Option<u32> {
    let out = crate::daemon::reviews::removals(&since.0, &since.1, None).ok()?;
    let last = out.lines().last()?.strip_prefix("[removals] ")?;
    last.split(' ').next()?.parse().ok()
}

/// A failed run beats a running one, which beats a passed one; then the newest.
fn worst(runs: impl IntoIterator<Item = ChecksBrief>) -> Option<ChecksBrief> {
    runs.into_iter().max_by_key(|run| {
        let rank = match run.state {
            ChecksState::Passed => 0,
            ChecksState::Running => 1,
            _ => 2,
        };
        (rank, run.started_ms)
    })
}

impl Daemon {
    fn filed_report(&self, lead: &SessionId) -> Option<Filed> {
        let text = self.lock().store.meta(&key(lead)).ok().flatten()?;
        serde_json::from_str(&text).ok()
    }

    fn save_goal_report(&self, lead: &SessionId, filed: &Filed) -> Result<()> {
        let text = serde_json::to_string(filed)?;
        self.lock().store.set_meta(&key(lead), &text)
    }

    /// Show what `filed` says now on every device's card.
    fn show_report_update(&self, lead: &SessionId, filed: &Filed) -> Result<()> {
        let record = self.lock().store.session(lead)?;
        let native = record.context("unknown session")?.native;
        self.ingest(
            &SessionUpdate::for_native(native),
            EventSource::Daemon,
            vec![EventKind::GoalReportUpdate {
                report_id: filed.report.report_id.clone(),
                checks: filed.report.checks.clone(),
                removals: filed.report.removals,
                answer: filed.answer.clone(),
                closed: filed.closed,
            }],
        )?;
        Ok(())
    }

    /// The worst of the latest checks runs of the goal's sessions since `set_ms`.
    fn goal_checks(
        &self,
        lead: &SessionId,
        set_ms: i64,
        sessions: &[styr_core::ipc::SessionSummary],
    ) -> Result<Option<ChecksBrief>> {
        let parents = Self::goal_parents(sessions);
        let g = self.lock();
        let mut runs = Vec::new();
        for session in Self::goal_sessions(&g.store, lead, &parents, sessions)? {
            runs.extend(
                g.store
                    .latest_checks_of_session(session)?
                    .filter(|run| run.started_ms >= set_ms),
            );
        }
        Ok(worst(runs).map(|mut run| {
            run.failure = None;
            run
        }))
    }

    pub(super) fn file_goal_report(&self, lead: &SessionId, draft: GoalReportDraft) -> Result<()> {
        let mut report = shaped(&draft)?;
        report.report_id = format!("{:016x}", rand::random::<u64>());
        let sessions = self.summary_list(false, false, false)?.0;
        let parents = Self::goal_parents(&sessions);
        let prices = self.token_prices();
        // Held to the end: the goal can't change while its report is filed.
        let gate = self.brief_gates.for_lead(lead);
        let _goal = gate.lock().unwrap_or_else(|p| p.into_inner());
        let (native, cwd, set_ms) = {
            let mut g = self.lock();
            let record = g
                .store
                .session(lead)?
                .filter(|s| s.shared && s.role == Some(SessionRole::Lead))
                .context("run this inside a shared Lead session")?;
            let brief = g
                .store
                .briefs()?
                .into_iter()
                .find(|b| &b.session == lead)
                .context("this Lead has no goal to report on")?;
            report.goal_rev = brief.rev;
            report.limit_cents = g.store.goal_budget(lead)?.and_then(|b| b.limit_cents);
            let spend = Self::goal_usage(&mut g.store, &prices, lead, &parents, &sessions)?;
            report.spent_cents = spend.estimated_usd.map(|usd| (usd * 100.0).round() as i64);
            report.spend_partial = spend.has_unpriced_models;
            (record.native, record.cwd, brief.updated_ms)
        };
        report.checks = self.goal_checks(lead, set_ms, &sessions)?;
        let since = cwd.and_then(|cwd| goal_start(&cwd, set_ms));
        report.removals = since.as_ref().and_then(removals_count);
        // Both pictures are checked and copied before either is filed.
        let pictures = [(&draft.before, "Before"), (&draft.after, "After")];
        for path in pictures.iter().filter_map(|(path, _)| path.as_deref()) {
            let (mime, _) = crate::shown::shown_kind(path)?;
            ensure!(
                mime.starts_with("image/") && mime != "image/svg+xml",
                "{} isn't a picture (use PNG or JPEG)",
                path.display()
            );
        }
        let mut kept: Vec<Option<ReportImage>> = Vec::new();
        for (path, caption) in pictures {
            let copied = path
                .as_deref()
                .map(|path| self.keep_shown(lead, path, Some(caption.into()), None))
                .transpose();
            match copied {
                Ok(image) => kept.push(image.map(|(_, image)| image)),
                Err(e) => {
                    for image in kept.into_iter().flatten() {
                        self.remove_shown(lead, &image.file);
                    }
                    return Err(e);
                }
            }
        }
        for (path, caption) in pictures {
            if let Some(path) = path {
                self.record_shown(lead, path, caption);
            }
        }
        report.after = kept.pop().flatten();
        report.before = kept.pop().flatten();
        self.save_goal_report(
            lead,
            &Filed {
                report: report.clone(),
                since,
                answer: None,
                closed: false,
            },
        )?;
        self.ingest(
            &SessionUpdate::for_native(native),
            EventSource::Daemon,
            vec![EventKind::GoalReport {
                report: Box::new(report),
            }],
        )?;
        Ok(())
    }

    /// Send `choice` to the Lead as the answer to its report, once: only for the
    /// newest report, while the goal it reports on is unchanged.
    pub(crate) fn answer_goal_report(
        &self,
        lead: &SessionId,
        report_id: &str,
        choice: &str,
        device: DeviceId,
    ) -> Result<()> {
        // Goal saves take the same lock, so none can slip in before the send.
        let gate = self.brief_gates.for_lead(lead);
        let _goal = gate.lock().unwrap_or_else(|p| p.into_inner());
        let mut filed = self
            .filed_report(lead)
            .filter(|f| f.report.report_id == report_id)
            .context("This report was replaced by a newer one.")?;
        if let Some(answer) = &filed.answer {
            anyhow::bail!("This was already answered: {answer}");
        }
        let rev = self.lock().store.brief_revision(lead)?.map(|(_, rev)| rev);
        ensure!(
            !filed.closed && rev == Some(filed.report.goal_rev),
            "The goal changed since this report."
        );
        ensure!(
            filed.report.choices.iter().any(|c| c == choice),
            "That isn't one of the report's choices."
        );
        // Recorded first, so a crash can't let it be sent twice.
        filed.answer = Some(choice.to_owned());
        self.save_goal_report(lead, &filed)?;
        let id = Some(format!("goal-report:{report_id}"));
        if let Err(e) = self.send_prompt(lead, choice, device, id) {
            filed.answer = None;
            self.save_goal_report(lead, &filed)?;
            return Err(e);
        }
        self.show_report_update(lead, &filed)
    }

    /// The goal is now at `rev`: an older report's decision is off the table.
    /// The caller holds the Lead's goal lock.
    pub(super) fn close_goal_report(&self, lead: &SessionId, rev: u32) {
        let Some(mut filed) = self.filed_report(lead) else {
            return;
        };
        if filed.closed || filed.answer.is_some() || filed.report.goal_rev == rev {
            return;
        }
        filed.closed = true;
        if let Err(e) = self
            .save_goal_report(lead, &filed)
            .and_then(|()| self.show_report_update(lead, &filed))
        {
            tracing::warn!("couldn't close a goal report: {e:#}");
        }
    }

    /// A checks run of `session` changed: bring the reports of the goals it
    /// works on up to date.
    pub(super) fn goal_report_checks(&self, session: &SessionId) {
        if let Err(e) = self.refresh_goal_reports(session) {
            tracing::warn!("couldn't update a goal report: {e:#}");
        }
    }

    fn refresh_goal_reports(&self, session: &SessionId) -> Result<()> {
        let briefs = self.lock().store.briefs()?;
        for brief in briefs {
            let lead = &brief.session;
            if self.filed_report(lead).is_none() {
                continue;
            }
            let sessions = self.summary_list(false, false, false)?.0;
            let parents = Self::goal_parents(&sessions);
            if !Self::goal_sessions(&self.lock().store, lead, &parents, &sessions)?
                .contains(&session)
            {
                continue;
            }
            let gate = self.brief_gates.for_lead(lead);
            let _goal = gate.lock().unwrap_or_else(|p| p.into_inner());
            let Some(mut filed) = self.filed_report(lead) else {
                continue;
            };
            let rev = self.lock().store.brief_revision(lead)?.map(|(_, rev)| rev);
            if rev != Some(filed.report.goal_rev) {
                continue;
            }
            let checks = self.goal_checks(lead, brief.updated_ms, &sessions)?;
            let removals = filed.since.as_ref().and_then(removals_count);
            if checks == filed.report.checks && removals == filed.report.removals {
                continue;
            }
            filed.report.checks = checks;
            filed.report.removals = removals;
            self.save_goal_report(lead, &filed)?;
            self.show_report_update(lead, &filed)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn draft() -> GoalReportDraft {
        GoalReportDraft {
            outcome: " Sign-in works again ".into(),
            bullets: vec!["Fixed the token refresh".into()],
            decision: Some("Install it?".into()),
            choices: vec!["Install it".into(), "Not yet".into()],
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn the_report_carries_the_goals_spend_limit_and_pictures() {
        use crate::daemon::tokens::{Cursor, Sample};
        let dir = tempfile::tempdir().unwrap();
        let d = Daemon::open(
            crate::store::Store::open(&dir.path().join("styr.db")).unwrap(),
            vec![],
        )
        .unwrap();
        // Gives the daemon its data folder, where pictures are kept.
        let _ = d.reload_push(Some(dir.path()));
        let native =
            styr_core::ids::NativeSessionRef::new(styr_core::ids::AgentKind::Claude, "lead");
        let lead = d.set_sharing(&native, true).unwrap();
        let picture = dir.path().join("after.png");
        std::fs::write(&picture, b"png").unwrap();
        let mut with_picture = draft();
        with_picture.after = Some(picture);
        assert!(
            d.file_goal_report(&lead, with_picture.clone()).is_err(),
            "not a Lead"
        );
        d.lock().store.mark_lead(&lead, "Lead").unwrap();
        assert!(
            d.file_goal_report(&lead, with_picture.clone()).is_err(),
            "no goal"
        );
        d.brief_from_start(&lead, "Ship it", std::slice::from_ref(&lead))
            .unwrap();
        d.set_goal_budget(&lead, Some(1000), None).unwrap();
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
                    tokens: styr_core::usage::Tokens {
                        input: 1_000_000,
                        ..Default::default()
                    },
                }],
            )
            .unwrap();
        d.file_goal_report(&lead, with_picture).unwrap();

        let events = d.lock().store.events_since(&lead, 0, 100).unwrap();
        assert!(
            !events
                .iter()
                .any(|e| matches!(e.kind, EventKind::FileShared { .. })),
            "the picture is part of the card, not its own row"
        );
        let report = events
            .into_iter()
            .find_map(|e| match e.kind {
                EventKind::GoalReport { report } => Some(report),
                _ => None,
            })
            .unwrap();
        assert_eq!(report.goal_rev, 1);
        assert_eq!(report.spent_cents, Some(100));
        assert_eq!(report.limit_cents, Some(1000));
        assert_eq!(report.checks, None);
        let after = report.after.unwrap();
        assert_eq!(d.shown_file(&lead, &after.file).unwrap().0, b"png");
    }

    #[test]
    fn the_shape_is_fixed() {
        assert_eq!(shaped(&draft()).unwrap().outcome, "Sign-in works again");
        for change in [
            (|d| d.outcome = "a\nb".into()) as fn(&mut GoalReportDraft),
            |d| d.outcome = " ".into(),
            |d| d.bullets = vec!["x".into(); 4],
            |d| d.choices = vec!["only".into()],
            |d| d.choices = vec![],
            |d| d.decision = None,
            |d| d.choices[0] = "/model opus".into(),
            |d| d.choices[0] = "Take this goal: more".into(),
        ] {
            let mut bad = draft();
            change(&mut bad);
            assert!(shaped(&bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn a_failed_check_is_never_hidden_by_a_newer_pass() {
        let run = |state, started_ms| ChecksBrief {
            rehearsed: false,
            by_command: None,
            run: format!("{started_ms}"),
            state,
            summary: String::new(),
            passed: None,
            failed: None,
            started_ms,
            duration_ms: None,
            inferred: false,
            failure: None,
        };
        let picked = worst([run(ChecksState::Failed, 1), run(ChecksState::Passed, 2)]).unwrap();
        assert_eq!(picked.run, "1");
    }

    fn lead_with_goal(dir: &Path) -> (std::sync::Arc<Daemon>, SessionId) {
        let d = Daemon::open(
            crate::store::Store::open(&dir.join("styr.db")).unwrap(),
            vec![],
        )
        .unwrap();
        let _ = d.reload_push(Some(dir));
        let native =
            styr_core::ids::NativeSessionRef::new(styr_core::ids::AgentKind::Claude, "lead");
        let lead = d.set_sharing(&native, true).unwrap();
        d.lock().store.mark_lead(&lead, "Lead").unwrap();
        d.brief_from_start(&lead, "Ship it", std::slice::from_ref(&lead))
            .unwrap();
        (d, lead)
    }

    fn updates(d: &Daemon, lead: &SessionId) -> Vec<EventKind> {
        let events = d.lock().store.events_since(lead, 0, 100).unwrap();
        events
            .into_iter()
            .map(|e| e.kind)
            .filter(|k| matches!(k, EventKind::GoalReportUpdate { .. }))
            .collect()
    }

    #[tokio::test]
    async fn a_report_is_answered_once_and_only_for_its_goal() {
        let dir = tempfile::tempdir().unwrap();
        let (d, lead) = lead_with_goal(dir.path());
        let filed = |d: &Daemon| {
            d.file_goal_report(&lead, draft()).unwrap();
            d.filed_report(&lead).unwrap().report.report_id
        };
        let answer = |id: &str, choice: &str| {
            d.answer_goal_report(&lead, id, choice, "phone".into())
                .map_err(|e| e.to_string())
        };
        let first = filed(&d);
        let second = filed(&d);
        assert!(answer(&first, "Install it").unwrap_err().contains("newer"));
        assert!(answer(&second, "Delete it").is_err());
        answer(&second, "Install it").unwrap();
        // The other device's opposite choice comes too late.
        assert!(
            answer(&second, "Not yet")
                .unwrap_err()
                .contains("already answered: Install it")
        );
        assert!(matches!(
            updates(&d, &lead).last(),
            Some(EventKind::GoalReportUpdate { answer: Some(a), .. }) if a == "Install it"
        ));

        let third = filed(&d);
        d.set_brief(&lead, "Something else", &[], "phone".into(), None)
            .unwrap();
        assert!(matches!(
            updates(&d, &lead).last(),
            Some(EventKind::GoalReportUpdate { closed: true, .. })
        ));
        assert!(
            answer(&third, "Install it")
                .unwrap_err()
                .contains("goal changed")
        );
    }

    #[tokio::test]
    async fn checks_that_finish_after_the_report_update_it() {
        use styr_core::checks::ChecksRun;
        let dir = tempfile::tempdir().unwrap();
        let (d, lead) = lead_with_goal(dir.path());
        d.file_goal_report(&lead, draft()).unwrap();
        let mut run = ChecksRun {
            rehearsal: None,
            brief: ChecksBrief {
                rehearsed: false,
                by_command: None,
                run: "late".into(),
                state: ChecksState::Failed,
                summary: "1 failing".into(),
                passed: None,
                failed: Some(1),
                started_ms: crate::daemon::now_ms(),
                duration_ms: None,
                inferred: false,
                failure: None,
            },
            session: Some(lead.clone()),
            root: "/r".into(),
            commands: vec![],
            output: String::new(),
            truncated: false,
            freshness: None,
        };
        d.lock().store.save_checks_run(&run, None, None).unwrap();
        d.goal_report_checks(&lead);
        d.goal_report_checks(&lead);
        let seen = updates(&d, &lead);
        assert_eq!(seen.len(), 1, "only a change is told");
        assert!(matches!(
            &seen[0],
            EventKind::GoalReportUpdate { checks: Some(c), answer: None, .. }
                if c.state == ChecksState::Failed
        ));
        run.brief.state = ChecksState::Passed;
        d.lock().store.save_checks_run(&run, None, None).unwrap();
        d.goal_report_checks(&lead);
        assert_eq!(updates(&d, &lead).len(), 2);
    }

    #[test]
    fn removals_are_counted_from_the_commit_the_goal_started_at() {
        let dir = tempfile::tempdir().unwrap();
        let git = |args: &[&str], date: &str| {
            let ok = std::process::Command::new("git")
                .arg("-C")
                .arg(dir.path())
                .args(["-c", "user.name=t", "-c", "user.email=t@t"])
                .args(["-c", "commit.gpgsign=false"])
                .args(args)
                .env("GIT_COMMITTER_DATE", date)
                .output()
                .unwrap()
                .status
                .success();
            assert!(ok, "git {args:?}");
        };
        git(&["init", "-q"], "@1600000000 +0000");
        std::fs::create_dir(dir.path().join("scripts")).unwrap();
        std::fs::write(dir.path().join("scripts/check"), "#!/bin/sh\n").unwrap();
        std::fs::write(dir.path().join("README.md"), "# Title\n## A feature\n").unwrap();
        git(&["add", "."], "@1600000000 +0000");
        git(&["commit", "-qm", "one"], "@1600000000 +0000");
        std::fs::write(dir.path().join("README.md"), "# Title\n").unwrap();
        git(&["commit", "-qam", "two"], "@1700000000 +0000");
        let since = goal_start(dir.path(), 1_650_000_000_000).unwrap();
        assert_eq!(removals_count(&since), Some(1));
    }

    #[tokio::test]
    async fn a_bad_second_picture_leaves_no_copy_of_the_first() {
        let dir = tempfile::tempdir().unwrap();
        let (d, lead) = lead_with_goal(dir.path());
        let good = dir.path().join("before.png");
        std::fs::write(&good, b"png").unwrap();
        let empty = dir.path().join("after.png");
        std::fs::write(&empty, b"").unwrap();
        let mut report = draft();
        report.before = Some(good);
        report.after = Some(empty);
        assert!(d.file_goal_report(&lead, report).is_err());
        let kept: Vec<_> = walk(dir.path())
            .into_iter()
            .filter(|name| name.ends_with("-before.png"))
            .collect();
        assert!(kept.is_empty(), "{kept:?}");
    }

    #[test]
    fn only_an_owner_takes_a_reports_decision() {
        use crate::api::{Need, need};
        use crate::policy::{Mode, Role};
        let d = Daemon::open(crate::store::Store::open_in_memory().unwrap(), vec![]).unwrap();
        {
            let mut g = d.lock();
            g.store.set_team_mode(Mode::Team).unwrap();
            for (id, role) in [("o", Role::Owner), ("m", Role::Member)] {
                g.store.add_person(id, id, role, 1).unwrap();
                g.store.insert_device(id, id, b"test-secret", 1).unwrap();
                g.store.link_device_to_person(id, Some(id)).unwrap();
            }
        }
        let msg = styr_core::phone::ClientMsg::AnswerGoalReport {
            session: "s".into(),
            report_id: "r".into(),
            choice: "Install it".into(),
        };
        let (needed, session, _) = need(&msg);
        assert_eq!(needed, Need::Manage);
        assert!(d.check_phone_targets("m", [(needed, session)], "").is_err());
        assert!(d.check_phone_targets("o", [(needed, session)], "").is_ok());
    }

    fn walk(dir: &Path) -> Vec<String> {
        let mut names = Vec::new();
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                names.extend(walk(&path));
            } else {
                names.push(path.file_name().unwrap().to_string_lossy().into_owned());
            }
        }
        names
    }
}
