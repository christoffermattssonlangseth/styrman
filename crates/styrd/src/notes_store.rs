//! SQLite persistence for shared notes (what rules became): several short notes
//! per folder scope (and global), with who added them, a pin, and agents'
//! proposals waiting for the user. The table is created if missing on every open,
//! with no schema version of its own; each scope's rule text is copied into one
//! note once (`migrate_rules`), and the `rules` table is left as it was.

use super::Store;
use anyhow::{Result, ensure};
use rusqlite::{OptionalExtension, Transaction, TransactionBehavior, params};
use std::collections::HashMap;
use styr_core::ids::{AgentKind, SessionId};
use styr_core::phone::Note;

pub(crate) const SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS notes (
    id         INTEGER PRIMARY KEY AUTOINCREMENT,
    scope      TEXT NOT NULL,
    text       TEXT NOT NULL,
    by_label   TEXT NOT NULL,
    agent      TEXT,
    session    TEXT,
    created_ms INTEGER NOT NULL,
    updated_ms INTEGER NOT NULL,
    pinned     INTEGER NOT NULL DEFAULT 0,
    state      TEXT NOT NULL DEFAULT 'active'
               CHECK (state IN ('active', 'proposed', 'dismissed'))
);
CREATE INDEX IF NOT EXISTS notes_scope ON notes(scope, state);
CREATE INDEX IF NOT EXISTS notes_session ON notes(session, created_ms);
CREATE TABLE IF NOT EXISTS note_scope_versions (
    scope TEXT PRIMARY KEY NOT NULL,
    version INTEGER NOT NULL
);
CREATE TRIGGER IF NOT EXISTS note_scope_insert AFTER INSERT ON notes
WHEN NEW.state = 'active' BEGIN
    INSERT INTO note_scope_versions VALUES (NEW.scope, 1)
    ON CONFLICT(scope) DO UPDATE SET version = version + 1;
END;
CREATE TRIGGER IF NOT EXISTS note_scope_edit AFTER UPDATE ON notes
WHEN OLD.state = 'active' OR NEW.state = 'active' BEGIN
    INSERT INTO note_scope_versions VALUES (NEW.scope, 1)
    ON CONFLICT(scope) DO UPDATE SET version = version + 1;
END;
CREATE TRIGGER IF NOT EXISTS note_scope_delete AFTER DELETE ON notes
WHEN OLD.state = 'active' BEGIN
    INSERT INTO note_scope_versions VALUES (OLD.scope, 1)
    ON CONFLICT(scope) DO UPDATE SET version = version + 1;
END;
"#;

/// Set once the rules have been copied into notes.
const MIGRATED: &str = "notes_from_rules";

const COLS: &str =
    "id, scope, text, by_label, agent, session, created_ms, updated_ms, pinned, state, revision";

fn note_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<Note> {
    let agent: Option<String> = r.get(4)?;
    let session: Option<String> = r.get(5)?;
    let state: String = r.get(9)?;
    Ok(Note {
        revision: Some(r.get(10)?),
        id: r.get(0)?,
        scope: r.get(1)?,
        text: r.get(2)?,
        by: r.get(3)?,
        agent: agent.and_then(|a| a.parse::<AgentKind>().ok()),
        session: session.map(|s| SessionId::from(s.as_str())),
        created_ms: r.get(6)?,
        updated_ms: r.get(7)?,
        pinned: r.get(8)?,
        proposed: state == "proposed",
    })
}

/// A new note's author.
pub(crate) struct Author<'a> {
    /// "you", a person's name, or the agent's name.
    pub by: &'a str,
    pub agent: Option<AgentKind>,
    pub session: Option<&'a SessionId>,
}

impl Author<'static> {
    pub(crate) const YOU: Self = Self {
        by: "you",
        agent: None,
        session: None,
    };
}

