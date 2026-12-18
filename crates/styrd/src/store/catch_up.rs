use super::Store;
use anyhow::Result;
use rusqlite::{Connection, OpenFlags, OptionalExtension, params};
use std::path::{Path, PathBuf};
use std::time::Duration;
use styr_core::event::{EventKind, TimestampMs};
use styr_core::ids::SessionId;

pub(crate) const RESOLUTION_PAGE: usize = 512;

pub(crate) struct ResolutionRef {
    pub at_ms: TimestampMs,
    pub session: SessionId,
    pub seq: i64,
    pub request: Option<String>,
    pub outcome: Option<String>,
    pub resolver: Option<String>,
    pub device: Option<String>,
    pub source: String,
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

    pub(crate) fn open_presence_writer(path: &Path) -> Result<Self> {
        let conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
        conn.busy_timeout(Duration::from_millis(150))?;
        conn.pragma_update(None, "foreign_keys", "ON")?;
        Ok(Self {
            conn,
            summary_token_totals: Default::default(),
        })
    }

    /// Save a pending absence before updating live presence. The pending cursor
    /// survives failed sends, reconnects and daemon restarts.
    pub(crate) fn begin_device_connection(
        &self,
        id: &str,
        now: TimestampMs,
        min_gap_ms: i64,
    ) -> Result<()> {
        self.conn.execute(
            "INSERT INTO device_connections (device_id, last_connected_ms) VALUES (?1, ?2)
             ON CONFLICT(device_id) DO UPDATE SET
               pending_since_ms = COALESCE(pending_since_ms,
                 CASE WHEN last_connected_ms <= ?3 THEN last_connected_ms END),
               last_connected_ms = MAX(last_connected_ms, excluded.last_connected_ms)",
            params![id, now, now.saturating_sub(min_gap_ms)],
        )?;
        Ok(())
    }

    pub(crate) fn pending_device_gap(&self, id: &str) -> Result<Option<TimestampMs>> {
        Ok(self
            .conn
            .query_row(
                "SELECT pending_since_ms FROM device_connections WHERE device_id = ?1",
                [id],
                |r| r.get(0),
            )
            .optional()?
            .flatten())
    }

    pub(crate) fn finish_device_gap(&self, id: &str, since_ms: TimestampMs) -> Result<()> {
        self.conn.execute(
            "UPDATE device_connections SET pending_since_ms = NULL
             WHERE device_id = ?1 AND pending_since_ms = ?2",
            params![id, since_ms],
        )?;
        Ok(())
    }

    pub(crate) fn record_device_connection(&self, id: &str, now: TimestampMs) -> Result<()> {
        self.conn.execute(
            "UPDATE device_connections SET last_connected_ms = MAX(last_connected_ms, ?2)
             WHERE device_id = ?1",
            params![id, now],
        )?;
        Ok(())
    }

    /// The count pass visits compact indexed metadata in bounded pages. It never
    /// decodes the resolution, request, tool arguments or adjacent notice.
    pub(crate) fn catch_up_resolution_page(
        &self,
        since_ms: TimestampMs,
        until_ms: TimestampMs,
        before: Option<&ResolutionRef>,
        limit: usize,
    ) -> Result<Vec<ResolutionRef>> {
        let mut statement = self.conn.prepare_cached(
            "SELECT at_ms, session_id, seq,
               CASE WHEN json_valid(body) THEN json_extract(body, '$.request') END,
               CASE WHEN json_valid(body) THEN json_extract(body, '$.outcome.outcome') END,
               CASE WHEN json_valid(body) THEN json_extract(body, '$.by.by') END,
               CASE WHEN json_valid(body) THEN json_extract(body, '$.by.device') END,
               source
             FROM events INDEXED BY events_catch_up_time
             WHERE kind = 'permission_resolved' AND at_ms > ?1 AND at_ms <= ?2
               AND (at_ms, session_id, seq) < (?3, ?4, ?5)
             ORDER BY at_ms DESC, session_id DESC, seq DESC LIMIT ?6",
        )?;
        let (at_ms, session, seq) = before.map_or((until_ms.saturating_add(1), "", 0), |r| {
            (r.at_ms, r.session.as_str(), r.seq)
        });
        let rows = statement.query_map(
            params![since_ms, until_ms, at_ms, session, seq, limit as i64],
            |r| {
                Ok(ResolutionRef {
                    at_ms: r.get(0)?,
                    session: SessionId::from(r.get::<_, String>(1)?),
                    seq: r.get(2)?,
                    request: r.get(3)?,
                    outcome: r.get(4)?,
                    resolver: r.get(5)?,
                    device: r.get(6)?,
                    source: r.get(7)?,
                })
            },
        )?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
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
    fn catch_up_presence_never_moves_backwards_and_pending_survives_touches() {
        let mut store = Store::open_in_memory().unwrap();
        store.insert_device("phone", "Phone", &[0], 1).unwrap();
        store.begin_device_connection("phone", 1_000, 120).unwrap();
        store.record_device_connection("phone", 1_010).unwrap();
        store.record_device_connection("phone", 800).unwrap();
        store.begin_device_connection("phone", 900, 120).unwrap();
        store.begin_device_connection("phone", 1_100, 120).unwrap();
        assert_eq!(store.pending_device_gap("phone").unwrap(), None);
        store.begin_device_connection("phone", 1_220, 120).unwrap();
        store.record_device_connection("phone", 1_300).unwrap();
        store.begin_device_connection("phone", 1_340, 120).unwrap();
        assert_eq!(store.pending_device_gap("phone").unwrap(), Some(1_100));
        store.finish_device_gap("phone", 1_101).unwrap();
        assert_eq!(store.pending_device_gap("phone").unwrap(), Some(1_100));
        store.finish_device_gap("phone", 1_100).unwrap();
        assert_eq!(store.pending_device_gap("phone").unwrap(), None);
    }
}
