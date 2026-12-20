//! SQLite persistence for team Inbox claims, notes, and hand-offs (schema v15).

use super::Store;
use anyhow::{Context, Result, ensure};
use rusqlite::{OptionalExtension, params};
use styr_core::team::{ClaimCoverage, ClaimKind, ClaimNote, InboxClaim, SetClaimCoverage};

pub(crate) const SCHEMA_V15: &str = r#"
CREATE TABLE IF NOT EXISTS inbox_claims (
    item_kind       TEXT NOT NULL CHECK (item_kind IN ('session', 'deck', 'admin_request')),
    item_id         TEXT NOT NULL,
    claimed_by      TEXT NOT NULL,
    claimed_by_name TEXT NOT NULL,
    claimed_ms      INTEGER NOT NULL,
    handed_by       TEXT,
    handed_by_name  TEXT,
    PRIMARY KEY (item_kind, item_id)
);
CREATE INDEX IF NOT EXISTS inbox_claims_person ON inbox_claims(claimed_by, claimed_ms);
CREATE TABLE IF NOT EXISTS claim_notes (
    id          TEXT PRIMARY KEY NOT NULL,
    item_kind   TEXT NOT NULL,
    item_id     TEXT NOT NULL,
    author_id   TEXT NOT NULL,
    author_name TEXT NOT NULL,
    text        TEXT NOT NULL,
    created_ms  INTEGER NOT NULL,
    FOREIGN KEY (item_kind, item_id) REFERENCES inbox_claims(item_kind, item_id) ON DELETE CASCADE
);
CREATE INDEX IF NOT EXISTS claim_notes_item ON claim_notes(item_kind, item_id, created_ms, id);
"#;

// Keep the schema version readable by older daemons. This table is additive.
pub(crate) const COVERAGE_SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS claim_coverage (
    claimer_id TEXT PRIMARY KEY NOT NULL REFERENCES people(id) ON DELETE CASCADE,
    cover_id TEXT NOT NULL REFERENCES people(id) ON DELETE CASCADE,
    expires_ms INTEGER NOT NULL,
    returned INTEGER NOT NULL DEFAULT 0
);
";

pub(crate) const COVERAGE_RETURN_MS: i64 = 5 * 60 * 1000;

const MAX_NOTE_CHARS: usize = 2000;

pub(crate) fn validate_note(text: &str) -> Result<&str> {
    let text = text.trim();
    ensure!(!text.is_empty(), "note text is empty");
    ensure!(
        text.chars().count() <= MAX_NOTE_CHARS,
        "note is too long (at most {MAX_NOTE_CHARS} characters)"
    );
    Ok(text)
}

impl Store {
    pub(crate) fn claim_coverages(&self, now: i64) -> Result<Vec<ClaimCoverage>> {
        let mut stmt = self.conn.prepare(
            "SELECT c.claimer_id, c.cover_id, p.name, c.expires_ms
             FROM claim_coverage c JOIN people p ON p.id = c.cover_id
             WHERE c.expires_ms > ?1 ORDER BY c.claimer_id",
        )?;
        Ok(stmt
            .query_map([now], read_coverage)?
            .collect::<rusqlite::Result<_>>()?)
    }

    pub(crate) fn claim_coverage(&self, claimer: &str, now: i64) -> Result<Option<ClaimCoverage>> {
        Ok(self
            .conn
            .query_row(
                "SELECT c.claimer_id, c.cover_id, p.name, c.expires_ms
             FROM claim_coverage c JOIN people p ON p.id = c.cover_id
             WHERE c.claimer_id = ?1 AND c.returned = 0 AND c.expires_ms > ?2",
                params![claimer, now.saturating_add(COVERAGE_RETURN_MS)],
                read_coverage,
            )
            .optional()?)
    }

    pub(crate) fn claim_coverage_until_expiry(
        &self,
        claimer: &str,
        now: i64,
    ) -> Result<Option<ClaimCoverage>> {
        Ok(self
            .conn
            .query_row(
                "SELECT c.claimer_id, c.cover_id, p.name, c.expires_ms
             FROM claim_coverage c JOIN people p ON p.id = c.cover_id
             WHERE c.claimer_id = ?1 AND c.expires_ms > ?2",
                params![claimer, now],
                read_coverage,
            )
            .optional()?)
    }

