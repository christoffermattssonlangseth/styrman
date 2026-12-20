use super::Store;
use anyhow::Result;
use rusqlite::{Connection, OpenFlags, OptionalExtension, TransactionBehavior, params};
use std::path::{Path, PathBuf};
use std::time::Duration;
use styr_core::event::{EventKind, TimestampMs};
use styr_core::ids::SessionId;

pub(crate) const RESOLUTION_PAGE: usize = 512;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct PresenceStamp {
    pub at_ms: TimestampMs,
    pub cursor: Option<i64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Gap {
    pub start: PresenceStamp,
    pub end: PresenceStamp,
}

impl Gap {
    pub(crate) fn since_ms(self) -> TimestampMs {
        // Keep the wire interval ordered even if the wall clock moved backward.
        self.start.at_ms.min(self.end.at_ms)
    }
}

pub(super) fn migrate(conn: &Connection) -> Result<()> {
    // The cursor survives event deletion, VACUUM and daemon restart.
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS catch_up_events (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            session_id TEXT NOT NULL,
            seq INTEGER NOT NULL,
            kind TEXT NOT NULL,
            UNIQUE(session_id, seq),
            FOREIGN KEY (session_id, seq) REFERENCES events(session_id, seq) ON DELETE CASCADE
         );
         CREATE INDEX IF NOT EXISTS catch_up_events_kind ON catch_up_events(kind, id);
         CREATE TRIGGER IF NOT EXISTS catch_up_event_insert AFTER INSERT ON events
         WHEN NEW.kind IN ('permission_requested', 'permission_resolved') BEGIN
            INSERT INTO catch_up_events(session_id, seq, kind)
            VALUES (NEW.session_id, NEW.seq, NEW.kind);
         END;",
    )?;
    for name in [
        "last_cursor",
        "pending_until_ms",
        "pending_start_cursor",
        "pending_end_cursor",
    ] {
        if !conn
            .prepare("SELECT 1 FROM pragma_table_info('device_connections') WHERE name = ?1")?
            .exists([name])?
        {
            conn.execute_batch(&format!(
                "ALTER TABLE device_connections ADD COLUMN {name} INTEGER"
            ))?;
        }
    }
    conn.execute(
        "UPDATE device_connections SET pending_until_ms = MAX(pending_since_ms, last_connected_ms)
         WHERE pending_since_ms IS NOT NULL AND pending_until_ms IS NULL",
        [],
    )?;
    Ok(())
}

pub(crate) struct ResolutionRef {
    pub at_ms: TimestampMs,
    pub session: SessionId,
    pub seq: i64,
    pub request: Option<String>,
    pub outcome: Option<String>,
    pub resolver: Option<String>,
    pub device: Option<String>,
    pub source: String,
    cursor: Option<i64>,
}

impl Store {
    pub(crate) fn database_path(&self) -> Option<PathBuf> {
        self.conn
            .path()
            .filter(|path| !path.is_empty())
            .map(PathBuf::from)
    }

    pub(crate) fn open_reader(path: &Path) -> Result<Self> {
        let conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        conn.busy_timeout(Duration::from_millis(250))?;
        Ok(Self {
            conn,
            summary_token_totals: Default::default(),
        })
    }

    pub(crate) fn open_presence_cursor(path: &Path) -> Result<Self> {
        let store = Self::open_reader(path)?;
        store.conn.busy_timeout(Duration::ZERO)?;
        Ok(store)
    }

    pub(crate) fn presence_cursor(&self) -> Result<i64> {
        Ok(self
            .conn
            .prepare_cached("SELECT seq FROM sqlite_sequence WHERE name = 'catch_up_events'")?
            .query_row([], |row| row.get(0))
            .optional()?
            .unwrap_or_default())
    }

    pub(crate) fn open_presence_writer(path: &Path) -> Result<Self> {
        let mut conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
        conn.busy_timeout(Duration::from_millis(500))?;
        conn.pragma_update(None, "foreign_keys", "ON")?;
        conn.set_transaction_behavior(TransactionBehavior::Immediate);
        Ok(Self {
            conn,
            summary_token_totals: Default::default(),
        })
    }

