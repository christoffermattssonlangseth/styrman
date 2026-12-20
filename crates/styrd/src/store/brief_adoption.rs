use super::{Connection, Store, params};
use anyhow::Result;
use rusqlite::OptionalExtension;
use styr_core::event::{Event, EventKind, Origin, TurnEndReason};
use styr_core::ids::SessionId;

pub(super) fn init(conn: &Connection) -> Result<()> {
    let tx = conn.unchecked_transaction()?;
    tx.execute_batch(
        "CREATE TABLE IF NOT EXISTS brief_revisions (
             session TEXT NOT NULL, rev INTEGER NOT NULL, text TEXT NOT NULL,
             PRIMARY KEY (session, rev)
         );
         CREATE TABLE IF NOT EXISTS brief_adoption (
             session TEXT NOT NULL, member TEXT NOT NULL,
             picked_up INTEGER NOT NULL DEFAULT 0, answered INTEGER NOT NULL DEFAULT 0,
             awaiting_start INTEGER NOT NULL DEFAULT 0, turn_seq INTEGER,
             PRIMARY KEY (session, member)
         );
         CREATE INDEX IF NOT EXISTS brief_awaiting_answer ON brief_adoption(member)
             WHERE answered < picked_up;
         CREATE INDEX IF NOT EXISTS brief_awaiting_start ON brief_adoption(member)
             WHERE awaiting_start;
         INSERT OR IGNORE INTO brief_revisions SELECT session, rev, text FROM briefs;",
    )?;
    if !tx
        .prepare("SELECT 1 FROM pragma_table_info('brief_adoption') WHERE name = 'turn_seq'")?
        .exists([])?
    {
        tx.execute_batch("ALTER TABLE brief_adoption ADD COLUMN turn_seq INTEGER;")?;
    }
    // Rebuild previously inferred progress from the prompt echoes and turn boundaries.
    if tx.execute(
        "INSERT OR IGNORE INTO meta(key, value) VALUES ('brief_adoption_turns_backfilled', '1')",
        [],
    )? != 0
    {
        tx.execute("DELETE FROM brief_adoption WHERE picked_up > 0", [])?;
        backfill(&tx)?;
    }
    tx.commit()?;
    Ok(())
}

fn backfill(conn: &Connection) -> Result<()> {
    let mut stmt = conn.prepare(
        "SELECT e.session_id, e.seq, e.body FROM
             (SELECT DISTINCT member FROM brief_sent) AS members
         JOIN events e ON e.session_id = members.member AND e.kind = 'user_message'
         WHERE (CASE WHEN json_valid(e.body) THEN json_extract(e.body, '$.prompt_id') END)
               GLOB 'goal-brief:*'
         ORDER BY e.session_id, e.seq",
    )?;
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        let session = SessionId::new(row.get::<_, String>(0)?);
        let seq: i64 = row.get(1)?;
        let body: String = row.get(2)?;
        let Ok(EventKind::UserMessage {
            text,
            origin: Origin::Remote(_),
            prompt_id: Some(id),
        }) = serde_json::from_str(&body)
        else {
            continue;
        };
        let Some((lead, member, rev)) = crate::daemon::brief_delivery_id(&id) else {
            continue;
        };
        if member != session || !recover_pickup(conn, &lead, &member, rev, seq)? {
            continue;
        }
        if let Some(text) = crate::daemon::brief_message_text(rev, &text) {
            conn.execute(
                "INSERT OR IGNORE INTO brief_revisions(session, rev, text) VALUES (?1, ?2, ?3)",
                params![lead.as_str(), rev, text],
            )?;
        }
    }

    // Rev 1 launch prompts predate revision-tagged delivery. Match a recorded
    // goal echo, or the first remote prompt for a known daemon-started session.
    let mut stmt = conn.prepare(
        "SELECT s.session, s.member, r.text, CASE WHEN b.rev = 1 THEN b.updated_ms END
         FROM brief_sent s JOIN briefs b ON b.session = s.session
         LEFT JOIN brief_revisions r ON r.session = s.session AND r.rev = 1
         LEFT JOIN brief_adoption p ON p.session = s.session AND p.member = s.member
         WHERE s.rev = 1 AND COALESCE(p.picked_up, 0) = 0",
    )?;
    let launches = stmt
        .query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, Option<String>>(2)?,
                r.get::<_, Option<i64>>(3)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for (lead, member, goal, sent_ms) in launches {
        let lead = SessionId::new(lead);
        let member = SessionId::new(member);
        if let Some(seq) = initial_echo(conn, &member, goal.as_deref(), sent_ms, true)? {
            recover_pickup(conn, &lead, &member, 1, seq)?;
        }
    }
    Ok(())
}