impl Store {
    pub(crate) fn migrate_note_revisions(&self) -> Result<()> {
        if !self
            .conn
            .prepare("SELECT 1 FROM pragma_table_info('notes') WHERE name = 'revision'")?
            .exists([])?
        {
            self.conn.execute_batch(
                "ALTER TABLE notes ADD COLUMN revision INTEGER NOT NULL DEFAULT 0",
            )?;
        }
        // A downgraded daemon still updates notes with the old column list.
        self.conn.execute_batch(
            "CREATE TRIGGER IF NOT EXISTS note_row_revision AFTER UPDATE ON notes
             WHEN NEW.revision = OLD.revision BEGIN
                 UPDATE notes SET revision = OLD.revision + 1 WHERE id = NEW.id;
             END;",
        )?;
        Ok(())
    }

    /// Copy each scope's rule text into one note, once. Nothing is lost: the text
    /// is kept whole, and the `rules` table stays (an older styrd still reads it).
    pub(crate) fn migrate_rules_to_notes(&mut self) -> Result<()> {
        if self.meta(MIGRATED)?.is_some() {
            return Ok(());
        }
        let tx = self.conn.unchecked_transaction()?;
        let has_rules = tx
            .prepare("SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'rules'")?
            .exists([])?;
        if has_rules {
            tx.execute(
                "INSERT INTO notes (scope, text, by_label, created_ms, updated_ms, state)
                 SELECT scope, text, 'you', updated_ms, updated_ms, 'active' FROM rules
                 WHERE trim(text) != '' ORDER BY scope",
                [],
            )?;
        }
        tx.execute(
            "INSERT INTO meta (key, value) VALUES (?1, '1')
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            [MIGRATED],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Every note and proposal (not dismissed ones): by scope, then pinned first,
    /// then newest first.
    pub(crate) fn notes(&self) -> Result<Vec<Note>> {
        let mut stmt = self.conn.prepare(&format!(
            "SELECT {COLS} FROM notes WHERE state != 'dismissed'
             ORDER BY scope, pinned DESC, created_ms DESC, id DESC"
        ))?;
        Ok(stmt
            .query_map([], note_row)?
            .collect::<rusqlite::Result<_>>()?)
    }

    pub(crate) fn note(&self, id: i64) -> Result<Option<Note>> {
        Ok(self
            .conn
            .query_row(
                &format!("SELECT {COLS} FROM notes WHERE id = ?1 AND state != 'dismissed'"),
                [id],
                note_row,
            )
            .optional()?)
    }

    pub(crate) fn add_note(
        &mut self,
        scope: &str,
        text: &str,
        pinned: bool,
        author: &Author<'_>,
        proposed: bool,
        now: i64,
    ) -> Result<i64> {
        self.conn.execute(
            "INSERT INTO notes (scope, text, by_label, agent, session, created_ms, updated_ms,
                 pinned, state)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?6, ?7, ?8)",
            params![
                scope,
                text,
                author.by,
                author.agent.map(|a| a.as_str()),
                author.session.map(|s| s.as_str()),
                now,
                pinned,
                if proposed { "proposed" } else { "active" },
            ],
        )?;
        Ok(self.conn.last_insert_rowid())
    }

    /// Change a note's text or pin. Replacing text requires the draft revision.
    pub(crate) fn edit_note(
        &mut self,
        id: i64,
        text: Option<&str>,
        pinned: Option<bool>,
        now: i64,
        revision: Option<i64>,
    ) -> Result<bool> {
        Ok(self.conn.execute(
            "UPDATE notes SET text = coalesce(?2, text), pinned = coalesce(?3, pinned),
                 updated_ms = ?4, revision = revision + 1
             WHERE id = ?1 AND state != 'dismissed'
                 AND (revision = ?5 OR (?5 IS NULL AND (?2 IS NULL OR text = ?2)))",
            params![id, text, pinned, now, revision],
        )? != 0)
    }