    /// The socket count and elapsed time are measured in memory. A first connection
    /// after a daemon restart falls back to the last durable wall time.
    pub(crate) fn begin_device_connection(
        &mut self,
        id: &str,
        stamp: PresenceStamp,
        min_gap_ms: Option<i64>,
        elapsed_qualifies: Option<bool>,
    ) -> Result<()> {
        let tx = self.conn.transaction()?;
        tx.execute(
            "INSERT INTO device_connections (device_id, last_connected_ms, last_cursor)
             VALUES (?1, ?2, ?3)
             ON CONFLICT(device_id) DO UPDATE SET
               pending_since_ms = CASE WHEN pending_since_ms IS NULL AND
                  COALESCE(?5, last_connected_ms <= ?4)
                  THEN last_connected_ms ELSE pending_since_ms END,
               pending_until_ms = CASE WHEN pending_since_ms IS NULL AND
                  COALESCE(?5, last_connected_ms <= ?4)
                  THEN ?2 ELSE pending_until_ms END,
               pending_start_cursor = CASE WHEN pending_since_ms IS NULL AND
                  COALESCE(?5, last_connected_ms <= ?4)
                  THEN last_cursor ELSE pending_start_cursor END,
               pending_end_cursor = CASE WHEN pending_since_ms IS NULL AND
                  COALESCE(?5, last_connected_ms <= ?4)
                  THEN ?3 ELSE pending_end_cursor END,
               last_connected_ms = ?2, last_cursor = ?3",
            params![
                id,
                stamp.at_ms,
                stamp.cursor,
                min_gap_ms.map(|min| stamp.at_ms.saturating_sub(min)),
                elapsed_qualifies
            ],
        )?;
        tx.execute(
            "UPDATE devices SET last_seen_ms = ?2 WHERE id = ?1",
            params![id, stamp.at_ms],
        )?;
        tx.commit()?;
        Ok(())
    }

    pub(crate) fn pending_device_gap(&self, id: &str) -> Result<Option<Gap>> {
        Ok(self.conn.query_row(
            "SELECT pending_since_ms, pending_until_ms, pending_start_cursor, pending_end_cursor
             FROM device_connections WHERE device_id = ?1 AND pending_since_ms IS NOT NULL",
            [id],
            |r| Ok(Gap {
                start: PresenceStamp { at_ms: r.get(0)?, cursor: r.get(2)? },
                end: PresenceStamp { at_ms: r.get(1)?, cursor: r.get(3)? },
            }),
        ).optional()?)
    }

    pub(crate) fn finish_device_gap(&self, id: &str, gap: Gap) -> Result<()> {
        self.conn.execute(
            "UPDATE device_connections SET pending_since_ms = NULL, pending_until_ms = NULL,
                pending_start_cursor = NULL, pending_end_cursor = NULL
             WHERE device_id = ?1 AND pending_since_ms = ?2 AND pending_until_ms = ?3
               AND pending_start_cursor IS ?4 AND pending_end_cursor IS ?5",
            params![
                id,
                gap.start.at_ms,
                gap.end.at_ms,
                gap.start.cursor,
                gap.end.cursor
            ],
        )?;
        Ok(())
    }

    pub(crate) fn record_device_connection(&self, id: &str, stamp: PresenceStamp) -> Result<()> {
        self.conn.execute(
            "UPDATE device_connections SET last_connected_ms = ?2, last_cursor = ?3
             WHERE device_id = ?1",
            params![id, stamp.at_ms, stamp.cursor],
        )?;
        Ok(())
    }

    pub(crate) fn request_before_gap_end(
        &self,
        session: &SessionId,
        seq: i64,
        at_ms: TimestampMs,
        end: PresenceStamp,
    ) -> Result<bool> {
        let Some(cursor) = end.cursor else {
            return Ok(at_ms <= end.at_ms);
        };
        // Requests written before the cursor was introduced predate any cursor boundary.
        Ok(!self
            .conn
            .prepare_cached(
                "SELECT 1 FROM catch_up_events WHERE session_id = ?1 AND seq = ?2 AND id > ?3",
            )?
            .exists(params![session.as_str(), seq, cursor])?)
    }