fn matches_launch_goal(text: &str, goal: &str) -> bool {
    text.split_whitespace().eq(goal.split_whitespace())
        || text.contains(&format!("\n\nGoal:\n{goal}\n\nFindings:\n"))
}

fn initial_echo(
    conn: &Connection,
    member: &SessionId,
    goal: Option<&str>,
    sent_ms: Option<i64>,
    legacy: bool,
) -> Result<Option<i64>> {
    let mut stmt = conn.prepare_cached(
        "SELECT seq, at_ms, body FROM events WHERE session_id = ?1 AND kind = 'user_message'
         AND CASE WHEN json_valid(body) THEN json_extract(body, '$.origin.from') = 'remote' END
         ORDER BY seq",
    )?;
    let mut rows = stmt.query([member.as_str()])?;
    while let Some(row) = rows.next()? {
        let seq: i64 = row.get(0)?;
        let at_ms: i64 = row.get(1)?;
        let body: String = row.get(2)?;
        if let Ok(EventKind::UserMessage {
            text, prompt_id, ..
        }) = serde_json::from_str(&body)
        {
            if prompt_id
                .as_deref()
                .is_some_and(|id| crate::daemon::brief_delivery_id(id).is_some())
            {
                continue;
            }
            if goal.is_some_and(|goal| matches_launch_goal(&text, goal)) {
                return Ok(Some(seq));
            }
            if legacy
                && prompt_id.is_none()
                && (sent_ms.is_some_and(|sent| at_ms >= sent)
                    || conn
                        .prepare_cached(
                            "SELECT 1 FROM events WHERE session_id = ?1 AND seq < ?2
                     AND kind = 'session_started' AND source = 'daemon'",
                        )?
                        .exists(params![member.as_str(), seq])?)
            {
                return Ok(Some(seq));
            }
        }
    }
    Ok(None)
}

fn echo_turn(conn: &Connection, member: &SessionId, seq: i64) -> Result<Option<i64>> {
    Ok(conn
        .prepare_cached(
            "SELECT CASE WHEN kind = 'turn_started' THEN seq END FROM events
         WHERE session_id = ?1 AND seq < ?2
         AND kind IN ('session_started','session_ended','turn_started','turn_ended','user_message')
         AND kind != 'user_message' ORDER BY seq DESC LIMIT 1",
        )?
        .query_row(params![member.as_str(), seq], |r| {
            r.get::<_, Option<i64>>(0)
        })
        .optional()?
        .flatten())
}

fn recover_pickup(
    conn: &Connection,
    lead: &SessionId,
    member: &SessionId,
    rev: u32,
    seq: i64,
) -> Result<bool> {
    let turn = echo_turn(conn, member, seq)?;
    if !mark_pickup(conn, lead, member, rev, turn)? {
        return Ok(false);
    }
    if let Some(turn) = turn {
        let end: Option<String> = conn.prepare_cached(
            "SELECT e.body FROM events e JOIN events start ON start.session_id = e.session_id AND start.seq = ?3
             WHERE e.session_id = ?1 AND e.seq > ?2 AND e.kind IN
                   ('session_started','session_ended','turn_started','turn_ended','user_message')
               AND e.kind = 'turn_ended'
               AND CASE WHEN json_valid(e.body) AND json_valid(start.body)
                   THEN json_extract(e.body, '$.turn') IS json_extract(start.body, '$.turn') END
               AND e.seq < COALESCE((SELECT MIN(seq) FROM events WHERE session_id = ?1 AND seq > ?3
                   AND kind IN ('session_started','session_ended','turn_started','turn_ended','user_message')
                   AND kind IN ('turn_started','session_started','session_ended')), 9223372036854775807)
             ORDER BY e.seq LIMIT 1",
        )?.query_row(params![member.as_str(), seq, turn], |r| r.get(0)).optional()?;
        if let Some(body) = end {
            let replied = serde_json::from_str(&body).is_ok_and(|event| turn_replied(&event));
            conn.execute(
                "UPDATE brief_adoption SET answered = CASE WHEN ?3 THEN picked_up ELSE answered END, turn_seq = NULL
                 WHERE session = ?1 AND member = ?2",
                params![lead.as_str(), member.as_str(), replied],
            )?;
        }
    }
    Ok(true)
}

fn mark_pickup(
    conn: &Connection,
    lead: &SessionId,
    member: &SessionId,
    rev: u32,
    turn: Option<i64>,
) -> Result<bool> {
    let changed = conn.execute(
        "INSERT INTO brief_adoption(session, member, picked_up, turn_seq)
         SELECT session, ?2, ?3, ?4 FROM briefs WHERE session = ?1 AND rev >= ?3
         ON CONFLICT(session, member) DO UPDATE SET picked_up = excluded.picked_up,
             turn_seq = excluded.turn_seq, awaiting_start = 0
         WHERE brief_adoption.picked_up < excluded.picked_up",
        params![lead.as_str(), member.as_str(), rev, turn],
    )? != 0;
    if changed {
        Store::write_brief_sent(conn, lead, member, rev)?;
    }
    Ok(changed)
}