    /// Make a proposal a note. Replacing its text requires the draft revision.
    pub(crate) fn accept_note(
        &mut self,
        id: i64,
        text: Option<&str>,
        now: i64,
        revision: Option<i64>,
    ) -> Result<bool> {
        Ok(self.conn.execute(
            "UPDATE notes SET state = 'active', text = coalesce(?2, text), updated_ms = ?3, revision = revision + 1
             WHERE id = ?1 AND state = 'proposed'
                 AND (revision = ?4 OR (?4 IS NULL AND (?2 IS NULL OR text = ?2)))",
            params![id, text, now, revision],
        )? != 0)
    }

    /// Dismiss a proposal: kept (hidden) for the proposal limit, then dropped.
    pub(crate) fn dismiss_note(
        &mut self,
        id: i64,
        now: i64,
        revision: Option<i64>,
    ) -> Result<bool> {
        Ok(self.conn.execute(
            "UPDATE notes SET state = 'dismissed', updated_ms = ?2, revision = revision + 1
             WHERE id = ?1 AND state = 'proposed' AND (?3 IS NULL OR revision = ?3)",
            params![id, now, revision],
        )? != 0)
    }

    pub(crate) fn delete_note(&mut self, id: i64, revision: Option<i64>) -> Result<bool> {
        Ok(self.conn.execute(
            "DELETE FROM notes WHERE id = ?1 AND state != 'dismissed' AND (?2 IS NULL OR revision = ?2)",
            params![id, revision],
        )? != 0)
    }

    /// How many notes `session` proposed since `since_ms` (dismissed ones too).
    pub(crate) fn proposals_since(&self, session: &SessionId, since_ms: i64) -> Result<u32> {
        Ok(self.conn.query_row(
            "SELECT count(*) FROM notes WHERE session = ?1 AND created_ms >= ?2",
            params![session.as_str(), since_ms],
            |r| r.get(0),
        )?)
    }

    /// Forget dismissed proposals older than `before_ms`.
    pub(crate) fn prune_dismissed_notes(&mut self, before_ms: i64) -> Result<()> {
        self.conn.execute(
            "DELETE FROM notes WHERE state = 'dismissed' AND updated_ms < ?1",
            [before_ms],
        )?;
        Ok(())
    }

    pub(crate) fn rules_snapshot(&self) -> Result<(HashMap<String, i64>, Vec<Note>)> {
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Deferred)?;
        let versions = tx
            .prepare("SELECT scope, version FROM note_scope_versions")?
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
            .collect::<rusqlite::Result<_>>()?;
        let notes = active_notes(&tx, None)?;
        tx.commit()?;
        Ok((versions, notes))
    }

    /// The legacy editor replaces the whole scope only if its read is current.
    /// A matching projection leaves even oversized or separately authored notes intact.
    pub(crate) fn replace_scope_notes(
        &mut self,
        scope: &str,
        text: &str,
        now: i64,
        expected: Option<i64>,
        from_phone: bool,
    ) -> Result<(i64, bool)> {
        let tx = self.conn.transaction()?;
        let current = scope_version(&tx, scope)?;
        let projection = crate::daemon::notes::rules_projection(active_notes(&tx, Some(scope))?);
        let current_text = projection.first().map_or("", |rule| rule.text.as_str());
        if current_text == text.trim() {
            return Ok((current, false));
        }
        ensure!(
            expected.is_none_or(|version| version == current),
            "These notes changed since you opened Rules. Reload Rules before saving."
        );
        ensure!(
            !from_phone || expected.is_some() || projection.is_empty(),
            "Reload Rules in an updated app, or use Notes to edit individual notes. This editor cannot verify which notes it would replace."
        );
        ensure!(
            text.chars().count() <= crate::prompts::MAX_PROMPT_CHARS
                && (!from_phone
                    || current_text.chars().count() <= crate::prompts::MAX_PROMPT_CHARS),
            "Rule text is too long. Use Notes to edit individual notes in this scope."
        );
        let text = text.trim();
        tx.execute(
            "DELETE FROM notes WHERE scope = ?1 AND state = 'active'",
            [scope],
        )?;
        if !text.is_empty() {
            tx.execute(
                "INSERT INTO notes (scope, text, by_label, created_ms, updated_ms, state)
                 VALUES (?1, ?2, 'you', ?3, ?3, 'active')",
                params![scope, text, now],
            )?;
        }
        let version = scope_version(&tx, scope)?;
        tx.commit()?;
        Ok((version, true))
    }
}