    /// The count pass visits compact indexed metadata in bounded pages. It never
    /// decodes the resolution, request, tool arguments or adjacent notice.
    pub(crate) fn catch_up_resolution_page(
        &self,
        gap: Gap,
        before: Option<&ResolutionRef>,
        limit: usize,
    ) -> Result<Vec<ResolutionRef>> {
        const FIELDS: &str = "
            SELECT e.at_ms, e.session_id, e.seq,
               CASE WHEN json_valid(e.body) THEN json_extract(e.body, '$.request') END,
               CASE WHEN json_valid(e.body) THEN json_extract(e.body, '$.outcome.outcome') END,
               CASE WHEN json_valid(e.body) THEN json_extract(e.body, '$.by.by') END,
               CASE WHEN json_valid(e.body) THEN json_extract(e.body, '$.by.device') END,
               e.source, c.id";
        fn read(r: &rusqlite::Row<'_>) -> rusqlite::Result<ResolutionRef> {
            Ok(ResolutionRef {
                at_ms: r.get(0)?,
                session: SessionId::from(r.get::<_, String>(1)?),
                seq: r.get(2)?,
                request: r.get(3)?,
                outcome: r.get(4)?,
                resolver: r.get(5)?,
                device: r.get(6)?,
                source: r.get(7)?,
                cursor: r.get(8)?,
            })
        }
        let limit = limit as i64;
        if let (Some(start), Some(end)) = (gap.start.cursor, gap.end.cursor) {
            let mut statement = self.conn.prepare_cached(&format!(
                "{FIELDS} FROM catch_up_events c INDEXED BY catch_up_events_kind
                 CROSS JOIN events e ON e.session_id = c.session_id AND e.seq = c.seq
                 WHERE c.kind = 'permission_resolved' AND c.id > ?1 AND c.id <= ?2
                 ORDER BY c.id DESC LIMIT ?3"
            ))?;
            let end = before.and_then(|r| r.cursor).map_or(end, |id| id - 1);
            return Ok(statement
                .query_map(params![start, end, limit], read)?
                .collect::<rusqlite::Result<_>>()?);
        }
        let mut statement = self.conn.prepare_cached(&format!(
            "{FIELDS} FROM events e INDEXED BY events_catch_up_time
             LEFT JOIN catch_up_events c ON c.session_id = e.session_id AND c.seq = e.seq
             WHERE e.kind = 'permission_resolved' AND e.at_ms >= ?1 AND e.at_ms <= ?2
               AND (?3 IS NULL OR c.id IS NULL OR c.id <= ?3)
               AND (?4 IS NULL OR (e.at_ms, e.session_id, e.seq) < (?4, ?5, ?6))
             ORDER BY e.at_ms DESC, e.session_id DESC, e.seq DESC LIMIT ?7"
        ))?;
        let (at_ms, session, seq) = before.map_or((None, "", 0), |r| {
            (Some(r.at_ms), r.session.as_str(), r.seq)
        });
        Ok(statement
            .query_map(
                params![
                    gap.since_ms(),
                    gap.end.at_ms,
                    gap.end.cursor,
                    at_ms,
                    session,
                    seq,
                    limit,
                ],
                read,
            )?
            .collect::<rusqlite::Result<_>>()?)
    }

    pub(crate) fn first_resolution_request(
        &self,
        resolution: &ResolutionRef,
        request: &str,
    ) -> Result<Option<i64>> {
        // Request IDs can be reused. Deduplicate only within this occurrence.
        let Some(seq) = self
            .conn
            .prepare_cached(
                "SELECT q.seq FROM events q INDEXED BY events_request_id
             WHERE q.session_id = ?1 AND q.kind = 'permission_requested'
               AND (CASE WHEN json_valid(q.body) THEN json_extract(q.body, '$.request') END) = ?2
               AND q.seq < ?3
             ORDER BY q.seq DESC LIMIT 1",
            )?
            .query_row(
                params![resolution.session.as_str(), request, resolution.seq],
                |row| row.get::<_, i64>(0),
            )
            .optional()?
        else {
            return Ok(None);
        };
        let duplicate = self
            .conn
            .prepare_cached(
                "SELECT 1 FROM events INDEXED BY events_resolution_request
             WHERE session_id = ?1 AND kind = 'permission_resolved'
               AND (CASE WHEN json_valid(body) THEN json_extract(body, '$.request') END) = ?2
               AND seq > ?3 AND seq < ?4",
            )?
            .exists(params![
                resolution.session.as_str(),
                request,
                seq,
                resolution.seq
            ])?;
        Ok((!duplicate).then_some(seq))
    }