    pub(crate) fn set_claim_coverage(&self, grant: &SetClaimCoverage) -> Result<()> {
        self.conn.execute(
            "INSERT INTO claim_coverage (claimer_id, cover_id, expires_ms) VALUES (?1, ?2, ?3)
             ON CONFLICT(claimer_id) DO UPDATE SET
                 cover_id = excluded.cover_id, expires_ms = excluded.expires_ms, returned = 0",
            params![grant.claimer_id, grant.cover_id, grant.expires_ms],
        )?;
        Ok(())
    }

    pub(crate) fn end_claim_coverage(&self, claimer: &str) -> Result<bool> {
        Ok(self.conn.execute(
            "DELETE FROM claim_coverage WHERE claimer_id = ?1",
            [claimer],
        )? != 0)
    }

    pub(crate) fn clear_claim_coverage(&self) -> Result<()> {
        self.conn.execute("DELETE FROM claim_coverage", [])?;
        Ok(())
    }

    pub(crate) fn due_claim_coverage(&self, now: i64) -> Result<Vec<ClaimCoverage>> {
        let mut stmt = self.conn.prepare(
            "SELECT c.claimer_id, c.cover_id, p.name, c.expires_ms
             FROM claim_coverage c JOIN people p ON p.id = c.cover_id
             WHERE c.returned = 0 AND c.expires_ms <= ?1",
        )?;
        Ok(stmt
            .query_map([now.saturating_add(COVERAGE_RETURN_MS)], read_coverage)?
            .collect::<rusqlite::Result<_>>()?)
    }

    pub(crate) fn finish_claim_coverage(&self, now: i64) -> Result<(bool, Option<i64>)> {
        self.conn.execute(
            "UPDATE claim_coverage SET returned = 1 WHERE returned = 0 AND expires_ms <= ?1",
            [now.saturating_add(COVERAGE_RETURN_MS)],
        )?;
        let expired = self
            .conn
            .execute("DELETE FROM claim_coverage WHERE expires_ms <= ?1", [now])?;
        let next = self.conn.query_row(
            "SELECT MIN(CASE WHEN returned = 1 THEN expires_ms ELSE expires_ms - ?1 END)
             FROM claim_coverage",
            [COVERAGE_RETURN_MS],
            |r| r.get(0),
        )?;
        Ok((expired != 0, next))
    }

