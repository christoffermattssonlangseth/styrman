use super::{Connection, Store, params};
use anyhow::Result;
use rusqlite::OptionalExtension;
use styr_core::event::{Event, EventKind, Origin, TextMode};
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
             awaiting_start INTEGER NOT NULL DEFAULT 0,
             PRIMARY KEY (session, member)
         );
         CREATE INDEX IF NOT EXISTS brief_awaiting_answer ON brief_adoption(member)
             WHERE answered < picked_up;
         CREATE INDEX IF NOT EXISTS brief_awaiting_start ON brief_adoption(member)
             WHERE awaiting_start;
         INSERT OR IGNORE INTO brief_revisions SELECT session, rev, text FROM briefs;",
    )?;
    // Older daemons only saved the latest text and sent markers. Recover historical
    // progress where the agent's recorded prompt identifies a specific revision.
    if tx.execute(
        "INSERT OR IGNORE INTO meta(key, value) VALUES ('brief_adoption_backfilled', '1')",
        [],
    )? != 0
    {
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
        if member != session || !mark_pickup(conn, &lead, &member, rev)? {
            continue;
        }
        if let Some(text) = crate::daemon::brief_message_text(rev, &text) {
            conn.execute(
                "INSERT OR IGNORE INTO brief_revisions(session, rev, text) VALUES (?1, ?2, ?3)",
                params![lead.as_str(), rev, text],
            )?;
        }
        if has_reply_after(conn, &member, seq)? {
            conn.execute(
                "UPDATE brief_adoption SET answered = picked_up WHERE session = ?1 AND member = ?2",
                params![lead.as_str(), member.as_str()],
            )?;
        }
    }
    Ok(())
}

fn has_reply_after(conn: &Connection, member: &SessionId, seq: i64) -> Result<bool> {
    Ok(conn
        .prepare_cached(
            "SELECT 1 FROM events WHERE session_id = ?1 AND seq > ?2 AND kind = 'assistant_message'
         AND CASE WHEN json_valid(body) THEN json_extract(body, '$.mode') = 'final'
             AND length(trim(json_extract(body, '$.text'), char(9, 10, 13, 32))) > 0 END",
        )?
        .exists(params![member.as_str(), seq])?)
}

fn mark_pickup(conn: &Connection, lead: &SessionId, member: &SessionId, rev: u32) -> Result<bool> {
    let changed = conn.execute(
        "INSERT INTO brief_adoption(session, member, picked_up)
         SELECT session, ?2, ?3 FROM briefs WHERE session = ?1 AND rev >= ?3
         ON CONFLICT(session, member) DO UPDATE SET picked_up = excluded.picked_up, awaiting_start = 0
         WHERE brief_adoption.picked_up < excluded.picked_up",
        params![lead.as_str(), member.as_str(), rev],
    )? != 0;
    if changed {
        Store::write_brief_sent(conn, lead, member, rev)?;
    }
    Ok(changed)
}

pub(super) fn observe(conn: &Connection, event: &Event) -> Result<bool> {
    let member = &event.session;
    match &event.kind {
        EventKind::UserMessage {
            origin: Origin::Remote(_),
            prompt_id,
            ..
        } => {
            if let Some((lead, target, rev)) = prompt_id
                .as_deref()
                .and_then(crate::daemon::brief_delivery_id)
                && target == *member
                && mark_pickup(conn, &lead, member, rev)?
            {
                return Ok(true);
            }
            Ok(conn
                .prepare_cached(
                    "UPDATE brief_adoption SET picked_up = MAX(1, picked_up), awaiting_start = 0
                 WHERE member = ?1 AND awaiting_start",
                )?
                .execute([member.as_str()])?
                != 0)
        }
        EventKind::AssistantMessage {
            text,
            mode: TextMode::Final,
            ..
        } if !text.trim().is_empty() => Ok(conn
            .prepare_cached(
                "UPDATE brief_adoption SET answered = picked_up
                 WHERE member = ?1 AND answered < picked_up",
            )?
            .execute([member.as_str()])?
            != 0),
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

    /// Goal briefs created by a launch use its first phone prompt instead of a
    /// separate revision-tagged message. It may echo before this call.
    pub(crate) fn mark_initial_brief(
        &mut self,
        lead: &SessionId,
        member: &SessionId,
    ) -> Result<()> {
        let tx = self.conn.transaction()?;
        let first = tx
            .query_row(
                "SELECT seq FROM events WHERE session_id = ?1 AND kind = 'user_message'
             AND CASE WHEN json_valid(body) THEN json_extract(body, '$.origin.from') = 'remote' END
             ORDER BY seq LIMIT 1",
                [member.as_str()],
                |r| r.get::<_, i64>(0),
            )
            .optional()?;
        Self::write_brief_sent(&tx, lead, member, 1)?;
        if let Some(seq) = first {
            mark_pickup(&tx, lead, member, 1)?;
            if has_reply_after(&tx, member, seq)? {
                tx.execute(
                    "UPDATE brief_adoption SET answered = MAX(answered, 1) WHERE session = ?1 AND member = ?2",
                    params![lead.as_str(), member.as_str()],
                )?;
            }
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
        Ok(!self
            .conn
            .prepare_cached(
                "SELECT 1 FROM brief_adoption WHERE session = ?1 AND member = ?2 AND
             (picked_up >= ?3 OR (?3 = 1 AND awaiting_start AND EXISTS (
                 SELECT 1 FROM queued_prompts WHERE session = ?2
             )))",
            )?
            .exists(params![lead.as_str(), member.as_str(), rev])?)
    }
}