    pub(crate) fn catch_up_event(
        &self,
        session: &SessionId,
        seq: i64,
    ) -> Result<Option<EventKind>> {
        let body = self
            .conn
            .prepare_cached("SELECT body FROM events WHERE session_id = ?1 AND seq = ?2")?
            .query_row(params![session.as_str(), seq], |r| r.get::<_, String>(0))
            .optional()?;
        Ok(body.and_then(|body| serde_json::from_str(&body).ok()))
    }

    pub(crate) fn catch_up_followed_by(&self, r: &ResolutionRef, kind: &str) -> Result<bool> {
        Ok(self
            .conn
            .prepare_cached(
                "SELECT 1 FROM events
             WHERE session_id = ?1 AND seq = ?2 AND at_ms = ?3 AND kind = ?4 AND source = ?5",
            )?
            .exists(params![
                r.session.as_str(),
                r.seq + 1,
                r.at_ms,
                kind,
                r.source
            ])?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn catch_up_migrates_an_existing_pending_gap_without_moving_its_end() {
        let home = tempfile::tempdir().unwrap();
        let db = home.path().join("store.sqlite");
        let store = Store::open(&db).unwrap();
        store.conn.execute_batch(
            "DROP TABLE device_connections;
             CREATE TABLE device_connections (
                 device_id TEXT PRIMARY KEY, last_connected_ms INTEGER NOT NULL, pending_since_ms INTEGER
             );
             INSERT INTO device_connections VALUES ('phone', 250, 100);",
        ).unwrap();
        drop(store);

        let store = Store::open(&db).unwrap();
        store
            .record_device_connection(
                "phone",
                PresenceStamp {
                    at_ms: 500,
                    cursor: Some(12),
                },
            )
            .unwrap();
        let gap = store.pending_device_gap("phone").unwrap().unwrap();
        assert_eq!(
            gap.start,
            PresenceStamp {
                at_ms: 100,
                cursor: None
            }
        );
        assert_eq!(
            gap.end,
            PresenceStamp {
                at_ms: 250,
                cursor: None
            }
        );
    }

    #[test]
    fn catch_up_presence_preserves_both_boundaries_through_later_updates() {
        let mut store = Store::open_in_memory().unwrap();
        store.insert_device("phone", "Phone", &[0], 1).unwrap();
        let stamp = |at_ms, cursor| PresenceStamp {
            at_ms,
            cursor: Some(cursor),
        };
        store
            .begin_device_connection("phone", stamp(1_000, 3), Some(120), None)
            .unwrap();
        store
            .record_device_connection("phone", stamp(1_010, 5))
            .unwrap();
        store
            .begin_device_connection("phone", stamp(1_130, 9), Some(120), None)
            .unwrap();
        store
            .record_device_connection("phone", stamp(1_300, 11))
            .unwrap();
        store
            .begin_device_connection("phone", stamp(1_450, 15), Some(120), None)
            .unwrap();
        let gap = Gap {
            start: stamp(1_010, 5),
            end: stamp(1_130, 9),
        };
        assert_eq!(store.pending_device_gap("phone").unwrap(), Some(gap));
        store
            .finish_device_gap(
                "phone",
                Gap {
                    end: stamp(1_450, 15),
                    ..gap
                },
            )
            .unwrap();
        assert_eq!(store.pending_device_gap("phone").unwrap(), Some(gap));
        store.finish_device_gap("phone", gap).unwrap();
        assert_eq!(store.pending_device_gap("phone").unwrap(), None);
    }
}