fn scope_version(conn: &rusqlite::Connection, scope: &str) -> Result<i64> {
    Ok(conn
        .query_row(
            "SELECT version FROM note_scope_versions WHERE scope = ?1",
            [scope],
            |row| row.get(0),
        )
        .optional()?
        .unwrap_or_default())
}

fn active_notes(conn: &rusqlite::Connection, scope: Option<&str>) -> Result<Vec<Note>> {
    let sql = match scope {
        Some(_) => format!("SELECT {COLS} FROM notes WHERE scope = ?1 AND state = 'active'"),
        None => format!("SELECT {COLS} FROM notes WHERE state = 'active'"),
    };
    let mut statement = conn.prepare(&sql)?;
    Ok(statement
        .query_map(rusqlite::params_from_iter(scope), note_row)?
        .collect::<rusqlite::Result<_>>()?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rules_become_one_note_each_once() {
        let mut store = Store::open_in_memory().unwrap();
        // A database from before notes: rules, and no migration mark yet.
        store
            .conn
            .execute_batch(
                "INSERT INTO rules (scope, text, updated_ms) VALUES
                    ('', 'Global rule', 10),
                    ('/repo', 'Line one\n\nLine two, kept whole', 20),
                    ('/blank', '   ', 30);
                 DELETE FROM notes;
                 DELETE FROM meta WHERE key = 'notes_from_rules';",
            )
            .unwrap();
        store.migrate_rules_to_notes().unwrap();
        let notes = store.notes().unwrap();
        assert_eq!(notes.len(), 2);
        assert_eq!(notes[0].scope, "");
        assert_eq!(notes[0].text, "Global rule");
        assert_eq!(notes[0].by, "you");
        assert_eq!(notes[0].created_ms, 10);
        assert_eq!(notes[1].scope, "/repo");
        assert_eq!(notes[1].text, "Line one\n\nLine two, kept whole");
        assert!(!notes[1].proposed && !notes[1].pinned);
        // Only once: a second open (or a rule set later by an older styrd) adds nothing.
        store.migrate_rules_to_notes().unwrap();
        assert_eq!(store.notes().unwrap().len(), 2);
        // The rules table itself is left alone.
        let rules: i64 = store
            .conn
            .query_row("SELECT count(*) FROM rules", [], |r| r.get(0))
            .unwrap();
        assert_eq!(rules, 3);
    }

    #[test]
    fn proposals_dismissed_and_accepted() {
        let mut store = Store::open_in_memory().unwrap();
        let s = SessionId::from("s1");
        let claude = Author {
            by: "Claude",
            agent: Some(AgentKind::Claude),
            session: Some(&s),
        };
        let a = store
            .add_note("/r", "one", false, &claude, true, 100)
            .unwrap();
        let b = store
            .add_note("/r", "two", false, &claude, true, 200)
            .unwrap();
        assert_eq!(store.proposals_since(&s, 0).unwrap(), 2);
        assert!(store.dismiss_note(a, 300, None).unwrap());
        assert!(!store.dismiss_note(a, 300, None).unwrap());
        // Dismissed ones still count toward the limit, but aren't listed.
        assert_eq!(store.proposals_since(&s, 0).unwrap(), 2);
        assert_eq!(store.notes().unwrap().len(), 1);
        assert!(!store.accept_note(b, Some("unversioned"), 400, None).unwrap());
        let revision = store.note(b).unwrap().unwrap().revision;
        assert!(
            store
                .accept_note(b, Some("two, edited"), 400, revision)
                .unwrap()
        );
        let note = store.note(b).unwrap().unwrap();
        assert!(!note.proposed);
        assert_eq!(note.text, "two, edited");
        assert_eq!(note.agent, Some(AgentKind::Claude));
        assert_eq!(note.session, Some(s.clone()));
        store.prune_dismissed_notes(1_000).unwrap();
        assert_eq!(store.proposals_since(&s, 0).unwrap(), 1);
    }
}

// Handoffs are task context, not standing instructions. Keep them separate
// from the notes/rules migration and from proposed user instructions.
pub(crate) const CONTEXT_SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS session_areas (
    session TEXT PRIMARY KEY, repo TEXT NOT NULL, area TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS handoff_notes (
    session TEXT PRIMARY KEY, repo TEXT NOT NULL, area TEXT NOT NULL,
    source TEXT NOT NULL, text TEXT NOT NULL, created_ms INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS handoff_area ON handoff_notes(repo, area, created_ms);
CREATE TABLE IF NOT EXISTS context_packs (
    repo TEXT NOT NULL, area TEXT NOT NULL, commit_id TEXT NOT NULL,
    text TEXT NOT NULL, PRIMARY KEY(repo, area)
);
";

impl Store {
    pub(crate) fn set_session_area(
        &self,
        session: &SessionId,
        repo: &str,
        area: &str,
    ) -> Result<()> {
        self.conn.execute(
            "INSERT OR REPLACE INTO session_areas VALUES (?1,?2,?3)",
            params![session.as_str(), repo, area],
        )?;
        Ok(())
    }

    pub(crate) fn session_area(&self, session: &SessionId) -> Result<Option<(String, String)>> {
        Ok(self
            .conn
            .query_row(
                "SELECT repo,area FROM session_areas WHERE session=?1",
                [session.as_str()],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?)
    }

    const HANDOFF_RETENTION_MS: i64 = 30 * 24 * 60 * 60 * 1000;

    pub(crate) fn prune_handoff_context(&self, now: i64) -> Result<()> {
        let cutoff = now - Self::HANDOFF_RETENTION_MS;
        self.conn.execute(
            "DELETE FROM handoff_notes WHERE created_ms < ?1 OR source LIKE '%(last reply, not a handoff note)'",
            [cutoff],
        )?;
        self.conn.execute(
            "DELETE FROM handoff_notes WHERE session IN (
                SELECT session FROM (
                    SELECT session, ROW_NUMBER() OVER (
                        PARTITION BY repo, area ORDER BY created_ms DESC, session DESC
                    ) AS rank FROM handoff_notes
                ) WHERE rank > 20
            )",
            [],
        )?;
        self.conn.execute(
            "DELETE FROM session_areas WHERE NOT EXISTS (
                SELECT 1 FROM sessions WHERE id = session_areas.session
            ) OR EXISTS (
                SELECT 1 FROM events e WHERE e.session_id = session_areas.session
                    AND e.kind = 'session_ended' AND e.at_ms < ?1
                    AND e.seq = (SELECT MAX(l.seq) FROM events l
                        WHERE l.session_id = e.session_id
                            AND l.kind IN ('session_started', 'session_ended'))
            )",
            [cutoff],
        )?;
        Ok(())
    }

    pub(crate) fn save_handoff(
        &self,
        session: &SessionId,
        repo: &str,
        area: &str,
        source: &str,
        text: &str,
        now: i64,
    ) -> Result<()> {
        self.conn.execute(
            "INSERT OR REPLACE INTO handoff_notes VALUES (?1,?2,?3,?4,?5,?6)",
            params![session.as_str(), repo, area, source, text, now],
        )?;
        self.conn.execute(
            "DELETE FROM handoff_notes WHERE repo=?1 AND area=?2 AND session NOT IN (
                SELECT session FROM handoff_notes WHERE repo=?1 AND area=?2
                ORDER BY created_ms DESC,session DESC LIMIT 20
            )",
            params![repo, area],
        )?;
        Ok(())
    }

    pub(crate) fn handoffs(
        &self,
        repo: &str,
        area: &str,
        now: i64,
    ) -> Result<Vec<(String, String, String, i64)>> {
        let mut stmt = self.conn.prepare("SELECT session,source,text,created_ms FROM handoff_notes WHERE repo=?1 AND area=?2 AND created_ms >= ?3 AND source NOT LIKE '%(last reply, not a handoff note)' ORDER BY created_ms DESC,session DESC LIMIT 20")?;
        Ok(stmt
            .query_map(params![repo, area, now - Self::HANDOFF_RETENTION_MS], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
            })?
            .collect::<rusqlite::Result<_>>()?)
    }

    pub(crate) fn save_pack(&self, repo: &str, area: &str, commit: &str, text: &str) -> Result<()> {
        self.conn.execute(
            "INSERT OR REPLACE INTO context_packs VALUES (?1,?2,?3,?4)",
            params![repo, area, commit, text],
        )?;
        Ok(())
    }

    pub(crate) fn pack(&self, repo: &str, area: &str) -> Result<Option<(String, String)>> {
        Ok(self
            .conn
            .query_row(
                "SELECT commit_id,text FROM context_packs WHERE repo=?1 AND area=?2",
                params![repo, area],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?)
    }
}

#[cfg(test)]
mod context_retention_tests {
    use super::*;
    use styr_core::{
        event::{EventKind, EventSource, StartKind},
        ids::{AgentKind, NativeSessionRef},
        ipc::SessionUpdate,
    };

    #[test]
    fn handoffs_are_bounded_and_expire_and_ended_areas_are_pruned() {
        let mut s = Store::open_in_memory().unwrap();
        let now = 40 * 24 * 60 * 60 * 1000;
        let old = now - Store::HANDOFF_RETENTION_MS - 1;
        for n in 0..25 {
            s.save_handoff(
                &format!("s{n}").as_str().into(),
                "repo",
                "area",
                "claude",
                "history",
                now + n,
            )
            .unwrap();
        }
        let count: i64 = s
            .conn
            .query_row("SELECT COUNT(*) FROM handoff_notes", [], |r| r.get(0))
            .unwrap();
        assert_eq!(count, 20);
        let rows = s.handoffs("repo", "area", now).unwrap();
        assert_eq!(rows[0].0, "s24");
        assert_eq!(rows[19].0, "s5");
        s.save_handoff(&"old".into(), "repo", "other", "claude", "expired", old)
            .unwrap();
        s.save_handoff(&"fresh".into(), "repo", "other", "claude", "fresh", now)
            .unwrap();
        assert_eq!(s.handoffs("repo", "other", now).unwrap().len(), 1);
        let mut make = |name: &str| {
            let native = NativeSessionRef::new(AgentKind::Claude, name);
            let (record, _) = s
                .upsert_session(&SessionUpdate::for_native(native.clone()), old)
                .unwrap();
            s.set_session_area(&record.id, "repo", "area").unwrap();
            (record.id, native)
        };
        let (ended, _) = make("ended");
        let (fresh_end, _) = make("fresh_end");
        let (live, _) = make("live");
        let (restarted, native) = make("restarted");
        for (session, at) in [(&ended, old), (&fresh_end, now), (&restarted, old)] {
            s.append(
                session,
                EventSource::Daemon,
                EventKind::SessionEnded { reason: None },
                at,
            )
            .unwrap();
        }
        s.append(
            &restarted,
            EventSource::Daemon,
            EventKind::SessionStarted {
                agent: AgentKind::Claude,
                native,
                cwd: None,
                workspace_roots: vec![],
                model: None,
                title: None,
                start: StartKind::New,
            },
            now,
        )
        .unwrap();
        s.prune_handoff_context(now).unwrap();
        assert!(s.session_area(&ended).unwrap().is_none());
        for session in [fresh_end, live, restarted] {
            assert!(s.session_area(&session).unwrap().is_some());
        }
        let count: i64 = s
            .conn
            .query_row(
                "SELECT COUNT(*) FROM handoff_notes WHERE area='other'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(count, 1);
    }
}
