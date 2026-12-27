//! SQLite persistence for goal permits (goal_permit.rs): one per goal, the helpers
//! started under it, and what it answered. New tables only, created if missing.

use super::Store;
use anyhow::Result;
use rusqlite::{OptionalExtension, params};
use std::path::PathBuf;
use styr_core::ids::SessionId;
use styr_core::phone::{GoalPermit, GoalPermitAnswer, GoalPermitState};

pub(crate) const SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS goal_permits (
    session      TEXT PRIMARY KEY NOT NULL REFERENCES briefs(session) ON DELETE CASCADE,
    id           TEXT NOT NULL UNIQUE,
    -- The goal's revision it was asked for: a changed goal ends it.
    rev          INTEGER NOT NULL,
    checks       TEXT NOT NULL,
    state        TEXT NOT NULL,
    proposed_ms  INTEGER NOT NULL,
    decided_ms   INTEGER
);
-- Helpers Styrman started restricted under a permit, each bound to that launch.
CREATE TABLE IF NOT EXISTS goal_permit_helpers (
    session   TEXT PRIMARY KEY NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
    permit    TEXT NOT NULL REFERENCES goal_permits(id) ON DELETE CASCADE,
    launch    TEXT NOT NULL,
    worktree  TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS goal_permit_answers (
    permit   TEXT NOT NULL REFERENCES goal_permits(id) ON DELETE CASCADE,
    session  TEXT NOT NULL,
    at_ms    INTEGER NOT NULL,
    action   TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS goal_permit_answers_permit ON goal_permit_answers(permit, at_ms);
-- An end is written down in the same transaction as what caused it, so nothing the lead
-- does later (resuming, sharing again) makes the permit good again. A fresh lead takes
-- the permit over before the old one ends (`move_goal_permit`).
CREATE TRIGGER IF NOT EXISTS goal_permit_lead_ended AFTER INSERT ON events
WHEN NEW.kind = 'session_ended'
  OR (NEW.kind = 'session_started' AND json_extract(NEW.body, '$.start') = 'resume') BEGIN
    UPDATE goal_permits SET state = 'ended', decided_ms = NEW.at_ms
    WHERE session = NEW.session_id AND state IN ('proposed', 'granted');
END;
-- Not shared any more, or in another terminal: that lead's process is gone.
CREATE TRIGGER IF NOT EXISTS goal_permit_lead_moved AFTER UPDATE OF shared, launch_id ON sessions
WHEN (OLD.shared AND NOT NEW.shared)
  OR (OLD.launch_id IS NOT NULL AND NEW.launch_id IS NOT OLD.launch_id) BEGIN
    UPDATE goal_permits SET state = 'ended'
    WHERE session = NEW.id AND state IN ('proposed', 'granted');
END;
CREATE TRIGGER IF NOT EXISTS goal_permit_goal_changed AFTER UPDATE OF rev ON briefs
WHEN NEW.rev IS NOT OLD.rev BEGIN
    UPDATE goal_permits SET state = 'ended'
    WHERE session = NEW.session AND state IN ('proposed', 'granted');
END;
"#;

/// Answers sent with the goal's card; the audit log keeps them all.
const RECENT: usize = 5;

/// The permit a helper's request is judged by.
pub(crate) struct HelperPermit {
    pub id: String,
    pub lead: SessionId,
    pub checks: Vec<String>,
    pub worktree: PathBuf,
}

fn state_name(state: GoalPermitState) -> &'static str {
    match state {
        GoalPermitState::Proposed => "proposed",
        GoalPermitState::Granted => "granted",
        GoalPermitState::Declined => "declined",
        GoalPermitState::Revoked => "revoked",
        GoalPermitState::Ended | GoalPermitState::Unknown => "ended",
    }
}

fn state_of(name: &str) -> GoalPermitState {
    match name {
        "proposed" => GoalPermitState::Proposed,
        "granted" => GoalPermitState::Granted,
        "declined" => GoalPermitState::Declined,
        "revoked" => GoalPermitState::Revoked,
        _ => GoalPermitState::Ended,
    }
}

impl Store {
    /// The goal's permit as it stands. The triggers in `SCHEMA` write down when it ends;
    /// it's also over while its goal or lead don't match, whatever the row says.
    pub(crate) fn goal_permit(&self, lead: &SessionId) -> Result<Option<GoalPermit>> {
        let row = self
            .conn
            .query_row(
                "SELECT p.id, p.checks, p.state, p.proposed_ms, p.decided_ms, p.rev = b.rev, s.shared
                 FROM goal_permits p JOIN briefs b ON b.session = p.session
                 JOIN sessions s ON s.id = p.session WHERE p.session = ?1",
                [lead.as_str()],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, i64>(3)?,
                        r.get::<_, Option<i64>>(4)?,
                        r.get::<_, bool>(5)? && r.get::<_, bool>(6)?,
                    ))
                },
            )
            .optional()?;
        let Some((id, checks, state, proposed_ms, decided_ms, current)) = row else {
            return Ok(None);
        };
        let mut state = state_of(&state);
        if !current || (state.is_open() && self.last_session_ended(lead)? == Some(true)) {
            state = GoalPermitState::Ended;
        }
        let answered = self.conn.query_row(
            "SELECT COUNT(*) FROM goal_permit_answers WHERE permit = ?1",
            [&id],
            |r| r.get(0),
        )?;
        let mut stmt = self.conn.prepare_cached(
            "SELECT session, at_ms, action FROM goal_permit_answers WHERE permit = ?1
             ORDER BY at_ms DESC, rowid DESC LIMIT ?2",
        )?;
        let recent = stmt
            .query_map(params![id, RECENT as i64], |r| {
                Ok(GoalPermitAnswer {
                    session: SessionId::new(r.get::<_, String>(0)?),
                    at_ms: r.get(1)?,
                    action: r.get(2)?,
                })
            })?
            .collect::<rusqlite::Result<_>>()?;
        Ok(Some(GoalPermit {
            id,
            state,
            checks: serde_json::from_str(&checks)?,
            proposed_ms,
            decided_ms,
            answered,
            recent,
        }))
    }

    /// Ask for a new permit, replacing whatever the goal had.
    pub(crate) fn propose_goal_permit(
        &mut self,
        lead: &SessionId,
        id: &str,
        rev: u32,
        checks: &[String],
        now: i64,
    ) -> Result<()> {
        let tx = self.conn.transaction()?;
        tx.execute(
            "DELETE FROM goal_permits WHERE session = ?1",
            [lead.as_str()],
        )?;
        tx.execute(
            "INSERT INTO goal_permits (session, id, rev, checks, state, proposed_ms)
             VALUES (?1, ?2, ?3, ?4, 'proposed', ?5)",
            params![lead.as_str(), id, rev, serde_json::to_string(checks)?, now],
        )?;
        tx.commit()?;
        Ok(())
    }

    pub(crate) fn set_goal_permit_state(
        &self,
        id: &str,
        state: GoalPermitState,
        now: i64,
    ) -> Result<()> {
        self.conn.execute(
            // A permit that is over stays over.
            "UPDATE goal_permits SET state = ?2, decided_ms = ?3
             WHERE id = ?1 AND state IN ('proposed', 'granted')",
            params![id, state_name(state), now],
        )?;
        Ok(())
    }

    pub(crate) fn add_goal_permit_helper(
        &self,
        permit: &str,
        helper: &SessionId,
        launch: &str,
        worktree: &std::path::Path,
    ) -> Result<()> {
        self.conn.execute(
            "INSERT OR REPLACE INTO goal_permit_helpers (session, permit, launch, worktree)
             VALUES (?1, ?2, ?3, ?4)",
            params![
                helper.as_str(),
                permit,
                launch,
                worktree.to_string_lossy().as_ref()
            ],
        )?;
        Ok(())
    }

    /// The granted permit `helper` works under. Only the very process Styrman started
    /// restricted counts: a session that ended, or came back in another terminal,
    /// runs without those limits. Claude only: a Codex helper isn't listed, its sandbox is
    /// its limit (see `Daemon::permit_start`).
    pub(crate) fn helper_permit(&self, helper: &SessionId) -> Result<Option<HelperPermit>> {
        let row = self
            .conn
            .prepare_cached(
                "SELECT p.session, h.permit, h.worktree FROM goal_permit_helpers h
                 JOIN goal_permits p ON p.id = h.permit
                 JOIN sessions s ON s.id = h.session AND s.launch_id = h.launch
                 WHERE h.session = ?1 AND s.agent = 'claude' AND NOT EXISTS (
                     SELECT 1 FROM events WHERE session_id = h.session AND kind = 'session_ended'
                 )",
            )?
            .query_row([helper.as_str()], |r| {
                Ok((
                    SessionId::new(r.get::<_, String>(0)?),
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                ))
            })
            .optional()?;
        let Some((lead, id, worktree)) = row else {
            return Ok(None);
        };
        Ok(self
            .goal_permit(&lead)?
            .filter(|p| p.id == id && p.state == GoalPermitState::Granted)
            .map(|p| HelperPermit {
                id,
                lead,
                checks: p.checks,
                worktree: PathBuf::from(worktree),
            }))
    }

    pub(crate) fn add_goal_permit_answer(
        &self,
        permit: &str,
        helper: &SessionId,
        action: &str,
        now: i64,
    ) -> Result<()> {
        self.conn.execute(
            "INSERT INTO goal_permit_answers (permit, session, at_ms, action) VALUES (?1, ?2, ?3, ?4)",
            params![permit, helper.as_str(), now, action],
        )?;
        Ok(())
    }

    /// The goal moved to a fresh lead (in that transaction): its permit goes along.
    pub(super) fn move_goal_permit(
        tx: &rusqlite::Connection,
        old: &SessionId,
        new: &SessionId,
    ) -> Result<()> {
        let ids = params![new.as_str(), old.as_str()];
        tx.execute(
            "DELETE FROM goal_permits WHERE session = ?1
             AND EXISTS (SELECT 1 FROM goal_permits WHERE session = ?2)",
            ids,
        )?;
        tx.execute(
            "UPDATE goal_permits SET session = ?1 WHERE session = ?2",
            ids,
        )?;
        Ok(())
    }
}
