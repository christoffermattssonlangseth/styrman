use super::{OptionalExtension, Store, params};
use crate::daemon::usage_history::CostRecord;
use anyhow::Result;
use styr_core::ids::SessionId;

pub(super) const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS session_usage (
    session TEXT PRIMARY KEY,
    ended_ms INTEGER,
    data TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS token_cursor (session TEXT PRIMARY KEY REFERENCES sessions(id) ON DELETE CASCADE, data TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS token_samples (
 session TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE, key TEXT NOT NULL, turn INTEGER NOT NULL, model TEXT, at INTEGER NOT NULL,
 input INTEGER NOT NULL, output INTEGER NOT NULL, cache_read INTEGER NOT NULL, cache_write INTEGER NOT NULL,
 PRIMARY KEY(session,key)
);
CREATE INDEX IF NOT EXISTS token_samples_period ON token_samples(session,at);
";

impl Store {
    pub(crate) fn save_cost_record(&mut self, record: &CostRecord) -> Result<()> {
        self.conn.execute(
            "INSERT INTO session_usage (session, ended_ms, data) VALUES (?1, ?2, ?3)
             ON CONFLICT(session) DO UPDATE SET ended_ms=excluded.ended_ms, data=excluded.data",
            params![
                record.session.as_str(),
                record.ended_ms,
                serde_json::to_string(record)?
            ],
        )?;
        Ok(())
    }

    pub(crate) fn cost_record(&self, session: &SessionId) -> Result<Option<CostRecord>> {
        let row: Option<String> = self
            .conn
            .query_row(
                "SELECT data FROM session_usage WHERE session=?1",
                [session.as_str()],
                |row| row.get(0),
            )
            .optional()?;
        Ok(row.map(|json| serde_json::from_str(&json)).transpose()?)
    }

    pub(crate) fn completed_cost_records(&self) -> Result<Vec<CostRecord>> {
        let mut statement = self
            .conn
            .prepare("SELECT data FROM session_usage WHERE ended_ms IS NOT NULL")?;
        let rows = statement.query_map([], |row| row.get::<_, String>(0))?;
        Ok(rows
            .filter_map(Result::ok)
            .filter_map(|json| serde_json::from_str(&json).ok())
            .collect())
    }
}

use crate::daemon::tokens::{Cursor, Sample};
use styr_core::usage::Tokens;
impl Store {
    pub(crate) fn token_cursor(&self, id: &SessionId) -> Result<Option<Cursor>> {
        let data: Option<String> = self
            .conn
            .query_row(
                "SELECT data FROM token_cursor WHERE session=?1",
                [id.as_str()],
                |r| r.get(0),
            )
            .optional()?;
        Ok(data.map(|s| serde_json::from_str(&s)).transpose()?)
    }
    pub(crate) fn save_token_samples(
        &mut self,
        id: &SessionId,
        c: &Cursor,
        samples: &[Sample],
        reset: bool,
    ) -> Result<()> {
        let tx = self.conn.transaction()?;
        if reset {
            tx.execute("DELETE FROM token_samples WHERE session=?1", [id.as_str()])?;
        }
        for s in samples {
            tx.execute("INSERT INTO token_samples(session,key,turn,model,at,input,output,cache_read,cache_write) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9)
              ON CONFLICT(session,key) DO UPDATE SET input=MAX(input,excluded.input), output=MAX(output,excluded.output), cache_read=MAX(cache_read,excluded.cache_read), cache_write=MAX(cache_write,excluded.cache_write)",params![id.as_str(),s.key,i64::try_from(s.turn)?,s.model,s.at,i64::try_from(s.tokens.input)?,i64::try_from(s.tokens.output)?,i64::try_from(s.tokens.cache_read)?,i64::try_from(s.tokens.cache_write)?])?;
        }
        tx.execute("INSERT INTO token_cursor(session,data) VALUES(?1,?2) ON CONFLICT(session) DO UPDATE SET data=excluded.data",params![id.as_str(),serde_json::to_string(c)?])?;
        tx.commit()?;
        Ok(())
    }
    pub(crate) fn token_totals(
        &self,
        id: &SessionId,
        since: i64,
    ) -> Result<Vec<(Option<String>, Tokens)>> {
        let mut stmt=self.conn.prepare("SELECT model,SUM(input),SUM(output),SUM(cache_read),SUM(cache_write) FROM token_samples WHERE session=?1 AND at>=?2 GROUP BY model")?;
        Ok(stmt
            .query_map(params![id.as_str(), since], |r| {
                Ok((
                    r.get(0)?,
                    Tokens {
                        input: r.get::<_, i64>(1)? as u64,
                        output: r.get::<_, i64>(2)? as u64,
                        cache_read: r.get::<_, i64>(3)? as u64,
                        cache_write: r.get::<_, i64>(4)? as u64,
                    },
                ))
            })?
            .collect::<rusqlite::Result<_>>()?)
    }
}
