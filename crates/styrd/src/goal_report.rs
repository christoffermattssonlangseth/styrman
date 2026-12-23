//! The Lead's end-of-goal report (`styr goal report`): one event in the Lead's
//! timeline, shown by the app as a card and pushed to the phone. The Lead writes
//! the prose; checks and cost come from what styrd recorded, so a tidy card
//! can't claim more than happened.

use super::{Daemon, results::Hints};
use anyhow::{Context, Result, ensure};
use std::path::Path;
use styr_core::checks::{ChecksBrief, ChecksState};
use styr_core::event::{EventKind, EventSource};
use styr_core::goal_report::{
    GoalReport, GoalReportDraft, MAX_BULLETS, MAX_CHOICE_CHARS, MAX_CHOICES, MAX_LINE_CHARS,
    ReportImage,
};
use styr_core::ids::SessionId;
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
    pub(super) fn file_goal_report(&self, lead: &SessionId, draft: GoalReportDraft) -> Result<()> {
        let mut report = shaped(&draft)?;
        let sessions = self.summary_list(false, false, false)?.0;
        let parents = Self::goal_parents(&sessions);
        let prices = self.token_prices();
        let native = {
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
            let mut runs = Vec::new();
            for session in Self::goal_sessions(&g.store, lead, &parents, &sessions)? {
                runs.extend(
                    g.store
                        .latest_checks_of_session(session)?
                        .filter(|run| run.started_ms >= brief.updated_ms),
                );
            }
            report.checks = worst(runs).map(|mut run| {
                run.failure = None;
                run
            });
            record.native
        };
        // Both pictures are checked before either is copied or anything is filed.
        for path in [&draft.before, &draft.after].into_iter().flatten() {
            ensure!(
                crate::shown::mime_of(path)
                    .is_some_and(|m| m.starts_with("image/") && m != "image/svg+xml"),
                "{} isn't a picture (use PNG or JPEG)",
                path.display()
            );
            ensure!(path.is_file(), "can't read {}", path.display());
        }
        let keep = |path: Option<&Path>, caption: &str| -> Result<Option<ReportImage>> {
            path.map(|path| {
                self.keep_shown(lead, path, Some(caption.into()), &Hints::default())
                    .map(|(_, image)| image)
            })
            .transpose()
        };
        report.before = keep(draft.before.as_deref(), "Before")?;
        report.after = keep(draft.after.as_deref(), "After")?;
        self.ingest(
            &SessionUpdate::for_native(native),
            EventSource::Daemon,
            vec![EventKind::GoalReport {
                report: Box::new(report),
            }],
        )?;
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
}