    pub fn list_claims(&self) -> Result<Vec<InboxClaim>> {
        let mut stmt = self.conn.prepare(
            "SELECT item_kind, item_id, claimed_by, claimed_by_name, claimed_ms,
                    handed_by, handed_by_name
             FROM inbox_claims
             ORDER BY claimed_ms DESC, item_kind, item_id",
        )?;
        let rows = stmt
            .query_map([], |row| {
                let kind_raw: String = row.get(0)?;
                Ok((
                    kind_raw,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, i64>(4)?,
                    row.get::<_, Option<String>>(5)?,
                    row.get::<_, Option<String>>(6)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;

        let mut out = Vec::with_capacity(rows.len());
        for (
            kind_raw,
            item_id,
            claimed_by,
            claimed_by_name,
            claimed_ms,
            handed_by,
            handed_by_name,
        ) in rows
        {
            let Ok(item_kind) = kind_raw.parse::<ClaimKind>() else {
                continue;
            };
            let notes = self.claim_notes(item_kind, &item_id)?;
            out.push(InboxClaim {
                item_kind,
                item_id,
                claimed_by,
                claimed_by_name,
                claimed_ms,
                handed_by,
                handed_by_name,
                notes,
                coverage: None,
            });
        }
        Ok(out)
    }

    pub fn get_claim(&self, kind: ClaimKind, item_id: &str) -> Result<Option<InboxClaim>> {
        let row = self
            .conn
            .query_row(
                "SELECT claimed_by, claimed_by_name, claimed_ms, handed_by, handed_by_name
                 FROM inbox_claims
                 WHERE item_kind = ?1 AND item_id = ?2",
                params![kind.as_str(), item_id],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, i64>(2)?,
                        row.get::<_, Option<String>>(3)?,
                        row.get::<_, Option<String>>(4)?,
                    ))
                },
            )
            .optional()?;
        let Some((claimed_by, claimed_by_name, claimed_ms, handed_by, handed_by_name)) = row else {
            return Ok(None);
        };
        let notes = self.claim_notes(kind, item_id)?;
        Ok(Some(InboxClaim {
            item_kind: kind,
            item_id: item_id.to_owned(),
            claimed_by,
            claimed_by_name,
            claimed_ms,
            handed_by,
            handed_by_name,
            notes,
            coverage: None,
        }))
    }

    pub fn upsert_claim(
        &self,
        kind: ClaimKind,
        item_id: &str,
        claimed_by: &str,
        claimed_by_name: &str,
        now_ms: i64,
        handed_by: Option<(&str, &str)>,
    ) -> Result<InboxClaim> {
        ensure!(!item_id.trim().is_empty(), "item_id is empty");
        let (hb_id, hb_name) = match handed_by {
            Some((id, name)) => (Some(id), Some(name)),
            None => (None, None),
        };
        self.conn.execute(
            "INSERT INTO inbox_claims (
                item_kind, item_id, claimed_by, claimed_by_name, claimed_ms, handed_by, handed_by_name
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
             ON CONFLICT(item_kind, item_id) DO UPDATE SET
                claimed_by = excluded.claimed_by,
                claimed_by_name = excluded.claimed_by_name,
                claimed_ms = excluded.claimed_ms,
                handed_by = excluded.handed_by,
                handed_by_name = excluded.handed_by_name",
            params![
                kind.as_str(),
                item_id,
                claimed_by,
                claimed_by_name,
                now_ms,
                hb_id,
                hb_name
            ],
        )?;
        self.get_claim(kind, item_id)?
            .context("reading back upserted claim")
    }

    pub fn clear_claim(&self, kind: ClaimKind, item_id: &str) -> Result<bool> {
        let changed = self.conn.execute(
            "DELETE FROM inbox_claims WHERE item_kind = ?1 AND item_id = ?2",
            params![kind.as_str(), item_id],
        )?;
        Ok(changed > 0)
    }

    /// Release every claim (team mode turned off). Returns how many.
    pub fn clear_all_claims(&self) -> Result<usize> {
        Ok(self.conn.execute("DELETE FROM inbox_claims", [])?)
    }

    pub fn add_claim_note(
        &self,
        note_id: &str,
        kind: ClaimKind,
        item_id: &str,
        author_id: &str,
        author_name: &str,
        text: &str,
        now_ms: i64,
    ) -> Result<InboxClaim> {
        let text = validate_note(text)?;
        self.conn.execute(
            "INSERT INTO claim_notes (id, item_kind, item_id, author_id, author_name, text, created_ms)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                note_id,
                kind.as_str(),
                item_id,
                author_id,
                author_name,
                text,
                now_ms
            ],
        )?;
        self.get_claim(kind, item_id)?
            .context("reading back claim after adding note")
    }

