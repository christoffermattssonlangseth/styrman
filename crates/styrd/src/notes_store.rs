//! SQLite persistence for shared notes (what rules became): several short notes
//! per folder scope (and global), with who added them, a pin, and agents'
//! proposals waiting for the user. The table is created if missing on every open,
//! with no schema version of its own; each scope's rule text is copied into one
//! note once (`migrate_rules`), and the `rules` table is left as it was.

use super::Store;
use anyhow::Result;
use rusqlite::{OptionalExtension, params};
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
"#;

/// Set once the rules have been copied into notes.
const MIGRATED: &str = "notes_from_rules";

const COLS: &str =
    "id, scope, text, by_label, agent, session, created_ms, updated_ms, pinned, state";

fn note_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<Note> {
    let agent: Option<String> = r.get(4)?;
    let session: Option<String> = r.get(5)?;
    let state: String = r.get(9)?;
    Ok(Note {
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

    /// Change a note's text or pin; false when there's no such note.
    pub(crate) fn edit_note(
        &mut self,
        id: i64,
        text: Option<&str>,
        pinned: Option<bool>,
        now: i64,
    ) -> Result<bool> {
        Ok(self.conn.execute(
            "UPDATE notes SET text = coalesce(?2, text), pinned = coalesce(?3, pinned),
                 updated_ms = ?4
             WHERE id = ?1 AND state != 'dismissed'",
            params![id, text, pinned, now],
        )? != 0)
    }

    /// Make a proposal a note (with `text` instead, if given); false when there's
    /// no such proposal.
    pub(crate) fn accept_note(&mut self, id: i64, text: Option<&str>, now: i64) -> Result<bool> {
        Ok(self.conn.execute(
            "UPDATE notes SET state = 'active', text = coalesce(?2, text), updated_ms = ?3
             WHERE id = ?1 AND state = 'proposed'",
            params![id, text, now],
        )? != 0)
    }

    /// Dismiss a proposal: kept (hidden) for the proposal limit, then dropped.
    pub(crate) fn dismiss_note(&mut self, id: i64, now: i64) -> Result<bool> {
        Ok(self.conn.execute(
            "UPDATE notes SET state = 'dismissed', updated_ms = ?2
             WHERE id = ?1 AND state = 'proposed'",
            params![id, now],
        )? != 0)
    }

    pub(crate) fn delete_note(&mut self, id: i64) -> Result<bool> {
        Ok(self.conn.execute(
            "DELETE FROM notes WHERE id = ?1 AND state != 'dismissed'",
            [id],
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

    /// Replace the notes of `scope` with one note by you (`text` empty: none), as
    /// setting a rule did: what older apps and `styr rules set` send.
    pub(crate) fn replace_scope_notes(&mut self, scope: &str, text: &str, now: i64) -> Result<()> {
        let tx = self.conn.unchecked_transaction()?;
        tx.execute(
            "DELETE FROM notes WHERE scope = ?1 AND state = 'active'",
            [scope],
        )?;
        if !text.trim().is_empty() {
            tx.execute(
                "INSERT INTO notes (scope, text, by_label, created_ms, updated_ms, state)
                 VALUES (?1, ?2, 'you', ?3, ?3, 'active')",
                params![scope, text, now],
            )?;
        }
        tx.commit()?;
        Ok(())
    }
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
        assert!(store.dismiss_note(a, 300).unwrap());
        assert!(!store.dismiss_note(a, 300).unwrap());
        // Dismissed ones still count toward the limit, but aren't listed.
        assert_eq!(store.proposals_since(&s, 0).unwrap(), 2);
        assert_eq!(store.notes().unwrap().len(), 1);
        assert!(store.accept_note(b, Some("two, edited"), 400).unwrap());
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

    pub(crate) fn has_handoff(&self, session: &SessionId) -> Result<bool> {
        Ok(self.conn.query_row("SELECT 1 FROM handoff_notes WHERE session=?1", [session.as_str()], |_| Ok(())).optional()?.is_some())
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
        Ok(())
    }

    pub(crate) fn handoffs(
        &self,
        repo: &str,
        area: &str,
    ) -> Result<Vec<(String, String, String, i64)>> {
        let mut stmt = self.conn.prepare("SELECT session,source,text,created_ms FROM handoff_notes WHERE repo=?1 AND area=?2 ORDER BY created_ms DESC,session DESC LIMIT 20")?;
        Ok(stmt
            .query_map(params![repo, area], |r| {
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