fn turn_replied(kind: &EventKind) -> bool {
    matches!(kind, EventKind::TurnEnded { reason, last_message: Some(text), .. }
        if *reason != TurnEndReason::Interrupted && !text.trim().is_empty())
}

pub(super) fn observe(conn: &Connection, event: &Event) -> Result<bool> {
    let member = &event.session;
    match &event.kind {
        EventKind::UserMessage {
            origin: Origin::Remote(_),
            prompt_id,
            text,
        } => {
            if let Some((lead, target, rev)) = prompt_id
                .as_deref()
                .and_then(crate::daemon::brief_delivery_id)
            {
                if target != *member {
                    return Ok(false);
                }
                let turn = echo_turn(conn, member, event.seq as i64)?;
                return mark_pickup(conn, &lead, member, rev, turn);
            }
            let mut stmt = conn.prepare_cached(
                "SELECT p.session, r.text FROM brief_adoption p JOIN brief_revisions r
                   ON r.session = p.session AND r.rev = 1
                 WHERE p.member = ?1 AND p.awaiting_start",
            )?;
            let launches = stmt.query_map([member.as_str()], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
            })?;
            let mut changed = false;
            for launch in launches {
                let (lead, goal) = launch?;
                if matches_launch_goal(text, &goal) {
                    let turn = echo_turn(conn, member, event.seq as i64)?;
                    changed |= mark_pickup(conn, &SessionId::new(lead), member, 1, turn)?;
                }
            }
            Ok(changed)
        }
        EventKind::TurnEnded { turn, .. } => {
            // A final transcript message can arrive late. Only the matching
            // turn's completion can confirm a reply to the prompt batch.
            let replied = turn_replied(&event.kind);
            let changed = conn.prepare_cached(
                "UPDATE brief_adoption SET answered = CASE WHEN ?3 THEN picked_up ELSE answered END, turn_seq = NULL
                 WHERE member = ?1 AND answered < picked_up AND turn_seq = (
                     SELECT CASE WHEN kind = 'turn_started'
                         AND json_extract(body, '$.turn') IS ?2 THEN seq END
                     FROM events WHERE session_id = ?1 AND seq < ?4
                       AND kind IN ('session_started','session_ended','turn_started','turn_ended','user_message')
                       AND kind IN ('turn_started','session_started','session_ended')
                     ORDER BY seq DESC LIMIT 1
                 )",
            )?.execute(params![member.as_str(), turn.as_ref().map(|id| id.as_str()), replied, event.seq as i64])? != 0;
            Ok(replied && changed)
        }
        _ => Ok(false),
    }
}

impl Store {
    pub(crate) fn was_sent_brief(&self, lead: &SessionId, member: &SessionId) -> Result<bool> {
        Ok(self
            .conn
            .prepare_cached("SELECT 1 FROM brief_sent WHERE session = ?1 AND member = ?2")?
            .exists(params![lead.as_str(), member.as_str()])?)
    }

    pub(crate) fn brief_prompt_in_flight(
        &self,
        member: &SessionId,
        original: &str,
        resend: &str,
    ) -> Result<bool> {
        for id in [original, resend] {
            if self.prompt_pending(member, id)? || self.prompt_delivered(member, id)? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    pub(crate) fn mark_initial_brief(
        &mut self,
        lead: &SessionId,
        member: &SessionId,
        goal: &str,
    ) -> Result<()> {
        let tx = self.conn.transaction()?;
        Self::write_brief_sent(&tx, lead, member, 1)?;
        if let Some(seq) = initial_echo(&tx, member, Some(goal), None, false)? {
            recover_pickup(&tx, lead, member, 1, seq)?;
        } else {
            tx.execute(
                "INSERT OR IGNORE INTO brief_adoption(session, member, awaiting_start) VALUES (?1, ?2, 1)",
                params![lead.as_str(), member.as_str()],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    pub(crate) fn brief_needs_resend(
        &self,
        lead: &SessionId,
        member: &SessionId,
        rev: u32,
    ) -> Result<bool> {
        Ok(self.conn.prepare_cached(
            "SELECT 1 FROM brief_adoption WHERE session = ?1 AND member = ?2 AND picked_up > 0 AND picked_up < ?3",
        )?.exists(params![lead.as_str(), member.as_str(), rev])?)
    }
}