    fn claim_notes(&self, kind: ClaimKind, item_id: &str) -> Result<Vec<ClaimNote>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, author_id, author_name, text, created_ms
             FROM claim_notes
             WHERE item_kind = ?1 AND item_id = ?2
             ORDER BY created_ms ASC, id ASC",
        )?;
        Ok(stmt
            .query_map(params![kind.as_str(), item_id], |row| {
                Ok(ClaimNote {
                    id: row.get(0)?,
                    author_id: row.get(1)?,
                    author_name: row.get(2)?,
                    text: row.get(3)?,
                    created_ms: row.get(4)?,
                })
            })?
            .collect::<rusqlite::Result<_>>()?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::Connection;
    use tempfile::tempdir;

    #[test]
    fn migrates_claims_from_v14() {
        let dir = tempdir().unwrap();
        let db = dir.path().join("styrman.db");

        // Open current store, then simulate a v14 database by dropping v15 tables
        // and resetting user_version to 14.
        {
            let _ = Store::open(&db).unwrap();
            let conn = Connection::open(&db).unwrap();
            conn.execute_batch(
                "DROP TABLE IF EXISTS claim_notes;
                 DROP TABLE IF EXISTS inbox_claims;
                 PRAGMA user_version = 14;",
            )
            .unwrap();
        }

        // Re-opening must migrate forward cleanly to the current schema.
        let store = Store::open(&db).unwrap();
        let version: i64 = store
            .conn
            .pragma_query_value(None, "user_version", |r| r.get(0))
            .unwrap();
        assert_eq!(version, super::super::SCHEMA_VERSION);

        let claim = store
            .upsert_claim(ClaimKind::Session, "sess-1", "p-anna", "Anna", 1000, None)
            .unwrap();
        assert_eq!(claim.claimed_by, "p-anna");
        assert_eq!(claim.claimed_by_name, "Anna");
        assert!(claim.notes.is_empty());
    }

    #[test]
    fn migration_v18_preserves_existing_claims_and_notes() {
        let dir = tempdir().unwrap();
        let db = dir.path().join("old.sqlite");
        drop(Store::open(&db).unwrap());
        let conn = Connection::open(&db).unwrap();
        conn.execute_batch("DROP TABLE claim_notes; DROP TABLE inbox_claims;")
            .unwrap();
        conn.execute_batch(SCHEMA_V15).unwrap();
        conn.execute_batch(
            "INSERT INTO inbox_claims VALUES ('deck','old','p','Pat',1,NULL,NULL);
            INSERT INTO claim_notes VALUES ('note','deck','old','p','Pat','Review',2);
            PRAGMA user_version=17;",
        )
        .unwrap();
        drop(conn);
        let store = Store::open(&db).unwrap();
        let claim = store.get_claim(ClaimKind::Deck, "old").unwrap().unwrap();
        assert_eq!(claim.notes[0].text, "Review");
        store
            .upsert_claim(ClaimKind::Task, "new", "p", "Pat", 3, None)
            .unwrap();
        assert!(store.get_claim(ClaimKind::Task, "new").unwrap().is_some());
    }

    #[test]
    fn claim_notes_handoff_and_cascade_clear() {
        let dir = tempdir().unwrap();
        let store = Store::open(&dir.path().join("styrman.db")).unwrap();

        let c = store
            .upsert_claim(ClaimKind::Deck, "deck-1", "p-anna", "Anna", 1000, None)
            .unwrap();
        assert_eq!(c.item_kind, ClaimKind::Deck);
        assert_eq!(c.claimed_by_name, "Anna");

        let c = store
            .add_claim_note(
                "n1",
                ClaimKind::Deck,
                "deck-1",
                "p-anna",
                "Anna",
                "Checking channel 2",
                1100,
            )
            .unwrap();
        assert_eq!(c.notes.len(), 1);
        assert_eq!(c.notes[0].text, "Checking channel 2");

        // Hand off preserves notes and records who handed it off.
        let c = store
            .upsert_claim(
                ClaimKind::Deck,
                "deck-1",
                "p-bo",
                "Bo",
                1200,
                Some(("p-anna", "Anna")),
            )
            .unwrap();
        assert_eq!(c.claimed_by, "p-bo");
        assert_eq!(c.handed_by.as_deref(), Some("p-anna"));
        assert_eq!(c.handed_by_name.as_deref(), Some("Anna"));
        assert_eq!(c.notes.len(), 1);

        // Clearing removes the claim and cascades to its notes.
        assert!(store.clear_claim(ClaimKind::Deck, "deck-1").unwrap());
        assert!(
            store
                .get_claim(ClaimKind::Deck, "deck-1")
                .unwrap()
                .is_none()
        );
        let remaining_notes: i64 = store
            .conn
            .query_row("SELECT COUNT(*) FROM claim_notes", [], |r| r.get(0))
            .unwrap();
        assert_eq!(remaining_notes, 0);
    }
}

fn read_coverage(row: &rusqlite::Row<'_>) -> rusqlite::Result<ClaimCoverage> {
    Ok(ClaimCoverage {
        claimer_id: row.get(0)?,
        cover_id: row.get(1)?,
        cover_name: row.get(2)?,
        expires_ms: row.get(3)?,
    })
}
